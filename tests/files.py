"""Exercise read/stat/write/edit/grep/glob/shell tools against a scripted loopback model.

Run: python3 -B tests/files.py target/debug/xh
"""
import base64
import json
import os
import re
import sqlite3
import struct
import sys
import tempfile
import zlib

from terminal import Terminal
from tools import EDIT_TOOLS, FULL_TOOLS, READ_TOOLS, Harness, names, properties, results

OLD_TOOLS = {'read_file', 'write_file', 'edit_file', 'list_files', 'grep_files'}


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
        [('write', {'path': 'created.txt', 'content': 'fresh 内容'})],
        [('write', {'path': 'created.txt', 'content': 'replaced 内容'})],
        [('read', {'path': 'created.txt'})],
        [('write', {'path': 'shots/inside.txt', 'content': 'inside'})],
        [('read', {'path': 'shots'})],
        [('read', {'path': 'pixel.png'})],
        [('shell', {'command': command})],
        [('read', {'path': 'from-shell.txt'})],
        [('read_file', {'path': 'notes.txt'}),
         ('write_file', {'path': 'legacy.txt', 'content': 'no'}),
         ('edit_file', {'path': 'notes.txt', 'old_string': 'alpha', 'new_string': 'changed'}),
         ('list_files', {'path': '.'}),
         ('grep_files', {'pattern': 'alpha'}),
         ('edit', {'path': 'old-style.txt', 'content': 'no'}),
         ('write', {'path': '.env', 'content': 'LEAK=1'}),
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
    assert secret.read_text(encoding='utf-8') == 'LEAK=1'
    assert not (h.root / 'legacy.txt').exists()
    assert not (h.root / 'old-style.txt').exists() and not (h.root / 'old-name.txt').exists()

    advertised = names(reqs[0])
    assert advertised == FULL_TOOLS
    assert not advertised & OLD_TOOLS
    assert 'move' not in advertised and 'delete' not in advertised

    tool_names = [step['name'] for step in reply['turn']['tools']]
    assert tool_names == [
        'write', 'write', 'read', 'write', 'read', 'read', 'shell', 'read',
        'read_file', 'write_file', 'edit_file', 'list_files', 'grep_files', 'edit', 'write', 'read',
    ], tool_names
    statuses = [step['status'] for step in reply['turn']['tools']]
    assert statuses == ['done'] * 8 + ['failed'] * 6 + ['done'] * 2, statuses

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
    batched = results(reqs[9])[-8:]
    assert all(isinstance(c, str) and c.startswith('Tool error') for c in batched[:6]), batched
    assert batched[-2].startswith('Wrote') and 'LEAK=1' in batched[-1], batched
    assert secret.read_text(encoding='utf-8') == 'LEAK=1'
    assert 'SECRET_TOKEN' not in json.dumps(reqs[9])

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
         ('write', {'path': 'denied-write.txt', 'content': 'no'}),
         ('shell', {'command': 'touch denied-shell'})],
        [('stat', {'path': 'notes.txt'}),
         ('grep', {'pattern': 'alpha', 'path': 'notes.txt'}),
         ('glob', {'pattern': '*', 'path': '.'})],
        [('read', {'path': 'notes.txt'})],
        'read-only',
    ]
    reply = h.run('ask', '--tools', 'read', 'read only')
    reqs = h.requests[start:]
    assert len(reqs) == 4
    advertised = names(reqs[0])
    assert advertised == READ_TOOLS
    assert 'move' not in advertised and 'delete' not in advertised
    assert [step['status'] for step in reply['turn']['tools']] == [
        'failed', 'failed', 'failed', 'done', 'done', 'done', 'done']
    search = results(reqs[2])[-2:]
    assert 'alpha' in search[0]
    assert 'notes.txt' in search[1] and '.env' in search[1]
    stat_result = json.loads(results(reqs[2])[-3])
    assert stat_result['kind'] == 'file' and stat_result['bytes'] == notes.stat().st_size
    assert 'alpha' in results(reqs[3])[-1]
    assert not (h.root / 'denied.txt').exists()
    assert notes.read_text(encoding='utf-8') == 'alpha\nbeta\n'
    assert not (h.root / 'denied-write.txt').exists() and not (h.root / 'denied-shell').exists()

    start = len(h.requests)
    h.script = [
        [('write', {'path': 'shots/write-mode.txt', 'content': 'wm'}),
         ('edit', {'path': 'shots/write-mode.txt', 'old_string': 'wm', 'new_string': 'edited'}),
         ('edit', {'path': 'shots/old-write.txt', 'content': 'no'}),
         ('read', {'path': 'shots'}),
         ('shell', {'command': 'touch denied-write-shell'})],
        'write-mode',
    ]
    reply = h.run('ask', '--tools', 'edit', 'edit only')
    reqs = h.requests[start:]
    assert len(reqs) == 2
    advertised = names(reqs[0])
    assert advertised == EDIT_TOOLS
    assert 'shell' not in advertised and not advertised & OLD_TOOLS
    assert [step['name'] for step in reply['turn']['tools']] == [
        'write', 'edit', 'edit', 'read', 'shell']
    assert [step['status'] for step in reply['turn']['tools']] == [
        'done', 'done', 'failed', 'done', 'failed']
    assert (shots / 'write-mode.txt').read_text(encoding='utf-8') == 'edited'
    assert 'write-mode.txt' in results(reqs[1])[3]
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
    assert advertised == READ_TOOLS
    assert [step['status'] for step in reply['turn']['tools']] == ['done']
    assert not image_urls(reqs[0])
    check_image_request(reqs[1], data_uri)
    pixel_text = visible_text(results(reqs[1])[-1])
    assert png_b64 not in pixel_text and 'data:image/png' not in pixel_text
    assert png_b64 not in json.dumps(reply)
    assert png_b64 not in json.dumps(h.run('history', image_session))

    assert_no_image_persisted(h, png_b64, raw_png)
    print('PASS: read/write/edit/grep/glob/shell tools, dotfiles, single-level directory, PNG image_url, privacy and permissions')


def settings_write(h):
    h.config['tools'] = 'write'
    h.save()
    start = len(h.requests)
    try:
        h.script = [[('write', {'path': 'settings.txt', 'content': 'from settings'}),
                     ('edit', {'path': 'settings.txt', 'old_string': 'settings',
                               'new_string': 'edit'})], 'settings-ok']
        reply = h.run('ask', 'settings write')
        reqs = h.requests[start:]
        assert len(reqs) == 2
        assert names(reqs[0]) == EDIT_TOOLS
        assert [s['name'] for s in reply['turn']['tools']] == ['write', 'edit']
        assert [s['status'] for s in reply['turn']['tools']] == ['done', 'done']
        assert (h.root / 'settings.txt').read_text() == 'from edit'
        with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
            row = db.execute(
                'SELECT workspace FROM session_workspaces WHERE session=?', (reply['session'],)
            ).fetchone()
        assert row and json.loads(row[0])['mode'] == 'edit', row
    finally:
        h.config.pop('tools', None)
        h.save()
    print('PASS: old settings.tools=write maps to edit with write and partial edit enabled')


def historical_write(h):
    h.script = [[('write', {'path': 'history.txt', 'content': 'old content'})], 'history-done']
    reply = h.run('ask', '--tools', 'write', 'historical')
    sid = reply['session']
    assert reply['turn']['tools'][0]['name'] == 'write'
    assert h.run('history', sid)['turns'][0]['tools'][0]['name'] == 'write'
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('history-done', 'write', absent=('edit',))
        view.detach()
    finally:
        view.close()
    start = len(h.requests)
    h.script = [[('write', {'path': 'history-new.txt', 'content': 'new'}),
                 ('edit', {'path': 'history-new.txt', 'old_string': 'new', 'new_string': 'edited'}),
                 ('edit', {'path': 'history-old.txt', 'content': 'no'})], 'continued']
    turn = h.run('ask', '--session', sid, 'continue')['turn']
    reqs = h.requests[start:]
    assert [s['name'] for s in turn['tools']] == ['write', 'edit', 'edit']
    assert [s['status'] for s in turn['tools']] == ['done', 'done', 'failed']
    assert not (h.root / 'history-old.txt').exists()
    assert (h.root / 'history-new.txt').read_text() == 'edited'
    tool_results = results(reqs[-1])[-3:]
    assert not tool_results[0].startswith('Tool error'), tool_results
    assert not tool_results[1].startswith('Tool error'), tool_results
    assert tool_results[2].startswith('Tool error'), tool_results
    print('PASS: historical write records display while write and partial edit work')


