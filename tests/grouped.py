"""Grouped tool blocks: shared margins, tree rows, per-item folds and details."""
import json
import tempfile

from terminal import Terminal
from tools import Handler, Harness

DEFAULT_POST = Handler.do_POST


def click(view, needle):
    lines = view.screen.text().splitlines()
    row = next(i for i, line in enumerate(lines) if needle in line)
    col = lines[row].index(needle) + 1
    view.send(f'\x1b[<0;{col};{row + 1}M\x1b[<0;{col};{row + 1}m')


def ordered(text, *markers):
    pos = -1
    for marker in markers:
        pos = text.find(marker, pos + 1)
        assert pos >= 0, (marker, text)


def grouped_card(h):
    (h.root / 'notes.txt').write_text('line-one\nline-two\nsecret-body-marker\nline-four\n')
    docs = h.root / 'docs'
    docs.mkdir()
    for n in range(22):
        (docs / f'entry-{n:02}').touch()
    sid = h.run('new', '--tools', 'full')['session']
    h.script = [[('read', {'path': 'notes.txt', 'start_line': 2, 'end_line': 4}),
                 ('read', {'path': 'docs'}),
                 ('edit', {'path': 'log', 'content': 'first\nsecond'}),
                 ('shell', {'command': 'seq 101 112'}),
                 ('shell', {'command': 'printf oops >&2; exit 7'})], 'finished-reply']
    view = Terminal(h.env, 'attach', sid, size=(78, 110))
    try:
        view.wait('────')
        view.send('inspect\r')
        view.wait('finished-reply', '5 tools · 2 read · 2 shell · 1 edit',
                  'read notes.txt:2-4', 'read docs/', 'entry-00', 'entry-19',
                  'Created · 2 lines', 'shell seq 101 112', 'failed', 'oops',
                  absent=('entry-20', 'line-one', 'secret-body-marker', '· done'))
        raw = [line.rstrip() for line in view.screen.text().splitlines()]
        find = lambda needle: next(i for i, line in enumerate(raw) if needle in line)
        header = find('5 tools · 2 read · 2 shell · 1 edit')
        notes = find('read notes.txt:2-4')
        docs_row = find('read docs/')
        assert notes == header + 1 and docs_row == notes + 1, raw
        assert '├─ read notes.txt:2-4' in raw[notes], raw
        assert '├─ read docs/' in raw[docs_row], raw
        assert '│  entry-00' in raw[docs_row + 1], raw
        assert '│  entry-19' in raw[docs_row + 20], raw
        assert '│  …' in raw[docs_row + 21], raw
        edit = docs_row + 22
        assert '├─ edit log' in raw[edit], raw
        assert '│  Created · 2 lines' in raw[edit + 1], raw
        shell = find('shell seq 101 112')
        assert shell == edit + 2, raw
        assert any(line.strip().removeprefix('│  ') == '112' for line in raw), raw
        assert not any(line.strip().removeprefix('│  ') == '101' for line in raw), raw
        failed = find('└─ shell printf oops')
        assert 'failed' in raw[failed], raw
        assert '   exit code: 7' in raw[failed + 1], raw
        assert '   oops' in raw[failed + 2], raw
        # One shared block: no blank rows between the header and the last preview.
        assert all(line.strip() for line in raw[header:failed + 3]), raw
        assert not raw[header - 1].strip() and not raw[failed + 3].strip(), raw

        # A title or preview flips only its own item; expanded detail stays in place.
        click(view, 'read notes.txt')
        view.wait('secret-body-marker', 'Input', '│  Result', absent=('line-one', 'entry-20', 'entry-21'))
        assert any(line.lstrip().startswith('│  Input') for line in view.screen.text().splitlines())
        click(view, 'entry-04')
        view.wait('entry-21', 'entry-20', 'secret-body-marker')
        click(view, 'read docs/')
        view.wait('secret-body-marker', 'entry-19', absent=('entry-20', 'entry-21'))
        click(view, 'read notes.txt')
        view.wait('entry-19', absent=('secret-body-marker', 'Input'))
        click(view, '5 tools ·')
        view.wait('secret-body-marker', 'entry-21', 'stdout:', 'stderr:')
        click(view, '5 tools ·')
        view.wait('entry-19', absent=('secret-body-marker', 'entry-20', 'stdout:', 'stderr:'))
        click(view, '│  112')
        view.wait('stdout:', '│  101', absent=('secret-body-marker', 'entry-20'))
        click(view, '│  101')
        view.wait('entry-19', absent=('stdout:', '│  101'))
        click(view, '└─ shell printf oops')
        view.wait('stderr:', absent=('secret-body-marker', 'entry-20'))
        click(view, '└─ shell printf oops')
        view.wait('entry-19', absent=('stderr:',))
        view.send('\x0f')
        view.wait('secret-body-marker', 'entry-21', 'stdout:', 'stderr:')
        view.send('\x0f')
        view.wait('entry-19', absent=('secret-body-marker', 'entry-20', 'stdout:', 'stderr:'))

        # Viewer-local folds stay independent.
        other = Terminal(h.env, 'attach', sid, size=(78, 110))
        try:
            other.wait('finished-reply', 'entry-19', absent=('secret-body-marker',))
            click(view, 'read notes.txt')
            view.wait('secret-body-marker')
            other.send('local-draft')
            other.wait('local-draft', 'finished-reply', 'entry-19', absent=('secret-body-marker',))
            other.send('\x0f')
            other.wait('secret-body-marker', 'entry-21')
            other.detach()
        finally:
            other.close()
        view.detach()
    finally:
        view.close()
    print('PASS: grouped tree layout, shared block, previews, group/tool folds and viewer isolation')


