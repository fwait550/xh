"""Keep the top border moving even if no tokens arrive. Use a blocked local gateway."""
import re
import signal
import tempfile
import termios
import threading

from terminal import Terminal
from tools import Harness, MODEL


SPIN = re.compile(r'── ([⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏]) Working ─')


def check_spinner(view):
    view.wait('Working')
    lines = view.screen.text().splitlines()
    match = SPIN.search(lines[view.screen.row - 1])
    assert match and view.screen.text().count('Working') == 1, lines
    assert 'Queue a message' not in view.screen.text()
    assert set(lines[view.screen.row + 1].strip()) == {'─'}
    cursor = view.screen.row, view.screen.col
    # Only the spinner cell needs a repaint while the model is silent.
    before = len(view.seen)
    view.wait('Working', absent=(match[1],))
    assert SPIN.search(view.screen.text())
    assert b'Working' not in view.seen[before:]
    assert cursor == (view.screen.row, view.screen.col)


def check(h):
    sid = h.run('new', '--tools', 'read')['session']
    view = Terminal(h.env, 'attach', sid)
    released = threading.Event()

    def blocked(body):
        h.started.set()
        assert h.release.wait(10)
        released.set()
        return 'cancelled-reply'

    try:
        view.wait(MODEL)
        h.script = blocked
        view.send('blocked-question\r')
        assert h.started.wait(5)
        view.wait('blocked-question', 'Working')
        check_spinner(view)
        # Escape belongs to an open overlay before it can cancel work.
        view.send('/st')
        view.wait('/status', 'Working')
        view.send('\x1b')
        view.wait('/st', 'Working', absent=('/status', 'Cancelled'))
        view.send('\x15/status\r')
        view.wait('1 connected', 'Working')
        view.send('\x1b')
        view.wait('Working', absent=('connected', 'Cancelled'))
        view.send('draft-edit')
        view.wait('draft-edit')
        check_spinner(view)
        for size in [(20, 90), (25, 120)]:
            view.screen.resize(*size)
            termios.tcsetwinsize(view.slave, size)
            view.process.send_signal(signal.SIGWINCH)
            view.wait('draft-edit', 'Working')
            check_spinner(view)
        view.send('\x1b')
        view.wait('Cancelled', 'draft-edit', absent=('Working', 'Running'))
        assert h.run('history', sid)['turns'][0]['status'] == 'cancelled'
        h.release.set()
        assert released.wait(5)
        h.script = ['done-reply']
        view.send('\x15finish-question\r')
        view.wait('done-reply', absent=('Working', 'Running', 'cancelled-reply'))
        assert not re.search(r'[\u2800-\u28ff]', view.screen.text())
        view.detach()
    finally:
        h.release.set()
        view.close()
    print('PASS: single-cell Working animation during silent requests, edits, resize, cancel and completion')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-working-') as tmp, Harness(tmp) as harness:
        check(harness)