def absolute_paths(h):
    root = h.root.resolve()
    outside = root.parent / 'outside'
    outside.mkdir()
    (root / 'in.txt').write_text('inside-absolute')
    keep = outside / 'out.txt'
    (outside / '.env').write_text('OUTSIDE_SECRET=hidden')
    (outside / 'out.png').write_bytes(png_bytes())
    uri = 'data:image/png;base64,' + base64.b64encode(png_bytes()).decode()
    profile_mock = h.profile.resolve() / 'profile-note.txt'
    profile_mock.write_text('profile-mock-alpha\n', encoding='utf-8')
    paths = (root / 'in.txt', keep, outside, outside / 'out.png', outside / '.env',
             h.profile.resolve() / 'settings.json', profile_mock)
    calls = [('read', {'path': str(path)}) for path in paths]
    calls.extend([
        ('write', {'path': str(outside / '.env'), 'content': 'OUTSIDE_SECRET=updated'}),
        ('edit', {'path': str(outside / '.env'), 'old_string': 'updated', 'new_string': 'done'}),
        ('write', {'path': str(profile_mock), 'content': 'profile-updated'}),
        ('edit', {'path': str(profile_mock), 'old_string': 'updated', 'new_string': 'done'}),
    ])
    expected_names = {
        'read': READ_TOOLS,
        'edit': EDIT_TOOLS,
        'full': FULL_TOOLS,
    }
    for mode, prompt in [('read', 'inspect'), ('edit', 'inspect'), ('full', 'inspect'),
                         ('read', '/agent scout collect')]:
        keep.write_text('outside-absolute')
        (outside / '.env').write_text('OUTSIDE_SECRET=hidden')
        profile_mock.write_text('profile-mock-alpha\n', encoding='utf-8')
        created = outside / mode / ('worker' if prompt.startswith('/agent') else 'main') / 'new.txt'
        writes = [
            ('write', {'path': str(keep), 'content': 'updated'}),
            ('edit', {'path': str(keep), 'old_string': 'updated', 'new_string': 'edited'}),
            ('write', {'path': str(created), 'content': 'updated'}),
        ]
        h.script = [calls + writes, 'done']
        reply = h.run('ask', '--tools', mode, prompt)
        first, last = h.requests[-2:]
        assert reply['turn']['output'] == 'done'
        assert names(first) == (expected_names['read'] if prompt.startswith('/agent')
                                else expected_names[mode])
        res = results(last)
        assert len(res) == len(calls) + len(writes), res
        assert 'inside-absolute' in res[0] and 'outside-absolute' in res[1], res
        assert 'out.txt' in res[2] and '.env' in res[2], res
        check_image_request(last, uri)
        assert 'OUTSIDE_SECRET=hidden' in res[4], res
        assert '{' in res[5] and 'profile-mock-alpha' in res[6], res
        if mode in ('edit', 'full'):
            assert all(not r.startswith('Tool error') for r in res), res
            assert res[-3].startswith('Wrote') and res[-1].startswith('Wrote'), res
            assert all(r.startswith('Wrote') for r in (res[7], res[9])), res
            assert (outside / '.env').read_text() == 'OUTSIDE_SECRET=done'
            assert profile_mock.read_text() == 'profile-done'
            assert created.read_text() == 'updated' and keep.read_text() == 'edited'
        else:
            assert not created.exists() and keep.read_text() == 'outside-absolute'
            assert all('not enabled' in r for r in res[7:]), res
            assert (outside / '.env').read_text() == 'OUTSIDE_SECRET=hidden'
            assert profile_mock.read_text() == 'profile-mock-alpha\n'
    print('PASS: absolute paths across modes, read-only workers, profile mock files, links and job modes')


def edit_operations(h):
    partial = h.root / 'partial.txt'
    partial.write_text('alpha beta alpha\ngamma\n', encoding='utf-8')
    nonunique = h.root / 'nonunique.txt'
    nonunique.write_text('x x\n', encoding='utf-8')
    replaceall = h.root / 'replaceall.txt'
    replaceall.write_text('cat dog cat\n', encoding='utf-8')
    oldparam = h.root / 'oldparam.txt'
    oldparam.write_text('keep\n', encoding='utf-8')
    full = h.root / 'full.txt'
    full.write_text('before', encoding='utf-8')
    crlf = h.root / 'crlf.txt'
    crlf.write_bytes(b'alpha\r\nbeta\r\ngamma\r\n')
    uni = h.root / 'unicode.txt'
    uni.write_text('你好，世界 😀\n第二行\n', encoding='utf-8')
    large = h.root / 'large.txt'
    large_text = 'head\n' + 'x' * (70 * 1024) + '\nMARKER\n'
    large.write_text(large_text, encoding='utf-8')
    perm = h.root / 'perm.sh'
    perm.write_text('#!/bin/sh\necho old\n', encoding='utf-8')
    os.chmod(perm, 0o1751)
    permwrite = h.root / 'permwrite.txt'
    permwrite.write_text('old', encoding='utf-8')
    os.chmod(permwrite, 0o640)
    secret = h.root / '.env'
    secret.write_text('SECRET_TOKEN=hidden\n', encoding='utf-8')
    escape_edit = h.root.parent / 'escape-edit.txt'
    escape_edit.write_text('x', encoding='utf-8')

    start = len(h.requests)
    h.script = [[
        ('write', {'path': 'nested/deep/created.txt', 'content': '新建 😀\n'}),
        ('write', {'path': 'full.txt', 'content': 'after 内容'}),
        ('write', {'path': 'permwrite.txt', 'content': 'changed'}),
        ('write', {'path': '.env', 'content': 'TOKEN=hidden\n'}),
        ('write', {'path': 'sub/.ssh/config', 'content': 'no'}),
        ('write', {'path': '../escape.txt', 'content': 'no'}),
        ('edit', {'path': 'oldparam.txt', 'content': 'bad'}),
        ('edit', {'path': 'legacy-new.txt', 'content': 'bad'}),
        ('edit', {'path': 'missing.txt', 'old_string': 'x', 'new_string': 'y'}),
        ('edit', {'path': 'nonunique.txt', 'old_string': 'x', 'new_string': 'y'}),
        ('edit', {'path': 'replaceall.txt', 'old_string': 'cat', 'new_string': 'CAT',
                  'replace_all': True}),
        ('edit', {'path': 'partial.txt', 'old_string': 'beta', 'new_string': 'BETA'}),
        ('edit', {'path': 'crlf.txt', 'old_string': 'alpha\r\nbeta',
                  'new_string': 'first\r\nsecond'}),
        ('edit', {'path': 'unicode.txt', 'old_string': '世界 😀', 'new_string': 'xh 🚀'}),
        ('edit', {'path': 'large.txt', 'old_string': 'MARKER', 'new_string': 'UPDATED'}),
        ('edit', {'path': 'perm.sh', 'old_string': 'old', 'new_string': 'new'}),
        ('edit', {'path': '.env', 'old_string': 'hidden', 'new_string': 'LEAK'}),
        ('edit', {'path': '../escape-edit.txt', 'old_string': 'x', 'new_string': 'y'}),
        ('read', {'path': 'partial.txt'}),
    ], 'edit-ok']
    reply = h.run('ask', '--mode', 'edit', 'edit operations')
    reqs = h.requests[start:]
    assert len(reqs) == 2 and reply['turn']['output'] == 'edit-ok'
    assert names(reqs[0]) == EDIT_TOOLS
    assert [s['name'] for s in reply['turn']['tools']] == ['write'] * 6 + ['edit'] * 12 + ['read']
    assert [s['status'] for s in reply['turn']['tools']] == (
        ['done'] * 6 + ['failed'] * 4 + ['done'] * 9)
    res = results(reqs[-1])
    assert len(res) == 19
    for index in (6, 7, 8, 9):
        assert res[index].startswith('Tool error'), (index, res[index])
    assert all(res[index].startswith('Wrote') for index in range(6)), res[:6]
    assert (h.root / 'nested/deep/created.txt').read_text(encoding='utf-8') == '新建 😀\n'
    assert full.read_text(encoding='utf-8') == 'after 内容'
    assert permwrite.read_text(encoding='utf-8') == 'changed'
    assert os.stat(permwrite).st_mode & 0o7777 == 0o640
    assert (h.root / 'sub/.ssh/config').read_text(encoding='utf-8') == 'no'
    assert (h.root.parent / 'escape.txt').read_text(encoding='utf-8') == 'no'
    assert escape_edit.read_text(encoding='utf-8') == 'y'
    assert oldparam.read_text(encoding='utf-8') == 'keep\n'
    assert not (h.root / 'legacy-new.txt').exists() and not (h.root / 'missing.txt').exists()
    assert nonunique.read_text(encoding='utf-8') == 'x x\n'
    assert replaceall.read_text(encoding='utf-8') == 'CAT dog CAT\n'
    assert partial.read_text(encoding='utf-8') == 'alpha BETA alpha\ngamma\n'
    assert crlf.read_bytes() == b'first\r\nsecond\r\ngamma\r\n'
    assert uni.read_text(encoding='utf-8') == '你好，xh 🚀\n第二行\n'
    assert large.read_text(encoding='utf-8') == large_text.replace('MARKER', 'UPDATED')
    assert perm.read_text(encoding='utf-8') == '#!/bin/sh\necho new\n'
    assert os.stat(perm).st_mode & 0o7777 == 0o1751
    assert secret.read_text(encoding='utf-8') == 'TOKEN=LEAK\n'
    assert 'SECRET_TOKEN' not in json.dumps(reqs[-1])
    assert 'alpha BETA alpha' in res[18]
    assert not any(p.name.startswith('.xh-tmp-') for p in h.root.rglob('*'))
    print('PASS: partial edit, replace_all, CRLF, Unicode, large source, modes, in-place permission preservation and Pi-style paths')


