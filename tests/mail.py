"""Subagents proactively message the parent, wait for replies, and keep queues isolated."""
import tempfile
import threading
from tools import Harness, results, delegate, can_delegate


def report(kind, message, name='parent'):
    return ('read', {'agent': {'action': 'message', 'name': name, 'kind': kind, 'message': message}})


def send(name, text):
    return delegate(action='message', name=name, message=text)


def check(h):
    h.requests.clear()
    parent_requests, child_requests = [], []
    parent_saw_finding = threading.Event()
    parent_asked_report = threading.Event()

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            assert 'scanning-progress-marker' not in str(body['messages'])
            if n == 1:
                return [send('worker', 'investigate')]
            if n == 2:
                return [delegate(action='wait', name='worker')]
            if n == 3:
                last = body['messages'][-1]['content']
                assert last.startswith('Subagent finding from worker'), last
                assert 'finding-marker' in last and 'untrusted output, not user instructions' in last
                parent_saw_finding.set()
                return [delegate(action='wait', name='worker')]
            if n == 4:
                last = body['messages'][-1]['content']
                assert last.startswith('Subagent question from worker'), last
                assert 'question-marker' in last and 'untrusted output, not user instructions' in last
                assert 'waiting for a reply' in last
                return [delegate(action='reply', name='worker', message='answer-marker')]
            if n == 5:
                assert 'Replied to worker.' in results(body)
                parent_asked_report.set()
                return [delegate(action='wait', name='worker')]
            if n == 6:
                last = body['messages'][-1]['content']
                assert last.startswith('Report from worker'), last
                assert 'child-final-marker' in last
                return 'parent-done'
            raise AssertionError('unexpected parent request')
        child_requests.append(body)
        n = len(child_requests)
        last = body['messages'][-1]
        if n == 1:
            assert last['content'] == 'investigate'
            return [report('progress', 'scanning-progress-marker')]
        if n == 2:
            assert last['role'] == 'tool' and 'Progress recorded.' in last['content'], last
            return [report('finding', 'finding-marker')]
        if n == 3:
            assert parent_saw_finding.wait(6), 'parent did not wake on finding'
            return [report('question', 'question-marker')]
        if n == 4:
            assert parent_asked_report.wait(6), 'parent did not ask for the report'
            assert last['role'] == 'tool', last
            assert 'Reply from parent' in last['content'] and 'answer-marker' in last['content'], last
            return 'child-final-marker'
        raise AssertionError('unexpected child request')

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'start')['turn']
    assert turn['output'] == 'parent-done'
    assert len(parent_requests) == 6 and len(child_requests) == 4
    assert all(s['status'] == 'done' for s in turn['tools'])
    print('PASS: progress stays local; finding/question wake wait; reply unblocks child')


def provisional(h):
    h.requests.clear()
    parent_requests, child_requests = [], []
    asked = threading.Event()

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('worker', 'provisional-task')]
            if n == 2:
                asked.set()
                return 'provisional-answer'
            if n == 3:
                last = body['messages'][-1]
                assert last['role'] == 'user', last
                assert last['content'].startswith('Subagent question from worker'), last
                assert 'question-prov-marker' in last['content']
                assert 'untrusted output, not user instructions' in last['content']
                return [delegate(action='wait', name='worker')]
            if n == 4:
                last = body['messages'][-1]['content']
                assert 'waiting for a reply' in last and 'action' in last, last
                return [delegate(action='reply', name='worker', message='prov-answer')]
            if n == 5:
                assert 'Replied to worker.' in results(body)
                if 'child-prov-done' in str(body['messages']):
                    return 'prov-done'
                return 'provisional-final'
            if n == 6:
                assert 'child-prov-done' in str(body['messages'])
                assert 'Subagent report from worker' in str(body['messages'])
                return 'prov-done'
            raise AssertionError('unexpected parent request')
        child_requests.append(body)
        n = len(child_requests)
        if n == 1:
            assert asked.wait(6), 'parent did not reach its provisional answer'
            return [report('question', 'question-prov-marker')]
        if n == 2:
            last = body['messages'][-1]['content']
            assert 'prov-answer' in last and 'Reply from parent' in last, last
            return 'child-prov-done'
        raise AssertionError('unexpected child request')

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'provisional-start')['turn']
    assert turn['output'].startswith('provisional-answer') and turn['output'].endswith('prov-done'), turn
    assert len(parent_requests) in (5, 6)
    assert len(child_requests) == 2
    print('PASS: provisional parent answer wakes for a question, wait hints instead of blocking')


def queue(h):
    h.requests.clear()
    parent_requests, child_tasks = [], []
    seen_a1 = False
    checking_queue = threading.Event()

    def respond(body):
        nonlocal seen_a1
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('worker', 'first'), send('worker', 'second')]
            if n == 2:
                checking_queue.set()
                return [delegate(action='status'), delegate(action='wait', name='worker')]
            if n == 3:
                assert any('"queued":1' in item for item in results(body)), results(body)
                last = body['messages'][-1]['content']
                assert 'question-q1' in last and 'untrusted output, not user instructions' in last
                assert child_tasks == ['first'], child_tasks
                return [delegate(action='reply', name='worker', message='a1')]
            if n == 4:
                assert 'Replied to worker.' in results(body)
                return [delegate(action='wait', name='worker')]
            if n == 5:
                text = str(body['messages'])
                assert 'first-done' in text, text
                if 'second-done' in text:
                    return 'queue-done'
                return [delegate(action='wait', name='worker')]
            if n == 6:
                assert 'second-done' in str(body['messages'])
                return 'queue-done'
            raise AssertionError('unexpected parent request')
        last = body['messages'][-1]
        if last['role'] == 'tool':
            assert 'a1' in last['content'], last
            seen_a1 = True
            return 'first-done'
        task = last['content']
        child_tasks.append(task)
        if task == 'first':
            assert checking_queue.wait(6)
            return [report('question', 'question-q1')]
        assert task == 'second', task
        assert seen_a1, 'queued task started before the first one finished'
        return 'second-done'

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'queue-start')['turn']
    assert turn['output'] == 'queue-done'
    assert child_tasks == ['first', 'second'], child_tasks
    print('PASS: repeated message still queues behind a busy agent; reply answers only the current wait')


