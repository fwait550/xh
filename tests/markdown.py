"""Verify rendered cells and code in the actual chat viewport."""
import re
import signal
import tempfile
import termios
from tools import Harness
from terminal import Terminal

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
        v.wait('Table complete', absent=('Working',))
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
        v.wait('表格结束', absent=('Working', 'Running'))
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
