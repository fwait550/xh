"""Exercise read/edit/shell tools against a scripted loopback model.

Run: python3 -B tests/files.py target/debug/xh
"""
import base64
import json
import sqlite3
import struct
import tempfile
import zlib

from terminal import Terminal
from tools import Harness, names, results

OLD_TOOLS = {'read_file', 'write_file', 'edit_file', 'list_files', 'grep_files', 'write'}


def png_bytes():
    def chunk(kind, data):
        body = kind + data
        return struct.pack('>I', len(data)) + body + struct.pack('>I', zlib.crc32(body) & 0xffffffff)

    header = struct.pack('>IIBBBBB', 1, 1, 8, 6, 0, 0, 0)
    pixels = zlib.compress(b'\x00\xff\x00\x00\xff')
    return b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', header) + chunk(b'IDAT', pixels) + chunk(b'IEND', b'')


def image_urls(request):
    found = []
    for index, message in enumerate(request['messages']):
        content = message.get('content')
        if not isinstance(content, list):
            continue
        for part in content:
            if isinstance(part, dict) and part.get('type') == 'image_url':
                reference = part.get('image_url')
                assert isinstance(reference, dict), part
                found.append((index, message['role'], reference.get('url')))
    return found


def check_image_request(request, expected_url):
    urls = image_urls(request)
    assert len(urls) == 1, urls
    index, role, url = urls[0]
    assert url == expected_url, url
    tool_messages = [i for i, message in enumerate(request['messages']) if message.get('role') == 'tool']
    assert tool_messages, 'missing tool response'
    assert index in (tool_messages[-1], tool_messages[-1] + 1), (index, tool_messages)
    assert role == ('tool' if index == tool_messages[-1] else 'user'), role


def visible_text(content):
    if isinstance(content, str):
        return content
    parts = []
    for part in content if isinstance(content, list) else []:
        if isinstance(part, dict) and part.get('type') == 'text':
            parts.append(str(part.get('text', '')))
    return '\n'.join(parts)


def assert_no_image_persisted(h, png_b64, raw_png):
    for path in h.profile.rglob('*'):
        if path.is_file():
            data = path.read_bytes()
            assert png_b64.encode() not in data and raw_png not in data, path


