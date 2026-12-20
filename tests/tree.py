"""Navigate user, assistant and tool nodes without mutating old turns."""
import tempfile
from models import request
from tools import Harness
from terminal import Terminal


def check(h):
    sid = h.run('new', '--tools', 'read')['session']
    (h.root / 'sample').write_text('file marker')
    h.script = ['first reply', [('read', {'path': 'sample'})], 'reply to discard', 'last reply']
    for token in ('alpha', 'beta', 'gamma'):
        h.run('ask', '--session', sid, '--request-id', token, token + ' question')

    def tree():
        return request(h, op='tree', session=sid)

    def jump(node, seq):
        return request(h, op='navigate', session=sid, target=node, seq=seq)

    graph = tree()
    assert graph['type'] == 'tree', graph
    assert [n['kind'] for n in graph['nodes']] == ['user', 'assistant', 'user', 'tool', 'assistant', 'user', 'assistant']
    tool = graph['nodes'][3]
    assert 'read' in tool['label']
    v = Terminal(h.env, 'attach', sid)
    try:
        v.wait('last reply')
        assert jump(tool['id'], graph['seq'])['type'] == 'navigated'
        v.wait('read · done', absent=('last reply', 'reply to discard'))
        assert jump(graph['active'], graph['seq'])['type'] == 'error'
        h.script = ['different reply']
        h.run('ask', '--session', sid, '--request-id', 'delta', 'branch question')
        v.wait('different reply', absent=('last reply', 'reply to discard'))
        assert 'reply to discard' not in str(h.requests[-1]) and 'gamma question' not in str(h.requests[-1])
        assert 'first reply' in str(h.requests[-1])
        graph2 = tree()
        assert sum(n['parent'] == tool['id'] for n in graph2['nodes']) == 2
        assert [t['id'] for t in h.run('history', sid)['turns']] == ['alpha', 'beta', 'delta']
        v.send('/tree\r')
        v.wait('Session tree', 'branch question', 'last reply', 'read', '├', '└')
        v.send('last reply\r')
        v.wait('last reply', 'Type a message', absent=('different reply', 'Session tree'))
        assert len(h.requests) == 5
        v.send('/tree\rbeta question\r')
        v.wait('› beta question', 'first reply', absent=('last reply', 'Session tree'))
        v.send('\x15/tree\rread\r')
        v.wait('read · done', 'Type a message', absent=('Session tree', 'last reply'))
        v.detach()
    finally:
        v.close()
    h.run('server', 'stop')
    assert [t['id'] for t in h.run('history', sid)['turns']] == ['alpha', 'beta']
    final = tree()
    assert len(final['nodes']) == 9 and final['active'] == tool['id']
    assert jump(graph['active'], final['seq'])['type'] == 'navigated'
    assert h.run('history', sid)['turns'][-1]['output'] == 'last reply'
    assert len(h.requests) == 5
    print('PASS: tree, tool selection, branches, stale cursor, preserved history, user restore, restart')


def multiple_tools(h):
    sid = h.run('new', '--tools', 'read')['session']
    for name in ('first', 'second'):
        (h.root / name).write_text(f'result-{name}')
    h.script = [[('read', {'path': name}) for name in ('first', 'second')], 'old-answer', 'new-answer']
    v = Terminal(h.env, 'attach', sid)
    try:
        v.wait('Type a message')
        v.send('inspect\r')
        v.wait('old-answer', absent=('Running',))
        v.send('\x0f')
        v.wait('result-first', 'result-second')
        # Two distinct Esc events. Adjacent raw ESC bytes encode one key in crossterm.
        v.send('\x1b[27u\x1b[27u')
        v.wait('Session tree', '[tool]', 'first', 'second')
        v.send('\x1b[A\x1b[A\r')
        v.wait('result-first', absent=('result-second', 'Session tree', 'old-answer'))
        v.send('continue\r')
        v.wait('new-answer')
        history = str(h.requests[-1])
        assert 'result-first' in history and 'result-second' not in history and 'old-answer' not in history
        v.send('/tree\rold-answer\r')
        v.wait('result-second', 'old-answer', absent=('new-answer', 'Session tree'))
        v.detach()
    finally:
        v.close()
    for path in h.profile.glob('sessions.sqlite3*'):
        data = path.read_bytes()
        assert b'result-first' not in data and b'result-second' not in data
    print('PASS: selecting one of multiple adjacent tools includes only its own temporary result')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-tree-') as tmp, Harness(tmp) as harness:
        check(harness)
        multiple_tools(harness)
