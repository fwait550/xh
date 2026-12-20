"""PTY regression for large image paste, paths, tools, queue recall and privacy."""
import base64
import json
import os
import select
import shlex
import sqlite3
import struct
import tempfile
import threading
import time
import zlib

from images import composer, parts
from terminal import Terminal
from tools import Harness

PNG_SIG = b'\x89PNG\r\n\x1a\n'
FIVE_MIB = 5 * 1024 * 1024
MAX_RAW = FIVE_MIB * 3 // 4
MAX_FILE = 64 * 1024 * 1024


def chunk(kind, data):
    body = kind + data
    return struct.pack('>I', len(data)) + body + struct.pack('>I', zlib.crc32(body) & 0xffffffff)


def padded_png(size, tag):
    sig = PNG_SIG
    ihdr = chunk(b'IHDR', struct.pack('>IIBBBBB', 1, 1, 8, 6, 0, 0, 0))
    idat = chunk(b'IDAT', zlib.compress(b'\x00\x20\x40\x60\xff'))
    iend = chunk(b'IEND', b'')
    base = len(sig) + len(ihdr) + len(idat) + len(iend)
    text_len = size - base - 12
    prefix = f'Comment\x00{tag}-'.encode()
    assert text_len > len(prefix)
    text = prefix + b'P' * (text_len - len(prefix))
    return sig + ihdr + chunk(b'tEXt', text) + idat + iend


def huge_png(size, width=20000, height=2):
    """An over-wide PNG, with a small fixture and bounded encode work."""
    sig = PNG_SIG
    ihdr = chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 6, 0, 0, 0))
    comp = zlib.compressobj(9)
    row = b'\x00' + b'\x00' * (width * 4)
    blocks = []
    for _ in range(height):
        block = comp.compress(row)
        if block:
            blocks.append(block)
    blocks.append(comp.flush())
    idat = chunk(b'IDAT', b''.join(blocks))
    iend = chunk(b'IEND', b'')
    base = len(sig) + len(ihdr) + len(idat) + len(iend)
    text_len = size - base - 12
    prefix = b'Comment\x00HUGE-'
    assert text_len > len(prefix)
    return sig + ihdr + chunk(b'tEXt', prefix + b'Q' * (text_len - len(prefix))) + idat + iend


def data_uri(data):
    return 'data:image/png;base64,' + base64.b64encode(data).decode()


def urls_in(request):
    found = []
    for message in request['messages']:
        content = message.get('content')
        if not isinstance(content, list):
            continue
        for part in content:
            if isinstance(part, dict) and part.get('type') == 'image_url':
                found.append(part['image_url']['url'])
    return found


def validate_normalized(url, original):
    assert url.startswith('data:image/'), url[:64]
    head, encoded = url.split(',', 1)
    assert head.endswith(';base64'), head
    assert len(encoded) <= FIVE_MIB, len(encoded)
    raw = base64.b64decode(encoded)
    assert raw != original
    assert len(raw) <= MAX_RAW, len(raw)
    assert raw.startswith((PNG_SIG, b'\xff\xd8\xff', b'GIF87a', b'GIF89a', b'RIFF')), raw[:8]
    if raw.startswith(PNG_SIG):
        assert len(raw) >= 24
        width, height = struct.unpack('>II', raw[16:24])
        assert (width, height) == (1, 1)
    return encoded


def pump(view, predicate, what, timeout=15):
    end = time.monotonic() + timeout
    while not predicate():
        remaining = end - time.monotonic()
        if remaining <= 0 or not select.select([view.fd], [], [], remaining)[0]:
            raise AssertionError(f'{what}:\n{view.screen.text()}')
        chunk_data = os.read(view.fd, 65536)
        view.screen.feed(chunk_data)
        view.seen += chunk_data


def wait_screen(view, *markers, absent=(), timeout=15):
    pump(view, lambda: all(m in view.screen.text() for m in markers)
         and not any(a in view.screen.text() for a in absent),
         f'screen {markers} absent {absent}', timeout)


def wait_composer(view, *markers, absent=(), timeout=15):
    pump(view, lambda: all(m in composer(view) for m in markers)
         and not any(a in composer(view) for a in absent),
         f'composer {markers} absent {absent}', timeout)


def clear_composer(view):
    view.send('\x15')
    pump(view, lambda: composer(view) == '', 'Ctrl+U clears composer')


def send_bytes(view, payload):
    data = memoryview(payload.encode() if isinstance(payload, str) else payload)
    while data:
        data = data[os.write(view.fd, data[:65536]):]


def check_last(h, marker, expected_uri):
    assert h.requests, 'missing model request'
    text, images = parts(h.requests[-1]['messages'][-1])
    h.requests.clear()
    assert marker in text and images == [expected_uri], (marker, text[:120], len(images))