def single_card_and_long(h):
    sid = h.run('new', '--tools', 'full')['session']
    h.script = [[('shell', {'command': 'printf single-out'})], 'single-done']
    view = Terminal(h.env, 'attach', sid, size=(50, 100))
    try:
        view.wait('────')
        view.send('inspect\r')
        view.wait('single-done', 'shell printf single-out', 'single-out')
        text = view.screen.text()
        assert '1 tool' not in text and '├─' not in text and '└─' not in text, text
        lines = view.screen.text().splitlines()
        title = next(i for i, line in enumerate(lines) if 'shell printf single-out' in line)
        assert not lines[title - 1].strip() and not lines[title + 1].strip(), lines
        assert not any('│' in line for line in lines[title:title + 6]), lines
        click(view, 'shell printf single-out')
        view.wait('Input', 'Result', 'stdout:')
        assert any(line.lstrip().startswith('Input   ') for line in view.screen.text().splitlines())
        click(view, 'shell printf single-out')
        view.wait('single-out', absent=('Input', 'Result', 'stdout:'))
        view.send('\x0f')
        view.wait('Input', 'Result', 'stdout:')
        view.send('\x0f')
        view.wait('single-out', absent=('Input', 'Result', 'stdout:'))
        view.detach()
    finally:
        view.close()

    (h.root / 'long').write_text('\n'.join(f'file-line-{i:03}' for i in range(150)))
    (h.root / 'short').write_text('short-body\n')
    h.script = [[('read', {'path': 'long'}), ('read', {'path': 'short'})], 'long-done']
    sid = h.run('new', '--tools', 'read')['session']
    h.run('ask', '--session', sid, 'inspect')
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('read long', 'long-done', '2 tools · read')
        click(view, 'read long')
        view.wait('file-line-000', 'read long', 'Jump to latest')
        view.send('\x1b[1;5F')
        view.wait('file-line-149', 'long-done', absent=('Jump to latest',))
        click(view, 'file-line-149')
        view.wait('read long', 'read short', 'long-done', absent=('file-line-', 'Jump to latest'))
        view.detach()
    finally:
        view.close()
    print('PASS: single pi card, grouped long detail start/end positioning')


def narrow_group(h):
    (h.root / '中文.txt').write_text('你好世界\n')
    h.script = [[('read', {'path': '中文.txt'}),
                 ('shell', {'command': 'printf 你好'})], 'narrow-done']
    sid = h.run('new', '--tools', 'full')['session']
    h.run('ask', '--session', sid, 'inspect')
    view = Terminal(h.env, 'attach', sid, size=(50, 24))
    try:
        view.wait('narrow-done', '中文.txt', 'shell printf', '2 tools')
        click(view, 'shell printf')
        view.wait('Input', 'Result', '你好')
        rows = view.screen.text().splitlines()
        assert any('Input' in line for line in rows), rows
        assert any('printf 你好' in line for line in rows), rows
        assert all(len(line) <= 24 for line in rows), rows
        view.detach()
    finally:
        view.close()
    print('PASS: narrow terminal and wide characters keep tree indentation safe')


def stream_boundaries(self):
    app = self.server.app
    body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
    app.requests.append(body)
    n = len(app.requests)
    events = []

    def emit(delta, finish=None):
        events.append('data: ' + json.dumps({'choices': [{'index': 0, 'delta': delta,
                                                            'finish_reason': finish}]}) + '\n\n')

    def calls(paths):
        for i, path in enumerate(paths):
            args = json.dumps({'path': path})
            emit({'tool_calls': [{'index': i, 'type': 'function', 'id': f'call-{n}-{i}',
                                  'function': {'name': 'read', 'arguments': args}}]})

    if n == 1:
        emit({'content': 'first-text'})
        calls(('a.txt', 'b.txt'))
        emit({}, 'tool_calls')
    elif n == 2:
        emit({'content': 'middle-text'})
        calls(('c.txt', 'd.txt'))
        emit({}, 'tool_calls')
    elif n == 3:
        emit({'reasoning_content': 'thought-between'})
        emit({'content': 'after-thought'})
        calls(('e.txt', 'f.txt'))
        emit({}, 'tool_calls')
    else:
        emit({'content': 'boundaries-done'}, 'stop')
    self.send_response(200)
    self.send_header('Content-Type', 'text/event-stream')
    self.end_headers()
    self.wfile.write((''.join(events) + 'data: [DONE]\n\n').encode())


def boundaries(h):
    for name in 'abcdef':
        (h.root / f'{name}.txt').write_text(f'{name}-body\n')
    sid = h.run('new', '--tools', 'read')['session']
    h.requests.clear()
    h.script = []
    reply = h.run('ask', '--session', sid, 'group-boundaries')
    assert reply['turn']['output'].endswith('boundaries-done')
    view = Terminal(h.env, 'attach', sid, size=(80, 120))
    try:
        view.wait('boundaries-done')
        text = view.screen.text()
        assert text.count('2 tools · read') == 3, text
        ordered(text, 'first-text', 'a.txt', 'b.txt', 'middle-text', 'c.txt', 'd.txt',
                'Thinking…', 'after-thought', 'e.txt', 'f.txt', 'boundaries-done')
        view.detach()
    finally:
        view.close()
    print('PASS: text and thinking interrupt consecutive tool groups')


def check(h):
    Handler.do_POST = DEFAULT_POST
    grouped_card(h)
    single_card_and_long(h)
    narrow_group(h)
    Handler.do_POST = stream_boundaries
    try:
        boundaries(h)
    finally:
        Handler.do_POST = DEFAULT_POST


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-grouped-') as tmp, Harness(tmp) as harness:
        check(harness)
