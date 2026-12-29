"""Verify rendered cells and code in the actual chat viewport."""
import base64
import re
import signal
import tempfile
import termios
import time
from images import pump
from tools import Harness
from terminal import Terminal

OSC52 = re.compile(rb'\x1b\]52;([pc]);([A-Za-z0-9+/=]+)(?:\x07|\x1b\\)')


def mouse(code, row, col, end='M'):
    return f'\x1b[<{code};{col + 1};{row + 1}{end}'


def drag_copy(view, start, end):
    view.seen = b''
    view.send(mouse(0, *start) + mouse(32, *end) + mouse(0, *end, 'm'))
    pump(view, lambda: OSC52.search(view.seen), 'OSC 52 selection')
    (target, data), = OSC52.findall(view.seen)
    assert target == b'p'
    return base64.b64decode(data, validate=True).decode('utf-8')


def check_local_selection(h, sid):
    # Isolate each helper so xsel also exercises the missing-xclip fallback.
    for program, display, primary, clipboard in (
        ('wl-copy', 'WAYLAND_DISPLAY', '--primary --type text/plain;charset=utf-8',
         '--type text/plain;charset=utf-8'),
        ('xclip', 'DISPLAY', '-selection primary -in', '-selection clipboard -in'),
        ('xsel', 'DISPLAY', '--primary --input', '--clipboard --input'),
    ):
        bindir = h.root / program
        bindir.mkdir()
        writer = bindir / program
        writer.write_text('#!/bin/sh\nprintf "%s:%s\\n" "$*" "$(/bin/cat)" >> "$0.log"\n')
        writer.chmod(0o755)
        log = writer.with_suffix('.log')
        log.touch()
        env = dict(h.env, PATH=str(bindir), **{display: 'test'})
        view = Terminal(env, 'attach', sid)
        try:
            view.wait('```sh', 'plaintext marker')
            row = view.screen.text().splitlines().index('  ```sh') + 1
            drag = mouse(0, row, 6) + mouse(32, row, 9) + mouse(0, row, 9, 'm')
            expected = []
            for event, args in [(drag, primary), ('\x1b[99;6u', clipboard)]:
                view.send(event)
                expected.append(f'{args}:echo')
                deadline = time.monotonic() + 6
                while len(log.read_text().splitlines()) < len(expected) and time.monotonic() < deadline:
                    time.sleep(0.01)
                assert log.read_text().splitlines() == expected, (program, log.read_text())
            view.detach()
            assert not OSC52.search(view.seen)
        finally:
            view.close()


def check_selection(h):
    code = ['    echo 你好', '    if true; then', '        echo 缩进', '', '    fi 结束']
    block = ['```sh', *code, '```']
    h.script = ['\n'.join(block) + '\nplaintext marker']
    sid = h.run('ask', 'select')['session']
    check_local_selection(h, sid)
    # Use the terminal transport even on machines with a desktop clipboard.
    view = Terminal(dict(h.env, SSH_TTY='/dev/pts/test'), 'attach', sid)
    try:
        view.wait('```sh', 'plaintext marker')
        rows = view.screen.text().splitlines()
        top = rows.index('  ```sh')
        bottom = top + len(block) - 1
        assert rows[top:bottom + 1] == ['  ' + line if line else '' for line in block]
        # Include the first cell of the final wide character and omit UI padding.
        assert drag_copy(view, (top + 1, 0), (bottom - 1, 11)) == '\n'.join(code)
        assert b'\x1b[7m' in view.seen
        assert drag_copy(view, (bottom, 4), (top, 2)) == '\n'.join(block)
        for shortcut in ('\x1b[99;6u', '\x1b[99:67;6u'):
            view.send('draft')
            view.wait('  draft')
            assert drag_copy(view, (top + 1, 6), (top + 1, 9)) == 'echo'
            view.seen = b''
            view.send(shortcut + '!')
            view.wait('  draft!', absent=('again to exit',))
            assert OSC52.findall(view.seen) == [(b'c', base64.b64encode(b'echo'))]
            view.send('\x03')
            view.wait(absent=('  draft!',))

        # Ctrl+C still clears a draft or arms exit when a selection is highlighted.
        view.send('clear-me')
        view.wait('  clear-me')
        assert drag_copy(view, (top + 1, 6), (top + 1, 9)) == 'echo'
        view.seen = b''
        view.send('\x03')
        view.wait(absent=('  clear-me', 'again to exit'))
        assert not OSC52.search(view.seen)
        assert drag_copy(view, (top + 1, 6), (top + 1, 9)) == 'echo'
        view.seen = b''
        view.send('\x03')
        view.wait('again to exit')
        assert not OSC52.search(view.seen)

        view.seen = b''
        view.send(mouse(0, top + 1, 7) + mouse(0, top + 1, 7, 'm') + 'click-check')
        view.wait('click-check')
        assert not OSC52.search(view.seen)

        # Another terminal can complete a request before the mouse is released.
        view.seen = b''
        view.send(mouse(0, top + 1, 6) + mouse(32, top + 1, 9))
        pump(view, lambda: b'\x1b[7m' in view.seen, 'selection highlight')
        assert not OSC52.search(view.seen)
        h.script = ['new-output']
        h.run('ask', '--session', sid, 'another-task')
        view.send(mouse(0, top + 1, 9, 'm'))
        pump(view, lambda: OSC52.search(view.seen), 'stable selection while streaming')
        assert OSC52.findall(view.seen) == [(b'p', base64.b64encode(b'echo'))]
        view.wait('new-output', 'click-check')
        view.detach()
    finally:
        view.close()


