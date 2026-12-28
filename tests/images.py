"""PTY regression: clipboard image paste, data-URI paste, edit clearing and recall."""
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

from models import request
from terminal import Terminal
from tools import Harness, LAB, MODEL


def png_bytes(rgb):
    def chunk(kind, data):
        body = kind + data
        return struct.pack('>I', len(data)) + body + struct.pack('>I', zlib.crc32(body) & 0xffffffff)
    header = struct.pack('>IIBBBBB', 1, 1, 8, 6, 0, 0, 0)
    pixels = zlib.compress(bytes((0, *rgb, 255)))
    return b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', header) + chunk(b'IDAT', pixels) + chunk(b'IEND', b'')


def parts(message):
    content = message['content']
    if isinstance(content, str):
        return content, []
    texts, images = [], []
    for part in content:
        if part.get('type') == 'text':
            texts.append(str(part.get('text', '')))
        elif part.get('type') == 'image_url':
            images.append(part['image_url']['url'])
    return '\n'.join(texts), images


def pump(term, pred, what):
    end = time.monotonic() + 6
    while not pred():
        if not select.select([term.fd], [], [], max(0, end - time.monotonic()))[0]:
            raise AssertionError(f'{what}:\n{term.screen.text()}')
        chunk = os.read(term.fd, 65536)
        term.screen.feed(chunk)
        term.seen += chunk


def composer(term):
    lines = term.screen.text().splitlines()
    rules = [i for i, line in enumerate(lines)
             if line.strip().startswith('──') and line.strip().endswith('─')]
    bottom = rules[-1]
    top = rules[-2] if len(rules) >= 2 else bottom - 1
    return '\n'.join(line.strip() for line in lines[top + 1:bottom]).strip()


def wait_composer(term, *markers, absent=()):
    pump(term, lambda: all(m in composer(term) for m in markers)
         and not any(a in composer(term) for a in absent), f'composer {markers} {absent}')


