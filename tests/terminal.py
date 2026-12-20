"""Run two xh clients in independent Unix PTYs, with an isolated profile.

Build first, then run `python3 tests/terminal.py [path/to/xh]`.
"""
import json
import os
import pty
import re
import select
import signal
import shutil
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

from screen import Screen

BINARY = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/xh').resolve(strict=True)


class Terminal:
    def __init__(self, env, *args, binary=BINARY, size=(25, 120)):
        self.fd, self.slave = pty.openpty()
        self.original = termios.tcgetattr(self.slave)
        termios.tcsetwinsize(self.slave, size)
        self.process = subprocess.Popen([binary, *args], env=env, stdin=self.slave,
                                        stdout=self.slave, stderr=self.slave, start_new_session=True)
        self.screen = Screen(*size)
        self.seen = b''

    def wait(self, *markers, absent=()):
        deadline = time.monotonic() + 6
        while True:
            visible = self.screen.text()
            if all(m in visible for m in markers) and not any(m in visible for m in absent):
                return
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.fd], [], [], remaining)[0]:
                raise AssertionError(f'expected {markers!r}, absent {absent!r}, screen:\n{visible}')
            chunk = os.read(self.fd, 65536)
            self.screen.feed(chunk)
            self.seen += chunk

    def send(self, text):
        os.write(self.fd, text.encode())

    def detach(self):
        self.send('\x04')
        self.wait('Detached.')
        assert self.process.wait(timeout=3) == 0
        self.check_restored()

    def check_restored(self):
        assert termios.tcgetattr(self.slave) == self.original
        assert b'\x1b[?1049l' in self.seen

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
        self.process.wait(timeout=3)
        os.close(self.fd)
        os.close(self.slave)


def check(home):
    env = dict(HOME=home, XH_HOME=str(Path(home) / 'profile'), TERM='xterm-256color', LANG='C.UTF-8')
    clients = []

    def terminal(*args, binary=BINARY):
        clients.append(Terminal(env, *args, binary=binary))
        return clients[-1]

    def run(*args):
        result = subprocess.run([BINARY, *args, '--json'], env=env, capture_output=True,
                                check=True, timeout=6)
        return json.loads(result.stdout)

    try:
        a = terminal('new', '--title', 'shared-demo')
        version = 'v' + subprocess.check_output([BINARY, '--version'], env=env, text=True).split()[1]
        a.wait(version, '────', absent=('connected', 'shared-demo', 'X Harness', '▄'))
        assert a.screen.text().splitlines()[0].strip() == version
        a.send('/status\r')
        a.wait('1 connected', 'shared-demo')
        assert run('sessions')['sessions'] == []
        sid = re.search(r'\b[a-f0-9]{32}\b', a.screen.text())[0]
        picker = terminal('resume')
        picker.wait('No sessions in current folder', absent=('shared-demo',))
        picker.send('\x1b')
        picker.wait(absent=('Resume session',))
        assert picker.process.wait(timeout=3) == 0
        picker.check_restored()
        b = terminal('attach', sid)
        b.wait(version, '────', absent=('connected', 'shared-demo'))
        a.wait('2 connected')
        a.send('\x1b')
        a.wait(version, absent=('connected',))
        b.send('/status\r')
        b.wait('2 connected')
        assert not run('history', sid)['turns']
        b.send('local-draft')
        b.wait('  local-draft', absent=('connected',))
        a.send('first-task-streaming\r')
        for view in [a, b]:
            view.wait('  first-task-streaming\n\n\n  fir', 'Working')
        assert b'local-draft' not in a.seen
        assert '  local-draft' in b.screen.text()
        assert b'\x1b[48;5;' in b.seen
        b.send('\x15second-task\r')
        a.wait('  second-task', '○ Queued', '1 queued')
        b.send('\x03')
        for view in [a, b]:
            view.wait('  first-task-streaming', '× Cancelled', '  second-task', 'Working', absent=('○ Queued',))
        b.send('/status\r')
        b.wait('2 connected')
        a.detach()
        b.wait('1 connected')
        b.detach()
        # With no watchers, the accepted turn still has to complete exactly once.
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            status = run('server', 'status')
            if status['connected'] == 0 and status['busy'] == 0:
                break
            time.sleep(0.02)
        else:
            raise AssertionError('service did not finish unattended work')
        rows = run('history', sid)['turns']
        assert [t['status'] for t in rows] == ['cancelled', 'completed']
        assert rows[1]['output'] == 'second-task'
        c = terminal('resume')
        c.wait('Resume session', 'Current folder', 'shared-demo', '0 connected')
        c.send('no-such-session')
        c.wait('No matches')
        c.send('\x15SHARED')
        c.wait('shared-demo', 'SHARED', absent=('No matches',))
        c.send('\r')
        c.wait('  second-task\n\n\n  second-task', absent=('Working', '2 turns'))
        # Queue input alongside each resize. Each draft must appear without
        # a later key waking the terminal reader.
        for width in range(65, 49, -1):
            c.screen.resize(12, width)
            termios.tcsetwinsize(c.slave, (12, width))
            c.process.send_signal(signal.SIGWINCH)
            c.send(f'\x15你好{width}')
            c.wait(f'  你好{width}')
        c.send('\x15你好\r')
        c.wait('  你好\n\n\n  你好', absent=('Working', 'Running'))
        c.detach()
        assert len(run('history', sid)['turns']) == 3
        run('server', 'stop')
        # Start a service owned by this terminal, then lose it mid-turn.
        # Replace a private copy while it runs, as a rebuild or upgrade can do.
        binary = Path(home) / 'xh'
        shutil.copy2(BINARY, binary)
        d = terminal('resume', sid, binary=binary)
        d.wait('  你好\n\n\n  你好', '────', absent=('connected',))
        d.send('\x1b[5~')
        d.wait(version, 'first-task-streaming')
        d.send('\x1b[6~')
        d.wait('  你好\n\n\n  你好', absent=(version,))
        d.send('interrupted-work\r')
        d.wait('Working', '  interrupted-work\n\n\n  inter')
        d.send('private-text')
        d.wait('  private-text')
        replacement = Path(home) / 'next'
        shutil.copy2(BINARY, replacement)
        os.replace(replacement, binary)
        old_pid = run('server', 'status')['pid']
        os.kill(old_pid, signal.SIGKILL)
        d.wait('  interrupted-work', '! Interrupted', '  private-text', absent=('Working',))
        d.send('-kept')
        d.wait('  private-text-kept')
        d.send('\r')
        d.wait('  private-text-kept\n\n\n  private-text-kept', absent=('Working',))
        assert run('server', 'status')['pid'] != old_pid
        if sys.platform.startswith('linux'):
            assert not Path(f'/proc/{old_pid}').exists(), 'client did not reap old daemon'
        d.detach()
        picker = terminal('resume')
        picker.wait('Enter open')
        picker.process.send_signal(signal.SIGTERM)
        picker.wait(absent=('Enter open',))
        assert picker.process.wait(timeout=3) == 0
        picker.check_restored()
        print('PASS: live stream, independent drafts, remote cancel, detach, replay, resize, Unicode and recovery')
    finally:
        for view in clients:
            view.close()
        status = run('server', 'status')
        if status['running']:
            if status['busy']:
                # Only the service in this freshly created test profile is ours.
                os.kill(status['pid'], signal.SIGTERM)
            else:
                run('server', 'stop')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-pty-') as home:
        check(home)
