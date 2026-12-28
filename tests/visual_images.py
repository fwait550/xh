"""Inline tool pictures and draft thumbnails use the original bytes and stay terminal-local."""
import base64
import json
import os
import re
import select
import sqlite3
import struct
import tempfile
import time
import zlib
from large_images import PNG_SIG, chunk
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
    fallback = dict(h.env, COLORTERM='truecolor', TERM_PROGRAM='', KITTY_WINDOW_ID='')
    a, b = (Terminal(fallback, 'attach', sid, size=(36, 108)) for _ in range(2))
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
        a.wait('Esc', 'Click to close')
        a.send('\x1b')
        a.wait('read sample.png', '▀', absent=('Click to close',))
        click(a, '▀')
        a.wait('Click to close')
        click(a, '▀')
        a.wait('read sample.png', '▀', absent=('Click to close',))
        click(a, 'read sample.png')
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
    for db in h.profile.glob('sessions.sqlite3*'):
        raw = db.read_bytes()
        assert all(blob not in raw for blob in (b'"rgb"', red)), db
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        assert db.execute('SELECT COUNT(*) FROM pending_images').fetchone()[0] == 0
        for (payload,) in db.execute('SELECT payload FROM preview_details WHERE session=?', (sid,)):
            assert '"rgb"' not in payload
    h.run('server', 'stop')
    a = Terminal(h.env, 'attach', sid, size=(36, 108))
    try:
        a.wait('read sample.png', 'image/png', 'image read', 'request received',
               absent=('▀', '1×1', 'private notes'))
        click(a, 'read sample.png')
        a.wait('Input', 'Result', absent=('▀', '1×1', 'private notes'))
        a.detach()
    finally:
        a.close()
    h.run('server', 'stop')
    no_previews = dict(h.env, XH_PREVIEWS='0')
    a = Terminal(no_previews, 'attach', sid, size=(36, 108))
    try:
        a.wait('image read', 'request received', absent=('▀', 'sample.png'))
        a.detach()
    finally:
        a.close()
    print('PASS: tool image, independent click, inline labels, actual pixels and attachment removal', grouped)


def check_kitty(h):
    # Inspect raw APC commands. The text-only screen emulator cannot render graphics.
    width, height = 256, 128
    row = bytes(range(256)) * 3
    image = (PNG_SIG + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0))
             + chunk(b'IDAT', zlib.compress((b'\0' + row) * height)) + chunk(b'IEND', b''))
    (h.root / 'sample.png').write_bytes(image)
    sid = h.run('new', '--tools', 'read')['session']
    h.script = [[('read', {'path': 'sample.png'})], 'view this picture']
    h.run('ask', '--session', sid, 'inspect')
    env = dict(h.env, TERM_PROGRAM='xt', TMUX='', STY='')
    view = Terminal(env, 'attach', sid, size=(42, 110))

    def frame(marker):
        data = bytearray()
        deadline = time.monotonic() + 6
        while marker not in data or b'\x1b[?2026l' not in data[data.index(marker):]:
            assert select.select([view.fd], [], [], max(0, deadline - time.monotonic()))[0], (marker, len(data), data[-250:])
            data.extend(os.read(view.fd, 65536))
        return bytes(data)

    def check_upload(data):
        packets = re.findall(rb'\x1b_G([^;\x1b]*);([^\x1b]+)\x1b\\', data)
        assert packets and b'f=24' in packets[0][0] and b's=256,v=128' in packets[0][0], (len(data), data[:256], data[-190:])
        assert all(len(p) <= 4096 and b'm=1' in c for c, p in packets[:-1])
        assert b'm=0' in packets[-1][0] and b'a=p,' in data
        assert base64.b64decode(b''.join(p for _, p in packets), validate=True) == row * height
        assert '▀'.encode() not in data

    try:
        view.wait('view this picture', 'read sample.png')
        view.send('\x0f')
        check_upload(frame(b'a=p,'))
        view.send('\x0f')
        frame(b'a=d,')
        view.send('\x1b[200~data:image/png;base64,' + base64.b64encode(image).decode() + '\x1b[201~')
        check_upload(frame(b'a=p,'))
        view.send('a')
        assert b'a=t,' not in frame(b']a')
        view.send('\x15')
        frame(b'a=d,')
        # The raw reads skipped the emulator's cursor state. Check shutdown directly.
        view.send('\x04')
        assert view.process.wait(timeout=5) == 0
        while select.select([view.fd], [], [], 0)[0]:
            view.seen += os.read(view.fd, 65536)
        view.check_restored()
    finally:
        view.close()
    print('PASS: xt native RGB tool and draft previews, chunking, exact pixels, reuse and removal')


def check_many_images_and_tools(h):
    skill = h.root / '.xh/skills/browser-demo'
    skill.mkdir(parents=True)
    (skill / 'SKILL.md').write_text('---\ndescription: capture screenshots\n---\nbody')
    width, height = 256, 128
    row = bytes(range(256)) * 3
    image = (PNG_SIG + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0))
             + chunk(b'IDAT', zlib.compress((b'\0' + row) * height)) + chunk(b'IEND', b''))
    for i in range(7):
        (h.root / f'shot-{i}.png').write_bytes(image)
    sid = h.run('new', '--tools', 'full')['session']
    steps = [
        ('skill', {'name': 'browser-demo'}),
        ('shell', {'command': 'printf cmd-alpha'}),
        ('shell', {'command': 'printf cmd-beta'}),
        ('shell', {'command': 'printf cmd-gamma'}),
        *(('read', {'path': f'shot-{i}.png'}) for i in range(7)),
    ]
    h.script = [steps, 'screenshots reviewed']
    live = Terminal(h.env, 'attach', sid, size=(42, 116))
    try:
        live.wait('────')
        live.send('inspect all screenshots\r')
        live.wait_status(
            None,
            'screenshots reviewed',
            'Load 1 skill · Run 3 commands · Read 7 images',
            'skill browser-demo',
            'shell printf cmd-alpha',
            'shell printf cmd-beta',
            'shell printf cmd-gamma',
            'read shot-0.png',
            'read shot-6.png',
        )
        live.detach()
    finally:
        live.close()
    h.run('server', 'stop')
    restarted = Terminal(h.env, 'attach', sid, size=(42, 116))
    try:
        restarted.wait(
            'screenshots reviewed',
            'Load 1 skill · Run 3 commands · Read 7 images',
            'skill browser-demo',
            'shell printf cmd-alpha',
            'shell printf cmd-beta',
            'shell printf cmd-gamma',
            'read shot-0.png',
            'read shot-6.png',
            absent=('▀',),
        )
        restarted.detach()
    finally:
        restarted.close()
    print('PASS: multi-image turn preserves all earlier tool arguments and image counts live and after restart')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-graphics-') as base, Harness(base) as h:
        check_kitty(h)
    with tempfile.TemporaryDirectory(prefix='xh-multi-img-') as base, Harness(base) as h:
        check_many_images_and_tools(h)
    for grouped in (False, True):
        with tempfile.TemporaryDirectory(prefix='xh-pictures-') as base, Harness(base) as h:
            check(h, grouped)
