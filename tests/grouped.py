"""Activity trees preserve chronological rows and per-terminal folds."""
import json
import re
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
                 ('write', {'path': 'log', 'content': 'first\nsecond'}),
                 ('shell', {'command': 'seq 101 112'}),
                 ('shell', {'command': 'printf oops >&2; exit 7'})], 'finished-reply']
    view = Terminal(h.env, 'attach', sid, size=(78, 110))
    try:
        view.wait('────')
        view.send('inspect\r')
        view.wait('finished-reply', '▾ Read 1 file', 'List 1 directory', 'Write 1 file',
                  'Run 2 commands', '1 failed', 'read notes.txt:2-4',
                  'read docs/', '22 files', 'write log', '+2',
                  'shell seq 101 112', 'failed',
                  absent=('entry-00', 'line-one', 'secret-body-marker', 'first', 'second',
                          '· done', 'exit code: 7'))
        raw = [line.rstrip() for line in view.screen.text().splitlines()]
        header = next(i for i, line in enumerate(raw) if '▾ Read 1 file' in line)
        expected = ['├─ Thinking…', '├─ read notes.txt:2-4  3 lines',
                    '├─ read docs/  22 files', '├─ write log  +2',
                    '├─ shell seq 101 112  112', '└─ shell printf oops']
        for i, marker in enumerate(expected, 1):
            assert marker in raw[header + i], raw
        failed_row = raw[header + 6]
        assert re.search(r'failed \d+(?:\.\d+)?(?:ms|s)$', failed_row), raw
        assert '<' not in failed_row, raw
        assert not raw[header - 1].strip() and not raw[header + len(expected) + 1].strip(), raw

        click(view, 'read notes.txt')
        view.wait('secret-body-marker', 'Input', '│  Result', absent=('line-one', 'entry-20', 'entry-21'))
        assert any(line.lstrip().startswith('│  Input') for line in view.screen.text().splitlines())
        click(view, 'read docs/')
        view.wait('entry-21', 'entry-20', 'secret-body-marker')
        click(view, 'entry-04')
        view.wait('secret-body-marker', '22 files', absent=('entry-00', 'entry-21'))
        click(view, '▾ Read 1 file')
        view.wait('▸ Read 1 file', '1 failed', absent=('secret-body-marker', 'read docs/', 'oops'))
        click(view, '▸ Read 1 file')
        view.wait('secret-body-marker', '22 files', absent=('entry-00', 'stdout:'))
        click(view, 'read notes.txt')
        view.wait('22 files', absent=('secret-body-marker', 'Input'))
        click(view, 'shell seq')
        view.wait('stdout:', '│  101', absent=('secret-body-marker', 'entry-20'))
        click(view, '│  101')
        view.wait('22 files', absent=('stdout:', '│  101'))
        click(view, '└─ shell printf oops')
        view.wait('stderr:', absent=('secret-body-marker', 'entry-20'))
        click(view, '└─ shell printf oops')
        view.wait('22 files', absent=('stderr:',))
        view.send('\x0f')
        view.wait('secret-body-marker', 'entry-21', 'stdout:', 'stderr:')
        view.send('\x0f')
        view.wait('22 files', absent=('secret-body-marker', 'entry-20', 'stdout:', 'stderr:'))

        # Viewer-local folds stay independent.
        other = Terminal(h.env, 'attach', sid, size=(78, 110))
        try:
            other.wait('finished-reply', '22 files', absent=('secret-body-marker',))
            click(view, 'read notes.txt')
            view.wait('secret-body-marker')
            other.send('local-draft')
            other.wait('local-draft', 'finished-reply', '22 files', absent=('secret-body-marker',))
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
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('────')
        h.run('ask', '--session', sid, 'inspect')
        view.wait_status(None, 'read long', 'long-done', '▾ Read 2 files')
        click(view, 'read long')
        view.wait('file-line-000', 'read long', 'Jump to latest')
        view.send('\x1b[1;5F')
        view.wait('file-line-149', 'long-done', absent=('Jump to latest',))
        click(view, 'file-line-149')
        view.wait('read long', 'read short', 'long-done', absent=('file-line-', 'Jump to latest'))
        view.detach()
    finally:
        view.close()
    print('PASS: compact single row, grouped long detail start/end positioning')


