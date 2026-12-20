"""Parent read.agent steer reaches only the active async child attempt at safe boundaries."""
import tempfile
import threading
from tools import Harness, results, delegate, can_delegate


def send(name, text):
    return delegate(action='message', name=name, message=text)


def steer(name, text):
    return delegate(action='steer', name=name, message=text)


def boundary_and_no_replay(h):
    h.requests.clear()
    h.root.joinpath('note.txt').write_text('note-marker')
    parent_requests, child_requests = [], []
    child_inflight = threading.Event()
    steer_acked = threading.Event()

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('worker', 'task-one')]
            if n == 2:
                assert child_inflight.wait(6), 'child request was not in flight'
                return [steer('worker', 'steer-one'), steer('worker', 'steer-two')]
            if n == 3:
                items = results(body)
                assert sum('Sent steering to worker.' in item for item in items) == 2, items
                steer_acked.set()
                return [delegate(action='wait', name='worker')]
            if n == 4:
                last = body['messages'][-1]['content']
                assert last.startswith('Report from worker'), last
                assert 'steered-final-marker' in last, last
                return 'parent-done'
            raise AssertionError('unexpected parent request')
        child_requests.append(body)
        n = len(child_requests)
        messages = body['messages']
        if n == 1:
            assert messages[-1]['content'] == 'task-one'
            return [('read', {'path': 'note.txt'})]
        if n == 2:
            items = results(body)
            assert len(items) == 1 and 'note-marker' in items[0], items
            child_inflight.set()
            assert steer_acked.wait(6), 'parent did not receive steering acknowledgement'
            return 'premature-final-marker'
        if n == 3:
            items = results(body)
            calls = [c for m in messages for c in m.get('tool_calls', [])]
            assert len(calls) == 1 and len(items) == 1, (calls, items)
            assert 'note-marker' in items[0]
            idx_tool = next(i for i, m in enumerate(messages) if m['role'] == 'tool')
            idx_draft = next(i for i, m in enumerate(messages)
                             if m['role'] == 'assistant' and 'premature-final-marker' in str(m.get('content')))
            idx_one = next(i for i, m in enumerate(messages)
                           if m['role'] == 'user' and 'steer-one' in str(m.get('content')))
            idx_two = next(i for i, m in enumerate(messages)
                           if m['role'] == 'user' and 'steer-two' in str(m.get('content')))
            assert idx_tool < idx_draft < idx_one < idx_two, (idx_tool, idx_draft, idx_one, idx_two)
            assert 'Parent steering update' in messages[idx_one]['content']
            assert 'Parent steering update' in messages[idx_two]['content']
            return 'steered-final-marker'
        raise AssertionError('unexpected child request')

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'start')['turn']
    assert turn['output'] == 'parent-done', turn
    assert len(parent_requests) == 4 and len(child_requests) == 3
    assert all('premature-final-marker' not in str(r['messages']) for r in parent_requests)
    print('PASS: steer before final answer continues model, keeps order, and does not replay tools')


def waiting_and_idle_errors(h):
    h.requests.clear()
    parent_requests, child_requests = [], []

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('worker', 'waiting-task')]
            if n == 2:
                return [delegate(action='wait', name='worker')]
            if n == 3:
                last = body['messages'][-1]['content']
                assert 'question-wait-marker' in last, last
                return [steer('worker', 'must-not-queue'), steer('ghost', 'ghost-steer')]
            if n == 4:
                joined = '\n'.join(results(body))
                assert 'waiting for a reply' in joined and 'action reply' in joined, joined
                assert 'not running an asynchronous task' in joined and 'action message' in joined, joined
                return [delegate(action='reply', name='worker', message='answer-ok'),
                        delegate(action='wait', name='worker')]
            if n == 5:
                assert 'child-after-reply' in str(body['messages']), body['messages']
                return [steer('worker', 'idle-steer-marker')]
            if n == 6:
                last = results(body)[-1]
                assert 'not running an asynchronous task' in last, last
                return 'errors-done'
            raise AssertionError('unexpected parent request')
        child_requests.append(body)
        last = body['messages'][-1]
        if len(child_requests) == 1:
            assert last['content'] == 'waiting-task'
            return [('read', {'agent': {'action': 'message', 'name': 'parent',
                                        'kind': 'question', 'message': 'question-wait-marker'}})]
        assert len(child_requests) == 2
        assert last['role'] == 'tool' and 'answer-ok' in last['content'], last
        assert 'must-not-queue' not in str(body['messages'])
        assert 'ghost-steer' not in str(body['messages'])
        assert 'idle-steer-marker' not in str(body['messages'])
        return 'child-after-reply'

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'errors-start')['turn']
    assert turn['output'] == 'errors-done', turn
    assert len(parent_requests) == 6 and len(child_requests) == 2
    print('PASS: steer rejects waiting and non-running agents with actionable errors')


