"""Named workers reuse isolated history, overlap the parent and report late results."""
import tempfile
import threading
from models import configure
from terminal import Terminal
from tools import Harness, MODEL, names, results, delegate, can_delegate


def send(name, text):
    return delegate(action='message', name=name, message=text)


def child(body):
    if can_delegate(body):
        return False
    assert body['model'] == MODEL and body['reasoning_effort'] == 'persistent'
    assert names(body) == {'read'}
    return True


def reuse(h):
    sid = h.run('new', '--tools', 'read')['session']
    h.script = ['main-only', 'rose', 'blue', 'rose again', 'new-context']
    for text in ['main-question', '/agent a first', '/agent b second']:
        h.run('ask', '--session', sid, text)
    h.run('server', 'stop')
    h.run('ask', '--session', sid, '/agent a follow')
    prior = h.requests[-1]
    assert child(prior) and 'rose' in str(prior) and 'first' in str(prior)
    assert all(tag not in str(prior) for tag in ('blue', 'main-only', 'main-question'))
    viewer = Terminal(h.env, 'attach', sid)
    try:
        viewer.wait('rose again')
        viewer.send('/agents\r')
        viewer.wait('Agents 3', 'idle')
        viewer.send('\x1b')
        viewer.wait(absent=('Agents 3',))
        viewer.send('/close a\r')
        viewer.wait('────', absent=('Agents 3',))
        viewer.detach()
    finally:
        viewer.close()
    h.run('ask', '--session', sid, '/agent a fresh')
    assert 'rose' not in str(h.requests[-1])


def simultaneous(h):
    count = 10
    barrier = threading.Barrier(count + 1)
    parent = []

    def respond(body):
        if child(body):
            task = body['messages'][-1]['content']
            barrier.wait(timeout=6)
            return 'report-' + task
        parent.append(body)
        if len(parent) == 1:
            return [send(f'worker{i}', f'task{i}') for i in range(count)]
        if len(parent) == 2:
            # No child can finish until the parent sends its next request.
            barrier.wait(timeout=6)
            return [delegate(action='wait', name=f'worker{i}') for i in range(count)]
        assert all(f'report-task{i}' in str(body['messages']) for i in range(count))
        return 'combined'

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'parallel investigations')['turn']
    assert turn['output'] == 'combined' and len(parent) == 3
    assert len(turn['tools']) == 2 * count and all(s['status'] == 'done' for s in turn['tools'])


def asynchronous(h):
    release = threading.Event()
    parent = []

    def respond(body):
        if child(body):
            task = body['messages'][-1]['content']
            if task == 'first':
                assert release.wait(5)
                return 'earlier-result'
            assert task == 'second' and 'earlier-result' in str(body['messages'])
            return 'late-result'
        parent.append(body)
        if len(parent) == 1:
            return [send('reader', 'first'), send('reader', 'second'), delegate(action='status')]
        if len(parent) == 2:
            assert '"queued":1' in results(body)[-1]
            release.set()
            return 'own work'
        if 'late-result' not in str(body['messages']):
            return [delegate(action='wait')]
        return 'combined'

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'coordinate')['turn']
    assert turn['output'] == 'own work\ncombined'


def stop(h):
    blocked, release = threading.Event(), threading.Event()
    parent = []

    def respond(body):
        if child(body):
            if body['messages'][-1]['content'] == 'blocked':
                blocked.set()
                assert release.wait(8)
                return 'obsolete-result'
            assert 'blocked' not in str(body['messages'])
            return 'new-result'
        parent.append(body)
        if len(parent) == 1:
            return [send('worker', 'blocked')]
        if len(parent) == 2:
            assert blocked.wait(4)
            return [delegate(action='stop', name='worker'), send('worker', 'again')]
        if len(parent) == 3:
            return [delegate(action='wait', name='worker')]
        assert 'new-result' in str(body['messages']) and 'obsolete-result' not in str(body['messages'])
        return 'stopped'

    h.script = respond
    try:
        assert h.run('ask', '--tools', 'read', 'interrupt')['turn']['output'] == 'stopped'
    finally:
        release.set()


