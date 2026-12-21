"""Check single-cell blinking and phase changes against a blocked local gateway."""
import re
import signal
import tempfile
import termios
import threading

from terminal import Terminal
from tools import Harness, MODEL


def check_pulse(view):
    view.wait(rule=r'── • Working ─+')
    lit = view.top_rule()
    assert view.screen.text().count('Working') == 1
    assert 'Queue a message' not in view.screen.text()
    lines = view.screen.text().splitlines()
    assert set(lines[view.screen.row + 1].strip()) == {'─'}
    cursor = view.screen.row, view.screen.col
    before = len(view.seen)
    view.wait(rule=r'──   Working ─+')
    assert view.top_rule() == lit.replace('•', ' ')
    assert cursor == (view.screen.row, view.screen.col)
    view.wait(rule=r'── • Working ─+')
    assert view.top_rule() == lit
    assert b'Working' not in view.seen[before:]
    assert cursor == (view.screen.row, view.screen.col)


def check_phases(h):
    from timing import install
    reason, text, finish = (threading.Event() for _ in range(3))

    def stream(body, emit):
        assert reason.wait(10)
        emit({'reasoning_content': 'private-thought'})
        assert text.wait(10)
        emit({'content': 'streamed-reply'})
        assert finish.wait(10)
        emit({}, 'stop')

    install(stream)
    sid = h.run('new')['session']
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait(MODEL)
        view.send('phase-question\r')
        view.wait_status('Working', 'phase-question')
        reason.set()
        view.wait_status('Thinking', absent=('private-thought',))
        text.set()
        view.wait_status('Generating', 'streamed-reply')
        finish.set()
        view.wait_status(None, 'streamed-reply')
        turn, = h.run('history', sid)['turns']
        assert turn['status'] == 'completed' and turn['output'] == 'streamed-reply'
        view.detach()
    finally:
        for gate in (reason, text, finish):
            gate.set()
        view.close()
    print('PASS: Working, Thinking, Generating and a cleared border in a single turn')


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
        check_pulse(view)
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
        check_pulse(view)
        for size in [(20, 90), (25, 120)]:
            view.screen.resize(*size)
            termios.tcsetwinsize(view.slave, size)
            view.process.send_signal(signal.SIGWINCH)
            # The resize itself repaints the whole rule and may deliver more
            # than one SIGWINCH. Measure a cycle after the first dark frame.
            view.wait('draft-edit', rule=r'──   Working ─+')
            check_pulse(view)
        view.send('\x1b')
        view.wait_status(None, 'Cancelled', 'draft-edit')
        assert h.run('history', sid)['turns'][0]['status'] == 'cancelled'
        h.release.set()
        assert released.wait(5)
        h.script = ['done-reply']
        view.send('\x15finish-question\r')
        view.wait_status(None, 'done-reply', absent=('cancelled-reply',))
        assert not re.search(r'[\u2800-\u28ff]', view.seen.decode('utf-8', 'replace'))
        view.detach()
    finally:
        h.release.set()
        view.close()
    print('PASS: pulse border during silent requests, edits, resize, cancel and completion')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-working-') as tmp, Harness(tmp) as harness:
        check(harness)
    with tempfile.TemporaryDirectory(prefix='xh-phases-') as tmp, Harness(tmp) as harness:
        check_phases(harness)
