"""Live previews use executor metadata. Only explicit expansion shows file contents."""
import json
import re
import sqlite3
import tempfile
import time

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
            view.wait_status(None, 'finished-reply')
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
    assert not list(h.profile.glob('previews.sqlite3*'))
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        for row in db.execute(
            "SELECT prompt, output, coalesce(error, ''), tools FROM turns WHERE session=?",
            (sid,),
        ):
            text = json.dumps(row)
            assert all(s not in text for s in private), text
        for (payload,) in db.execute('SELECT payload FROM events WHERE session=?', (sid,)):
            assert all(s not in payload for s in private), payload
    # Let the idle session actor be evicted, then exercise a full restart too.
    time.sleep(1.5)
    for restart in (False, True):
        if restart:
            h.run('server', 'stop')
        view = Terminal(h.env, 'attach', sid, size=(58, 100))
        try:
            view.wait('finished-reply', 'read notes.txt:2-4', '22 files', absent=hidden)
            click(view, 'notes.txt')
            view.wait('secret-body-marker', 'Input', absent=('Details unavailable',))
            view.send('\x14')
            view.wait(PRIVATE)
            view.send('/tree\r')
            view.wait('Session tree', 'notes.txt:2-4', 'thinking: ' + PRIVATE)
            view.send('\x1b')
            view.wait('finished-reply', absent=('Session tree',))
            view.detach()
        finally:
            view.close()
    h.run('server', 'stop')
    no_previews = dict(h.env, XH_PREVIEWS='0')
    view = Terminal(no_previews, 'attach', sid)
    try:
        view.wait('finished-reply', 'read', absent=(*private, '· done'))
        click(view, 'read')
        view.wait('Details unavailable', absent=private)
        view.detach()
    finally:
        view.close()
        h.run('server', 'stop')
    print('PASS: file ranges, compact directory count and expanded entries, independent folds, viewers, tree and restart')


def other_tools(h):
    skill = h.root / '.xh/skills/demo'
    skill.mkdir(parents=True)
    (skill / 'SKILL.md').write_text('---\ndescription: demo description\n---\nprivate-skill-body')
    (h.root / 'looks-like-list').write_text('file-looking.txt\nfolder/\n')
    (h.root / 'icon.png').write_bytes(png_bytes((1, 2, 3)))
    h.script = [[('skill', {'name': 'demo'}), ('read', {'path': 'looks-like-list'}),
                 ('read', {'path': 'icon.png'}),
                 ('write', {'path': 'log', 'content': 'hide-this\nsecond'}),
                 ('edit', {'path': 'log', 'old_string': 'hide-this\nsecond',
                           'new_string': 'replacement'}),
                 ('shell', {'command': 'seq 101 112'}),
                 ('shell', {'command': 'printf oops >&2; exit 7'})], 'all-finished']
    sid = h.run('new', '--tools', 'full')['session']
    h.run('ask', '--session', sid, 'execute')
    view = Terminal(h.env, 'attach', sid, size=(66, 96))
    try:
        view.wait('all-finished', 'skill demo', 'demo description', 'read looks-like-list',
                  'read icon.png', 'image/png', 'write log', 'edit log', '+2', '+1 -2',
                  'shell seq 101 112', 'shell printf oops', 'failed',
                  absent=('file-looking.txt', 'hide-this', 'replacement', 'private-skill-body', '· done', 'exit code: 7'))
        lines = [s.strip().removeprefix('│  ') for s in view.screen.text().splitlines()]
        assert any('seq 101 112  112' in line for line in lines) and '101' not in lines and 'oops' not in lines, lines
        assert any('shell printf oops' in line and 'failed' in line for line in lines), lines
        click(view, 'shell printf oops')
        view.wait('exit code: 7', 'stderr:')
        click(view, 'shell printf oops')
        view.wait('shell printf oops', absent=('exit code: 7',))
        click(view, 'seq 101')
        view.wait('stdout:', '101', absent=('hide-this', 'replacement', 'private-skill-body'))
        view.detach()
    finally:
        view.close()
    print('PASS: skill, ordinary text, image, create/update and bounded shell previews')


