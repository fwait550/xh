"""Named workers reuse isolated history, overlap the parent and report late results."""
import tempfile
import threading
from models import configure
from terminal import Terminal
from tools import EDIT_TOOLS, FULL_TOOLS, READ_TOOLS, Harness, MODEL, names, results, delegate, can_delegate


def send(name, text):
    return delegate(action='message', name=name, message=text)


def child(body):
    if can_delegate(body):
        return False
    assert body['model'] == MODEL and body['reasoning_effort'] == 'persistent'
    assert names(body) == READ_TOOLS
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
        viewer.wait('Agents 3', 'completed', 'follow', 'second')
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
            # 'blocked' is also a valid message kind in the worker instructions.
            assert all(m.get('content') != 'blocked' for m in body['messages'] if m['role'] == 'user')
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
    assert names(h.requests[-1]) == FULL_TOOLS
    h.run('server', 'stop')
    viewer = Terminal(h.env, 'attach', sid)
    try:
        viewer.wait('remember-this')
        for mode, expected in [('read', READ_TOOLS), ('edit', EDIT_TOOLS), ('full', FULL_TOOLS)]:
            viewer.send(f'/mode {mode}\r')
            viewer.wait(f'Mode · {mode}')
            h.script = ['reply-' + mode]
            h.run('ask', '--session', sid, '/agent other next-' + mode)
            viewer.wait_status(None, 'reply-' + mode)
            assert names(h.requests[-1]) == expected and not can_delegate(h.requests[-1])
            assert 'remember-this' in str(h.requests[-1]['messages'])
            if mode == 'read':
                h.script = ['read-only']
                h.run('ask', '--session', sid, '/agent restricted inspect')
                viewer.wait_status(None, 'read-only')
        # A worker first created under read must keep that ceiling in full.
        h.script = [[('write', {'path': 'never', 'content': 'denied'}),
                     ('edit', {'path': 'never', 'old_string': 'a', 'new_string': 'b'}),
                     ('write', {'files': [
                         {'path': 'never-a', 'content': 'denied'},
                         {'path': 'never-b', 'content': 'denied'}]}),
                     ('edit', {'files': [
                         {'path': 'never', 'edits': [
                             {'old_string': 'a', 'new_string': 'b'}]},
                         {'path': 'never-b', 'edits': [
                             {'old_string': 'a', 'new_string': 'b'}]}]}),
                     ('shell', {'command': 'touch never'})], 'still read-only']
        h.run('ask', '--session', sid, '/agent restricted check access')
        assert names(h.requests[-1]) == READ_TOOLS
        assert all('not enabled' in item for item in results(h.requests[-1]))
        assert not (h.root / 'never').exists()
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
        for request in (parent[0], kids[0]):
            system = request['messages'][0]['content']
            for tool in ('read', 'grep', 'glob', 'stat', 'edit', 'write', 'shell'):
                assert (f'Use {tool} ' in system) == (tool in names(request)), (tool, names(request))
            assert ('files: [{path, edits}]' in system) == ('edit' in names(request))
            assert ('files: [{path, content}]' in system) == ('write' in names(request))
            assert ('for_edit=true' in system) == ({'read', 'edit'} <= names(request))
            assert ('grep to locate relevant lines' in system) == ({'read', 'grep'} <= names(request))
            assert ('apply and verify the change promptly' in system) == ({'read', 'edit'} <= names(request))
            assert ('Start with read' not in system)
            assert ('only when you need a directory listing' in system) == ('read' in names(request))
            assert ('first tool batch' not in system)
            assert ('standalone subagent tool' in system) == can_delegate(request)
            assert ('Prefer a configured profile' in system) == can_delegate(request)
            assert ('Handle simple queries and small tasks directly' in system) == can_delegate(request)
            assert ('Follow explicit delegation requirements' in system) == can_delegate(request)
            assert ('Prefer synchronous' in system) == can_delegate(request)
            assert ('request rework from the same worker' in system) == can_delegate(request)
            assert ('Use wait only when you have no independent work' in system) == can_delegate(request)
            assert ('Review actual changes yourself' in system) == can_delegate(request)
            assert ('never treat a subagent report as acceptance' in system) == can_delegate(request)
            if 'shell' in names(request):
                assert 'instead of shell commands' in system
        return kids

    kids = run('read', 'reader', [
        ('read', {'path': 'notes.txt'}),
        ('stat', {'path': 'notes.txt'}),
        ('write', {'path': 'read-write.txt', 'content': 'bad'}),
        ('write', {'files': [{'path': 'read-batch-a.txt', 'content': 'bad'},
                             {'path': 'read-batch-b.txt', 'content': 'bad'}]}),
        ('edit', {'path': 'notes.txt', 'old_string': 'note-visible', 'new_string': 'bad'}),
        ('edit', {'files': [
            {'path': 'notes.txt', 'edits': [
                {'old_string': 'note-visible', 'new_string': 'bad'}]},
            {'path': 'read-edit-b.txt', 'edits': [
                {'old_string': 'x', 'new_string': 'bad'}]}]}),
    ])
    res = results(kids[1])
    assert names(kids[0]) == READ_TOOLS and not can_delegate(kids[0])
    assert 'note-visible' in res[0] and '"kind":' in res[1] and all(
        r.startswith('Tool error') for r in res[2:])
    assert len(res) == 6, res
    for absent in ('read-write.txt', 'read-batch-a.txt', 'read-batch-b.txt', 'read-edit-b.txt'):
        assert not (h.root / absent).exists()
    assert (h.root / 'notes.txt').read_text() == 'note-visible'

    kids = run('edit', 'editor', [
        ('write', {'files': [{'path': 'edit-child.txt', 'content': 'edit-value'},
                             {'path': 'edit-batch.txt', 'content': 'batch-value'}]}),
        ('edit', {'files': [
            {'path': 'edit-child.txt', 'edits': [
                {'old_string': 'edit-value', 'new_string': 'edit-edited'}]},
            {'path': 'edit-batch.txt', 'edits': [
                {'old_string': 'batch-value', 'new_string': 'batch-edited'}]}]}),
        ('shell', {'command': 'touch edit-shell'}),
    ])
    res = results(kids[1])
    assert names(kids[0]) == EDIT_TOOLS and not can_delegate(kids[0])
    assert res[0].startswith('Wrote') and res[1].startswith('Wrote'), res
    assert res[2].startswith('Tool error'), res
    assert (h.root / 'edit-child.txt').read_text() == 'edit-edited'
    assert (h.root / 'edit-batch.txt').read_text() == 'batch-edited'
    assert not (h.root / 'edit-shell').exists()

    kids = run('full', 'fuller', [
        ('write', {'path': 'full-child.txt', 'content': 'alpha\nbeta\nalpha\n'}),
        ('edit', {'path': 'full-child.txt', 'old_string': 'alpha', 'new_string': 'ALPHA',
                  'replace_all': True}),
        ('edit', {'path': 'full-child.txt', 'edits': [
            {'old_string': 'beta', 'new_string': 'BETA'},
            {'old_string': 'ALPHA', 'new_string': 'omega', 'replace_all': True}]}),
        ('shell', {'command': 'printf full-shell > full-shell.txt'})])
    res = results(kids[1])
    assert names(kids[0]) == FULL_TOOLS and not can_delegate(kids[0])
    assert res[0].startswith('Wrote') and all(not r.startswith('Tool error') for r in res[1:3])
    assert (h.root / 'full-child.txt').read_text() == 'omega\nBETA\nomega\n'
    assert (h.root / 'full-shell.txt').read_text() == 'full-shell'

    kids = run('full', 'scout', [('read', {'path': 'notes.txt'}),
                                 ('grep', {'pattern': 'note-visible'}),
                                 ('glob', {'pattern': '*.txt'}),
                                 ('write', {'path': 'inspector-write', 'content': 'no'}),
                                 ('edit', {'path': 'notes.txt', 'old_string': 'note-visible',
                                           'new_string': 'no'}),
                                 ('shell', {'command': 'touch inspector-shell'})],
               profile='inspector')
    res = results(kids[1])
    assert names(kids[0]) == {'read'} and not can_delegate(kids[0])
    assert 'note-visible' in res[0] and all(r.startswith('Tool error') for r in res[1:])
    assert 'inspector-body-marker' in str(kids[0]['messages'][0])
    assert (h.root / 'notes.txt').read_text() == 'note-visible'
    assert not (h.root / 'inspector-write').exists() and not (h.root / 'inspector-shell').exists()
    (agents / 'patcher.md').write_text(
        '---\ndescription: Patch existing files\ntools: [read, grep, glob, edit]\nmcp_servers: []\n---\n'
        'Keep changes small.\n'
    )
    kids = run('full', 'patch', [('glob', {'pattern': 'notes.*'}),
                                 ('grep', {'pattern': 'note-visible', 'include': '*.txt'}),
                                 ('read', {'path': 'notes.txt'}),
                                 ('edit', {'path': 'notes.txt', 'old_string': 'visible', 'new_string': 'updated'}),
                                 ('write', {'path': 'notes.txt', 'content': 'overwritten'}),
                                 ('shell', {'command': 'touch patcher-shell'})], profile='patcher')
    res = results(kids[1])
    assert names(kids[0]) == {'read', 'grep', 'glob', 'edit'}
    assert 'notes.txt' in res[0] and 'notes.txt:1:note-visible' in res[1] and 'note-visible' in res[2]
    assert res[3].startswith('Wrote') and all('not enabled' in s for s in res[4:])
    assert (h.root / 'notes.txt').read_text() == 'note-updated' and not (h.root / 'patcher-shell').exists()
    print('PASS: subagent mode inheritance, targeted changes without write or shell, role narrowing and no recursion')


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
