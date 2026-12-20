"""The initial thinking display is a local preference, independent of model effort."""
import json
import subprocess
import tempfile

from terminal import BINARY, Terminal
from tools import Harness, MODEL, PRIVATE


def check(h):
    (h.root / 'one.txt').write_text('hello')
    sid = h.run('new', '--tools', 'read', '--title', 'saved-chat')['session']
    h.script = [[('read', {'path': 'one.txt'})], 'finished']
    h.run('ask', '--session', sid, 'inspect')
    keep = Terminal(h.env, 'attach', sid)
    try:
        keep.wait('finished', 'Thinking…', absent=(PRIVATE,))
        for mode in ['hidden', 'collapsed', 'expanded']:
            h.config['thinking_display'] = mode
            h.save()
            view = Terminal(h.env, 'attach', sid)
            try:
                shown = mode == 'expanded'
                for action in [None, '\x14', '/thinking\r']:
                    if action:
                        view.send(action)
                        shown = not shown
                    if shown:
                        view.wait('finished', PRIVATE, absent=('Thinking…',))
                    elif mode == 'hidden':
                        view.wait('finished', absent=('Thinking…', PRIVATE))
                    else:
                        view.wait('finished', 'Thinking…', absent=(PRIVATE,))
                view.send('/new\r')
                view.wait('New session started', absent=('finished',))
                view.send('/resume\r')
                view.wait('Current folder', 'saved-chat')
                view.send('saved-chat\r')
                view.wait('finished', MODEL, absent=('Resume session',))
                text = view.screen.text()
                assert ('Thinking…' in text) == (mode == 'collapsed'), text
                assert (PRIVATE in text) == (mode == 'expanded'), text
                view.detach()
            finally:
                view.close()
        keep.send('/status\r')
        keep.wait('Thinking…', '1 connected', absent=(PRIVATE,))
        assert len(h.requests) == 2
        keep.detach()
    finally:
        keep.close()
    h.run('server', 'stop')
    h.config = {'thinking_display': 'hidden'}
    h.save()
    assert h.run('new')['session']
    h.run('server', 'stop')
    h.config = {'thinking_display': 'bad-value-marker'}
    h.save()
    r = subprocess.run([BINARY, 'new', '--json'], env=h.env, cwd=h.root, capture_output=True)
    assert r.returncode != 0 and b'bad-value-marker' not in r.stderr
    assert 'settings.json' in json.loads(r.stderr)['message']
    print('PASS: per-terminal thinking defaults, toggles, /new, /resume and settings validation')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-thinking-') as tmp, Harness(tmp) as harness:
        check(harness)