def search_tools(h):
    (h.root / 'alpha.txt').write_text('line-one\nneedle secret-body\nline-three\n')
    (h.root / 'beta.rs').write_text('needle-one\nplain\nneedle-two\n')
    src = h.root / 'src'
    src.mkdir()
    (src / 'a.rs').write_text('plain-a\n')
    (src / 'b.rs').write_text('plain-b\n')
    sid = h.run('new', '--tools', 'read')['session']
    h.script = [[('grep', {'pattern': 'needle', 'include': '*.txt'}),
                 ('grep', {'pattern': 'needle', 'path': '.'}),
                 ('grep', {'pattern': 'needle', 'include': 'alpha.txt', 'context_lines': 1}),
                 ('glob', {'pattern': 'alpha*.txt'}),
                 ('glob', {'pattern': '**/*.rs'})], 'search-finished']
    reply = h.run('ask', '--session', sid, 'search')
    assert [s['status'] for s in reply['turn']['tools']] == ['done'] * 5
    view = Terminal(h.env, 'attach', sid, size=(64, 120))
    try:
        hidden = ('secret-body', 'needle-one', 'needle-two', 'line-one', 'line-three',
                  'beta.rs', 'beta', 'a.rs', 'b.rs', 'Input', 'Result', '· done')
        view.wait('search-finished', '▾ Search 5 queries',
                  'grep needle · *.txt  1 line in 1 file',
                  'grep needle  3 lines in 2 files',
                  'grep needle · alpha.txt  1 line in 1 file',
                  'glob alpha*.txt  1 file', 'glob **/*.rs  3 files', absent=hidden)
        click(view, 'grep needle · *.txt')
        view.wait('Input', 'Result', 'secret-body', 'needle', absent=('· done',))
        click(view, 'grep needle · *.txt')
        view.wait('grep needle · *.txt  1 line in 1 file',
                  absent=('secret-body', 'Input', 'Result'))
        click(view, 'grep needle · alpha.txt')
        view.wait('alpha.txt-1-line-one', 'alpha.txt:2:needle secret-body', 'alpha.txt-3-line-three', 'Input', 'Result')
        click(view, 'grep needle · alpha.txt')
        view.wait('grep needle · alpha.txt  1 line in 1 file',
                  absent=('line-one', 'line-three'))
        click(view, 'glob **/*.rs')
        view.wait('Input', 'Result', 'beta.rs', 'src/a.rs', 'src/b.rs')
        click(view, 'glob **/*.rs')
        view.wait('glob **/*.rs  3 files',
                  absent=('a.rs', 'b.rs', 'beta.rs', 'Input', 'Result'))
        view.send('\x0f')
        view.wait('secret-body', 'needle-one', 'needle-two', 'beta.rs', 'src/a.rs')
        view.send('\x0f')
        view.wait('glob **/*.rs  3 files', absent=hidden)
        view.detach()
    finally:
        view.close()
    print('PASS: grep and glob counts, context lines, headings, expansion and hidden match bodies')


def file_ops(h):
    for name, old in [('alpha.txt', 'old-alpha-secret'), ('beta.txt', 'old-beta-secret')]:
        (h.root / name).write_text(f'keep\n{old}\n')
    sid = h.run('new', '--tools', 'full')['session']
    h.script = [[('stat', {'path': 'alpha.txt'}),
                 ('write', {'files': [
                     {'path': 'gamma.txt', 'content': 'gamma-secret\n'},
                     {'path': 'delta.txt', 'content': 'delta-secret\n'}]}),
                 ('edit', {'files': [
                     {'path': 'alpha.txt', 'edits': [
                         {'old_string': 'old-alpha-secret', 'new_string': 'new-alpha-secret'}]},
                     {'path': 'beta.txt', 'edits': [
                         {'old_string': 'old-beta-secret', 'new_string': 'new-beta-secret'}]}]})],
                'ops-finished']
    reply = h.run('ask', '--session', sid, 'operate')
    assert [s['status'] for s in reply['turn']['tools']] == ['done'] * 3
    assert (h.root / 'gamma.txt').read_text() == 'gamma-secret\n'
    assert (h.root / 'delta.txt').read_text() == 'delta-secret\n'
    assert 'new-alpha-secret' in (h.root / 'alpha.txt').read_text()
    assert 'new-beta-secret' in (h.root / 'beta.txt').read_text()
    view = Terminal(h.env, 'attach', sid, size=(110, 100))
    try:
        hidden = ('old-alpha-secret', 'old-beta-secret', 'new-alpha-secret', 'new-beta-secret',
                  'gamma-secret', 'delta-secret', 'Input', 'Result', '· done')
        view.wait('ops-finished', 'stat alpha.txt', 'write 2 files', 'Write 2 files', 'Edit 2 files',
                  'edit 2 files', '2 files · +2 -2', absent=hidden)
        click(view, 'write 2 files')
        view.wait('gamma.txt', 'delta.txt', 'gamma-secret', 'delta-secret', absent=('Input',))
        click(view, 'write 2 files')
        view.wait('write 2 files', absent=hidden)
        stat_line = next(s for s in view.screen.text().splitlines() if 'stat alpha.txt' in s)
        assert 'file ·' in stat_line and 'mode 0644' in stat_line, stat_line
        click(view, 'stat alpha.txt')
        view.wait('line_endings', 'Input', 'Result', absent=('old-alpha-secret',))
        click(view, 'stat alpha.txt')
        click(view, 'edit 2 files')
        view.wait('alpha.txt  +1 -1', 'beta.txt  +1 -1',
                  '-   2  old-alpha-secret', '+   2  new-alpha-secret',
                  '-   2  old-beta-secret', '+   2  new-beta-secret', absent=('Input',))
        click(view, 'edit 2 files')
        view.wait('2 files · +2 -2', absent=('old-alpha-secret', 'new-alpha-secret'))
        view.detach()
    finally:
        view.close()
    print('PASS: stat metadata and batch write and edit diffs')


