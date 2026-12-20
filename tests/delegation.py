"""Named workers reuse isolated history, overlap the parent and report late results."""
import tempfile
import threading
from models import configure
from terminal import Terminal
from tools import Harness, MODEL, names, results


def send(name, text):
    return ('subagent', {'action': 'message', 'agent': name, 'message': text})


def child(body):
    if 'subagent' in names(body):
        return False
    assert body['model'] == MODEL and body['reasoning_effort'] == 'persistent'
    assert 'read_file' in names(body) and not names(body) & {'write_file', 'edit_file', 'shell'}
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
        viewer.wait('idle · default')
        viewer.send('\x15/close a\r')
        viewer.wait('Type a message', absent=('idle · default',))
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
            return [('subagent', {'action': 'wait', 'agent': f'worker{i}'}) for i in range(count)]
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
            return [send('reader', 'first'), send('reader', 'second'), ('subagent', {'action': 'status'})]
        if len(parent) == 2:
            assert '"queued":1' in results(body)[-1]
            release.set()
            return 'own work'
        if 'late-result' not in str(body['messages']):
            return [('subagent', {'action': 'wait'})]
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
            return [('subagent', {'action': 'stop', 'agent': 'worker'}), send('worker', 'again')]
        if len(parent) == 3:
            return [('subagent', {'action': 'wait', 'agent': 'worker'})]
        assert 'new-result' in str(body['messages']) and 'obsolete-result' not in str(body['messages'])
        return 'stopped'

    h.script = respond
    try:
        assert h.run('ask', '--tools', 'read', 'interrupt')['turn']['output'] == 'stopped'
    finally:
        release.set()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-workers-') as tmp, Harness(tmp) as harness:
        configure(harness)
        reuse(harness)
        simultaneous(harness)
        asynchronous(harness)
        stop(harness)
        print('PASS: 10 parallel workers, parent overlap, FIFO, late reports, restart, stop and close')
