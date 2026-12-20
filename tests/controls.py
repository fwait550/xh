"""Exercise actual terminal keys, colors and two clients against a loopback model."""
import tempfile
import re
import tools
from models import configure
from terminal import Terminal
from tools import Harness, MODEL


def check(h):
    configure(h)
    sid = h.run('new', '--tools', 'read')['session']
    other = 'group/example-2'
    a, b = (Terminal(h.env, 'attach', sid) for _ in range(2))
    try:
        for view in a, b:
            view.wait(MODEL, 'persistent', '────')
        a.send('/')
        a.wait('/status', '/help', 'Tab complete')
        a.send('sta\t')
        a.wait('  /status', absent=('Tab complete',))
        a.send('\r')
        a.wait('2 connected')
        a.send('\x1b')
        a.wait(absent=('connected',))
        a.send('alpha')
        b.send('beta')
        a.wait('  alpha')
        b.wait('  beta')
        for expected, old in [(other, MODEL), (MODEL, other)]:
            a.send('\x10')
            for view in a, b:
                view.wait(expected, 'low', absent=(old, 'Tab complete'))
            assert '  alpha' in a.screen.text() and '  beta' in b.screen.text()
        colors = set()
        for level in ['high', 'persistent', 'low']:
            a.seen = b''
            b.send('\x1b[Z')
            for view in a, b:
                view.wait(' · ' + level)
            # Both rules change together. The corresponding footer label is subdued.
            label = re.findall(rb'\x1b\[([0-9;]+)m' + level.encode(), a.seen)[-1]
            rules = re.findall(rb'\x1b\[([0-9;]+)m' + '────'.encode(), a.seen)
            assert len(rules) == 2 and rules[0] == rules[1] != label, (rules, label)
            colors.add((rules[0], label))
        assert len({rule for rule, _ in colors}) == len({label for _, label in colors}) == 3
        a.send('\x15/model\r')
        a.wait(MODEL, other, 'current')
        a.send('\x1b[B\r')
        for view in a, b:
            view.wait(other, absent=(MODEL, 'Tab complete'))
        assert '  beta' in b.screen.text() and not h.requests
        assert not h.run('history', sid)['turns']
        tools.MODEL = other
        h.script = ['second-model']
        b.send('\r')
        for view in a, b:
            view.wait('second-model', absent=('Working', '1 turn'))
        assert h.requests[-1]['model'] == other and h.requests[-1]['reasoning_effort'] == 'low'
        a.detach()
        b.detach()
    finally:
        tools.MODEL = MODEL
        a.close()
        b.close()
    print('PASS: slash completion, direct Ctrl+P wrap, /model picker, Shift+Tab colors, shared selection and local drafts')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-keys-') as tmp, Harness(tmp) as harness:
        check(harness)