def guarded_edits(h):
    path = h.root / 'guarded.txt'
    path.write_bytes(b'duplicate\r\nduplicate\r\ntail\r\n')
    edited = b'duplicate\r\nsecond\r\nextra\r\ntail\r\n'
    read = ('read', {'path': path.name, 'start_line': 2, 'end_line': 2, 'for_edit': True})

    def respond(request):
        previous = results(request)
        if not previous:
            return [read]
        if len(previous) == 4:
            return 'finished'
        text, token = previous[-1].strip().split('\nedit_range: ')
        change = {'path': path.name, 'edit_range': token}
        if len(previous) == 1:
            assert text == '2\tduplicate\n[CRLF]', text
            return [('edit', dict(change, old_string='duplicate', new_string='second\nextra')), read]
        assert len(previous) == 3 and text == '2\tsecond\n[CRLF]' and path.read_bytes() == edited, text
        assert previous[-1].strip().endswith(f'[CRLF]\nedit_range: {token}')
        path.write_bytes(edited + b'concurrent\r\n')
        return [('edit', dict(change, old_string='second', new_string='stale'))]

    h.script = respond
    reply = h.run('ask', '--mode', 'edit', 'guarded edit')
    assert [s['status'] for s in reply['turn']['tools']] == ['done', 'done', 'done', 'failed']
    assert 'changed' in results(h.requests[-1])[-1]
    assert path.read_bytes() == edited + b'concurrent\r\n'
    assert 'edit_range' not in json.dumps(h.run('history', reply['session']))
    print('PASS: edit_range selects duplicate text, preserves CRLF and rejects stale reads')


def batch_edits(h):
    batch = h.root / 'batch.txt'
    batch.write_text('one\ntwo\nthree\nfour\n', encoding='utf-8')
    with_replace = h.root / 'batch-replace.txt'
    with_replace.write_text('cat dog cat bird\n', encoding='utf-8')
    original = h.root / 'batch-original.txt'
    original.write_text('alpha beta\n', encoding='utf-8')
    missing_batch = h.root / 'batch-missing.txt'
    missing_batch.write_text('keep\n', encoding='utf-8')
    nonunique_batch = h.root / 'batch-nonunique.txt'
    nonunique_batch.write_text('x x y\n', encoding='utf-8')
    overlap = h.root / 'batch-overlap.txt'
    overlap.write_text('abc def\n', encoding='utf-8')
    divergent = h.root / 'batch-divergent.txt'
    divergent.write_text('abc\n', encoding='utf-8')

    start = len(h.requests)
    h.script = [[
        ('edit', {'path': 'batch.txt', 'edits': [
            {'old_string': 'three', 'new_string': 'THREE'},
            {'old_string': 'one', 'new_string': 'ONE'},
        ]}),
        ('edit', {'path': 'batch-replace.txt', 'edits': [
            {'old_string': 'cat', 'new_string': 'CAT', 'replace_all': True},
            {'old_string': 'bird', 'new_string': 'BIRD'},
        ]}),
        ('edit', {'path': 'batch-original.txt', 'edits': [
            {'old_string': 'beta', 'new_string': 'alpha'},
            {'old_string': 'alpha', 'new_string': 'gamma'},
        ]}),
        ('edit', {'path': 'batch-missing.txt', 'edits': [
            {'old_string': 'keep', 'new_string': 'KEEP'},
            {'old_string': 'absent', 'new_string': 'X'},
        ]}),
        ('edit', {'path': 'batch-nonunique.txt', 'edits': [
            {'old_string': 'x', 'new_string': 'X'},
            {'old_string': 'y', 'new_string': 'Y'},
        ]}),
        ('edit', {'path': 'batch-overlap.txt', 'edits': [
            {'old_string': 'abc def', 'new_string': 'X'},
            {'old_string': 'def', 'new_string': 'Y'},
        ]}),
        ('edit', {'path': 'batch-divergent.txt', 'edits': [
            {'old_string': 'abc', 'new_string': 'X'},
            {'old_string': 'abc', 'new_string': 'Y'},
        ]}),
    ], 'batch-ok']
    reply = h.run('ask', '--mode', 'edit', 'batch edits')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(res) == 7 and reply['turn']['output'] == 'batch-ok'
    assert [s['status'] for s in reply['turn']['tools']] == [
        'done', 'done', 'done', 'failed', 'failed', 'failed', 'failed']
    assert batch.read_text(encoding='utf-8') == 'ONE\ntwo\nTHREE\nfour\n'
    assert with_replace.read_text(encoding='utf-8') == 'CAT dog CAT BIRD\n'
    assert original.read_text(encoding='utf-8') == 'gamma alpha\n'
    assert missing_batch.read_text(encoding='utf-8') == 'keep\n'
    assert nonunique_batch.read_text(encoding='utf-8') == 'x x y\n'
    assert overlap.read_text(encoding='utf-8') == 'abc def\n'
    assert divergent.read_text(encoding='utf-8') == 'abc\n'
    for index in range(3, 7):
        assert res[index].startswith('Tool error'), (index, res[index])
    assert not any(p.name.startswith('.xh-tmp-') for p in h.root.rglob('*'))
    print('PASS: batch edit, original text matching, conflict rejection and all-or-nothing failure')


def search_tools(h):
    src = h.root / 'src'
    src.mkdir()
    (src / 'app.py').write_text('def run():\n    print("hello")\n    return 1\n', encoding='utf-8')
    (src / 'notes.txt').write_text('hello world\nsecond hello\n', encoding='utf-8')
    (src / 'literal.txt').write_text('h.llo\nhello\n', encoding='utf-8')
    (src / 'sub').mkdir()
    (src / 'sub' / 'deep.txt').write_text('deep hello\n', encoding='utf-8')
    (h.root / 'top.txt').write_text('top\n', encoding='utf-8')
    (h.root / '.env').write_text('SECRET_TOKEN=hidden\n', encoding='utf-8')
    (h.root / 'secret.key').write_text('KEY=hidden\n', encoding='utf-8')

    start = len(h.requests)
    h.script = [[
        ('grep', {'pattern': 'hello', 'path': 'src', 'include': 'notes.txt'}),
        ('grep', {'pattern': 'hello', 'path': 'src', 'include': '*.py'}),
        ('grep', {'pattern': 'deep', 'path': 'src'}),
        ('grep', {'pattern': 'HELLO', 'path': 'src', 'include': 'notes.txt',
                  'case_insensitive': True}),
        ('grep', {'pattern': 'hello', 'path': 'src', 'include': 'app.py', 'context_lines': 1}),
        ('grep', {'pattern': 'h.llo', 'path': 'src', 'include': 'literal.txt'}),
        ('grep', {'pattern': 'h.llo', 'path': 'src', 'include': 'literal.txt', 'regex': True}),
        ('grep', {'pattern': '(', 'path': 'src', 'regex': True}),
        ('grep', {'pattern': 'SECRET_TOKEN', 'path': '.'}),
        ('grep', {'pattern': 'hello', 'path': '.env'}),
        ('glob', {'pattern': '*.py', 'path': 'src'}),
        ('glob', {'pattern': '*.txt', 'path': 'src'}),
        ('glob', {'pattern': '*', 'path': '.'}),
        ('glob', {'pattern': '*', 'path': '.env'}),
        ('glob', {'path': 'src'}),
        ('grep', {'path': 'src'}),
    ], 'search-ok']
    reply = h.run('ask', '--mode', 'read', 'search')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(res) == 16 and reply['turn']['output'] == 'search-ok'
    assert names(reqs[0]) == READ_TOOLS
    assert [s['name'] for s in reply['turn']['tools']] == ['grep'] * 10 + ['glob'] * 5 + ['grep']
    assert [s['status'] for s in reply['turn']['tools']] == (
        ['done'] * 7 + ['failed'] + ['done'] * 6 + ['failed'] * 2)
    for index in (7, 14, 15):
        assert res[index].startswith('Tool error'), (index, res[index])
    assert 'hello' in res[0] and 'notes.txt' in res[0]
    assert 'app.py' in res[1] and 'notes.txt' not in res[1]
    assert 'deep.txt' in res[2]
    assert 'hello' in res[3]
    assert 'def run' in res[4] and 'print("hello")' in res[4] and 'return 1' in res[4]
    assert 'h.llo' in res[5] and 'hello' not in res[5]
    assert 'h.llo' in res[6] and 'hello' in res[6]
    assert '.env:1:SECRET_TOKEN=hidden' in res[8], res[8]
    assert 'no matches' in res[9] and not res[9].startswith('Tool error'), res[9]
    assert 'app.py' in res[10] and 'notes.txt' not in res[10]
    assert 'notes.txt' in res[11] and 'literal.txt' in res[11] and 'app.py' not in res[11]
    assert 'top.txt' in res[12] and '.env' in res[12] and 'secret.key' in res[12]
    assert res[13].strip() == '.env', res[13]
    print('PASS: grep and glob filters, context, regex, case and Pi-style dotfiles')