def narrow_group(h):
    (h.root / '中文.txt').write_text('你好世界\n')
    h.script = [[('read', {'path': '中文.txt'}),
                 ('shell', {'command': 'printf 你好'})], 'narrow-done']
    sid = h.run('new', '--tools', 'full')['session']
    view = Terminal(h.env, 'attach', sid, size=(50, 24))
    try:
        view.wait('────')
        h.run('ask', '--session', sid, 'inspect')
        view.wait_status(None, 'narrow-done', 'read 中文', 'shell pr', '▾ 2 tools')
        for prefix in ('read 中文', 'shell pr'):
            row = next(line for line in view.screen.text().splitlines() if prefix in line)
            assert re.search(r'\d+(?:\.\d+)?(?:ms|s)$', row), row
        click(view, 'shell pr')
        view.wait('Input', 'Result', '你好')
        rows = view.screen.text().splitlines()
        assert any('Input' in line for line in rows), rows
        assert any('printf 你好' in line for line in rows), rows
        assert all(len(line) <= 24 for line in rows), rows
        view.detach()
    finally:
        view.close()
    print('PASS: narrow terminal and wide characters keep tree indentation safe')


def narrow_chinese_long_and_failed_click(h):
    name = '这是一个非常非常长的中文文件名用来测试耗时不会被挤掉.txt'
    (h.root / name).write_text('中文内容\n')
    h.script = [[('read', {'path': name})], 'long-cn-done']
    sid = h.run('new', '--tools', 'read')['session']
    view = Terminal(h.env, 'attach', sid, size=(40, 26))
    try:
        view.wait('────')
        h.run('ask', '--session', sid, 'inspect')
        view.wait_status(None, 'long-cn-done', 'read')
        rows = view.screen.text().splitlines()
        assert all(len(line) <= 26 for line in rows), rows
        title = next(line for line in rows if 'read' in line and '…' in line)
        assert re.search(r'\d+(?:\.\d+)?(?:ms|s)$', title.rstrip()), rows
        click(view, 'read ')
        view.wait('中文内容', 'Input', 'Result')
        click(view, 'read ')
        view.wait('long-cn-done', absent=('中文内容', 'Input'))
        view.detach()
    finally:
        view.close()

    h.script = [[('shell', {'command': "printf '错误输出' >&2; exit 9"})], 'fail-done']
    sid = h.run('new', '--tools', 'full')['session']
    view = Terminal(h.env, 'attach', sid, size=(40, 26))
    try:
        view.wait('────')
        h.run('ask', '--session', sid, 'inspect')
        view.wait_status(None, 'fail-done', 'shell')
        rows = view.screen.text().splitlines()
        row = next(line for line in rows if 'shell' in line)
        assert 'failed' in row, rows
        assert re.search(r'failed \d+(?:\.\d+)?(?:ms|s)$', row.rstrip()), rows
        assert '<' not in row, rows
        assert '错误输出' not in '\n'.join(rows), rows
        click(view, 'shell')
        view.wait('错误输出', 'stderr:', 'exit code:')
        assert 'exit code: 9' in ' '.join(view.screen.text().split())
        click(view, 'shell')
        view.wait('fail-done', absent=('错误输出', 'stderr:'))
        view.send('\x0f')
        view.wait('错误输出', 'stderr:')
        view.send('\x0f')
        view.wait('fail-done', absent=('错误输出', 'stderr:'))
        view.detach()
    finally:
        view.close()
    print('PASS: Chinese long lines, narrow terminal and failed click toggle')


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
    view = Terminal(h.env, 'attach', sid, size=(80, 120))
    try:
        # Keep the session live while the CLI runs. Tool previews are transient.
        view.wait('────')
        reply = h.run('ask', '--session', sid, 'group-boundaries')
        assert reply['turn']['output'].endswith('boundaries-done')
        view.wait_status(None, 'boundaries-done', 'f.txt', 'Thinking…')
        text = view.screen.text()
        assert text.count('▾ Read 2 files') == 3, text
        ordered(text, 'first-text', 'a.txt', 'b.txt', 'middle-text', 'c.txt', 'd.txt',
                'Thinking…', 'after-thought', 'e.txt', 'f.txt', 'boundaries-done')
        view.detach()
    finally:
        view.close()
    print('PASS: assistant prose separates trees while thinking keeps its actual position')


def check(h):
    Handler.do_POST = DEFAULT_POST
    grouped_card(h)
    single_card_and_long(h)
    narrow_group(h)
    narrow_chinese_long_and_failed_click(h)
    Handler.do_POST = stream_boundaries
    try:
        boundaries(h)
    finally:
        Handler.do_POST = DEFAULT_POST


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-grouped-') as tmp, Harness(tmp) as harness:
        check(harness)