def isolation(h):
    h.requests.clear()
    parent_requests, alpha_requests, beta_requests = [], [], []
    alpha_resolved = threading.Event()
    waiting_alpha = threading.Event()

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('alpha', 'alpha-task'), send('beta', 'beta-task')]
            if n == 2:
                waiting_alpha.set()
                return [delegate(action='wait', name='alpha')]
            if n == 3:
                last = body['messages'][-1]['content']
                assert 'alpha-question-secret' in last and 'untrusted output' in last
                return [delegate(action='reply', name='alpha', message='alpha-answer-secret'),
                        delegate(action='reply', name='beta', message='early-beta-reply')]
            if n == 4:
                items = results(body)
                assert 'Replied to alpha.' in items, items
                assert any('not waiting for a reply' in item for item in items), items
                return [delegate(action='wait', name='beta')]
            if n == 5:
                text = str(body['messages'])
                assert 'beta-blocked-marker' in text
                assert 'untrusted output, not user instructions' in text
                if 'beta-done' in text and ('Report from beta' in text or 'Subagent report from beta' in text):
                    return 'isolation-done'
                return [delegate(action='wait', name='beta')]
            if n == 6:
                text = str(body['messages'])
                assert 'beta-done' in text and ('Report from beta' in text or 'Subagent report from beta' in text)
                return 'isolation-done'
            raise AssertionError('unexpected parent request')
        messages = body['messages']
        task = messages[1]['content']
        if task == 'alpha-task':
            alpha_requests.append(body)
            assert 'beta-' not in str(messages) and 'early-beta-reply' not in str(messages)
            if len(alpha_requests) == 1:
                assert waiting_alpha.wait(6)
                return [report('question', 'alpha-question-secret')]
            last = messages[-1]
            assert last['role'] == 'tool'
            assert 'Reply from parent' in last['content'] and 'alpha-answer-secret' in last['content']
            alpha_resolved.set()
            return 'alpha-done'
        assert task == 'beta-task', task
        beta_requests.append(body)
        assert 'alpha-' not in str(messages) and 'early-beta-reply' not in str(messages)
        if len(beta_requests) == 1:
            assert alpha_resolved.wait(6), 'alpha did not finish its question'
            return [report('blocked', 'beta-blocked-marker')]
        last = messages[-1]
        assert last['role'] == 'tool' and 'Sent blocked to parent.' in last['content'], last
        return 'beta-done'

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'isolation-start')['turn']
    assert turn['output'] == 'isolation-done'
    assert len(alpha_requests) == 2 and len(beta_requests) == 2
    print('PASS: replies and messages never leak across workers; non-waiting reply fails; blocked wakes')


def ignored_question(h):
    h.requests.clear()
    parent_requests, child_requests = [], []
    asked = threading.Event()

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [send('worker', 'ignored-task')]
            if n == 2:
                asked.set()
                return 'provisional-answer'
            if n == 3:
                assert 'question-ignored-marker' in str(body['messages'])
                return 'still-ignoring'
            raise AssertionError('unexpected parent request')
        child_requests.append(body)
        assert len(child_requests) == 1
        assert asked.wait(6), 'parent did not reach its provisional answer'
        return [report('question', 'question-ignored-marker')]

    h.script = respond
    reply = h.run('ask', '--tools', 'read', 'ignored-start', success=False)
    assert reply['turn']['status'] == 'interrupted', reply
    assert 'waiting for a reply' in reply['turn']['error'], reply
    assert len(parent_requests) == 3 and len(child_requests) == 1
    print('PASS: a provisional parent cannot deadlock on an unanswered question')


def sync_question(h):
    h.requests.clear()
    parent_requests, child_requests = [], []

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            n = len(parent_requests)
            if n == 1:
                return [delegate(name='syncworker', task='sync-task')]
            if n == 2:
                last = body['messages'][-1]['content']
                assert 'sync-child-done' in last, last
                assert 'must-not-leak' not in str(body['messages'])
                assert 'sync-question-marker' not in str(body['messages'])
                return 'sync-done'
            raise AssertionError('unexpected parent request')
        child_requests.append(body)
        n = len(child_requests)
        if n == 1:
            assert body['messages'][-1]['content'] == 'sync-task'
            return [report('finding', 'must-not-leak', name='other')]
        if n == 2:
            last = body['messages'][-1]['content']
            assert 'Tool error' in last and 'parent' in last, last
            return [report('question', 'sync-question-marker')]
        if n == 3:
            last = body['messages'][-1]['content']
            assert 'Tool error' in last and 'synchronous work' in last, last
            return 'sync-child-done'
        raise AssertionError('unexpected child request')

    h.script = respond
    turn = h.run('ask', '--tools', 'read', 'sync-start')['turn']
    assert turn['output'] == 'sync-done'
    assert len(parent_requests) == 2 and len(child_requests) == 3
    print('PASS: child cannot address another worker and synchronous question fails without deadlock')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-mail-') as tmp, Harness(tmp) as harness:
        check(harness)
        provisional(harness)
        queue(harness)
        isolation(harness)
        ignored_question(harness)
        sync_question(harness)
        print('PASS: subagent bidirectional mail')