def search_regressions(h):
    long_dir = h.root / 'search-cases' / 'long'
    long_dir.mkdir(parents=True)
    head = '中文开头'
    cut = 24 * 1024 - 24
    head += 'a' * (cut - 1 - len(head.encode('utf-8')))
    assert len(head.encode('utf-8')) == cut - 1
    stress = '中文测试' * 10
    remaining = 61 * 1024 - len(head.encode('utf-8')) - len(stress.encode('utf-8')) - len('needle')
    long_line = head + stress + 'z' * remaining + 'needle'
    assert len(long_line.encode('utf-8')) == 61 * 1024
    (long_dir / 'a-huge.txt').write_text(long_line + '\n后续中文 needle\n', encoding='utf-8')
    (long_dir / 'b-next.txt').write_text('next needle\n', encoding='utf-8')

    start = len(h.requests)
    h.script = [[('grep', {'pattern': 'needle', 'path': 'search-cases/long'})], 'long-grep']
    reply = h.run('ask', '--mode', 'read', 'long grep')
    reqs = h.requests[start:]
    assert len(reqs) == 2 and reply['turn']['output'] == 'long-grep'
    long_res = results(reqs[-1])[-1]
    assert 'a-huge.txt:1:' in long_res, long_res[:200]
    assert 'needle' in long_res.splitlines()[0] and len(long_res.encode()) < 8192
    assert 'a-huge.txt:2:后续中文 needle' in long_res, long_res[-500:]
    assert 'b-next.txt:1:next needle' in long_res, long_res[-500:]
    assert '\ufffd' not in long_res

    consumed = 0
    pages = 0

    def read_bytes(body):
        nonlocal consumed, pages
        chunks = results(body)
        args = {'path': 'search-cases/long/a-huge.txt', 'start_line': 1, 'end_line': 1}
        if not chunks:
            return [('read', args)]
        latest = chunks[-1]
        assert len(latest.encode()) <= 24 * 1024 + 64, len(latest.encode())
        assert '\ufffd' not in latest, latest[:200]
        text = latest.splitlines()[0].removeprefix('1\t')
        assert text
        pages += 1
        assert long_line[consumed:consumed + len(text)] == text, (
            consumed, len(text), text[:40], text[-40:], long_line[consumed:consumed + 40])
        consumed += len(text)
        match = re.search(r'start_column=(\d+)', latest)
        if match:
            column = int(match.group(1))
            assert column == consumed + 1
            return [('read', dict(args, start_column=column))]
        assert consumed == len(long_line)
        return 'done'

    h.script = read_bytes
    h.run('ask', '--mode', 'read', 'read long line by column')
    assert pages >= 3 and consumed == len(long_line)

    ignored = h.root / 'search-cases' / 'ignored'
    (ignored / 'pkg' / 'build').mkdir(parents=True)
    (ignored / 'pkg' / 'target').mkdir(parents=True)
    (ignored / 'pkg' / 'src').mkdir(parents=True)
    (ignored / '.git').mkdir()
    (ignored / '.ssh').mkdir()
    (ignored / 'pkg' / 'build' / 'gen.txt').write_text('include-needle build\n', encoding='utf-8')
    (ignored / 'pkg' / 'target' / 'out.txt').write_text('include-needle target\n', encoding='utf-8')
    (ignored / 'pkg' / 'src' / 'main.txt').write_text('include-needle src\n', encoding='utf-8')
    (ignored / '.env').write_text('include-needle env\n', encoding='utf-8')
    (ignored / '.git' / 'config').write_text('include-needle git\n', encoding='utf-8')
    (ignored / '.ssh' / 'config').write_text('include-needle ssh\n', encoding='utf-8')
    (ignored / 'real.txt').write_text('symlink-needle real\n', encoding='utf-8')
    os.symlink('real.txt', ignored / 'alias.txt')
    os.symlink('pkg', ignored / 'alias-dir')

    calls = [
        ('grep', {'pattern': 'include-needle', 'path': 'search-cases/ignored'}),
        ('grep', {'pattern': 'include-needle', 'path': 'search-cases/ignored',
                  'include_ignored': True}),
        ('grep', {'pattern': 'symlink-needle', 'path': 'search-cases/ignored',
                  'include_ignored': True}),
        ('glob', {'pattern': '*.txt', 'path': 'search-cases/ignored'}),
        ('glob', {'pattern': '*.txt', 'path': 'search-cases/ignored', 'include_ignored': True}),
        ('grep', {'pattern': 'include-needle', 'path': 'search-cases/ignored/.env',
                  'include_ignored': True}),
        ('glob', {'pattern': '*', 'path': 'search-cases/ignored/.git', 'include_ignored': True}),
        ('grep', {'pattern': 'symlink-needle', 'path': 'search-cases/ignored/alias.txt',
                  'include_ignored': True}),
        ('glob', {'pattern': '*', 'path': 'search-cases/ignored/alias-dir',
                  'include_ignored': True}),
    ]
    h.script = [calls, 'ignored-ok']
    reply = h.run('ask', '--mode', 'read', 'ignored search')
    res = results(h.requests[-1])
    assert len(res) == len(calls) and reply['turn']['output'] == 'ignored-ok'
    default_grep, include_grep, symlink_grep, default_glob, include_glob = res[:5]
    assert 'pkg/src/main.txt' in default_grep
    assert all(piece in default_grep for piece in (
        '.env', '.git/config', '.ssh/config'))
    assert 'build' not in default_grep and 'target' not in default_grep
    assert 'alias.txt' not in default_grep and 'alias-dir' not in default_grep
    assert all(piece in include_grep for piece in (
        'pkg/build/gen.txt', 'pkg/target/out.txt', 'pkg/src/main.txt',
        '.env', '.git/config', '.ssh/config'))
    assert 'alias.txt' not in include_grep and 'alias-dir' not in include_grep
    assert 'real.txt' in symlink_grep and 'alias.txt' not in symlink_grep
    assert default_glob.strip().splitlines() == [
        'search-cases/ignored/pkg/src/main.txt', 'search-cases/ignored/real.txt']
    assert include_glob.strip().splitlines() == [
        'search-cases/ignored/pkg/build/gen.txt',
        'search-cases/ignored/pkg/src/main.txt',
        'search-cases/ignored/pkg/target/out.txt',
        'search-cases/ignored/real.txt']
    assert 'search-cases/ignored/.env:1:include-needle env' in res[5], res[5]
    assert res[6].strip().splitlines() == ['search-cases/ignored/.git/config'], res[6]
    assert 'search-cases/ignored/alias.txt:1:symlink-needle real' in res[7], res[7]
    assert sorted(res[8].strip().splitlines()) == [
        'search-cases/ignored/alias-dir/build/gen.txt',
        'search-cases/ignored/alias-dir/src/main.txt',
        'search-cases/ignored/alias-dir/target/out.txt'], res[8]
    print('PASS: long-line grep, UTF-8 bounds, include_ignored build/target, dotfiles and explicit link search')


def write_limit(h):
    # Limit only the temporary server. Its database still fits below the limit.
    import resource
    original = b'a' * (700 * 1024)
    path = h.root / 'original.bin'
    path.write_bytes(original)
    h.run('server', 'start')
    pid = h.run('server', 'status')['pid']
    limits = resource.prlimit(pid, resource.RLIMIT_FSIZE)
    try:
        resource.prlimit(pid, resource.RLIMIT_FSIZE, (640 * 1024, limits[1]))
        h.script = [[('write', {'path': path.name, 'content': 'b' * (750 * 1024)})], 'done']
        reply = h.run('ask', '--mode', 'edit', 'write beyond file size limit')
        assert reply['turn']['tools'][0]['status'] == 'failed'
        assert 'file size limit' in results(h.requests[-1])[0].lower()
        assert path.read_bytes() == original
    finally:
        resource.prlimit(pid, resource.RLIMIT_FSIZE, limits)
    print('PASS: failed 750 KiB overwrite preserves the full 700 KiB original')


