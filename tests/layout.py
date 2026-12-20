"""Pseudo-terminal regression for padding, block spacing, mouse folds and tables."""
import json
import re
import tempfile

from terminal import Terminal
from tools import Handler, Harness, MODEL

TABLE = '| Name | Value |\n| --- | --- |\n| alpha | beta |'


def stream(self):
    app = self.server.app
    body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
    assert self.path == '/v1/chat/completions' and body['model'] == MODEL and body['stream']
    app.requests.append(body)
    n = len(app.requests)
    events = []

    def emit(delta, finish=None):
        frame = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
        events.append('data: ' + json.dumps(frame) + '\n\n')

    if n == 1:
        emit({'reasoning_content': 'thought-one'})
        for i, path in enumerate(('notes.txt', 'other.txt')):
            args = json.dumps({'path': path})
            call = {'index': i, 'type': 'function', 'id': f'call-{i}',
                    'function': {'name': 'read', 'arguments': args}}
            emit({'tool_calls': [call]})
        emit({}, 'tool_calls')
    elif n == 2:
        emit({'reasoning_content': 'thought-two'})
        emit({'content': TABLE}, 'stop')
    else:
        emit({'content': 'zero-answer'}, 'stop')
    self.send_response(200)
    self.send_header('Content-Type', 'text/event-stream')
    self.end_headers()
    self.wfile.write((''.join(events) + 'data: [DONE]\n\n').encode())


def rule_bounds(term):
    for row in term.screen.grid:
        marks = [(i, c) for i, c in enumerate(row) if c not in (' ', '')]
        if len(marks) > 40 and len({c for _, c in marks}) == 1 and marks[0][1] in '─━-═':
            return marks[0][0], marks[-1][0]
    raise AssertionError('no horizontal rule:\n' + term.screen.text())


def col_of(term, needle):
    for row in term.screen.grid:
        text = ''.join(row)
        if needle in text:
            return text.index(needle)
    raise AssertionError(f'missing {needle!r}:\n{term.screen.text()}')


def check_padding(term, padding):
    text = term.screen.text()
    cols = term.screen.cols
    assert '┃' not in text and '›' not in text, text
    assert rule_bounds(term) == (padding, cols - 1 - padding), (padding, text)
    assert 'Type a message' not in text and 'Queue a message' not in text, text
    assert term.screen.col == padding and not text.splitlines()[term.screen.row].strip(), text


def click_thinking(term, which, label):
    lines = term.screen.text().splitlines()
    marks = [i for i, line in enumerate(lines) if 'Thinking' in line or label in line]
    row = marks[which]
    col = len(lines[row]) - len(lines[row].lstrip())
    term.send(f'\x1b[<0;{col + 2};{row + 1}M\x1b[<0;{col + 2};{row + 1}m')


