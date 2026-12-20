"""Verify rendered cells and code in the actual chat viewport."""
import tempfile
from tools import Harness
from terminal import Terminal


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
        v.wait('Type a message')
        v.send('report\r')
        v.wait('Table complete', absent=('Running',))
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
    print('PASS: Markdown table borders, wide cell alignment, escaped pipes, raw code and source preservation')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-md-') as tmp, Harness(tmp) as harness:
        check(harness)
