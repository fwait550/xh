"""Inspect the final SGR stream from multiple viewers of a single saved turn."""
import fcntl
import json
import os
import pty
import re
import select
import subprocess
import tempfile
import termios
import time

from markdown import styled_runs
from screen import Screen
from terminal import BINARY, Terminal
from tools import Harness


def render(h, sid, **overrides):
    v = Terminal(dict(h.env, **overrides), 'attach', sid, size=(42, 100))
    try:
        v.wait('sample-code', 'Thinking…', 'persistent', 'read item', 'failed', 'check-prompt')
        text = v.screen.text()
        # Compact successful rows keep the terminal background. Only the
        # expanded result uses the tool panel color.
        compact = v.seen
        v.send('\x0f')
        v.wait('private body', 'read item', 'failed')
        raw = v.seen
        styles = {token: next(style for style, body in reversed(list(styled_runs(raw))) if token in body)
                  for token in ['sample-code', 'Thinking…', 'persistent', 'check-prompt', '────', 'failed']}
        assert b'48;2;24;24;37m' not in compact and b'48;2;1;16;255m' not in compact
        v.detach()
        return text, styles, raw
    finally:
        v.close()


def render_probed(h, sid):
    fd, slave = pty.openpty()
    size = (42, 100)
    termios.tcsetwinsize(slave, size)
    env = dict(h.env, TERM='xterm-256color')
    env.pop('COLORFGBG', None)
    env.pop('COLORTERM', None)
    env.pop('TERM_PROGRAM', None)

    def attach_ctty():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    process = subprocess.Popen(
        [BINARY, 'attach', sid],
        env=env,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        preexec_fn=attach_ctty,
    )
    screen = Screen(*size)
    seen = b''
    answered = False
    probe = b'\x1b]11;?\x1b\\\x1b[?996n\x1b[c'
    reply = b'\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b[?997;2n\x1b[?62;22c'
    markers = ('sample-code', 'Thinking…', 'persistent', 'read item', 'failed', 'check-prompt')
    try:
        deadline = time.monotonic() + 6
        while True:
            visible = screen.text()
            if answered and all(m in visible for m in markers):
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                raise AssertionError(
                    f'probed terminal did not render (answered={answered}), screen:\n{visible}'
                )
            chunk = os.read(fd, 65536)
            screen.feed(chunk)
            seen += chunk
            if not answered and probe in seen:
                os.write(fd, reply)
                answered = True
        styles = {
            token: next(style for style, body in reversed(list(styled_runs(seen))) if token in body)
            for token in ['sample-code', 'Thinking…', 'persistent', 'check-prompt', '────', 'failed']
        }
        os.write(fd, b'\x04')
        detach_deadline = time.monotonic() + 3
        while 'Detached.' not in screen.text():
            remaining = detach_deadline - time.monotonic()
            if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                raise AssertionError(f'probed terminal did not detach, screen:\n{screen.text()}')
            chunk = os.read(fd, 65536)
            screen.feed(chunk)
            seen += chunk
        assert process.wait(timeout=3) == 0
        return styles
    finally:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=3)
        os.close(fd)
        os.close(slave)