def search_modes(h):
    (h.root / 'alpha.txt').write_text('line-one\nneedle secret-body\nneedle-again-secret\n')
    (h.root / 'beta.txt').write_text('needle beta-secret\nplain\n')
    sid = h.run('new', '--tools', 'read')['session']
    h.script = [[('grep', {'pattern': 'needle', 'mode': 'count'}),
                 ('grep', {'pattern': 'needle', 'mode': 'files_with_matches'}),
                 ('glob', {'pattern': '*.txt', 'mode': 'count'})], 'modes-finished']
    reply = h.run('ask', '--session', sid, 'search modes')
    assert [s['status'] for s in reply['turn']['tools']] == ['done'] * 3
    view = Terminal(h.env, 'attach', sid, size=(110, 120))
    try:
        hidden = ('secret-body', 'beta-secret', 'needle-again-secret', 'alpha.txt', 'beta.txt',
                  'Input', 'Result', '· done')
        view.wait('modes-finished', '▾ Search 3 queries',
                  'grep needle · count  3 lines in 2 files',
                  'grep needle · files_with_matches  3 lines in 2 files',
                  'glob *.txt · count  2 files', absent=hidden)
        click(view, 'grep needle · count')
        view.wait('alpha.txt', 'beta.txt', 'Input', 'Result',
                  absent=('secret-body', 'beta-secret', 'needle-again-secret'))
        click(view, 'grep needle · count')
        view.wait('grep needle · count  3 lines in 2 files',
                  absent=('alpha.txt', 'beta.txt', 'Input', 'Result'))
        click(view, 'grep needle · files_with_matches')
        view.wait('alpha.txt', 'beta.txt', 'Input', 'Result',
                  absent=('secret-body', 'beta-secret', 'needle-again-secret'))
        click(view, 'grep needle · files_with_matches')
        view.wait('glob *.txt · count  2 files', absent=('alpha.txt', 'beta.txt'))
        view.detach()
    finally:
        view.close()
    print('PASS: grep and glob count/files modes keep real totals and raw expanded results')


def long_tool_rows(h):
    sid = h.run('new', '--tools', 'full')['session']
    h.script = [[('shell', {'command': 'printf ok # ' + 'x' * 200}),
                 ('read', {'path': 'missing-' + 'y' * 180})], 'rows-finished']
    reply = h.run('ask', '--session', sid, 'long tool rows')
    assert [s['status'] for s in reply['turn']['tools']] == ['done', 'failed']
    for width in (38, 96):
        view = Terminal(h.env, 'attach', sid, size=(36, width))
        try:
            view.wait('rows-finished', 'shell printf', 'read missing', 'failed', absent=('Tool error', 'Result'))
            lines = view.screen.text().splitlines()
            ok = next(row for row in lines if 'shell printf' in row)
            error = next(row for row in lines if 'read missing' in row)
            duration = r'(?:<1ms|\d+ms|\d+\.\ds)$'
            assert re.search(duration, ok) and re.search('failed +' + duration, error), (ok, error)
            assert len(ok) == len(error) and len(ok) >= width - 4, (ok, error)
            click(view, 'read missing')
            view.wait('Input', 'Result', 'Tool error')
            click(view, 'read missing')
            view.wait('read missing', absent=('Tool error', 'Result'))
            view.detach()
        finally:
            view.close()
    print('PASS: clipped command and failed path retain aligned times, click toggles diagnostics')


def large_write(h):
    content = 'x' * (70 * 1024)
    sid = h.run('new', '--tools', 'full')['session']
    h.script = [[('write', {'path': 'big.txt', 'content': content})], 'big-finished']
    reply = h.run('ask', '--session', sid, 'write big')
    assert [s['status'] for s in reply['turn']['tools']] == ['done']
    assert (h.root / 'big.txt').read_text() == content
    view = Terminal(h.env, 'attach', sid, size=(64, 100))
    try:
        view.wait('big-finished', 'write big.txt', absent=('xxxxxxxx', 'Input'))
        click(view, 'write big.txt')
        view.wait('Diff preview truncated', absent=('Input', 'Result'))
        view.detach()
    finally:
        view.close()
    print('PASS: oversized write title keeps its path and expanded preview stays bounded')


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
        view.wait('file-line-000', 'read long', 'Jump to latest')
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
        search_tools(harness)
        file_ops(harness)
        long_tool_rows(harness)
        large_write(harness)
        long_preview(harness)
    with tempfile.TemporaryDirectory(prefix='xh-modes-') as tmp, Harness(tmp) as harness:
        search_modes(harness)
