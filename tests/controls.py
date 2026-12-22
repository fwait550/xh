"""Exercise actual terminal keys, colors and two clients against a loopback model."""
import tempfile
import re
from models import configure
from terminal import Terminal
from tools import Harness, MODEL, OTHER


def check(h):
    configure(h)
    sid = h.run('new', '--tools', 'read')['session']
    other = OTHER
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
        a.send('\x1b[100;6u\x1b[99;6u\x1b[117;6u\x1b[13;6u\x1b[13:13;6u')
        a.send('\x1b[B\r')
        for view in a, b:
            view.wait(other, absent=(MODEL, 'Tab complete'))
        assert '  beta' in b.screen.text() and not h.requests
        assert not h.run('history', sid)['turns']
        h.models = {other}
        h.script = ['second-model']
        b.send('\r')
        for view in a, b:
            view.wait_status(None, 'second-model', absent=('1 turn',))
        assert h.requests[-1]['model'] == other and h.requests[-1]['reasoning_effort'] == 'low'
        a.detach()
        b.detach()
    finally:
        h.models = {MODEL}
        a.close()
        b.close()
    print('PASS: slash completion, direct Ctrl+P wrap, /model picker, Shift+Tab colors, shared selection and local drafts')


def check_newlines(h, raw):
    env = dict(h.env)
    if raw:
        env['SSH_TTY'] = '/dev/pts/test'
    sid = h.run('new')['session']
    v = Terminal(env, 'attach', sid)
    try:
        v.wait(MODEL, '────')
        assert b'\x1b[>3u' in v.seen, 'request distinct modified keys and repeat events'
        h.script = ['multiline-ok']
        v.send('first行\x1b[D\x1b[13;2u第二\x1b[F\x0athird')
        v.wait('  first\n  第二行\n  third')
        assert not h.requests and not h.run('history', sid)['turns']
        v.send('\r')
        v.wait_status(None, 'multiline-ok')
        assert h.requests[-1]['messages'][-1]['content'] == 'first\n第二行\nthird'
        v.send('/st\x1b[13;2unext')
        v.wait('  /st\n  next', absent=('connected', 'Tab complete'))
        assert len(h.requests) == 1
        v.detach()
        assert b'\x1b[<1u' in v.seen, 'restore terminal keyboard mode'
    finally:
        v.close()
    print('PASS: Shift+Enter and Ctrl+J edit multiline drafts', 'raw' if raw else 'local')


def check_ctrl_c(h, raw):
    env = dict(h.env, SSH_TTY='/dev/pts/test') if raw else h.env
    sid = h.run('new')['session']
    a, b = (Terminal(env, 'attach', sid) for _ in range(2))
    hint = 'Press Ctrl+C again to exit'

    def hold(body):
        h.started.set()
        assert h.release.wait(15)
        return 'task-reply'

    try:
        for view in (a, b):
            view.wait(MODEL, '────')
        h.script = hold
        b.send('running-task\r')
        assert h.started.wait(5)
        a.wait_status('Working', 'running-task')
        a.send('keep-shift\x1b[99;6u!\x1b[99:67;6u?')
        a.wait_status('Working', '  keep-shift!?')
        a.send('\x03')
        a.wait_status('Working', 'running-task', absent=('  keep-shift!?', hint))
        a.send('\x1b[99;5u')
        a.wait_status('Working', hint)
        a.wait_status('Working', absent=(hint,))
        a.send('\x03')
        a.wait_status('Working', hint)
        a.send('draft')
        a.wait_status('Working', '  draft', absent=(hint,))
        a.send('\x1b[99;5u')
        a.wait_status('Working', absent=('  draft', hint))
        a.send('\x03')
        a.wait_status('Working', hint)
        a.send('\x1b[99;5u')
        a.wait('Detached.')
        assert a.process.wait(timeout=3) == 0
        a.check_restored()
        b.send('/status\r')
        b.wait_status('Working', '1 connected', 'running-task')
        h.release.set()
        b.wait_status(None, 'task-reply')
        turn, = h.run('history', sid)['turns']
        assert turn['status'] == 'completed' and turn['output'] == 'task-reply'
        b.detach()
    finally:
        h.release.set()
        a.close()
        b.close()
    print('PASS: Ctrl+C clears or detaches one viewer without cancelling work', 'raw' if raw else 'local')


def check_modified_shortcuts(h, raw):
    configure(h)
    env = dict(h.env)
    if raw:
        env['SSH_TTY'] = '/dev/pts/test'
    sid = h.run('new')['session']
    v = Terminal(env, 'attach', sid)
    try:
        v.wait(MODEL, '────')
        h.script = ['accepted']
        v.send('keep')
        v.wait('  keep')
        v.send('\x1b[111;6u\x1b[111:79;6u\x1b[79;5u'
              '\x1b[117;6u\x1b[117:85;6u'
              '\x1b[100;6u\x1b[100:68;6u'
              '\x1b[13;6u\x1b[13:13;6u'
              '\x1b[106;6u\x1b[106:74;6u')
        v.wait('  keep', absent=('Detached.',))
        assert v.process.poll() is None
        assert not h.requests and not h.run('history', sid)['turns']
        v.send('\x15')
        v.wait(absent=('  keep',))
        v.send('answer\r')
        v.wait_status(None, 'accepted')
        assert h.requests[-1]['messages'][-1]['content'] == 'answer'
        v.detach()
    finally:
        v.close()
    print('PASS: Ctrl+Shift shortcuts do not clear, detach or submit', 'raw' if raw else 'local')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-keys-') as tmp, Harness(tmp) as harness:
        check(harness)
    for raw in (False, True):
        with tempfile.TemporaryDirectory(prefix='xh-lines-') as tmp, Harness(tmp) as harness:
            check_newlines(harness, raw)
        with tempfile.TemporaryDirectory(prefix='xh-interrupt-') as tmp, Harness(tmp) as harness:
            check_ctrl_c(harness, raw)
        with tempfile.TemporaryDirectory(prefix='xh-shift-') as tmp, Harness(tmp) as harness:
            check_modified_shortcuts(harness, raw)