def check_live_theme_switch(h, sid):
    fd, slave = pty.openpty()
    size = (42, 100)
    termios.tcsetwinsize(slave, size)
    env = dict(h.env, TERM='xterm-256color')
    env.pop('COLORFGBG', None)
    env.pop('COLORTERM', None)
    env.pop('TERM_PROGRAM', None)

    def attach_ctty():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    process = subprocess.Popen(
        [BINARY, 'attach', sid],
        env=env,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        preexec_fn=attach_ctty,
    )
    screen = Screen(*size)
    seen = b''
    probe = b'\x1b]11;?\x1b\\\x1b[?996n\x1b[c'
    osc11_query = b'\x1b]11;?\x1b\\'
    light_reply = b'\x1b]11;rgb:efef/f1f1/f5f5\x1b\\\x1b[?997;2n\x1b[?62;22c'
    markers = ('sample-code', 'Thinking…', 'persistent', 'read item', 'failed', 'check-prompt')

    def latest_style(raw, token):
        for style, body in reversed(list(styled_runs(raw))):
            if token in body:
                return style
        return None

    def wait_repaint(expected_prompt, expected_thinking, osc11_reply):
        nonlocal seen
        answered_bg = False
        deadline = time.monotonic() + 6
        while True:
            if not answered_bg and osc11_query in seen:
                os.write(fd, osc11_reply)
                answered_bg = True
            prompt_style = latest_style(seen, 'check-prompt')
            thinking_style = latest_style(seen, 'Thinking…')
            if (
                answered_bg
                and prompt_style == expected_prompt
                and thinking_style is not None
                and expected_thinking in thinking_style
            ):
                visible = screen.text()
                assert '11;rgb' not in visible and '997;' not in visible, visible
                return
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                raise AssertionError(
                    f'live theme switch did not repaint (answered_bg={answered_bg}, '
                    f'prompt={prompt_style!r}, thinking={thinking_style!r}), screen:\n{screen.text()}'
                )
            chunk = os.read(fd, 65536)
            screen.feed(chunk)
            seen += chunk

    try:
        answered = False
        deadline = time.monotonic() + 6
        while True:
            visible = screen.text()
            if answered and all(m in visible for m in markers):
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                raise AssertionError(
                    f'live theme terminal did not render (answered={answered}), screen:\n{visible}'
                )
            chunk = os.read(fd, 65536)
            screen.feed(chunk)
            seen += chunk
            if not answered and probe in seen:
                os.write(fd, light_reply)
                answered = True
        assert b'\x1b[?2031h' in seen, 'DEC Mode 2031 was not enabled on enter'
        assert latest_style(seen, 'check-prompt') == '38;2;76;79;105;48;2;227;229;233'
        assert '38;2;92;95;119' in (latest_style(seen, 'Thinking…') or '')

        # Live Light -> Dark flip via DEC Mode 2031 + OSC 11 reply.
        seen = b''
        os.write(fd, b'\x1b[?997;1n')
        wait_repaint(
            '38;2;205;214;244;48;2;49;50;68',
            '38;2;147;153;178',
            b'\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\',
        )

        # Live Dark -> Light flip via DEC Mode 2031 + OSC 11 reply.
        seen = b''
        os.write(fd, b'\x1b[?997;2n')
        wait_repaint(
            '38;2;76;79;105;48;2;227;229;233',
            '38;2;92;95;119',
            b'\x1b]11;rgb:efef/f1f1/f5f5\x1b\\',
        )

        seen = b''
        os.write(fd, b'\x04')
        detach_deadline = time.monotonic() + 3
        while 'Detached.' not in screen.text():
            remaining = detach_deadline - time.monotonic()
            if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
                raise AssertionError(f'live theme terminal did not detach, screen:\n{screen.text()}')
            chunk = os.read(fd, 65536)
            screen.feed(chunk)
            seen += chunk
        assert b'\x1b[?2031l' in seen, 'DEC Mode 2031 was not disabled on drop'
        assert process.wait(timeout=3) == 0
    finally:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=3)
        os.close(fd)
        os.close(slave)