def same_name_queue(h):
    h.requests.clear()
    parent_requests, worker_requests = [], []
    first_started = threading.Event()
    steer_acked = threading.Event()
    second_release = threading.Event()

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('worker', 'first-task'), send('worker', 'second-task')]
            if n == 2:
                assert first_started.wait(6), 'first task did not start'
                return [steer('worker', 'same-name-steer')]
            if n == 3:
                assert 'Sent steering to worker.' in results(body)[-1], results(body)
                steer_acked.set()
                return [delegate(action='wait', name='worker')]
            if n == 4:
                assert 'first-final' in str(body['messages']), body['messages']
                second_release.set()
                return [delegate(action='wait', name='worker')]
            if n == 5:
                assert 'second-final' in str(body['messages']), body['messages']
                return 'queue-done'
            raise AssertionError('unexpected parent request')
        worker_requests.append(body)
        messages = body['messages']
        last = messages[-1]
        if last['role'] == 'user' and last['content'] == 'first-task':
            first_started.set()
            assert steer_acked.wait(6), 'parent did not acknowledge steering'
            return 'first-premature'
        if last['role'] == 'user' and 'same-name-steer' in last['content']:
            assert 'Parent steering update' in last['content']
            assert 'first-premature' in str(messages)
            return 'first-final'
        assert last['role'] == 'user' and last['content'] == 'second-task', last
        assert 'same-name-steer' not in str(messages)
        assert second_release.wait(6), 'second queued task was not released'
        return 'second-final'

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'queue-start')['turn']
    assert turn['output'] == 'queue-done', turn
    assert len(worker_requests) == 3
    assert sum('same-name-steer' in str(r['messages']) for r in worker_requests) == 1
    print('PASS: steer stays on the active attempt and never reaches a queued same-name task')


def isolation(h):
    h.requests.clear()
    h.root.joinpath('beta.txt').write_text('beta-file-marker')
    parent_requests, alpha_requests, beta_requests = [], [], []
    alpha_started, beta_started = threading.Event(), threading.Event()
    alpha_acked, beta_release = threading.Event(), threading.Event()

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('alpha', 'alpha-task'), send('beta', 'beta-task')]
            if n == 2:
                assert alpha_started.wait(6) and beta_started.wait(6)
                return [steer('alpha', 'alpha-only-steer')]
            if n == 3:
                assert 'Sent steering to alpha.' in results(body)[-1], results(body)
                alpha_acked.set()
                return [delegate(action='wait', name='alpha')]
            if n == 4:
                assert 'alpha-final' in str(body['messages']), body['messages']
                beta_release.set()
                return [delegate(action='wait', name='beta')]
            if n == 5:
                assert 'beta-final' in str(body['messages']), body['messages']
                return 'isolation-done'
            raise AssertionError('unexpected parent request')
        messages = body['messages']
        task = messages[1]['content']
        if task == 'alpha-task':
            alpha_requests.append(body)
            assert 'beta-' not in str(messages)
            if len(alpha_requests) == 1:
                alpha_started.set()
                assert alpha_acked.wait(6)
                return 'alpha-premature'
            last = messages[-1]
            assert last['role'] == 'user' and 'alpha-only-steer' in last['content'], last
            return 'alpha-final'
        assert task == 'beta-task', task
        beta_requests.append(body)
        assert 'alpha-' not in str(messages)
        if len(beta_requests) == 1:
            beta_started.set()
            assert beta_release.wait(6), 'beta was interrupted or released too early'
            return [('read', {'path': 'beta.txt'})]
        assert len(beta_requests) == 2
        assert 'alpha-' not in str(messages), 'alpha steering leaked into beta context'
        assert 'beta-file-marker' in results(body)[0]
        return 'beta-final'

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'isolation-start')['turn']
    assert turn['output'] == 'isolation-done', turn
    assert len(alpha_requests) == 2 and len(beta_requests) == 2
    print('PASS: steering one child does not leak into or interrupt another worker')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-child-steer-') as tmp, Harness(tmp) as harness:
        boundary_and_no_replay(harness)
        waiting_and_idle_errors(harness)
        same_name_queue(harness)
        isolation(harness)
        print('PASS: parent active-child steering')