def check_selection_scroll(h):
    source = [f'line-{i:02} content-{i:02}' for i in range(80)]
    source[74] = 'double-click targetWord42 tail'
    h.script = ['\n'.join(source)]
    sid = h.run('ask', 'scroll')['session']
    env = dict(h.env, SSH_TTY='/dev/pts/test')
    view = Terminal(env, 'attach', sid)

    def top(v):
        v.wait('v0.', source[0], source[1], source[2], 'Jump to latest')

    def bottom(v):
        v.wait(source[-19], source[-1], absent=('Jump to latest',))

    try:
        view.wait(source[-19], source[-1], 'targetWord42', absent=('Jump to latest',))
        rows = view.screen.text().splitlines()
        row = next(i for i, line in enumerate(rows) if 'targetWord42' in line)
        col = rows[row].index('targetWord42')
        view.seen = b''
        click = mouse(0, row, col) + mouse(0, row, col, 'm')
        view.send(click + click)
        pump(view, lambda: b'\x1b[7m' in view.seen, 'double-click highlight')
        view.send('\x1b[99;6u')
        pump(view, lambda: any(t == b'c' for t, _ in OSC52.findall(view.seen)),
             'Ctrl+Shift+C after double-click')
        copies = [(t, base64.b64decode(d)) for t, d in OSC52.findall(view.seen)]
        assert (b'c', b'targetWord42') in copies and all(text == b'targetWord42' for _, text in copies)

        view.seen = b''
        view.send(mouse(64, 2, 2) * 40)
        top(view)
        rows = view.screen.text().splitlines()
        start_row = next(i for i, line in enumerate(rows) if source[1] in line)
        start_col = rows[start_row].index(source[1])
        near_row = next(i for i, line in enumerate(rows) if source[2] in line)
        near_col = rows[near_row].index(source[2]) + len(source[2])
        view.seen = b''
        view.send(mouse(0, start_row, start_col) + mouse(32, near_row, near_col))
        pump(view, lambda: b'\x1b[7m' in view.seen, 'drag highlight')
        assert not OSC52.search(view.seen)

        view.send(mouse(65, near_row, near_col) * 40)
        bottom(view)
        view.send(mouse(64, near_row, near_col) * 40)
        top(view)
        rows = view.screen.text().splitlines()
        edge = next(i for i, line in enumerate(rows) if line.strip().startswith('──')) - 1
        view.send(mouse(32, edge, 0))
        view.send(mouse(65, edge, 0) * 40)
        bottom(view)
        rows = view.screen.text().splitlines()
        end_row = next(i for i, line in enumerate(rows) if source[-1] in line)
        end_col = rows[end_row].index(source[-1]) + len(source[-1])
        view.send(mouse(32, end_row, end_col))
        view.seen = b''
        view.send(mouse(0, end_row, end_col, 'm'))
        pump(view, lambda: OSC52.search(view.seen), 'copy after multi-screen drag')
        expected = '\n'.join(source[1:])
        assert [(t, base64.b64decode(d)) for t, d in OSC52.findall(view.seen)] == [
            (b'p', expected.encode())]

        view.seen = b''
        view.send(mouse(64, 2, 2) * 40)
        top(view)
        view.seen = b''
        view.send('\x1b[99;6u')
        pump(view, lambda: OSC52.search(view.seen), 'Ctrl+Shift+C after scrolling')
        assert [(t, base64.b64decode(d)) for t, d in OSC52.findall(view.seen)] == [
            (b'c', expected.encode())]
        view.detach()
    finally:
        view.close()

    view = Terminal(env, 'attach', sid)
    try:
        bottom(view)
        rows = view.screen.text().splitlines()
        anchor_row = next(i for i, line in enumerate(rows) if source[-1] in line)
        anchor_col = len(rows[anchor_row].rstrip())
        initial_top = int(re.search(r'line-(\d+)', rows[0])[1])
        view.seen = b''
        view.send(mouse(0, anchor_row, anchor_col) + mouse(32, 0, 0))
        pump(view, lambda: b'\x1b[7m' in view.seen, 'edge drag highlight')
        view.seen = b''

        def scrolled_up():
            match = re.search(r'line-(\d+)', view.screen.text().splitlines()[0])
            return bool(match) and int(match[1]) <= initial_top - 3

        pump(view, scrolled_up, 'drag edge auto-scroll')
        view.send(mouse(0, 0, 0, 'm'))
        pump(view, lambda: OSC52.search(view.seen), 'copy after edge auto-scroll')
        (target, data), = OSC52.findall(view.seen)
        assert target == b'p'
        text = base64.b64decode(data, validate=True).decode()
        selected = text.split('\n')
        assert selected == source[len(source) - len(selected):], selected[:2]
        assert len(selected) >= len(source) - initial_top + 3, (len(selected), initial_top)
        view.detach()
    finally:
        view.close()
    print('PASS: double-click copy, multi-screen drag/scroll selection and edge auto-scroll')