def check(h):
    (h.root / 'notes.txt').write_text('notes-body\n')
    (h.root / 'other.txt').write_text('other-body\n')
    sid = h.run('new', '--tools', 'read')['session']
    view = Terminal(h.env, 'attach', sid, size=(34, 120))
    try:
        view.wait(MODEL, '────')
        check_padding(view, 2)
        view.send('draft')
        view.wait('draft')
        assert '›' not in view.screen.text() and col_of(view, 'draft') == 2
        view.send('\x15inspect\r')
        view.wait('Name', 'Value', 'alpha', 'beta', 'Thinking', 'read notes.txt', 'read other.txt',
                  absent=('Working', 'Running', '· done', 'notes-body', 'other-body'))
        lines = view.screen.text().splitlines()
        assert '┃' not in '\n'.join(lines) and '›' not in '\n'.join(lines), lines
        assert col_of(view, 'inspect') == 2
        assert any('Name' in line and 'Value' in line for line in lines), lines
        assert any('alpha' in line and 'beta' in line for line in lines), lines

        thinking = [i for i, line in enumerate(lines) if 'Thinking' in line]
        tools = [i for i, line in enumerate(lines) if 'read ' in line and '.txt' in line]
        headers = [i for i, line in enumerate(lines) if '2 tools' in line]
        assert len(thinking) == 2 and len(tools) == 2 and len(headers) == 1, (thinking, tools, headers, lines)
        assert thinking[0] < headers[0] < tools[0] < tools[1] < thinking[1], (thinking, tools, headers, lines)
        for index in thinking:
            assert index > 0 and index + 1 < len(lines), (index, lines)
            assert not lines[index - 1].strip(), (index, lines)
            assert not lines[index + 1].strip(), (index, lines)
        # One shared block: header, adjacent tree rows, and one background margin.
        assert tools[0] == headers[0] + 1 and tools[1] == tools[0] + 1, (headers, tools, lines)
        assert '2 tools · read' in lines[headers[0]], lines
        assert lines[tools[0]].lstrip().startswith('├─ read notes.txt'), lines
        assert lines[tools[1]].lstrip().startswith('└─ read other.txt'), lines
        assert not lines[headers[0] - 1].strip() and not lines[tools[1] + 1].strip(), lines

        # One click folds one Thinking section; the other stays unchanged.
        click_thinking(view, 0, 'thought-one')
        view.wait('thought-one')
        assert 'thought-two' not in view.screen.text()
        expanded = view.screen.text().splitlines()
        idx = next(i for i, line in enumerate(expanded) if 'thought-one' in line)
        assert not expanded[idx - 1].strip() and not expanded[idx + 1].strip()
        click_thinking(view, 0, 'thought-one')
        view.wait(absent=('thought-one',))
        assert 'thought-two' not in view.screen.text()
        click_thinking(view, 1, 'thought-two')
        view.wait('thought-two')
        assert 'thought-one' not in view.screen.text()
        click_thinking(view, 1, 'thought-two')
        view.wait(absent=('thought-two',))
        view.send('\x14')
        view.wait('thought-one', 'thought-two')
        view.send('\x14')
        view.wait(absent=('thought-one', 'thought-two'))
        view.detach()
    finally:
        view.close()

    # A top-level padding value moves both margins to the terminal edges.
    h.run('server', 'stop')
    h.config['padding'] = 0
    h.config['provider']['context_window'] = 10000
    h.save()
    sid = h.run('new', '--tools', 'read')['session']
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait(MODEL, '────')
        check_padding(view, 0)
        view.send('zero-draft')
        view.wait('zero-draft')
        assert '›' not in view.screen.text() and col_of(view, 'zero-draft') == 0
        view.send('\x15zero\r')
        view.wait('zero-answer', absent=('Working', 'Running'))
        assert '┃' not in view.screen.text() and '›' not in view.screen.text()
        assert col_of(view, 'zero') == col_of(view, 'zero-answer') == 0
        lines = view.screen.text().splitlines()
        message = lines.index('zero')
        reply = lines.index('zero-answer')
        assert re.match(r'^v\d+\.', lines[0])
        assert reply == message + 3 and lines[message - 1:message + 3] == ['', 'zero', '', '']
        assert lines[reply + 1] == '' and lines[reply + 2].startswith('────')
        assert lines[-2] == str(h.root.resolve())
        assert lines[-1].startswith('— / 10,000') and lines[-1].endswith(MODEL)
        # The three full-width rows share the same background, with no bold prompt.
        runs = re.findall(rb'\x1b\[([0-9;]*48;5;[0-9]+)m(.*?)\x1b\[0m', view.seen)
        style = next(style for style, row in runs if row.strip() == b'zero')
        assert not style.startswith(b'1;')
        assert sum(row == b' ' * view.screen.cols and color == style for color, row in runs) >= 2
        view.detach()
    finally:
        view.close()
    print('PASS: padding, rail-free prompts, block spacing, per-segment mouse folds, Ctrl+T')


if __name__ == '__main__':
    Handler.do_POST = stream
    with tempfile.TemporaryDirectory(prefix='xh-layout-') as tmp, Harness(tmp) as harness:
        check(harness)
