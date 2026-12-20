"""Exercise read/write/shell tools against a scripted loopback model.

Run: python3 -B tests/files.py target/debug/xh
"""
import base64
import json
import struct
import tempfile
import zlib

from tools import Harness, names, results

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
    assert secret.read_text(encoding='utf-8') == 'SECRET_TOKEN=hidden\n'
    assert not (h.root / 'legacy.txt').exists()

    advertised = names(reqs[0])
    assert {'read', 'write', 'shell'} == advertised
    assert not advertised & OLD_TOOLS

    tool_names = [step['name'] for step in reply['turn']['tools']]
    assert tool_names == [
        'write', 'write', 'read', 'write', 'read', 'read', 'shell', 'read',
        'read_file', 'write_file', 'edit_file', 'list_files', 'grep_files', 'write', 'read',
    ], tool_names
    statuses = [step['status'] for step in reply['turn']['tools']]
    assert statuses == ['done'] * 8 + ['failed'] * 7, statuses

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
    denied = results(reqs[9])[-7:]
    assert all(isinstance(c, str) and c.startswith('Tool error') for c in denied), denied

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
        [('write', {'path': 'denied.txt', 'content': 'no'}),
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
        [('write', {'path': 'shots/write-mode.txt', 'content': 'wm'}),
         ('read', {'path': 'shots'}),
         ('shell', {'command': 'touch denied-write-shell'})],
        'write-mode',
    ]
    reply = h.run('ask', '--tools', 'write', 'write only')
    reqs = h.requests[start:]
    assert len(reqs) == 2
    advertised = names(reqs[0])
    assert {'read', 'write'} <= advertised and 'shell' not in advertised and not advertised & OLD_TOOLS
    assert [step['status'] for step in reply['turn']['tools']] == ['done', 'done', 'failed']
    assert (shots / 'write-mode.txt').read_text(encoding='utf-8') == 'wm'
    assert 'write-mode.txt' in results(reqs[1])[1]
    assert not (h.root / 'denied-write-shell').exists()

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
    print('PASS: read/write/shell tools, single-level directory, PNG image_url, privacy and permissions')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-files-') as tmp, Harness(tmp) as harness:
        check(harness)