def mode_changes(h):
    sid = h.run('new', '--mode', 'full')['session']
    h.script = ['remember-this']
    h.run('ask', '--session', sid, '/agent other original')
    assert names(h.requests[-1]) == {'read', 'edit', 'shell'}
    h.run('server', 'stop')
    viewer = Terminal(h.env, 'attach', sid)
    try:
        viewer.wait('remember-this')
        for mode, expected in [('read', {'read'}), ('edit', {'read', 'edit'}),
                               ('full', {'read', 'edit', 'shell'})]:
            viewer.send(f'/mode {mode}\r')
            viewer.wait(f'Mode · {mode}')
            h.script = ['reply-' + mode]
            h.run('ask', '--session', sid, '/agent other next-' + mode)
            assert names(h.requests[-1]) == expected and not can_delegate(h.requests[-1])
            assert 'remember-this' in str(h.requests[-1]['messages'])
        viewer.detach()
    finally:
        viewer.close()


def inheritance(h):
    (h.root / 'notes.txt').write_text('note-visible')
    agents = h.root / '.xh' / 'agents'
    agents.mkdir(parents=True)
    (agents / 'inspector.md').write_text(
        '---\ndescription: Read-only inspector\ntools: [read]\nmcp_servers: []\n---\n'
        'inspector-body-marker\n'
    )

    def run(mode, name, child_calls, profile=None):
        parent = []
        def respond(body):
            if not can_delegate(body):
                return child_calls if body['messages'][-1]['role'] == 'user' else 'child-done'
            parent.append(body)
            if len(parent) == 1:
                options = dict(action='message', name=name, message='role-task')
                if profile:
                    options['profile'] = profile
                return [delegate(**options)]
            if len(parent) == 2:
                return [delegate(action='wait', name=name)]
            return 'main-done'
        start = len(h.requests)
        h.script = respond
        reply = h.run('ask', '--mode', mode, 'role check')
        assert reply['turn']['output'] == 'main-done'
        kids = [r for r in h.requests[start:] if not can_delegate(r)]
        assert len(kids) == 2
        return kids

    kids = run('read', 'reader', [('read', {'path': 'notes.txt'}),
                                  ('edit', {'path': 'read-write.txt', 'content': 'bad'})])
    res = results(kids[1])
    assert names(kids[0]) == {'read'} and not can_delegate(kids[0])
    assert 'note-visible' in res[0] and res[1].startswith('Tool error')
    assert not (h.root / 'read-write.txt').exists()

    kids = run('edit', 'editor', [('edit', {'path': 'edit-child.txt', 'content': 'edit-value'}),
                                  ('shell', {'command': 'touch edit-shell'})])
    res = results(kids[1])
    assert names(kids[0]) == {'read', 'edit'} and not can_delegate(kids[0])
    assert res[0].startswith('Wrote') and res[1].startswith('Tool error')
    assert (h.root / 'edit-child.txt').read_text() == 'edit-value'
    assert not (h.root / 'edit-shell').exists()

    kids = run('full', 'fuller', [('edit', {'path': 'full-child.txt', 'content': 'full-edit'}),
                                  ('shell', {'command': 'printf full-shell > full-shell.txt'})])
    assert names(kids[0]) == {'read', 'edit', 'shell'} and not can_delegate(kids[0])
    assert (h.root / 'full-child.txt').read_text() == 'full-edit'
    assert (h.root / 'full-shell.txt').read_text() == 'full-shell'

    kids = run('full', 'scout', [('read', {'path': 'notes.txt'}),
                                 ('edit', {'path': 'inspector-edit', 'content': 'no'}),
                                 ('shell', {'command': 'touch inspector-shell'})],
               profile='inspector')
    res = results(kids[1])
    assert names(kids[0]) == {'read'} and not can_delegate(kids[0])
    assert 'note-visible' in res[0] and all(r.startswith('Tool error') for r in res[1:])
    assert 'inspector-body-marker' in str(kids[0]['messages'][0])
    assert not (h.root / 'inspector-edit').exists() and not (h.root / 'inspector-shell').exists()
    print('PASS: subagent mode inheritance, editable/shell roles, role narrowing and no recursion')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-workers-') as tmp, Harness(tmp) as harness:
        configure(harness)
        reuse(harness)
        simultaneous(harness)
        asynchronous(harness)
        stop(harness)
        mode_changes(harness)
        inheritance(harness)
        print('PASS: 10 parallel workers, parent overlap, FIFO, late reports, restart, stop and close')