def check(h):
    clipboard = h.profile.parent / 'clipboard.png'
    bindir = h.profile.parent / 'bin'
    bindir.mkdir()
    script = bindir / 'wl-paste'
    png_path = shlex.quote(str(clipboard))
    text_file = h.profile.parent / 'clipboard.txt'
    text_path = shlex.quote(str(text_file))
    script.write_text(
        '#!/bin/sh\n'
        'case " $* " in *" --version "*) printf "wl-paste 1.0\\n"; exit 0 ;; esac\n'
        'for arg in "$@"; do\n'
        f'  case "$arg" in --list-types|-l) [ -s {png_path} ] && printf "image/png\\n"; exit 0 ;; esac\n'
        'done\n'
        'for arg in "$@"; do\n'
        '  case "$arg" in\n'
        f'    text) [ -f {text_path} ] || exit 1; exec /bin/cat {text_path} ;;\n'
        '    *text/*) exit 0 ;;\n'
        f'    *image/png*) /bin/cat {png_path}; exit 0 ;;\n'
        '  esac\n'
        'done\n'
        f'/bin/cat {png_path}\n')
    script.chmod(0o755)
    h.env['PATH'] = f'{bindir}:{os.environ.get("PATH", "/usr/bin:/bin")}'
    h.env['WAYLAND_DISPLAY'] = 'wayland-xh-test'

    pngs = [png_bytes(rgb) for rgb in
            ((255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 0), (255, 0, 255), (0, 255, 255))]
    uris = [f'data:image/png;base64,{base64.b64encode(png).decode()}' for png in pngs]
    base64s = [uri.split(',', 1)[1] for uri in uris]

    def set_clipboard(index):
        clipboard.write_bytes(pngs[index])

    started, release = threading.Event(), threading.Event()

    def respond(body):
        text, _ = parts(body['messages'][-1])
        if 'hold-turn' in text:
            started.set()
            assert release.wait(12)
            return 'hold-reply'
        return f'reply-{len(h.requests)}'

    h.script = respond
    sid = h.run('new')['session']  # tools mode stays off
    view = Terminal(h.env, 'attach', sid, size=(45, 120))
    try:
        view.wait('────')
        # Neither the legacy byte nor enhanced Ctrl+V should read the clipboard.
        text_file.write_bytes('not-pasted'.encode())
        view.send('a\x16\x1b[118;5ub')
        view.wait('  ab', absent=('not-pasted', '[Image #'))
        view.send('\x03')
        # A forwarded paste inserts text at the cursor once, before later keys.
        text_file.write_bytes('你好\r\n  pasted'.encode())
        view.send('LR\x1b[D\x1b[118;6u!')
        view.wait('  L你好\n    pasted!R')
        view.send('\x03\x1b[118:86;6u\x1b[118;6:2u.')
        view.wait('  你好\n    pasted.', absent=('pasted!R',))
        view.send('\x03\x1b[200~native-text\x1b[201~!')
        view.wait('  native-text!', absent=('pasted',))
        text_file.unlink()
        set_clipboard(0)
        view.send('\x03\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        view.send('\x03')
        pump(view, lambda: composer(view) == '', 'clear pasted image')
        assert not h.requests

        # A forwarded Ctrl+Shift+V can also attach an image.
        set_clipboard(0)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        view.send('image-one')
        wait_composer(view, 'image-one')
        view.send('\r')
        view.wait_status(None, 'reply-1')
        text, images = parts(h.requests[-1]['messages'][-1])
        assert 'image-one' in text and images == [uris[0]], (text, images)

        # Append a second image and send both.
        set_clipboard(1)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        set_clipboard(2)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]', '[Image #2]')
        view.send('two-images')
        wait_composer(view, 'two-images')
        view.send('\r')
        view.wait_status(None, 'reply-2')
        text, images = parts(h.requests[-1]['messages'][-1])
        assert 'two-images' in text and images == [uris[1], uris[2]], (text, images)

        # Image-only message.
        set_clipboard(3)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        view.send('\r')
        view.wait_status(None, 'reply-3')
        text, images = parts(h.requests[-1]['messages'][-1])
        assert images == [uris[3]], (text, images)

        # Ctrl+C and Ctrl+U clear text and image attachments. Numbering starts again.
        set_clipboard(1)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        set_clipboard(2)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #2]')
        view.send('with-text')
        wait_composer(view, 'with-text')
        view.send('\x03')
        pump(view, lambda: composer(view) == '', 'Ctrl+C clears draft and attachments')
        assert 'again to exit' not in view.screen.text()
        set_clipboard(4)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        view.send('\x15')
        pump(view, lambda: composer(view) == '', 'Ctrl+U clears image')

        # Backspace on an empty-text draft removes only the last image.
        set_clipboard(1)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        set_clipboard(2)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #2]')
        view.send('\x7f')
        wait_composer(view, '[Image #1]', absent=('[Image #2]',))
        view.send('\x15')
        pump(view, lambda: composer(view) == '', 'draft cleanup')

        # Bracketed paste of a PNG data URI becomes an image attachment.
        view.send(f'\x1b[200~{uris[4]}\x1b[201~')
        wait_composer(view, '[Image #1]', absent=(uris[4], base64s[4]))
        view.send('tail\x01head')
        wait_composer(view,'head[Image #1]tail')
        view.send('\x1b[Cpasted-data')
        wait_composer(view,'head[Image #1]pasted-datatail')
        view.send('\r')
        view.wait_status(None, 'reply-4')
        text, images = parts(h.requests[-1]['messages'][-1])
        assert 'pasted-data' in text and images == [uris[4]], (text, images)

        # A queued image message recalled with Alt+Up still has its image on resend.
        pending = h.run('ask', '--session', sid, '--detach', 'hold-turn')
        assert pending['turn']['id'] and started.wait(5)
        view.wait('Working')
        set_clipboard(5)
        view.send('\x1b[118;6u')
        wait_composer(view, '[Image #1]')
        view.send('recall-resend')
        wait_composer(view, 'recall-resend')
        view.send('\x1b\r')
        view.wait('1 queued')
        pump(view, lambda: composer(view) == '', 'queued draft clears')
        view.send('\x1b[1;3A')
        wait_composer(view, '[Image #1]', 'recall-resend')
        view.wait(absent=('1 queued',))
        release.set()
        view.wait_status(None, 'hold-reply')
        view.send('\r')
        view.wait_status(None, 'reply-6')
        text, images = parts(h.requests[-1]['messages'][-1])
        assert 'recall-resend' in text and images == [uris[5]], (text, images)

        screen = view.screen.text()
        history = json.dumps(h.run('history', sid), ensure_ascii=False)
        assert 'data:image/png;base64' not in screen and 'data:image/png;base64' not in history
        for value in base64s:
            assert value not in screen and value not in history
        view.detach()
    finally:
        release.set()
        view.close()
    print('PASS: Ctrl+Shift+V images, text/multi/only, data-URI paste, clears, recall resend and privacy')


def check_duplicates():
    with tempfile.TemporaryDirectory(prefix='xh-images-dup-') as tmp, Harness(tmp) as h:
        hold, release = threading.Event(), threading.Event()

        def respond(body):
            text, _ = parts(body['messages'][-1])
            if 'hold-turn' in text:
                hold.set()
                assert release.wait(12)
                return 'held'
            return 'ok'

        h.script = respond
        sid = h.run('new')['session']
        pngs = [png_bytes(rgb) for rgb in ((10, 20, 30), (40, 50, 60))]

        def image(png):
            return {'mime': 'image/png', 'data': base64.b64encode(png).decode()}

        route = {'provider': LAB, 'model': MODEL, 'endpoint': h.url + '/chat/completions'}

        def submit(turn, prompt, images):
            return request(
                h, op='submit', route=route, session=sid, id=turn, prompt=prompt, images=images
            )

        def wait_turn(turn, status):
            end = time.monotonic() + 6
            while time.monotonic() < end:
                turns = h.run('history', sid)['turns']
                found = next((t for t in turns if t['id'] == turn), None)
                if found and found['status'] == status:
                    return found
                time.sleep(0.05)
            raise AssertionError(f'turn {turn} did not reach {status}')

        # Running and queued duplicate request IDs compare ordered image content.
        assert submit('run', 'hold-turn', [image(pngs[0])])['type'] == 'turn'
        assert hold.wait(5)
        assert submit('run', 'hold-turn', [image(pngs[0])])['turn']['status'] == 'running'
        assert submit('run', 'hold-turn', [image(pngs[1])])['type'] == 'error'
        assert submit('run', '[Image #1] hold-turn', [])['type'] == 'error'
        assert submit('q', 'queued', [image(pngs[0]), image(pngs[1])])['turn']['status'] == 'queued'
        assert submit('q', 'queued', [image(pngs[0]), image(pngs[1])])['turn']['status'] == 'queued'
        assert submit('q', 'queued', [image(pngs[1]), image(pngs[0])])['type'] == 'error'
        assert submit('q', 'queued', [image(pngs[0])])['type'] == 'error'
        cancelled = request(h, op='cancel', session=sid, id='q')['turn']
        assert cancelled['status'] == 'cancelled'
        assert submit('q', 'queued', [image(pngs[0]), image(pngs[1])])['turn']['status'] == 'cancelled'
        assert submit('q', 'queued', [image(pngs[1]), image(pngs[0])])['type'] == 'error'
        release.set()

        # Completed turns retain evidence across a server restart.
        assert submit('done', 'look', [image(pngs[0])])['type'] == 'turn'
        wait_turn('done', 'completed')
        assert submit('done', 'look', [image(pngs[0])])['turn']['status'] == 'completed'
        assert submit('done', 'look', [image(pngs[1])])['type'] == 'error'
        assert submit('done', '[Image #1] look', [])['type'] == 'error'
        h.run('server', 'stop')
        h.run('server', 'start')
        assert submit('done', 'look', [image(pngs[0])])['turn']['status'] == 'completed'
        assert submit('done', 'look', [image(pngs[1])])['type'] == 'error'

        # A legacy turn without digest evidence never matches new image content.
        h.run('server', 'stop')
        with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
            db.execute("DELETE FROM turn_image_digests WHERE session=? AND turn='done'", (sid,))
        h.run('server', 'start')
        assert submit('done', 'look', [image(pngs[0])])['type'] == 'error'
    print('PASS: duplicate image request IDs across queued/running/completed/cancelled, restart and old rows')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-images-') as tmp, Harness(tmp) as harness:
        check(harness)
    check_duplicates()
