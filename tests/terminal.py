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

    def top_rule(self):
        # Multiline drafts may put the cursor several lines below the rule.
        rows = self.screen.text().splitlines()[:self.screen.row]
        return next((r.strip() for r in reversed(rows) if r.lstrip().startswith('──')), '')

    def wait_status(self, status, *markers, **options):
        rule = r'─+' if status is None else rf'── [• ] {status}(?: · \d+ queued)? ─+'
        self.wait(*markers, rule=rule, **options)

    def wait(self, *markers, absent=(), rule=None, timeout=6):
        deadline = time.monotonic() + timeout
        while True:
            visible = self.screen.text()
            if (all(m in visible for m in markers) and not any(m in visible for m in absent)
                    and (rule is None or re.fullmatch(rule, self.top_rule()))):
                return
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.fd], [], [], remaining)[0]:
                raise AssertionError(f'expected {markers!r}, absent {absent!r}, rule {rule!r}, screen:\n{visible}')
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
    # Imported lazily: provider imports Terminal from this module.
    from provider import Gateway, MODEL

    profile = Path(home) / 'profile'
    profile.mkdir(mode=0o700)
    gateway = Gateway()
    (profile / 'settings.json').write_text(json.dumps({
        'provider': 'lab', 'model': MODEL, 'mode': 'read',
    }))
    (profile / 'models.json').write_text(json.dumps({'providers': {'lab': {
        'base_url': f'http://127.0.0.1:{gateway.port}/v1',
        'model_metadata': {MODEL: {'reasoning_efforts': {}}},
    }}}))
    env = dict(HOME=home, XH_HOME=str(profile), TERM='xterm-256color', LANG='C.UTF-8')
    clients = []
    releases = []

    def terminal(*args, binary=BINARY):
        clients.append(Terminal(env, *args, binary=binary))
        return clients[-1]

    def run(*args):
        result = subprocess.run([BINARY, *args, '--json'], env=env, capture_output=True,
                                check=True, timeout=6)
        return json.loads(result.stdout)

    def hold(chunks):
        gateway.configure('hold', chunks)
        events = (gateway.first_delta, gateway.release, gateway.hold_done)
        releases.append(events[1])
        return events

    def wait_status(predicate, message):
        deadline = time.monotonic() + 6
        while True:
            status = run('server', 'status')
            if predicate(status):
                return status
            assert time.monotonic() < deadline, f'{message}: {status}'

    try:
        a = terminal('new', '--title', 'shared-demo')
        version = 'v' + subprocess.check_output([BINARY, '--version'], env=env, text=True).split()[1]
        a.wait(version, '────', MODEL, absent=('connected', 'shared-demo', 'X Harness', '▄'))
        assert a.screen.text().splitlines()[0].strip() == version
        assert b'No model configured' not in a.seen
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
        first_delta, first_release, first_done = hold(['first-held-reply'])
        a.send('first-task-streaming\r')
        assert first_delta.wait(5), 'gateway did not stream first reply'
        for view in [a, b]:
            view.wait_status('Generating', '  first-task-streaming\n\n\n  first-held-reply')
        assert b'local-draft' not in a.seen
        assert '  local-draft' in b.screen.text()
        assert re.search(rb'\x1b\[[0-9;]*48;5;[0-9]+m', b.seen)
        second_delta, second_release, second_done = hold(['second-reply'])
        b.send('\x15second-task\x1b\r')
        a.wait('  second-task', '○ Queued', '1 queued')
        b.send('\x1b')
        assert second_delta.wait(5), 'gateway did not stream queued second reply'
        first_release.set()
        assert first_done.wait(5), 'first held response did not finish'
        for view in [a, b]:
            view.wait_status('Generating', '  first-task-streaming', 'first-held-reply', '× Cancelled',
                             '  second-task', 'second-reply', absent=('○ Queued',))
        b.send('/status\r')
        b.wait('2 connected')
        a.detach()
        b.wait('1 connected')
        b.detach()
        # With no watchers, the accepted queued turn still completes exactly once.
        before = wait_status(lambda s: s['connected'] == 0, 'clients did not detach')
        assert before['busy'] == 1, before
        second_release.set()
        assert second_done.wait(5), 'second held response did not finish'
        wait_status(lambda s: s['connected'] == 0 and s['busy'] == 0,
                    'service did not finish unattended work')
        rows = run('history', sid)['turns']
        assert [t['status'] for t in rows] == ['cancelled', 'completed']
        assert [t['output'] for t in rows] == ['first-held-reply', 'second-reply']
        c = terminal('resume')
        c.wait('Resume session', 'Current folder', 'shared-demo', '0 connected')
        c.send('no-such-session')
        c.wait('No matches')
        c.send('\x15SHARED')
        c.wait('shared-demo', 'SHARED', absent=('No matches',))
        c.send('\r')
        c.wait_status(None, '  second-task\n\n\n  second-reply', absent=('2 turns',))
        # Queue input alongside each resize. Each draft must appear without
        # a later key waking the terminal reader.
        for width in range(65, 49, -1):
            c.screen.resize(12, width)
            termios.tcsetwinsize(c.slave, (12, width))
            c.process.send_signal(signal.SIGWINCH)
            c.send(f'\x15你好{width}')
            c.wait(f'  你好{width}')
        gateway.configure('normal', ['third-reply'])
        c.send('\x15你好\r')
        c.wait_status(None, '  你好\n\n\n  third-reply')
        c.detach()
        rows = run('history', sid)['turns']
        assert len(rows) == 3
        assert [t['output'] for t in rows] == ['first-held-reply', 'second-reply', 'third-reply']
        run('server', 'stop')
        # Start a service owned by this terminal, then lose it mid-turn.
        # Replace a private copy while it runs, as a rebuild or upgrade can do.
        binary = Path(home) / 'xh'
        shutil.copy2(BINARY, binary)
        d = terminal('resume', sid, binary=binary)
        d.wait('  你好\n\n\n  third-reply', '────', absent=('connected',))
        d.send('\x1b[5~')
        d.wait(version, 'first-task-streaming')
        d.send('\x1b[6~')
        d.wait('  你好\n\n\n  third-reply', absent=(version,))
        interrupted_delta, interrupted_release, interrupted_done = hold(['interrupted-partial'])
        d.send('interrupted-work\r')
        assert interrupted_delta.wait(5), 'gateway did not stream interrupted reply'
        d.wait_status('Generating', '  interrupted-work\n\n\n  interrupted-partial')
        d.send('private-text')
        d.wait('  private-text')
        replacement = Path(home) / 'next'
        shutil.copy2(BINARY, replacement)
        os.replace(replacement, binary)
        old_pid = run('server', 'status')['pid']
        os.kill(old_pid, signal.SIGKILL)
        interrupted_release.set()
        assert interrupted_done.wait(5), 'interrupted held response did not finish'
        d.wait_status(None, '  interrupted-work', 'interrupted-partial', '! Interrupted', '  private-text')
        gateway.configure('normal', ['recovery-reply'])
        d.send('-kept')
        d.wait('  private-text-kept')
        d.send('\r')
        d.wait_status(None, '  private-text-kept\n\n\n  recovery-reply')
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
        for release in releases:
            release.set()
        for view in clients:
            view.close()
        try:
            status = run('server', 'status')
            if status['running']:
                if status['busy']:
                    # Only the service in this freshly created test profile is ours.
                    os.kill(status['pid'], signal.SIGTERM)
                else:
                    run('server', 'stop')
        finally:
            gateway.close()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-pty-') as home:
        check(home)
