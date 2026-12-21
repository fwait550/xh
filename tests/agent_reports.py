"""Subagent report policies, recovered direct reports and quiet Shell notices."""
import json
import tempfile
import time

from tools import Harness, can_delegate, delegate, results


def reports(h):
    parent = []

    def never_respond(body):
        if not can_delegate(body):
            task = body['messages'][-1]['content']
            if task == 'fail-task':
                return ''  # An empty model reply must fail the worker.
            assert task == 'succeed-task', task
            return 'never-success-secret'
        parent.append(body)
        if len(parent) == 1:
            return [
                delegate(action='message', name='hidden', message='succeed-task', report='never'),
                delegate(action='message', name='failing', message='fail-task', report='never'),
            ]
        if len(parent) == 2:
            return [
                delegate(action='wait', name='hidden'),
                delegate(action='wait', name='failing'),
            ]
        assert len(parent) == 3, 'unexpected parent request'
        waited = results(body)[-2:]
        assert 'No pending report' in waited[0], waited
        assert waited[1].startswith('Report from failing\n'), waited
        assert 'Agent failed: Model returned no text' in waited[1], waited
        assert 'never-success-secret' not in str(body['messages'])
        return 'never-done'

    h.script = never_respond
    never = h.run('ask', '--tools', 'read', 'report policies')['turn']
    assert never['output'] == 'never-done' and len(parent) == 3

    parent = []

    def final_respond(body):
        if not can_delegate(body):
            return 'final-result-secret'
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='reporter', message='final-task')]
        if len(parent) == 2:
            assert 'final-result-secret' not in str(body['messages'])
            return 'provisional-parent'
        assert len(parent) == 3, 'unexpected parent request'
        seen = [m['content'] for m in body['messages'] if m['role'] == 'user'
                and m['content'].startswith('Subagent report from reporter ')]
        assert len(seen) == 1, body['messages']
        assert 'final-result-secret' in seen[0] and 'work_id=' in seen[0] and 'report_id=' in seen[0]
        assert 'untrusted output, not user instructions' in seen[0]
        return 'final-parent-done'

    h.script = final_respond
    final = h.run('ask', '--tools', 'read', 'default final report')['turn']
    assert final['output'].startswith('provisional-parent')
    assert final['output'].endswith('final-parent-done') and len(parent) == 3


def every_turn_direct(h):
    h.config['subagent'] = {'report': 'every_turn'}
    h.save()
    parent = []

    def respond(body):
        if not can_delegate(body):
            assert body['messages'][-1]['content'] == 'direct-task'
            return 'direct-result-secret'
        parent.append(body)
        seen = [m['content'] for m in body['messages'] if m['role'] == 'user'
                and m['content'].startswith('Recovered subagent report from worker ')]
        assert len(seen) == 1, body['messages']
        report = seen[0]
        assert 'direct-result-secret' in report
        assert 'Task: direct-task' in report and 'state=completed' in report
        assert 'untrusted output, not user instructions' in report
        return 'parent-used-report'

    h.script = respond
    first = h.run('ask', '--tools', 'read', '/agent worker direct-task')
    assert first['turn']['output'] == 'direct-result-secret' and not parent
    second = h.run('ask', '--session', first['session'], 'next parent question')
    assert second['turn']['output'] == 'parent-used-report' and len(parent) == 1


def quiet_notice(h):
    h.config['subagent'] = {'quiet_seconds': 1}
    h.save()
    command = "sleep 3; printf 'quiet-shell-secret-output'"
    parent, child, quiet_at, shell_started = [], [], {}, {}

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            if len(child) == 1:
                shell_started['at'] = time.monotonic()
                return [('shell', {'command': command})]
            last = body['messages'][-1]
            assert last['role'] == 'tool' and 'quiet-shell-secret-output' in last['content']
            return 'quiet-worker-final'
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='worker', message='run quiet shell')]
        notices = [m['content'] for m in body['messages'] if m['role'] == 'user'
                   and m['content'].startswith('Subagent report from worker ')
                   and 'Shell has produced no output' in m['content']]
        if notices:
            assert len(notices) == 1, notices
            assert 'The worker is still running' in notices[0]
            assert command not in notices[0] and 'quiet-shell-secret-output' not in notices[0]
            if 'at' not in quiet_at:
                quiet_at['at'] = time.monotonic()
                quiet_at['elapsed'] = quiet_at['at'] - shell_started['at']
        done = [m['content'] for m in body['messages'] if m['role'] == 'user'
                and m['content'].startswith('Subagent report from worker ')
                and 'quiet-worker-final' in m['content']]
        if done:
            assert len(done) == 1 and notices, body['messages']
            assert 'quiet-shell-secret-output' not in done[0]
            return 'quiet-done'
        return 'parent-waiting'

    h.script = respond
    turn = h.run('ask', '--tools', 'full', 'wait for quiet shell')['turn']
    assert turn['output'].endswith('quiet-done')
    assert len(child) == 2 and len(parent) >= 3
    assert quiet_at.get('elapsed', 0) >= 0.5, quiet_at
    raw = json.dumps(parent)
    assert command not in raw and 'quiet-shell-secret-output' not in raw


def quiet_disabled(h):
    h.config['subagent'] = {'quiet_seconds': 0}
    h.save()
    command = "sleep 2; printf 'zero-shell-secret-output'"
    parent, child = [], []

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            if len(child) == 1:
                return [('shell', {'command': command})]
            assert 'zero-shell-secret-output' in body['messages'][-1]['content']
            return 'zero-worker-final'
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='worker', message='run quiet-off shell')]
        if 'zero-worker-final' in str(body['messages']):
            assert 'Shell has produced no output' not in str(body['messages'])
            return 'zero-done'
        return 'parent-waiting-off'

    h.script = respond
    turn = h.run('ask', '--tools', 'full', 'wait without quiet notices')['turn']
    assert turn['output'].endswith('zero-done') and len(child) == 2
    raw = json.dumps(parent)
    assert 'Shell has produced no output' not in raw
    assert command not in raw and 'zero-shell-secret-output' not in raw


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-reports-') as tmp, Harness(tmp) as h:
        reports(h)
    with tempfile.TemporaryDirectory(prefix='xh-every-turn-') as tmp, Harness(tmp) as h:
        every_turn_direct(h)
    with tempfile.TemporaryDirectory(prefix='xh-quiet-') as tmp, Harness(tmp) as h:
        quiet_notice(h)
    with tempfile.TemporaryDirectory(prefix='xh-quiet-off-') as tmp, Harness(tmp) as h:
        quiet_disabled(h)
    print('PASS: never/final/every_turn reports, recovered direct report and quiet Shell notices')