def path_roundtrip(h):
    special = h.root / '@roundtrip.txt'
    ordinary = h.root / 'roundtrip.txt'
    url_dir = h.root / 'roundtrip url'
    url_dir.mkdir()
    encoded = url_dir / 'a#b%20.txt'
    sibling = url_dir / 'a'
    for path in (special, encoded):
        path.write_text('only-this-target')
    for path in (ordinary, sibling):
        path.write_text('untouched')
    h.script = [[('glob', {'pattern': '@roundtrip.txt'}),
                 ('grep', {'path': url_dir.as_uri(), 'pattern': 'only-this-target',
                           'mode': 'files_with_matches'})], 'paths']
    h.run('ask', '--mode', 'read', 'locate files')
    paths = [result.strip() for result in results(h.requests[-1])]
    assert paths == ['./@roundtrip.txt', encoded.as_uri()], paths
    h.script = [[('write', {'path': path, 'content': 'updated'}) for path in paths], 'written']
    h.run('ask', '--mode', 'edit', 'use returned paths')
    assert special.read_text() == encoded.read_text() == 'updated'
    assert ordinary.read_text() == sibling.read_text() == 'untouched'
    print('PASS: search paths round-trip through write without modifying siblings')


def read_markers(h):
    root = h.root / 'read-cases'
    root.mkdir()
    (root / 'empty.txt').write_bytes(b'')
    (root / 'crlf.txt').write_bytes(b'first\r\nsecond\r\n')
    (root / 'short.txt').write_text('one\ntwo\n', encoding='utf-8')
    start = len(h.requests)
    h.script = [[
        ('read', {'path': 'read-cases/empty.txt'}),
        ('read', {'path': 'read-cases/crlf.txt'}),
        ('read', {'path': 'read-cases/short.txt', 'start_line': 10, 'end_line': 12}),
    ], 'read-markers']
    reply = h.run('ask', '--mode', 'read', 'read markers')
    reqs = h.requests[start:]
    assert len(reqs) == 2 and reply['turn']['output'] == 'read-markers'
    res = results(reqs[-1])
    assert len(res) == 3
    assert res[0].strip() == '[empty file]', res[0]
    assert 'first' in res[1] and 'second' in res[1] and 'CRLF' in res[1], res[1]
    assert 'end of file' in res[2], res[2]
    print('PASS: empty file, out-of-range read and CRLF hints')


def stat_tool(h):
    root = h.root / 'stat-cases'
    root.mkdir()
    lf = root / 'lf.txt'
    lf.write_bytes(b'one\ntwo\n')
    crlf = root / 'crlf.txt'
    crlf.write_bytes(b'one\r\ntwo')
    perm = root / 'perm.sh'
    perm.write_bytes(b'#!/bin/sh\necho ok\n')
    os.chmod(perm, 0o751)
    sub = root / 'sub'
    sub.mkdir()
    secret = root / '.env'
    secret.write_text('SECRET_TOKEN=hidden\n', encoding='utf-8')
    link = root / 'link.txt'
    os.symlink('lf.txt', link)
    hard = root / 'hard.txt'
    os.link(lf, hard)
    git = root / '.git'
    git.mkdir()
    (git / 'config').write_text('[core]\nname=mock\n', encoding='utf-8')
    ssh = root / '.ssh'
    ssh.mkdir()
    (ssh / 'config').write_text('Host mock.invalid\nHostName 203.0.113.7\n', encoding='utf-8')
    dangling = root / 'dangling'
    os.symlink('nowhere.txt', dangling)
    profile_mock = h.profile.resolve() / 'stat-profile.txt'
    profile_mock.write_text('profile stat\n第二行\n', encoding='utf-8')

    start = len(h.requests)
    h.script = [[
        ('stat', {'path': 'stat-cases/lf.txt'}),
        ('stat', {'path': 'stat-cases/crlf.txt'}),
        ('stat', {'path': 'stat-cases/perm.sh'}),
        ('stat', {'path': 'stat-cases/sub'}),
        ('stat', {'path': 'stat-cases/.env'}),
        ('stat', {'path': 'stat-cases/link.txt'}),
        ('stat', {'path': 'stat-cases/hard.txt'}),
        ('stat', {'path': 'stat-cases/.git/config'}),
        ('stat', {'path': 'stat-cases/.ssh/config'}),
        ('stat', {'path': '../profile/stat-profile.txt'}),
        ('stat', {'path': '..'}),
        ('stat', {'path': 'stat-cases/dangling'}),
        ('stat', {'path': 'stat-cases/missing.txt'}),
    ], 'stat-ok']
    reply = h.run('ask', '--mode', 'read', 'stat files')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(reqs) == 2 and reply['turn']['output'] == 'stat-ok'
    assert names(reqs[0]) == READ_TOOLS
    assert [s['status'] for s in reply['turn']['tools']] == ['done'] * 11 + ['failed'] * 2
    base = {'path', 'kind', 'bytes', 'mode', 'modified_ms'}
    keys = base | {'lines', 'line_endings', 'final_newline'}
    lf_info = json.loads(res[0])
    assert lf_info['path'] == 'stat-cases/lf.txt'
    assert lf_info['modified_ms'] == lf.stat().st_mtime_ns // 1_000_000
    assert set(lf_info) == keys, lf_info
    assert lf_info['kind'] == 'file' and lf_info['bytes'] == len(b'one\ntwo\n')
    assert lf_info['lines'] == 2 and lf_info['final_newline'] is True
    crlf_info = json.loads(res[1])
    assert set(crlf_info) == keys, crlf_info
    assert crlf_info['kind'] == 'file' and crlf_info['bytes'] == len(b'one\r\ntwo')
    assert crlf_info['lines'] == 2 and crlf_info['final_newline'] is False
    assert lf_info['line_endings'] == 'lf' and crlf_info['line_endings'] == 'crlf'
    assert json.loads(res[2])['mode'] == '0751'
    sub_info = json.loads(res[3])
    assert set(sub_info) == base and sub_info['kind'] == 'directory', sub_info
    env_info = json.loads(res[4])
    assert set(env_info) == keys and env_info['path'] == 'stat-cases/.env', env_info
    assert env_info['bytes'] == len(b'SECRET_TOKEN=hidden\n') and env_info['lines'] == 1
    assert env_info['final_newline'] is True
    for index in (5, 6):
        linked = json.loads(res[index])
        assert set(linked) == keys and linked['kind'] == 'file', linked
        assert linked['bytes'] == len(b'one\ntwo\n') and linked['lines'] == 2
        assert linked['final_newline'] is True and linked['line_endings'] == 'lf'
        assert linked['modified_ms'] == lf_info['modified_ms'], linked
    git_info = json.loads(res[7])
    assert set(git_info) == keys and git_info['bytes'] == len(b'[core]\nname=mock\n')
    assert git_info['lines'] == 2 and git_info['line_endings'] == 'lf', git_info
    ssh_info = json.loads(res[8])
    assert set(ssh_info) == keys and ssh_info['lines'] == 2, ssh_info
    assert ssh_info['bytes'] == len(b'Host mock.invalid\nHostName 203.0.113.7\n')
    profile_info = json.loads(res[9])
    assert set(profile_info) == keys and profile_info['path'] == '../profile/stat-profile.txt'
    assert profile_info['bytes'] == len('profile stat\n第二行\n'.encode('utf-8'))
    assert profile_info['lines'] == 2 and profile_info['line_endings'] == 'lf', profile_info
    parent_info = json.loads(res[10])
    assert set(parent_info) == base and parent_info['kind'] == 'directory', parent_info
    assert parent_info['path'] == '..'
    for failed in res[11:]:
        assert failed.startswith('Tool error'), failed
    assert 'SECRET_TOKEN' not in json.dumps(reqs[-1])
    print('PASS: stat follows links and covers dotfiles, profile mock files, .., permissions and line endings')