def check(h):
    h.config['effort'] = 'persistent'
    h.save()
    (h.root / 'item').write_text('private body')
    h.script = [[('read', {'path': 'item'}), ('read', {'path': 'absent'})], '`sample-code`']
    sid = h.run('new', '--tools', 'read')['session']
    h.run('ask', '--session', sid, 'check-prompt')
    text, dark, raw = render(h, sid, COLORTERM='truecolor')
    assert dark['check-prompt'] == '38;2;205;214;244;48;2;49;50;68', dark
    assert '38;2;116;199;236' in dark['sample-code'] and '38;2;147;153;178' in dark['Thinking…']
    assert b'48;2;24;24;37m' in raw and b'38;2;137;180;250m' in raw
    assert dark['persistent'] != dark['────'] and '38;2;243;139;168' in dark['failed']
    light = render(h, sid, TERM='xterm-direct', COLORFGBG='0;15')[1]
    assert light['check-prompt'] == '38;2;76;79;105;48;2;230;233;239', light
    assert '38;2;32;159;181' in light['sample-code'] and '38;2;92;95;119' in light['Thinking…']
    assert light['check-prompt'] != dark['check-prompt']
    probed = render_probed(h, sid)
    assert probed['check-prompt'] == '38;2;76;79;105;48;2;227;229;233', probed
    assert '38;2;32;159;181' in probed['sample-code'] and '38;2;92;95;119' in probed['Thinking…']
    check_live_theme_switch(h, sid)
    h.config['theme_mode'] = 'dark'
    h.config['dark_theme'] = 'catppuccin-macchiato'
    h.config['light_theme'] = 'catppuccin-latte'
    h.config['theme_accent'] = 'mauve'
    h.save()
    macchiato_text, macchiato, macchiato_raw = render(h, sid, COLORTERM='truecolor', COLORFGBG='0;15')
    assert macchiato_text == text and macchiato['check-prompt'] == '38;2;202;211;245;48;2;54;58;79', macchiato
    assert b'38;2;198;160;246m' in macchiato_raw
    for key in ('theme_mode', 'dark_theme', 'light_theme', 'theme_accent'):
        h.config.pop(key, None)
    h.config['theme'] = {'mode': 'light', 'colors': {'prompt_bg': '#123456', 'thinking': '#1020aB',
        'tool_bg': '#0110ff', 'effort_persistent': '#e6a280', 'tool_error_bg': '#330000'}}
    h.save()
    custom, styles, raw = render(h, sid, COLORTERM='24bit', COLORFGBG='15;0')
    assert custom == text and styles['check-prompt'] == '38;2;205;214;244;48;2;18;52;86'
    assert '38;2;16;32;171' in styles['Thinking…'] and '48;2;51;0;0' in styles['failed']
    assert b'48;2;1;16;255m' in raw and styles['sample-code'] == light['sample-code']
    assert styles['────'] == '38;2;230;162;128' and styles['persistent'] != dark['persistent']
    for opts, depth in [({}, 256), ({'TERM': 'xterm'}, 16),
                        ({'NO_COLOR': '1', 'COLORTERM': 'truecolor'}, 0),
                        ({'TERM': 'dumb', 'COLORTERM': 'truecolor'}, 0)]:
        current, _, raw = render(h, sid, **opts)
        assert text == current
        codes = re.findall(rb'\x1b\[([0-9;]*)m', raw)
        assert bool(codes) == bool(depth)
        assert not any(b'38;2;' in c or b'48;2;' in c for c in codes)
        assert any(b'48;5;' in c for c in codes) == (depth == 256)
    h.run('server', 'stop')
    for providerless in [{'theme': {'mode': 'dark'}},
                         {'theme_mode': 'auto', 'dark_theme': 'catppuccin-mocha', 'light_theme': 'catppuccin-latte'}]:
        h.config = providerless
        h.save()
        assert h.run('new')['session']
        h.run('server', 'stop')
    for bad in [{'theme': {'mode': 'neon'}}, {'theme': {'colors': {'unknown': '#123456'}}},
                {'theme': {'colors': {'text': '\x1b[2Jprivate'}}}, {'theme': {'colors': {'tool_bg': 'abcdef'}}},
                {'theme_mode': 'neon'}, {'dark_theme': 'missing'}, {'light_theme': 'missing'},
                {'theme_accent': 'not-an-accent'}]:
        h.config = bad
        h.save()
        r = subprocess.run([BINARY, 'new', '--json'], env=h.env, cwd=h.root, capture_output=True)
        assert r.returncode != 0 and b'private' not in r.stderr
        assert 'settings.json' in json.loads(r.stderr)['message']
    print('PASS: custom theme, dark/light, 24-bit/256/basic/plain, invalid colors, identical layout')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-theme-') as tmp, Harness(tmp) as harness:
        check(harness)
