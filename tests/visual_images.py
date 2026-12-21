"""Inline tool pictures and draft thumbnails use the original bytes and stay terminal-local."""
import base64
import json
import tempfile
from images import png_bytes, parts, wait_composer
from presentation import click
from tools import Harness
from terminal import Terminal


def check(h, grouped):
    red, blue = (png_bytes(rgb) for rgb in ((230, 90, 60), (30, 160, 220)))
    path = h.root / 'sample.png'
    path.write_bytes(red)
    (h.root / 'info.txt').write_text('private notes')
    sid = h.run('new', '--tools', 'read')['session']
    steps = [('read', {'path': 'sample.png'})]
    if grouped:
        steps.append(('read', {'path': 'info.txt'}))
    h.script = [steps, 'image read', 'request received']
    h.run('ask', '--session', sid, 'inspect')
    # Expansion must display the actual read result, even after the file changes.
    path.write_bytes(blue)
    a, b = (Terminal(dict(h.env, COLORTERM='truecolor'), 'attach', sid, size=(36, 108)) for _ in range(2))
    try:
        for view in a, b:
            view.wait('read sample.png', 'image/png', absent=('▀', 'private notes'))
        before = len(a.seen)
        click(a, 'read sample.png')
        a.wait('▀', '1×1', absent=('private notes',))
        assert b'38;2;230;90;60' in a.seen[before:]
        assert b'38;2;30;160;220' not in a.seen[before:]
        b.send('second viewer')
        b.wait('second viewer', absent=('▀', 'private notes'))
        click(a, '▀')
        a.wait('image read', absent=('▀',))
        a.send('左右\x1b[D')
        for i, data in enumerate((red, blue), 1):
            uri = base64.b64encode(data).decode()
            a.send(f'\x1b[200~data:image/png;base64,{uri}\x1b[201~')
            wait_composer(a, f'[Image #{i}]')
            rows = a.screen.text().splitlines()
            draft = next(n for n, row in enumerate(rows) if '左[Image #1]' in row)
            assert '─' in rows[draft - 1] and any('▀' in row for row in rows[:draft - 1]), rows
            assert any(f'#{i}' in row for row in rows[:draft - 1]), rows
            assert uri.encode() not in a.seen
        wait_composer(a, '左[Image #1][Image #2]右')
        a.send('\x1b[D\x7f')
        wait_composer(a, '左[Image #1]右', absent=('[Image #2]',))
        assert '#2' not in a.screen.text()
        a.send('\r')
        a.wait_status(None, 'request received', absent=('▀',))
        text, images = parts(h.requests[-1]['messages'][-1])
        assert text == '左[Image #1]右'
        assert images == ['data:image/png;base64,' + base64.b64encode(blue).decode()]
        for view in a, b:
            view.detach()
    finally:
        a.close()
        b.close()
    assert 'rgb' not in json.dumps(h.run('history', sid))
    h.run('server', 'stop')
    a = Terminal(h.env, 'attach', sid, size=(36, 108))
    try:
        a.wait('image read', 'request received', absent=('▀', 'sample.png'))
        a.detach()
    finally:
        a.close()
    print('PASS: tool image, independent click, inline labels, actual pixels and attachment removal', grouped)


if __name__ == '__main__':
    for grouped in (False, True):
        with tempfile.TemporaryDirectory(prefix='xh-pictures-') as base, Harness(base) as h:
            check(h, grouped)