def link_operations(h):
    root = h.root / 'link-cases'
    root.mkdir()
    target = root / 'target.txt'
    target.write_text('alpha\nbeta\n', encoding='utf-8')
    for name in ('sym-read.txt', 'sym-write.txt', 'sym-edit.txt', 'sym-to-dest.txt'):
        os.symlink('target.txt', root / name)
    hard = root / 'hard.txt'
    os.link(target, hard)
    dest = root / 'dest.txt'
    dest.write_text('existing-dest\n', encoding='utf-8')
    sub = root / 'sub'
    sub.mkdir()
    (sub / 'inside.txt').write_text('inside-link\n', encoding='utf-8')
    dir_link = root / 'dir-link'
    os.symlink('sub', dir_link)
    dangling = root / 'dangling'
    os.symlink('nowhere.txt', dangling)
    outside_dir = h.root.parent / 'link-outside'
    outside_dir.mkdir(exist_ok=True)
    outside = outside_dir / 'note.txt'
    outside.write_text('outside-link\n', encoding='utf-8')
    abs_link = root / 'abs-link.txt'
    os.symlink(str(outside), abs_link)
    profile_mock = h.profile.resolve() / 'link-profile.txt'
    profile_mock.write_text('profile-link\n', encoding='utf-8')
    target_mtime = target.stat().st_mtime_ns // 1_000_000
    profile_mtime = profile_mock.stat().st_mtime_ns // 1_000_000

    start = len(h.requests)
    h.script = [[
        ('read', {'path': 'link-cases/sym-read.txt'}),
        ('read', {'path': 'link-cases/hard.txt'}),
        ('read', {'path': 'link-cases/dangling'}),
        ('read', {'path': 'link-cases/dir-link/inside.txt'}),
        ('read', {'path': 'link-cases/abs-link.txt'}),
        ('read', {'path': '../profile/link-profile.txt'}),
        ('stat', {'path': 'link-cases/sym-read.txt'}),
        ('stat', {'path': 'link-cases/hard.txt'}),
        ('stat', {'path': '../profile/link-profile.txt'}),
        ('edit', {'path': 'link-cases/sym-edit.txt',
                  'old_string': 'beta', 'new_string': 'BETA'}),
        ('edit', {'path': 'link-cases/hard.txt',
                  'old_string': 'alpha', 'new_string': 'ALPHA'}),
        ('write', {'path': 'link-cases/sym-write.txt', 'content': 'sym-written\n'}),
        ('write', {'path': 'link-cases/hard.txt', 'content': 'hard-written\n'}),
        ('read', {'path': 'link-cases/sym-read.txt'}),
    ], 'link-ok']
    reply = h.run('ask', '--mode', 'edit', 'links')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(reqs) == 2 and reply['turn']['output'] == 'link-ok'
    assert names(reqs[0]) == EDIT_TOOLS
    assert 'move' not in names(reqs[0]) and 'delete' not in names(reqs[0])
    assert [s['status'] for s in reply['turn']['tools']] == (
        ['done', 'done', 'failed'] + ['done'] * 11)
    assert res[2].startswith('Tool error'), res[2]
    assert all(not r.startswith('Tool error') for i, r in enumerate(res) if i != 2)
    assert 'alpha' in res[0] and 'beta' in res[1]
    assert 'inside-link' in res[3] and 'outside-link' in res[4]
    assert 'profile-link' in res[5]
    keys = {'path', 'kind', 'bytes', 'mode', 'modified_ms',
            'lines', 'line_endings', 'final_newline'}
    sym_stat = json.loads(res[6])
    assert set(sym_stat) == keys and sym_stat['path'] == 'link-cases/sym-read.txt'
    assert sym_stat['bytes'] == len(b'alpha\nbeta\n') and sym_stat['lines'] == 2
    assert sym_stat['modified_ms'] == target_mtime, sym_stat
    hard_stat = json.loads(res[7])
    assert set(hard_stat) == keys and hard_stat['path'] == 'link-cases/hard.txt'
    assert hard_stat['bytes'] == len(b'alpha\nbeta\n') and hard_stat['lines'] == 2
    assert hard_stat['modified_ms'] == target_mtime, hard_stat
    profile_stat = json.loads(res[8])
    assert set(profile_stat) == keys and profile_stat['path'] == '../profile/link-profile.txt'
    assert profile_stat['bytes'] == len(b'profile-link\n')
    assert profile_stat['modified_ms'] == profile_mtime, profile_stat
    assert 'hard-written' in res[13], res[13]
    assert target.read_text() == 'hard-written\n'
    for name in ('sym-write.txt', 'sym-edit.txt'):
        link_path = root / name
        assert os.path.islink(link_path) and os.readlink(link_path) == 'target.txt'
    assert os.path.islink(root / 'sym-read.txt') and os.readlink(root / 'sym-read.txt') == 'target.txt'
    assert (root / 'hard.txt').exists() and not os.path.islink(root / 'hard.txt')
    assert os.path.samefile(root / 'hard.txt', target)
    assert os.path.islink(root / 'dir-link') and os.readlink(root / 'dir-link') == 'sub'
    assert (sub / 'inside.txt').read_text() == 'inside-link\n'
    assert os.path.islink(root / 'dangling') and os.readlink(root / 'dangling') == 'nowhere.txt'
    assert not (root / 'nowhere.txt').exists()
    assert profile_mock.read_text() == 'profile-link\n'
    assert dest.read_text() == 'existing-dest\n'
    sym_to_dest = root / 'sym-to-dest.txt'
    assert os.path.islink(sym_to_dest) and os.readlink(sym_to_dest) == 'target.txt'
    assert os.path.islink(abs_link) and os.readlink(abs_link) == str(outside)
    assert outside.read_text() == 'outside-link\n'
    assert not any(p.name.startswith('.xh-tmp-') for p in root.iterdir())
    print('PASS: read/write/edit/stat follow links; links and targets preserved without overwrite')


def batch_paths(h):
    root = h.root / 'batch-paths'
    root.mkdir()
    env = root / '.env'
    git = root / '.git'
    git.mkdir()
    git_config = git / 'config'
    ssh = root / '.ssh'
    ssh.mkdir()
    ssh_config = ssh / 'config'
    link_target = root / 'link-target.txt'
    hard_target = root / 'hard-target.txt'
    link = root / 'link.txt'
    hard = root / 'hard.txt'
    outside_dir = h.root.parent / 'batch-outside'
    outside_dir.mkdir(exist_ok=True)
    outside = outside_dir / 'note.txt'
    profile_mock = h.profile.resolve() / 'batch-profile.txt'
    fixtures = (env, git_config, ssh_config, link_target, hard_target, outside, profile_mock)

    def reset():
        contents = ('ENV=first\n', 'GIT=first\n', 'SSH=first\n', 'LINK=first\n',
                    'HARD=first\n', 'OUT=first\n', 'PROFILE=first\n')
        for fixture, content in zip(fixtures, contents):
            fixture.write_text(content, encoding='utf-8')

    reset()
    os.symlink('link-target.txt', link)
    os.link(hard_target, hard)
    expected_names = {'read': READ_TOOLS, 'edit': EDIT_TOOLS, 'full': FULL_TOOLS}
    for mode in ('read', 'edit', 'full'):
        reset()
        edit_paths = [
            'batch-paths/.env',
            'batch-paths/.git/config',
            'batch-paths/.ssh/config',
            'batch-paths/link.txt',
            'batch-paths/hard.txt',
            '../batch-outside/note.txt',
            '../profile/batch-profile.txt',
        ]
        files = [
            {'path': path, 'edits': [{'old_string': 'first',
                                      'new_string': f'{mode}-updated'}]}
            for path in edit_paths
        ]
        start = len(h.requests)
        h.script = [[('edit', {'files': files})], f'batch-{mode}']
        reply = h.run('ask', '--tools', mode, f'batch paths {mode}')
        reqs = h.requests[start:]
        assert len(reqs) == 2 and reply['turn']['output'] == f'batch-{mode}'
        assert names(reqs[0]) == expected_names[mode]
        res = results(reqs[-1])
        assert len(res) == 1
        if mode == 'read':
            assert res[0].startswith('Tool error') and 'not enabled' in res[0], res[0]
            for fixture, prefix in zip(fixtures, ('ENV', 'GIT', 'SSH', 'LINK', 'HARD', 'OUT', 'PROFILE')):
                assert fixture.read_text() == f'{prefix}=first\n', fixture
        else:
            assert not res[0].startswith('Tool error'), res[0]
            for fixture, prefix in zip(fixtures, ('ENV', 'GIT', 'SSH', 'LINK', 'HARD', 'OUT', 'PROFILE')):
                assert fixture.read_text() == f'{prefix}={mode}-updated\n', fixture
        assert os.path.islink(link) and os.path.samefile(link, link_target)
        assert not os.path.islink(hard) and os.path.samefile(hard, hard_target)
        assert not any(p.name.startswith('.xh-tmp-') for p in root.iterdir())
    print('PASS: batch edits over dotfiles, .., profile mock, symlink and hardlink in read/edit/full')


def multi_file_edits(h):
    one = h.root / 'multi-one.txt'
    one.write_text('alpha\nkeep\n', encoding='utf-8')
    two = h.root / 'multi-two.txt'
    two.write_text('beta\ngamma\n', encoding='utf-8')
    limit = []
    for index in range(33):
        path = h.root / f'multi-limit-{index}.txt'
        path.write_text(f'value-{index}\n', encoding='utf-8')
        limit.append({'path': path.name,
                      'edits': [{'old_string': f'value-{index}', 'new_string': 'changed'}]})

    start = len(h.requests)
    h.script = [
        [('edit', {'files': [
            {'path': 'multi-one.txt', 'edits': [
                {'old_string': 'alpha', 'new_string': 'ALPHA'},
                {'old_string': 'keep', 'new_string': 'KEPT'}]},
            {'path': 'multi-two.txt', 'edits': [
                {'old_string': 'beta\ngamma', 'new_string': 'BETA\nGAMMA'}]},
        ]})],
        [('edit', {'files': [
            {'path': 'multi-one.txt', 'edits': [{'old_string': 'ALPHA', 'new_string': 'bad'}]},
            {'path': 'multi-two.txt', 'edits': [{'old_string': 'absent', 'new_string': 'x'}]},
        ]})],
        [('edit', {'files': [
            {'path': 'multi-one.txt', 'edits': [{'old_string': 'ALPHA', 'new_string': 'bad'}]},
            {'path': 'multi-new.txt', 'edits': [{'old_string': 'x', 'new_string': 'y'}]},
        ]})],
        [('edit', {'files': []})],
        [('edit', {'files': limit})],
        'multi-ok',
    ]
    reply = h.run('ask', '--mode', 'edit', 'multi file edit')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(reqs) == 6 and reply['turn']['output'] == 'multi-ok'
    assert names(reqs[0]) == EDIT_TOOLS
    assert [s['status'] for s in reply['turn']['tools']] == [
        'done', 'failed', 'failed', 'failed', 'failed']
    assert 'files' in properties(reqs[0], 'edit')
    assert not res[0].startswith('Tool error'), res[0]
    for index in range(1, 5):
        assert res[index].startswith('Tool error'), (index, res[index])
    assert one.read_text() == 'ALPHA\nKEPT\n' and two.read_text() == 'BETA\nGAMMA\n'
    assert not (h.root / 'multi-new.txt').exists()
    for index in range(33):
        assert (h.root / f'multi-limit-{index}.txt').read_text() == f'value-{index}\n'
    assert not any(p.name.startswith('.xh-tmp-') for p in h.root.rglob('*'))
    print('PASS: multi-file edit success, bounds and all-or-nothing failure')


