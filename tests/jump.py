"""PTY regression for the centered scroll-jump hint, click/Ctrl+End and narrow layouts."""
import re
import signal
import tempfile
import termios
import threading

from terminal import Terminal
from tools import Harness, MODEL, PRIVATE

HINT = '↓ Jump to latest message · Ctrl+End'


def find_row(view, needle):
    lines = view.screen.text().splitlines()
    row = next(i for i, line in enumerate(lines) if needle in line)
    return row, lines[row]


def click(view, row, column):
    view.send(f'\x1b[<0;{column + 1};{row + 1}M\x1b[<0;{column + 1};{row + 1}m')


def check(h):
    (h.root / 'notes.txt').write_text('note-body')
    long_reply = '\n'.join(f'answer-line-{i:02}' for i in range(55))
    h.script = [[('read', {'path': 'notes.txt'})], long_reply]
    sid = h.run('new', '--tools', 'read')['session']
    h.run('ask', '--session', sid, 'first question')
    started, release = threading.Event(), threading.Event()

    def scripted(body):
        text = body['messages'][-1]['content']
        if text == 'holding':
            started.set()
            assert release.wait(10)
            return 'held reply'
        assert text == 'queued'
        return 'queued reply'

    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait(MODEL, '────')
        view.wait_status(None, 'answer-line-54')
        # A wheel round trip must restore every row, including the cleared hint.
        initial = view.screen.text()
        offset = len(view.seen)
        view.send('\x1b[<64;22;10M')
        view.wait(HINT)
        view.send('\x1b[<65;22;10M')
        view.wait('answer-line-54', absent=(HINT,))
        assert view.screen.text() == initial, view.screen.text()
        frames = view.seen[offset:]
        assert frames.count(b'\x1b[?2026h') == frames.count(b'\x1b[?2026l') >= 2

        # Arrows should move between draft rows before scrolling the chat.
        view.send('\x1b[200~abcd\n中\nwxyz\x1b[201~')
        view.wait('abcd', 'wxyz')
        view.send('\x1b[A\x1b[A!')
        view.wait('abcd!', absent=(HINT,))
        view.send('\x1b[B*')
        view.wait('中*', absent=(HINT,))
        view.send('\x15')
        view.wait('answer-line-54', absent=('abcd!', '中*', 'wxyz'))
        h.script = scripted
        h.run('ask', '--session', sid, '--detach', 'holding')
        assert started.wait(5)
        h.run('ask', '--session', sid, '--detach', 'queued')
        view.wait('Working', '1 queued')
        view.send('draft-keep')
        view.wait('  draft-keep')

        for _ in range(6):
            view.send('\x1b[5~')
        view.wait(HINT, 'Thinking', 'Working', '1 queued', 'first question', 'draft-keep')
        text = view.screen.text()
        assert not re.search(r'↑\s*\d+/\d+', text) and '↑' not in text, text
        row, line = find_row(view, HINT)
        assert line.strip() == HINT, line
        assert row + 1 < view.screen.row, (row, view.screen.row, text)
        center = (line.index('↓') + line.index('Ctrl+End') + len('Ctrl+End')) / 2
        assert abs(center - (view.screen.cols - 1) / 2) <= 2, (center, line)
        top = text.splitlines()[0]

        thinking_row, thinking = find_row(view, 'Thinking')
        click(view, thinking_row, len(thinking) - len(thinking.lstrip()))
        view.wait(PRIVATE, HINT)
        assert view.screen.text().splitlines()[0] == top
        thought_row, thought = find_row(view, PRIVATE)
        click(view, thought_row, len(thought) - len(thought.lstrip()))
        view.wait(absent=(PRIVATE,))
        assert HINT in view.screen.text() and view.screen.text().splitlines()[0] == top

        row, line = find_row(view, HINT)
        click(view, row, (line.index('↓') + line.index('Ctrl+End')) // 2)
        view.wait('holding', 'Working', '1 queued', 'draft-keep', absent=(HINT,))

        view.send('\x1b[5~')
        view.wait(HINT)
        view.send('\x1b[1;5F')
        view.wait('holding', absent=(HINT,))
        assert 'draft-keep' in view.screen.text()

        view.send('\x1b[5~')
        view.wait(HINT)
        view.screen.resize(25, 36)
        termios.tcsetwinsize(view.slave, (25, 36))
        view.process.send_signal(signal.SIGWINCH)
        view.send('\x1b[5~')
        view.wait('↓ Jump to latest · Ctrl+End', absent=(HINT,))
        narrow = view.screen.text()
        assert HINT not in narrow
        row, line = find_row(view, '↓ Jump to latest')
        assert len(line) <= 36 and row < view.screen.row, (row, view.screen.row, narrow)
        view.send('\x1b[1;5F')
        view.wait('holding', absent=('↓ Jump to latest',))

        release.set()
        view.wait_status(None, 'queued reply')
        view.detach()
    finally:
        release.set()
        view.close()
    print('PASS: jump hint, click/Ctrl+End, Working/queue, thinking hit, draft and narrow layout')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-jump-') as tmp, Harness(tmp) as harness:
        check(harness)