def check(h):
    notes = h.root / 'notes.txt'
    notes.write_text('alpha\nbeta\n', encoding='utf-8')
    shots = h.root / 'shots'
    shots.mkdir()
    (shots / 'one.txt').write_text('one-content', encoding='utf-8')
    (shots / 'nested').mkdir()
    (shots / 'nested' / 'two.txt').write_text('two-content', encoding='utf-8')
    secret = h.root / '.env'
    secret.write_text('SECRET_TOKEN=hidden\n', encoding='utf-8')
    raw_png = png_bytes()
    (h.root / 'pixel.png').write_bytes(raw_png)
    png_b64 = base64.b64encode(raw_png).decode()
    data_uri = f'data:image/png;base64,{png_b64}'

    start = len(h.requests)
    command = 'printf "ran\\n" > from-shell.txt; printf "shell-result"'
    h.script = [
        [('edit', {'path': 'created.txt', 'content': 'fresh 内容'})],
        [('edit', {'path': 'created.txt', 'content': 'replaced 内容'})],
        [('read', {'path': 'created.txt'})],
        [('edit', {'path': 'shots/inside.txt', 'content': 'inside'})],
        [('read', {'path': 'shots'})],
        [('read', {'path': 'pixel.png'})],
        [('shell', {'command': command})],
        [('read', {'path': 'from-shell.txt'})],
        [('read_file', {'path': 'notes.txt'}),
         ('write_file', {'path': 'legacy.txt', 'content': 'no'}),
         ('edit_file', {'path': 'notes.txt', 'old_string': 'alpha', 'new_string': 'changed'}),
         ('list_files', {'path': '.'}),
         ('grep_files', {'pattern': 'alpha'}),
         ('write', {'path': 'old-name.txt', 'content': 'no'}),
         ('edit', {'path': '.env', 'content': 'LEAK=1'}),
         ('read', {'path': '.env'})],
        'complete',
    ]
    reply = h.run('ask', '--tools', 'full', 'test')
    reqs = h.requests[start:]
    session = reply['session']
    assert reply['turn']['output'] == 'complete'
    assert len(reqs) == 10
    assert (h.root / 'created.txt').read_text(encoding='utf-8') == 'replaced 内容'
    assert (shots / 'inside.txt').read_text(encoding='utf-8') == 'inside'
    assert (h.root / 'from-shell.txt').read_text(encoding='utf-8') == 'ran\n'
    assert notes.read_text(encoding='utf-8') == 'alpha\nbeta\n'
    assert secret.read_text(encoding='utf-8') == 'SECRET_TOKEN=hidden\n'
    assert not (h.root / 'legacy.txt').exists()
    assert not (h.root / 'old-name.txt').exists()

    advertised = names(reqs[0])
    assert {'read', 'edit', 'shell'} == advertised
    assert not advertised & OLD_TOOLS

    tool_names = [step['name'] for step in reply['turn']['tools']]
    assert tool_names == [
        'edit', 'edit', 'read', 'edit', 'read', 'read', 'shell', 'read',
        'read_file', 'write_file', 'edit_file', 'list_files', 'grep_files', 'write', 'edit', 'read',
    ], tool_names
    statuses = [step['status'] for step in reply['turn']['tools']]
    assert statuses == ['done'] * 8 + ['failed'] * 8, statuses

    created = results(reqs[3])[-1]
    assert isinstance(created, str) and 'replaced 内容' in created and 'fresh' not in created
    listing = results(reqs[5])[-1]
    assert isinstance(listing, str)
    assert all(entry in listing for entry in ('one.txt', 'nested', 'inside.txt'))
    assert 'two.txt' not in listing and 'two-content' not in listing
    assert not image_urls(reqs[5])
    check_image_request(reqs[6], data_uri)
    pixel_text = visible_text(results(reqs[6])[-1])
    assert png_b64 not in pixel_text and 'data:image/png' not in pixel_text
    assert 'shell-result' in results(reqs[7])[-1]
    assert 'ran' in results(reqs[8])[-1]
    denied = results(reqs[9])[-8:]
    assert all(isinstance(c, str) and c.startswith('Tool error') for c in denied), denied
    assert 'not enabled' in denied[5], denied

    assert png_b64 not in json.dumps(reply)
    assert png_b64 not in json.dumps(h.run('history', session))

    start = len(h.requests)
    h.script = ['continued']
    h.run('ask', '--session', session, 'follow up')
    follow = h.requests[start:]
    assert len(follow) == 1 and not image_urls(follow[0])
    assert png_b64 not in json.dumps(follow[0])

    start = len(h.requests)
    h.script = [
        [('edit', {'path': 'denied.txt', 'content': 'no'}),
         ('shell', {'command': 'touch denied-shell'})],
        [('read', {'path': 'notes.txt'})],
        'read-only',
    ]
    reply = h.run('ask', '--tools', 'read', 'read only')
    reqs = h.requests[start:]
    assert len(reqs) == 3
    advertised = names(reqs[0])
    assert advertised == {'read'}
    assert [step['status'] for step in reply['turn']['tools']] == ['failed', 'failed', 'done']
    assert 'alpha' in results(reqs[2])[-1]
    assert not (h.root / 'denied.txt').exists() and not (h.root / 'denied-shell').exists()

    start = len(h.requests)
    h.script = [
        [('edit', {'path': 'shots/write-mode.txt', 'content': 'wm'}),
         ('write', {'path': 'shots/old-write.txt', 'content': 'no'}),
         ('read', {'path': 'shots'}),
         ('shell', {'command': 'touch denied-write-shell'})],
        'write-mode',
    ]
    reply = h.run('ask', '--tools', 'edit', 'edit only')
    reqs = h.requests[start:]
    assert len(reqs) == 2
    advertised = names(reqs[0])
    assert advertised == {'read', 'edit'}
    assert 'shell' not in advertised and not advertised & OLD_TOOLS
    assert [step['name'] for step in reply['turn']['tools']] == ['edit', 'write', 'read', 'shell']
    assert [step['status'] for step in reply['turn']['tools']] == ['done', 'failed', 'done', 'failed']
    assert (shots / 'write-mode.txt').read_text(encoding='utf-8') == 'wm'
    assert 'write-mode.txt' in results(reqs[1])[2]
    assert not (shots / 'old-write.txt').exists()
    assert not (h.root / 'denied-write-shell').exists()
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        row = db.execute(
            'SELECT workspace FROM session_workspaces WHERE session=?', (reply['session'],)
        ).fetchone()
    assert row and json.loads(row[0])['mode'] == 'edit', row

    start = len(h.requests)
    h.script = [[('read', {'path': 'pixel.png'})], 'saw-image']
    reply = h.run('ask', '--tools', 'read', 'describe pixel')
    reqs = h.requests[start:]
    image_session = reply['session']
    assert len(reqs) == 2
    advertised = names(reqs[0])
    assert advertised == {'read'}
    assert [step['status'] for step in reply['turn']['tools']] == ['done']
    assert not image_urls(reqs[0])
    check_image_request(reqs[1], data_uri)
    pixel_text = visible_text(results(reqs[1])[-1])
    assert png_b64 not in pixel_text and 'data:image/png' not in pixel_text
    assert png_b64 not in json.dumps(reply)
    assert png_b64 not in json.dumps(h.run('history', image_session))

    assert_no_image_persisted(h, png_b64, raw_png)
    print('PASS: read/edit/shell tools, single-level directory, PNG image_url, privacy and permissions')