def multi_file_writes(h):
    existing = h.root / 'multi-write-existing.txt'
    existing.write_text('old\n', encoding='utf-8')
    batch_root = h.root / 'multi-writes'
    limit = [
        {'path': f'multi-writes/too-many-{index}.txt', 'content': f'too-many-{index}\n'}
        for index in range(33)
    ]
    too_big = 'x' * (1024 * 1024 + 1)
    start = len(h.requests)
    h.script = [
        [('write', {'path': 'multi-writes/single.txt', 'content': 'single\n'})],
        [('write', {'files': [
            {'path': 'multi-writes/batch-one.txt', 'content': 'batch-one\n'}]})],
        [('write', {'files': [
            {'path': 'multi-writes/one.txt', 'content': 'one\n'},
            {'path': 'multi-writes/nested/two.txt', 'content': 'two 内容\n'},
            {'path': 'multi-write-existing.txt', 'content': 'new\n'},
        ]})],
        [('write', {'files': []})],
        [('write', {'files': limit})],
        [('write', {'path': 'multi-writes/mixed.txt', 'content': 'mixed\n',
                   'files': [{'path': 'multi-writes/mixed-batch.txt', 'content': 'batch\n'}]})],
        [('write', {'files': [
            {'path': 'multi-writes/dup.txt', 'content': 'first\n'},
            {'path': 'multi-writes/dup.txt', 'content': 'second\n'},
            {'path': './multi-writes/alias.txt', 'content': 'alias-first\n'},
            {'path': str((h.root / 'multi-writes/alias.txt').resolve()), 'content': 'alias-second\n'},
            {'path': 'multi-writes/untouched.txt', 'content': 'nope\n'},
        ]})],
        [('write', {'files': [
            {'path': 'multi-writes/precheck-ok.txt', 'content': 'ok\n'},
            {'path': 'multi-writes/precheck-bad.bin', 'content': 'bad\x00binary'},
            {'path': 'multi-writes/precheck-ok2.txt', 'content': 'ok2\n'},
        ]})],
        [('write', {'files': [
            {'path': 'multi-writes/precheck-ok3.txt', 'content': 'ok3\n'},
            {'path': 'multi-writes/precheck-too-big.txt', 'content': too_big},
        ]})],
        [('write', {'files': [
            {'path': 'multi-writes/precheck-ok4.txt', 'content': 'ok4\n'},
            {'path': 'multi-writes', 'content': 'cannot replace directory\n'},
        ]})],
        [('write', {'files': [
            {'path': f'multi-writes/limit-{index}.txt', 'content': f'value-{index}\n'}
            for index in range(32)
        ]})],
        'multi-write-ok',
    ]
    reply = h.run('ask', '--mode', 'edit', 'multi file write')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(reqs) == 12 and reply['turn']['output'] == 'multi-write-ok'
    advertised = names(reqs[0])
    assert advertised == EDIT_TOOLS
    assert 'move' not in advertised and 'delete' not in advertised
    assert properties(reqs[0], 'move') is None and properties(reqs[0], 'delete') is None
    write_schema = properties(reqs[0], 'write')
    assert {'path', 'content', 'files'} <= set(write_schema), write_schema
    files_schema = write_schema['files']
    assert files_schema['minItems'] == 1 and files_schema['maxItems'] == 32, files_schema
    assert set(files_schema['items']['properties']) == {'path', 'content'}, files_schema
    assert [step['status'] for step in reply['turn']['tools']] == [
        'done', 'done', 'done', 'failed', 'failed', 'failed', 'failed', 'failed',
        'failed', 'failed', 'done']
    assert [res[index].startswith('Tool error') for index in range(11)] == [
        False, False, False, True, True, True, True, True, True, True, False]
    assert 'created multi-writes/limit-31.txt (9 B)' in res[-1] and 'value-31' not in res[-1]
    assert (batch_root / 'single.txt').read_text() == 'single\n'
    assert (batch_root / 'batch-one.txt').read_text() == 'batch-one\n'
    assert (batch_root / 'one.txt').read_text() == 'one\n'
    assert (batch_root / 'nested' / 'two.txt').read_text() == 'two 内容\n'
    assert existing.read_text() == 'new\n'
    assert all(not (batch_root / f'too-many-{index}.txt').exists() for index in range(33))
    assert not (batch_root / 'limit-32.txt').exists()
    assert not (batch_root / 'mixed.txt').exists() and not (batch_root / 'mixed-batch.txt').exists()
    for name in ('dup.txt', 'alias.txt', 'untouched.txt', 'precheck-ok.txt',
                 'precheck-bad.bin', 'precheck-ok2.txt', 'precheck-ok3.txt',
                 'precheck-ok4.txt', 'precheck-too-big.txt'):
        assert not (batch_root / name).exists(), name
    assert batch_root.is_dir() and not batch_root.is_symlink()
    for index in range(32):
        assert (batch_root / f'limit-{index}.txt').read_text() == f'value-{index}\n'
    assert not any(p.name.startswith('.xh-tmp-') for p in h.root.rglob('*'))
    print('PASS: batch write path/content and files 1..32, precheck, duplicates and no partial writes')


def large_write(h):
    content = 'x' * (1024 * 1024)
    h.script = [[('write', {'path': 'large-write.txt', 'content': content}),
                 ('write', {'path': 'too-big/file', 'content': content + 'x'}),
                 ('stat', {'path': 'large-write.txt'})], 'write-ok']
    reply = h.run('ask', '--mode', 'edit', 'write boundary')
    assert [s['status'] for s in reply['turn']['tools']] == ['done', 'failed', 'done']
    written, rejected, info = results(h.requests[-1])
    assert 'Wrote 1048576 bytes' in written and 'oversized' in rejected
    assert json.loads(info)['bytes'] == len(content)
    assert (h.root / 'large-write.txt').read_bytes() == content.encode()
    assert not (h.root / 'too-big').exists()
    print('PASS: 1 MiB write and oversize rejection without creating parent directories')


def matching_lines(text, expected):
    wanted = set(expected)
    return [line for line in text.splitlines() if line in wanted]


