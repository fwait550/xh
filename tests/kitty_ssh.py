"""Exercise Kitty Graphics discovery over an SSH-like controlling PTY."""
import fcntl
import os
import pty
import re
import select
import struct
import subprocess
import tempfile
import termios
import time

from images import png_bytes
from terminal import BINARY
from tools import Harness


QUERY = re.compile(rb'\x1b_Ga=q,i=(\d+),s=1,v=1,t=d,f=24;AAAA\x1b\\')
THEME = b'\x1b]11;?\x1b\\\x1b[?996n\x1b[c'
THEME_REPLY = b'\x1b]11;rgb:1111/1111/1111\x1b\\\x1b[?997;1n\x1b[?62;22c'
FRAME_END = b'\x1b[?2026l'
BLOCK = '▀'.encode()


def controlling_tty():
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def check(h, sid, mode, **overrides):
    env = dict(h.env, TERM='xterm-256color', SSH_TTY='/dev/pts/5')
    for key in ('TERM_PROGRAM', 'KITTY_WINDOW_ID', 'TMUX', 'STY', 'COLORFGBG', 'NO_COLOR'):
        env.pop(key, None)
    env.update(overrides)
    fd, slave = pty.openpty()
    original = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('4H', 42, 110, 1100, 420))
    proc = subprocess.Popen([BINARY, 'attach', sid], env=env, stdin=slave, stdout=slave,
                            stderr=slave, preexec_fn=controlling_tty)

    def until(marker, frame=True):
        data = bytearray()
        deadline = time.monotonic() + 6
        while marker not in data or frame and FRAME_END not in data[data.index(marker):]:
            assert select.select([fd], [], [], max(0, deadline - time.monotonic()))[0], (
                mode, marker, len(data), data[-300:])
            data.extend(os.read(fd, 65536))
        return bytes(data)

    def placement(data, ratio):
        command = re.search(rb'\x1b_Ga=p,[^\x1b]*?c=(\d+),r=(\d+)', data)
        assert command, (mode, data[-220:])
        columns, rows = map(int, command.groups())
        assert abs(columns - rows * ratio) <= 1, (mode, columns, rows, ratio)

    try:
        probe = until(FRAME_END if mode == 'no-color' else THEME, frame=False)
        if mode == 'no-color':
            assert THEME not in probe
        queries = QUERY.findall(probe)
        if mode == 'multiplexer':
            assert not queries, probe
            reply = b''
        else:
            assert len(queries) == 1, probe
            reply = b'\x1b_Gi=' + queries[0] + b';OK\x1b\\'
        # Input in the same read as the startup replies must survive, in order.
        positive = mode in ('ok', 'no-color')
        early = reply if positive else b''
        if mode == 'error':
            early = reply.replace(b'OK', b'EINVAL: unsupported')
        theme = b'' if mode in ('no-color', 'silent') else THEME_REPLY
        os.write(fd, b'early-' + early + theme + b'keys')
        until(b'early-keys')
        os.write(fd, b'\x0f')
        frame = until(b'a=p,' if positive else BLOCK)
        if not positive:
            assert b'a=t,' not in frame and b'a=p,' not in frame
        if mode == 'late':
            os.write(fd, b'\x1b_Gi=98;OK\x1b\\' + reply[:-3])
            time.sleep(1.2)  # cross the APC timeout with the last part of OK and ST still pending
            os.write(fd, reply[-3:])
            frame = until(b'a=p,')
        if positive or mode == 'late':
            assert frame.count(b'a=t,') == 1 and BLOCK not in frame
            placement(frame, 1)
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('4H', 44, 110, 1100, 880))
            resized = until(b'a=p,')
            placement(resized, 2)
            assert b'a=t,' not in resized
        # Late errors and duplicate successes never appear in the composer.
        late = reply.replace(b'OK', b'EINVAL: unsupported') if mode == 'silent' else reply
        os.write(fd, late + b'-tail')
        edited = until(b'early-keys-tail')
        assert not re.search(rb'\x1b_Ga=[tpq],', edited), (mode, edited[-280:])
        os.write(fd, b'\x15\x04')
        until(b'\x1b[?1049l', frame=False)
        assert proc.wait(timeout=3) == 0 and termios.tcgetattr(slave) == original
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=3)
        os.close(fd)
        os.close(slave)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as home, Harness(home) as harness:
        (harness.root / 'sample.png').write_bytes(png_bytes((230, 90, 60)))
        session = harness.run('new', '--tools', 'read')['session']
        harness.script = [[('read', {'path': 'sample.png'})], 'view this picture']
        harness.run('ask', '--session', session, 'inspect')
        for case in ('ok', 'late', 'error', 'silent'):
            check(harness, session, case)
        check(harness, session, 'no-color', NO_COLOR='1')
        check(harness, session, 'multiplexer', TMUX='/tmp/test,1,0')
        check(harness, session, 'multiplexer', TERM='screen-256color')
    print('PASS: SSH graphics discovery, input preservation, fallback, resize and cache reuse')
