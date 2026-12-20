"""Live previews use executor metadata. Only explicit expansion shows file contents."""
import json
import tempfile

from images import png_bytes
from terminal import Terminal
from tools import Harness, PRIVATE


def click(view, needle):
    lines = view.screen.text().splitlines()
    row = next(i for i, line in enumerate(lines) if needle in line)
    col = lines[row].index(needle) + 1
    view.send(f'\x1b[<0;{col};{row + 1}M\x1b[<0;{col};{row + 1}m')


def check(h):
    (h.root / 'notes.txt').write_text('line-one\nline-two\nsecret-body-marker\nline-four\n')
    docs = h.root / 'docs'
    docs.mkdir()
    for n in range(22):
        (docs / f'entry-{n:02}').touch()
    sid = h.run('new', '--tools', 'read')['session']
    a, b = (Terminal(h.env, 'attach', sid, size=(58, 100)) for _ in range(2))
    try:
        for view in a, b:
            view.wait('────')
        h.script = [[('read', {'path': 'notes.txt', 'start_line': 2, 'end_line': 4}),
                     ('read', {'path': 'docs'})], 'finished-reply']
        a.send('inspect\r')
        hidden = ('entry-20', 'secret-body-marker', '· done', 'Input', PRIVATE)
        for view in a, b:
            view.wait('finished-reply', absent=('Working',))
            text = view.screen.text()
            assert 'read notes.txt:2-4' in text and 'read docs/' in text, text
            assert '22 files' in text and 'entry-00' not in text, text
            assert not any(word in text for word in hidden), text
        click(a, 'notes.txt')
        a.wait('secret-body-marker', 'Input', '22 files', absent=('entry-20', 'line-one'))
        b.send('still-collapsed')
        b.wait('still-collapsed', '22 files', absent=hidden)
        click(a, 'secret-body-marker')
        a.wait('22 files', absent=hidden)
        click(a, 'read docs/')
        a.wait('entry-21', 'Input', absent=('secret-body-marker',))
        a.send('\x0f')
        a.wait('secret-body-marker', 'entry-21')
        click(a, 'docs/')
        a.wait('secret-body-marker', absent=('entry-20',))
        a.send('\x0f')
        a.wait('22 files', absent=hidden)
        a.send('\x14')
        a.wait(PRIVATE, absent=hidden[:-1])
        a.send('/tree\r')
        a.wait('Session tree', 'notes.txt:2-4', absent=('· done', 'secret-body-marker'))
        a.send('\x1b')
        a.wait('finished-reply', absent=('Session tree',))
        for view in a, b:
            view.detach()
    finally:
        a.close()
        b.close()
    private = ('notes.txt', 'entry-19', 'secret-body-marker', 'start_line', PRIVATE)
    assert all(s not in json.dumps(h.run('history', sid)) for s in private)
    for db in h.profile.glob('sessions.sqlite3*'):
        data = db.read_bytes()
        assert all(s.encode() not in data for s in private), db
    h.run('server', 'stop')
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('finished-reply', 'read', absent=(*private, '· done'))
        click(view, 'read')
        view.wait('Details unavailable', absent=private)
        view.detach()
    finally:
        view.close()
    print('PASS: file ranges, compact directory count and expanded entries, independent folds, viewers, tree and restart')


def other_tools(h):
    skill = h.root / '.xh/skills/demo'
    skill.mkdir(parents=True)
    (skill / 'SKILL.md').write_text('---\ndescription: demo description\n---\nprivate-skill-body')
    (h.root / 'looks-like-list').write_text('file-looking.txt\nfolder/\n')
    (h.root / 'icon.png').write_bytes(png_bytes((1, 2, 3)))
    h.script = [[('read', {'skill': 'demo'}), ('read', {'path': 'looks-like-list'}),
                 ('read', {'path': 'icon.png'}),
                 ('edit', {'path': 'log', 'content': 'hide-this\nsecond'}),
                 ('edit', {'path': 'log', 'content': 'replacement'}),
                 ('shell', {'command': 'seq 101 112'}),
                 ('shell', {'command': 'printf oops >&2; exit 7'})], 'all-finished']
    sid = h.run('new', '--tools', 'full')['session']
    h.run('ask', '--session', sid, 'execute')
    view = Terminal(h.env, 'attach', sid, size=(66, 96))
    try:
        view.wait('all-finished', 'skill demo', 'demo description', 'read looks-like-list',
                  'read icon.png', 'image/png', 'edit log', '+2', '+1 -2',
                  'shell seq 101 112', 'exit code: 7', 'failed',
                  absent=('file-looking.txt', 'hide-this', 'replacement', 'private-skill-body', '· done'))
        lines = [s.strip().removeprefix('│  ') for s in view.screen.text().splitlines()]
        assert any('seq 101 112  112' in line for line in lines) and '101' not in lines and 'oops' in lines, lines
        click(view, 'seq 101')
        view.wait('stdout:', '101', absent=('hide-this', 'replacement', 'private-skill-body'))
        view.detach()
    finally:
        view.close()
    print('PASS: skill, ordinary text, image, create/update and bounded shell previews')


def long_preview(h):
    (h.root / 'long').write_text('\n'.join(f'file-line-{i:03}' for i in range(150)))
    h.script = [[('read', {'path': 'long'})], 'final-reply']
    sid = h.run('new', '--tools', 'read')['session']
    h.run('ask', '--session', sid, 'inspect')
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('read long', 'final-reply')
        view.send('draft')
        view.wait('draft')
        click(view, 'read long')
        view.wait('file-line-')
        text = view.screen.text()
        assert 'file-line-000' in text and 'read long' in text and 'Jump to latest' in text, text
        view.send('\x1b[1;5F')
        view.wait('file-line-149', 'final-reply', 'draft', absent=('Jump to latest',))
        click(view, 'file-line-149')
        view.wait('read long', 'final-reply', 'draft', absent=('file-line-', 'Jump to latest'))
        view.detach()
    finally:
        view.close()
    print('PASS: opening a long tool shows the beginning, jump to end and click its last row to close')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-present-') as tmp, Harness(tmp) as harness:
        check(harness)
        other_tools(harness)
        long_preview(harness)