def search_controls(h):
    root = h.root / 'search-ctl'
    root.mkdir()
    filenames = ['a.txt', 'b.txt', 'c.txt', 'd.txt', 'e.txt']
    for name in filenames:
        (root / name).write_text(f'needle {name}\nsecond {name}\n', encoding='utf-8')
    paths = [f'search-ctl/{name}' for name in filenames]
    grep_lines = [f'{path}:1:needle {name}' for path, name in zip(paths, filenames)]

    start = len(h.requests)
    h.script = [[
        ('glob', {'pattern': '*.txt', 'path': 'search-ctl'}),
        ('glob', {'pattern': '*.txt', 'path': 'search-ctl', 'offset': 2, 'limit': 2}),
        ('glob', {'pattern': '*.txt', 'path': 'search-ctl', 'offset': 4, 'limit': 2}),
        ('glob', {'pattern': '*.txt', 'path': 'search-ctl', 'offset': 10, 'limit': 2}),
        ('glob', {'pattern': '*.txt', 'path': 'search-ctl', 'mode': 'count'}),
        ('grep', {'pattern': 'needle', 'path': 'search-ctl'}),
        ('grep', {'pattern': 'needle', 'path': 'search-ctl', 'offset': 1, 'limit': 2}),
        ('grep', {'pattern': 'needle', 'path': 'search-ctl', 'offset': 3, 'limit': 2}),
        ('grep', {'pattern': 'needle', 'path': 'search-ctl', 'mode': 'count'}),
        ('grep', {'pattern': 'needle', 'path': 'search-ctl', 'mode': 'files_with_matches'}),
    ], 'search-controls']
    reply = h.run('ask', '--mode', 'read', 'search controls')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(reqs) == 2 and reply['turn']['output'] == 'search-controls'
    assert names(reqs[0]) == READ_TOOLS
    assert all(s['status'] == 'done' for s in reply['turn']['tools'])
    grep_schema = properties(reqs[0], 'grep')
    assert {'offset', 'limit', 'mode', 'exclude'} <= set(grep_schema), grep_schema
    glob_schema = properties(reqs[0], 'glob')
    assert {'offset', 'limit', 'mode', 'exclude'} <= set(glob_schema), glob_schema
    assert matching_lines(res[0], paths) == paths
    assert matching_lines(res[1], paths) == paths[2:4]
    assert matching_lines(res[2], paths) == paths[4:5]
    assert matching_lines(res[3], paths) == []
    assert int(re.search(r'\d+', res[4]).group()) == len(paths)
    assert matching_lines(res[5], grep_lines) == grep_lines
    assert matching_lines(res[6], grep_lines) == grep_lines[1:3]
    assert matching_lines(res[7], grep_lines) == grep_lines[3:5]
    assert 'needle' not in res[8]
    for path in paths:
        found = [line for line in res[8].splitlines() if path in line]
        assert len(found) == 1, (path, res[8])
        tail = found[0][found[0].index(path) + len(path):]
        assert re.search(r'(?<!\d)1(?!\d)', tail), found[0]
    assert matching_lines(res[9], paths) == paths and 'needle' not in res[9]
    print('PASS: grep and glob pagination, grep count/files_with_matches and glob count')


def resume_search(h):
    root = h.root / 'resume'
    root.mkdir()
    expected = []
    for branch in ('a', 'b', 'c'):
        folder = root / branch
        folder.mkdir()
        (folder / '.gitignore').write_text('hidden\n')
        (folder / 'hidden').write_text('hit\n')
        for i in range(735):
            p = folder / f'{i:04}.txt'
            if i in (0, 1, 734):
                p.write_text('hit\n')
                expected.append(p.relative_to(h.root).as_posix())
            else:
                p.touch()

    def search(**opts):
        h.script = [[('grep', {'path': 'resume', 'pattern': 'hit', **opts})], 'ok']
        h.run('ask', '--mode', 'read', 'search continuation')
        return results(h.requests[-1])[0]

    for mode in ('matches', 'files_with_matches', 'count'):
        args = dict(mode=mode, limit=3)
        paths = []
        for _ in range(8):
            out = search(**args)
            paths += [line.partition(':')[0] for line in out.splitlines() if not line.startswith('[')]
            if cursor := re.search(r'\[next_cursor: ([^\]]+)\]', out):
                args['cursor'] = cursor[1]
            if not (offset := re.search(r'\[next_offset: (\d+)\]', out)):
                break
            args['offset'] = int(offset[1])
        assert paths == expected and 'cursor' in args, (mode, paths)
        assert 'Tool error:' in search(**args, case_insensitive=True)
        if mode == 'count':
            assert '[total: 9 matches in 9 files]' in out, out
    assert 'Tool error:' in search(limit=0)
    assert 'Tool error:' in search(limit=201)
    assert 'Tool error:' in search(cursor='not-a-cursor')
    assert '[no matches]' in search(path=expected[0], exclude='*.txt')
    print('PASS: nested search continuation across 2,205 files, exact counts and query binding')


def search_ignores_excludes(h):
    root = h.root / 'search-rules'
    root.mkdir()
    (root / '.gitignore').write_text('*.log\nignored/\n', encoding='utf-8')
    (root / 'keep.txt').write_text('rule-needle keep\n', encoding='utf-8')
    (root / 'drop.log').write_text('rule-needle drop-log\n', encoding='utf-8')
    (root / 'ignored').mkdir()
    (root / 'ignored' / 'inside.txt').write_text('rule-needle ignored-root\n', encoding='utf-8')
    sub = root / 'sub'
    sub.mkdir()
    (sub / '.gitignore').write_text('local.txt\n', encoding='utf-8')
    (sub / 'local.txt').write_text('rule-needle nested-local\n', encoding='utf-8')
    (sub / 'keep.txt').write_text('rule-needle nested-keep\n', encoding='utf-8')
    other = root / 'other'
    other.mkdir()
    (other / 'local.txt').write_text('rule-needle other-local\n', encoding='utf-8')
    (root / '.env').write_text('rule-needle hidden-env\n', encoding='utf-8')
    (root / '.git').mkdir()
    (root / '.git' / 'config').write_text('rule-needle git-config\n', encoding='utf-8')
    (root / '.ssh').mkdir()
    (root / '.ssh' / 'config').write_text('rule-needle ssh-config\n', encoding='utf-8')
    profile_mock = h.profile.resolve() / 'search-profile.txt'
    profile_mock.write_text('rule-needle profile\n', encoding='utf-8')
    all_paths = [
        'search-rules/keep.txt', 'search-rules/drop.log',
        'search-rules/ignored/inside.txt', 'search-rules/other/local.txt',
        'search-rules/sub/keep.txt', 'search-rules/sub/local.txt',
        'search-rules/.env', 'search-rules/.git/config', 'search-rules/.ssh/config']
    txt_paths = [path for path in all_paths if path.endswith('.txt')]

    start = len(h.requests)
    h.script = [[
        ('grep', {'pattern': 'rule-needle', 'path': 'search-rules'}),
        ('grep', {'pattern': 'rule-needle', 'path': 'search-rules', 'include_ignored': True}),
        ('glob', {'pattern': '*.txt', 'path': 'search-rules'}),
        ('glob', {'pattern': '*.txt', 'path': 'search-rules', 'include_ignored': True}),
        ('grep', {'pattern': 'rule-needle', 'path': 'search-rules', 'exclude': '*.txt'}),
        ('grep', {'pattern': 'rule-needle', 'path': 'search-rules',
                  'include_ignored': True, 'exclude': '*.log'}),
        ('glob', {'pattern': '*.txt', 'path': 'search-rules', 'exclude': 'keep.txt'}),
        ('glob', {'pattern': '*.txt', 'path': 'search-rules', 'exclude': 'other/*'}),
        ('grep', {'pattern': 'rule-needle', 'path': '../profile/search-profile.txt'}),
    ], 'search-rules']
    reply = h.run('ask', '--mode', 'read', 'ignored search rules')
    reqs = h.requests[start:]
    res = results(reqs[-1])
    assert len(reqs) == 2 and reply['turn']['output'] == 'search-rules'
    assert names(reqs[0]) == READ_TOOLS
    assert all(s['status'] == 'done' for s in reply['turn']['tools'])
    assert len(res) == 9
    default_paths = {'search-rules/keep.txt', 'search-rules/other/local.txt',
                     'search-rules/sub/keep.txt', 'search-rules/.env',
                     'search-rules/.git/config', 'search-rules/.ssh/config'}
    for path in default_paths:
        assert path in res[0], (path, res[0])
    for absent in ('drop.log', 'ignored/inside.txt', 'sub/local.txt'):
        assert absent not in res[0], (absent, res[0])
    for path in all_paths:
        assert path in res[1], (path, res[1])
    assert sorted(matching_lines(res[2], txt_paths)) == sorted(set(txt_paths) & default_paths)
    assert sorted(matching_lines(res[3], txt_paths)) == sorted(txt_paths)
    for path in ('search-rules/.env', 'search-rules/.git/config', 'search-rules/.ssh/config'):
        assert path in res[4], (path, res[4])
    assert 'keep.txt' not in res[4]
    for path in all_paths:
        if path.endswith('.log'):
            assert path not in res[5], (path, res[5])
        else:
            assert path in res[5], (path, res[5])
    assert matching_lines(res[6], txt_paths) == ['search-rules/other/local.txt']
    assert sorted(matching_lines(res[7], txt_paths)) == sorted(
        ['search-rules/keep.txt', 'search-rules/sub/keep.txt'])
    assert '../profile/search-profile.txt:1:rule-needle profile' in res[8], res[8]
    print('PASS: nested .gitignore defaults, include_ignored, dotfiles, .. and exclude globs')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-files-') as tmp, Harness(tmp) as harness:
        check(harness)
        settings_write(harness)
        historical_write(harness)
        absolute_paths(harness)
        edit_operations(harness)
        guarded_edits(harness)
        batch_edits(harness)
        search_tools(harness)
        search_regressions(harness)
        read_markers(harness)
        stat_tool(harness)
        link_operations(harness)
        batch_paths(harness)
        multi_file_edits(harness)
        multi_file_writes(harness)
        large_write(harness)
        search_controls(harness)
        search_ignores_excludes(harness)
        resume_search(harness)
        path_roundtrip(harness)
    if sys.platform == 'linux':
        with tempfile.TemporaryDirectory(prefix='xh-fsize-') as tmp, Harness(tmp) as harness:
            write_limit(harness)