def check(h):
    clipboard = h.profile.parent / 'clipboard.png'
    bindir = h.profile.parent / 'bin'
    bindir.mkdir()
    script = bindir / 'wl-paste'
    png_path = shlex.quote(str(clipboard))
    script.write_text(
        '#!/bin/sh\n'
        'case " $* " in *" --version "*) printf "wl-paste 1.0\\n"; exit 0 ;; esac\n'
        'for arg in "$@"; do\n'
        f'  case "$arg" in --list-types|-l) [ -s {png_path} ] && printf "image/png\\n"; exit 0 ;; esac\n'
        'done\n'
        'for arg in "$@"; do\n'
        '  case "$arg" in\n'
        '    *text/*) exit 0 ;;\n'
        f'    *image/png*) /bin/cat {png_path}; exit 0 ;;\n'
        '  esac\n'
        'done\n'
        f'/bin/cat {png_path}\n')
    script.chmod(0o755)
    h.env['PATH'] = f'{bindir}:{os.environ.get("PATH", "/usr/bin:/bin")}'
    h.env['WAYLAND_DISPLAY'] = 'wayland-xh-test'

    exact = padded_png(1_700_000, 'EXACT')
    assert 1536 * 1024 < len(exact) < 2 * 1024 * 1024
    normal = padded_png(4_200_000, 'NORMAL')
    assert len(normal) > 3_750 * 1024
    exact_uri = data_uri(exact)
    exact_b64 = exact_uri.split(',', 1)[1]
    (h.root / 'exact.png').write_bytes(exact)
    (h.root / 'normal.png').write_bytes(normal)
    with open(h.root / 'over.png', 'wb') as file:
        file.write(PNG_SIG)
        file.truncate(MAX_FILE + 1)

    started, release = threading.Event(), threading.Event()

    def respond(body):
        text, _ = parts(body['messages'][-1])
        if 'hold-turn' in text:
            started.set()
            assert release.wait(25)
            return 'hold-reply'
        for marker in ('wayland-turn', 'slash-exact', 'slash-normal',
                       'url-paste', 'plain-after'):
            if marker in text:
                return f'{marker}-reply'
        if 'queued-big' in text and 'local-draft' in text:
            return 'recall-reply'
        return 'ok'

    h.script = respond
    sid = h.run('new')['session']
    view = Terminal(h.env, 'attach', sid, size=(48, 120))
    normalized_secrets = set()
    try:
        view.wait('────')
        # Wayland Ctrl+V: a real 1.6 MiB PNG arrives byte-for-byte unchanged.
        clipboard.write_bytes(exact)
        view.send('wayland-turn')
        wait_composer(view, 'wayland-turn')
        view.send('\x16')
        view.send('~')
        wait_composer(view, '~')
        assert '[Image #1]' in composer(view), composer(view)
        view.send('\r')
        wait_screen(view, 'wayland-turn-reply', absent=('Working',))
        check_last(h, 'wayland-turn', exact_uri)

        # Failed oversized clipboards must leave an existing text/image draft intact.
        huge = huge_png(4_200_000)
        (h.root / 'huge.png').write_bytes(huge)
        clipboard.write_bytes(huge)
        clear_composer(view)
        view.send('keep-draft')
        wait_composer(view, 'keep-draft')
        view.send('\x16')
        view.send('x')
        wait_composer(view, 'keep-draftx')
        assert '[Image #' not in composer(view), composer(view)
        clear_composer(view)

        clipboard.write_bytes(exact)
        view.send('\x16')
        wait_composer(view, '[Image #1]')
        view.send('kept')
        wait_composer(view, 'kept', '[Image #1]')
        clipboard.write_bytes(huge)
        view.send('\x16')
        view.send('y')
        wait_composer(view, 'kepty')
        assert '[Image #1]' in composer(view) and '[Image #2]' not in composer(view), composer(view)
        clear_composer(view)

        # /image PATH preserves a 1.6 MiB PNG unchanged.
        view.send('/image exact.png\r')
        wait_composer(view, '[Image #1]')
        view.send('slash-exact')
        wait_composer(view, 'slash-exact')
        view.send('\r')
        wait_screen(view, 'slash-exact-reply', absent=('Working',))
        check_last(h, 'slash-exact', exact_uri)

        # /image PATH re-encodes/scales a >3.75 MiB PNG to fit 5 MiB Base64.
        view.send('/image normal.png\r')
        wait_composer(view, '[Image #1]')
        view.send('slash-normal')
        wait_composer(view, 'slash-normal')
        view.send('\r')
        wait_screen(view, 'slash-normal-reply', absent=('Working',))
        urls = urls_in(h.requests[-1])
        assert len(urls) == 1, len(urls)
        text, _ = parts(h.requests[-1]['messages'][-1])
        assert 'slash-normal' in text
        normalized_secrets.add(validate_normalized(urls[0], normal))
        h.requests.clear()

        # Bracketed paste of a large PNG data URL is parsed without echoing it.
        view.send('url-paste')
        wait_composer(view, 'url-paste')
        send_bytes(view, b'\x1b[200~' + exact_uri.encode() + b'\x1b[201~')
        view.send('~')
        wait_composer(view, '~')
        assert '[Image #1]' in composer(view), composer(view)
        view.send('\r')
        wait_screen(view, 'url-paste-reply', absent=('Working',))
        check_last(h, 'url-paste', exact_uri)

        # Oversized file and unsafe huge-dimension PNG fail safely, keeping input.
        for name, timeout in (('over.png', 15), ('huge.png', 25)):
            clear_composer(view)
            view.send(f'/image {name}\r')
            view.send('~')
            wait_composer(view, '~', timeout=timeout)
            assert '[Image #' not in composer(view), composer(view)
            assert name in composer(view), composer(view)
            clear_composer(view)

        # Queue an image with Alt+Enter, add a local draft, recall with Alt+Up,
        # then send the recalled image and the preserved local draft together.
        h.requests.clear()
        root = h.run('ask', '--session', sid, '--detach', 'hold-turn')['turn']
        assert root['id'] and started.wait(5)
        wait_screen(view, 'Working')
        view.send('/image exact.png\r')
        wait_composer(view, '[Image #1]')
        view.send('queued-big')
        wait_composer(view, 'queued-big')
        view.send('\x1b\r')
        wait_screen(view, '1 queued')
        pump(view, lambda: composer(view) == '', 'queued draft clears')
        view.send('local-draft')
        wait_composer(view, 'local-draft')
        view.send('\x1b[1;3A')
        wait_composer(view, '[Image #1]', 'queued-big', 'local-draft')
        wait_screen(view, absent=('1 queued',))
        release.set()
        wait_screen(view, 'hold-reply', absent=('Working',))
        view.send('\r')
        wait_screen(view, 'recall-reply', absent=('Working',))
        text, images = parts(h.requests[-1]['messages'][-1])
        h.requests.clear()
        assert 'queued-big' in text and 'local-draft' in text and images == [exact_uri]
        assert '1 queued' not in view.screen.text()

        # A later conversation request must not resend stored image bytes.
        view.send('plain-after\r')
        wait_screen(view, 'plain-after-reply', absent=('Working',))
        payload = json.dumps(h.requests[-1], ensure_ascii=False)
        assert not urls_in(h.requests[-1])
        assert 'data:image/' not in payload and exact_b64 not in payload
        h.requests.clear()
        screen_text = view.screen.text()
        view.detach()
    finally:
        release.set()
        view.close()

    # read tool paths: exact image untouched, large image normalized, unsafe fail.
    h.requests.clear()
    h.script = [
        [('read', {'path': 'exact.png'}), ('read', {'path': 'normal.png'}),
         ('read', {'path': 'huge.png'}), ('read', {'path': 'over.png'})],
        'read-done',
    ]
    read_sid = h.run('new', '--tools', 'read')['session']
    reply = h.run('ask', '--session', read_sid, 'read images')
    assert reply['turn']['output'] == 'read-done'
    assert len(h.requests) == 2
    tool_request = h.requests[1]
    urls = urls_in(tool_request)
    assert len(urls) == 2 and urls[0] == exact_uri, len(urls)
    normalized_secrets.add(validate_normalized(urls[1], normal))
    assert [step['status'] for step in reply['turn']['tools']] == ['done', 'done', 'failed', 'failed']
    for message in tool_request['messages']:
        if message.get('role') == 'tool':
            content = message.get('content')
            assert isinstance(content, str)
            assert 'data:image/' not in content and exact_b64 not in content
            assert all(secret not in content for secret in normalized_secrets)
    h.requests.clear()

    # Privacy: screens, history, model follow-ups, logs/events and pending tables.
    secrets = {exact_b64} | normalized_secrets
    for history_sid in (sid, read_sid):
        history = json.dumps(h.run('history', history_sid), ensure_ascii=False)
        assert 'data:image/' not in history
        assert all(secret not in history for secret in secrets)
    for secret in secrets:
        assert secret.encode() not in view.seen
    assert b'data:image/' not in view.seen
    assert 'data:image/' not in screen_text
    assert all(secret not in screen_text for secret in secrets)
    for path in h.profile.rglob('*'):
        if path.is_file() and not path.name.startswith('sessions.sqlite3'):
            data = path.read_bytes()
            assert b'data:image/' not in data
            assert all(secret.encode() not in data for secret in secrets), path
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        for (payload,) in db.execute('SELECT payload FROM events'):
            assert 'data:image/' not in payload and all(s not in payload for s in secrets)
        for row in db.execute('SELECT prompt, output, error, tools FROM turns'):
            for value in row:
                if value:
                    assert 'data:image/' not in value and all(s not in value for s in secrets)
        for (history,) in db.execute('SELECT history FROM agents'):
            assert all(s not in history for s in secrets)
        assert db.execute('SELECT count(*) FROM pending_images').fetchone()[0] == 0
        # Only the count for the withdrawal receipt survives. A reconnect
        # must never recover an expired image as a text-only draft.
        counts = db.execute('SELECT i.count FROM turn_images i JOIN input_receipts r '
                            'ON r.session=i.session AND r.id=i.turn').fetchall()
        assert counts == [(1,)], counts
        assert db.execute('SELECT count(*) FROM turn_images').fetchone()[0] == 1
    print('PASS: large image Wayland, /image, data URL, read tool, queue/recall, limits and privacy')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-large-images-') as tmp, Harness(tmp) as h:
        check(h)
