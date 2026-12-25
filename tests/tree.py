"""Navigate user, assistant and tool nodes without mutating old turns."""
import json
import sqlite3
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
    ordinary = [n for n in graph['nodes'] if n['kind'] != 'thinking']
    assert [n['kind'] for n in ordinary] == ['user', 'assistant', 'user', 'tool', 'assistant', 'user', 'assistant']
    thought = next(n for n in graph['nodes'] if n['kind'] == 'thinking')
    assert jump(thought['id'], graph['seq'])['type'] == 'error'
    tool = ordinary[3]
    assert 'read' in tool['label']
    v = Terminal(h.env, 'attach', sid)
    try:
        v.wait('last reply')
        assert jump(tool['id'], graph['seq'])['type'] == 'navigated'
        v.wait('read sample', absent=('last reply', 'reply to discard'))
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
        v.wait('last reply', '────', absent=('different reply', 'Session tree'))
        assert len(h.requests) == 5
        v.send('/tree\rbeta question\r')
        v.wait('  beta question', 'first reply', absent=('last reply', 'Session tree'))
        v.send('\x15/tree\rread\r')
        v.wait('read sample', '────', absent=('Session tree', 'last reply'))
        v.detach()
    finally:
        v.close()
    h.run('server', 'stop')
    assert [t['id'] for t in h.run('history', sid)['turns']] == ['alpha', 'beta']
    final = tree()
    assert len([n for n in final['nodes'] if n['kind'] != 'thinking']) == 9 and final['active'] == tool['id']
    assert thought in final['nodes']
    assert jump(graph['active'], final['seq'])['type'] == 'navigated'
    assert h.run('history', sid)['turns'][-1]['output'] == 'last reply'
    assert len(h.requests) == 5
    print('PASS: tree, tool selection, branches, stale cursor, preserved history, user restore, restart')


def multiple_tools(h):
    sid = h.run('new', '--tools', 'read')['session']
    for name in ('first', 'second'):
        (h.root / name).write_text(f'result-{name}')
    h.script = [[('read', {'path': name}) for name in ('first', 'second')], 'old-answer', 'new-answer']
    v = Terminal(h.env, 'attach', sid, size=(36, 120))
    try:
        v.wait('────')
        v.send('inspect\r')
        v.wait_status(None, 'old-answer')
        v.send('\x0f')
        v.wait('result-first', 'result-second')
        # Two distinct Esc events. Adjacent raw ESC bytes encode one key in crossterm.
        v.send('\x1b[27u\x1b[27u')
        v.wait('Session tree', '[tool]', 'first', 'second')
        v.send('\x1b[A\x1b[A\r')
        v.wait('result-first', absent=('result-second', 'Session tree', 'old-answer'))
        v.send('continue\r')
        v.wait_status(None, 'new-answer')
        history = str(h.requests[-1])
        assert 'result-first' in history and 'result-second' not in history and 'old-answer' not in history
        v.send('/tree\rold-answer\r')
        v.wait('result-second', 'old-answer', absent=('new-answer', 'Session tree'))
        v.detach()
    finally:
        v.close()
    assert not list(h.profile.glob('previews.sqlite3*'))
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        for row in db.execute(
            "SELECT prompt, output, coalesce(error, ''), tools FROM turns WHERE session=?",
            (sid,),
        ):
            text = json.dumps(row)
            assert 'result-first' not in text and 'result-second' not in text, text
        for (payload,) in db.execute('SELECT payload FROM events WHERE session=?', (sid,)):
            assert 'result-first' not in payload and 'result-second' not in payload, payload
    print('PASS: selecting one of multiple adjacent tools includes only its own temporary result')


def old_worker_fork(h):
    sid = h.run('new', '--tools', 'read')['session']
    h.script = ['parent result', 'fork result']
    for turn in ('start', 'fork'):
        h.run('ask', '--session', sid, '--request-id', turn, turn)
    h.run('server', 'stop')
    # Recreate the history shape from before workers had their own transcripts.
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        steps = [{'index': 0, 'name': 'read', 'status': 'done', 'agent': 'delegate'},
                 {'index': 1, 'name': 'read', 'status': 'done', 'agent': {'worker': 'checker'}}]
        db.execute('UPDATE turns SET tools=? WHERE session=? AND id=?', (json.dumps(steps), sid, 'start'))
        db.executemany('INSERT INTO parents VALUES (?,?,?)', [(sid, 'start', ''), (sid, 'fork', 'start:t1')])
        db.execute('INSERT INTO heads VALUES (?,?)', (sid, 'fork:a'))
    assert h.run('history', sid)['turns'][-1]['output'] == 'fork result'
    graph = request(h, op='tree', session=sid)
    parents = {n['id']: n['parent'] for n in graph['nodes']}
    assert 'start:t1' not in parents and parents['fork:u'] == parents['start:a'] == 'start:t0'
    assert request(h, op='navigate', session=sid, seq=graph['seq'], target='start:a')['type'] == 'navigated'
    assert h.run('history', sid)['turns'][-1]['output'] == 'parent result'
    print('PASS: existing forks remain reachable without showing internal worker steps')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-tree-') as tmp, Harness(tmp) as harness:
        check(harness)
        multiple_tools(harness)
        old_worker_fork(harness)