def styled_runs(raw):
    chunks = re.split(r'\x1b\[([0-9;?]*[ -/]*[@-~])', raw.decode('utf-8', 'replace'))
    style = ''
    for code, text in zip(chunks[1::2], chunks[2::2]):
        if code.endswith('m'):
            style = '' if code in ('m', '0m') else code[:-1]
        if text:
            yield style, text


def check(h):
    sid = h.run('new')['session']
    source = ('## **Build report**\n\n'
              '| Target | Status | Count |\n'
              '| :--- | :---: | ---: |\n'
              '| **中文** | `a|b` | 2 |\n'
              '| release | x \\| y | 125 |\n\n'
              '```md\n| A | B |\n| --- | --- |\n| raw | code |\n```\n'
              'Table complete')
    h.script = [source]
    v = Terminal(h.env, 'attach', sid)
    try:
        v.wait('────')
        v.send('report\r')
        v.wait_status(None, 'Table complete')
        text = v.screen.text()
        assert '┌' in text and '┬' in text and '┼' in text and '┘' in text, text
        assert 'Build report' in text and '**' not in text
        assert 'a|b' in text and 'x | y' in text
        assert '| --- | --- |' in text and '| raw | code |' in text
        cells = [[i for i, ch in enumerate(row) if ch == '│'] for row in v.screen.grid
                 if any(s in ''.join(row) for s in ('Target', '中文', 'release'))]
        assert len(cells) == 3 and len(cells[0]) == 4 and cells[0] == cells[1] == cells[2], text
        assert h.run('history', sid)['turns'][0]['output'] == source
        v.detach()
    finally:
        v.close()

    source = (
        '## 用法说明\n\n'
        '| 用法 | 说明 |\n'
        '| --- | --- |\n'
        '| `path`（图片） | 读取文本或图片，支持 `start_line` 和 `end_line` 分页；'
        '`start_line end_line start_line end_line start_line end_line start_line end_line start_line end_line`；'
        '路径相对于当前会话目录，支持中文换行并保持列对齐和表格内边距。 |\n'
        '| `agent` | 委派只读任务，消息、状态、等待、停止均由 `agent` 名称管理，'
        '同时可使用 `start_line` 与 `end_line` 查看分页内容，说明文字很长需要换行显示。 |\n\n'
        '- **`usql`** 单词\n\n'
        '普通内联 `plain_code` 文本\n\n'
        '```rust\nlet alpha = 1;\nlet beta = 2;\n```\n\n'
        '表格结束'
    )
    h.script = [source]
    sid = h.run('new')['session']
    v = Terminal(h.env, 'attach', sid)
    try:
        v.screen.resize(45, 120)
        termios.tcsetwinsize(v.slave, (45, 120))
        v.process.send_signal(signal.SIGWINCH)
        v.wait('────')
        v.seen = b''
        v.send('long\r')
        v.wait_status(None, '表格结束')
        text = v.screen.text()
        assert text.count('```') == 2 and '`' not in text.replace('```', '') and '**' not in text, text
        assert any('usql' in line and '`' not in line for line in text.splitlines()), text
        assert '  ```rust\n  let alpha = 1;\n  let beta = 2;\n  ```' in text, text
        assert h.run('history', sid)['turns'][0]['output'] == source

        rows = [''.join(row).rstrip() for row in v.screen.grid]
        top = next(i for i, row in enumerate(rows) if '┌' in row)
        bottom = next(i for i, row in enumerate(rows) if '└' in row and i > top)
        table = rows[top:bottom + 1]
        table_rows = [row for row in table if '│' in row]
        assert len(table_rows) >= 5, table
        assert sum('┼' in row for row in table) == 2, table
        for row in table_rows:
            cells = row.strip().split('│')
            assert len(cells) == 4 and all(
                cell.startswith(' ') and cell.endswith(' ') for cell in cells[1:3]), row

        columns = []
        for i in range(top, bottom + 1):
            row = v.screen.grid[i]
            if '│' in row:
                positions = [j for j, cell in enumerate(row) if cell == '│']
                assert len(positions) == 3, (i, positions)
                columns.append(positions)
        assert len({tuple(p) for p in columns}) == 1, (columns, table)
        divider = columns[0][1:-1]
        for i in range(top, bottom + 1):
            row = v.screen.grid[i]
            seps = [j for j, cell in enumerate(row) if cell in ('┬', '┼', '┴')]
            if seps:
                assert seps == divider, (i, seps, divider)
        code_rows = [row for row in table if 'start_line' in row or 'end_line' in row]
        assert len(code_rows) >= 2, table

        runs = list(styled_runs(v.seen))
        styles_of = lambda token: {style for style, body in runs if token in body}
        plain = styles_of('plain_code')
        assert len(plain) == 1, plain
        code_style = next(iter(plain))
        assert code_style and code_style != '1', code_style
        for token in ('path', 'agent', 'start_line', 'end_line', 'usql'):
            styles = styles_of(token)
            assert styles and styles <= {code_style}, (token, styles, code_style)
        fence = styles_of('let alpha = 1;')
        assert fence == styles_of('let beta = 2;') and len(fence) == 1, fence
        assert '' not in fence and '1' not in fence, fence
        v.detach()
    finally:
        v.close()
    # Generated tables sometimes have one heading for two data cells.
    # A saved response must also be readable after upgrading the renderer.
    source = '| 文件和内容 |\n| --- |\n| `note.txt` | `tree-86` |\n\n- **`usql`** 测试'
    h.script = [source]
    sid = h.run('ask', 'files')['session']
    h.run('server', 'stop')
    v = Terminal(h.env, 'attach', sid)
    try:
        v.wait('note.txt', 'tree-86', 'usql', '┘', absent=('`', '**'))
        row = next(line for line in v.screen.text().splitlines() if 'note.txt' in line)
        assert row.count('│') == 3 and 'tree-86' in row
        assert h.run('history', sid)['turns'][0]['output'] == source
        v.detach()
    finally:
        v.close()
    print('PASS: Markdown styles, wide cell alignment, extra cells, wrapping and original saved text')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-md-') as tmp, Harness(tmp) as harness:
        check(harness)
        check_selection(harness)
        check_selection_scroll(harness)
