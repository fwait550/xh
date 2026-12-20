"""Inspect the final SGR stream from multiple viewers of a single saved turn."""
import json
import re
import subprocess
import tempfile

from markdown import styled_runs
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
        assert b'48;2;11;22;34m' not in compact
        v.detach()
        return text, styles, raw
    finally:
        v.close()


def check(h):
    h.config['provider']['reasoning_effort'] = 'persistent'
    h.save()
    (h.root / 'item').write_text('private body')
    h.script = [[('read', {'path': 'item'}), ('read', {'path': 'absent'})], '`sample-code`']
    sid = h.run('new', '--tools', 'read')['session']
    h.run('ask', '--session', sid, 'check-prompt')
    text, dark, raw = render(h, sid, COLORTERM='truecolor')
    assert dark['check-prompt'] == '48;2;71;83;99', dark
    assert '38;2;143;203;201' in dark['sample-code'] and '38;2;137;153;181' in dark['Thinking…']
    assert b'48;2;11;22;34m' in raw and b'38;2;154;184;232m' in raw
    assert dark['persistent'] != dark['────'] and '38;2;226;141;145' in dark['failed']
    light = render(h, sid, TERM='xterm-direct', COLORFGBG='0;15')[1]
    assert light['check-prompt'].startswith('48;2;') and light['check-prompt'] != dark['check-prompt']
    h.config['theme'] = {'mode': 'light', 'colors': {'prompt_bg': '#123456', 'thinking': '#1020aB',
        'tool_bg': '#0110ff', 'effort_persistent': '#e6a280', 'tool_error_bg': '#330000'}}
    h.save()
    custom, styles, raw = render(h, sid, COLORTERM='24bit', COLORFGBG='15;0')
    assert custom == text and styles['check-prompt'] == '48;2;18;52;86'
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
    h.config = {'theme': {'mode': 'dark'}}
    h.save()
    assert h.run('new')['session']
    h.run('server', 'stop')
    for bad in [{'mode': 'neon'}, {'colors': {'unknown': '#123456'}},
                {'colors': {'text': '\x1b[2Jprivate'}}, {'colors': {'tool_bg': 'abcdef'}}]:
        h.config = {'theme': bad}
        h.save()
        r = subprocess.run([BINARY, 'new', '--json'], env=h.env, cwd=h.root, capture_output=True)
        assert r.returncode != 0 and b'private' not in r.stderr
        assert 'settings.json' in json.loads(r.stderr)['message']
    print('PASS: custom theme, dark/light, 24-bit/256/basic/plain, invalid colors, identical layout')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-theme-') as tmp, Harness(tmp) as harness:
        check(harness)