def settings_write(h):
    h.config['tools'] = 'write'
    h.save()
    start = len(h.requests)
    try:
        h.script = [[('write', {'path': 'old-settings.txt', 'content': 'no'}),
                     ('edit', {'path': 'settings.txt', 'content': 'from settings'})], 'settings-ok']
        reply = h.run('ask', 'settings write')
        reqs = h.requests[start:]
        assert len(reqs) == 2
        assert names(reqs[0]) == {'read', 'edit'}
        assert [s['name'] for s in reply['turn']['tools']] == ['write', 'edit']
        assert [s['status'] for s in reply['turn']['tools']] == ['failed', 'done']
        assert not (h.root / 'old-settings.txt').exists()
        assert (h.root / 'settings.txt').read_text() == 'from settings'
        with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
            row = db.execute(
                'SELECT workspace FROM session_workspaces WHERE session=?', (reply['session'],)
            ).fetchone()
        assert row and json.loads(row[0])['mode'] == 'edit', row
    finally:
        h.config.pop('tools', None)
        h.save()
    print('PASS: old settings.tools=write maps to edit without enabling the write tool')


def historical_write(h):
    h.script = [[('edit', {'path': 'history.txt', 'content': 'old content'})], 'history-done']
    reply = h.run('ask', '--tools', 'write', 'historical')
    sid = reply['session']
    assert reply['turn']['tools'][0]['name'] == 'edit'
    h.run('server', 'stop')
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        row = db.execute(
            'SELECT tools FROM turns WHERE session=? AND id=?', (sid, reply['turn']['id'])
        ).fetchone()
        steps = json.loads(row[0])
        steps[0]['name'] = 'write'
        db.execute(
            'UPDATE turns SET tools=? WHERE session=? AND id=?',
            (json.dumps(steps), sid, reply['turn']['id']),
        )
    assert h.run('history', sid)['turns'][0]['tools'][0]['name'] == 'write'
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('history-done', 'write', absent=('edit',))
        view.detach()
    finally:
        view.close()
    start = len(h.requests)
    h.script = [[('write', {'path': 'history-old.txt', 'content': 'no'}),
                 ('edit', {'path': 'history-new.txt', 'content': 'new'})], 'continued']
    turn = h.run('ask', '--session', sid, 'continue')['turn']
    reqs = h.requests[start:]
    assert [s['name'] for s in turn['tools']] == ['write', 'edit']
    assert [s['status'] for s in turn['tools']] == ['failed', 'done']
    assert not (h.root / 'history-old.txt').exists()
    assert (h.root / 'history-new.txt').read_text() == 'new'
    tool_results = results(reqs[-1])[-2:]
    assert tool_results[0].startswith('Tool error') and 'not enabled' in tool_results[0]
    print('PASS: old sessions keep historical write name while new calls require edit')


def absolute_paths(h):
    root = h.root.resolve()
    outside = root.parent / 'outside'
    outside.mkdir()
    (root / 'in.txt').write_text('inside-absolute')
    keep = outside / 'out.txt'
    (outside / '.env').write_text('OUTSIDE_SECRET=hidden')
    (outside / 'out.png').write_bytes(png_bytes())
    uri = 'data:image/png;base64,' + base64.b64encode(png_bytes()).decode()
    paths = (root / 'in.txt', keep, outside, outside / 'out.png', outside / '.env',
             h.profile.resolve() / 'settings.json')
    calls = [('read', {'path': str(path)}) for path in paths]
    calls.extend([('edit', {'path': str(outside / '.env'), 'content': 'bad'}),
                  ('edit', {'path': str(h.profile.resolve() / 'injected'), 'content': 'bad'})])
    for mode, prompt in [('read', 'inspect'), ('edit', 'inspect'), ('full', 'inspect'),
                         ('full', '/agent scout collect')]:
        keep.write_text('outside-absolute')
        created = outside / mode / ('worker' if prompt.startswith('/agent') else 'main') / 'new.txt'
        writes = [('edit', {'path': str(path), 'content': 'updated'}) for path in (keep, created)]
        h.script = [calls + writes, 'done']
        reply = h.run('ask', '--tools', mode, prompt)
        first, last = h.requests[-2:]
        assert reply['turn']['output'] == 'done'
        if prompt.startswith('/agent'):
            assert names(first) == {'read'}
        res = results(last)
        assert 'inside-absolute' in res[0] and 'outside-absolute' in res[1], res
        assert 'out.txt' in res[2] and '.env' not in res[2], res
        check_image_request(last, uri)
        assert len(res) == len(calls) + 2 and all(r.startswith('Tool error') for r in res[4:-2]), res
        assert 'OUTSIDE_SECRET' not in json.dumps(last) and not (h.profile / 'injected').exists()
        assert (outside / '.env').read_text() == 'OUTSIDE_SECRET=hidden'
        if mode in ('edit', 'full') and not prompt.startswith('/agent'):
            assert all(r.startswith('Wrote') for r in res[-2:]), res
            assert created.read_text() == keep.read_text() == 'updated'
        else:
            assert not created.exists() and keep.read_text() == 'outside-absolute'
            assert all('not enabled' in r for r in res[-2:]), res
    print('PASS: absolute paths across modes, read-only workers and protected files')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-files-') as tmp, Harness(tmp) as harness:
        check(harness)
        settings_write(harness)
        historical_write(harness)
        absolute_paths(harness)
