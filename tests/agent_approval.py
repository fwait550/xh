"""Subagent edit/write/shell/MCP approval requests, decisions and invalidation."""
import json
import re
import sys
import tempfile
import threading
import time
from pathlib import Path

from agent_status import wait_agent
from empty import terminal
from models import request
from tools import Harness, can_delegate, delegate, results

ID = r'[0-9a-f]{32}'
SUMMARY = r"\d+ bytes of arguments\. Inspect the worker's tool call before approving\."


class Gate:
    """One-shot pause inside a scripted model callback."""

    def __init__(self):
        self.enter, self.leave = threading.Event(), threading.Event()
        self.value = self.reply = None

    def pause(self, value):
        self.value = value
        self.enter.set()
        assert self.leave.wait(10), 'test did not release model gate'
        return self.reply

    def wait(self):
        assert self.enter.wait(8), 'model did not reach expected approval gate'
        return self.value

    def release(self):
        self.leave.set()


def notice(content):
    tool = re.search(r'Approval requested for (\S+?)\.', content)
    found = re.search(r'(?:approval_id|/approve \S+) (' + ID + r')', content)
    return (tool.group(1), found.group(1)) if tool and found else None


def approval(h, sid, name, predicate):
    info = wait_agent(h, sid, name, predicate)
    value = info['approval']
    assert set(value) == {'id', 'tool', 'summary', 'user_only'}, value
    assert re.fullmatch(SUMMARY, value['summary']), value
    return info


def agent_list(h, sid):
    reply = request(h, op='agents', session=sid, action='status')
    assert reply['type'] == 'agents', reply
    return reply['agents']


def decide(h, sid, action, name, id, ok=True):
    reply = request(h, op='agents', session=sid,
                    action={action: {'name': name, 'id': id}})
    assert (reply['type'] == 'agents') == ok, reply
    return reply


def wait_turn(h, sid, id, timeout=10):
    end = time.monotonic() + timeout
    while True:
        turns = request(h, op='history', session=sid, before=None)['turns']
        turn = next(t for t in turns if t['id'] == id)
        if turn['status'] not in ('queued', 'running'):
            return turn
        assert time.monotonic() < end, turn
        time.sleep(0.02)


def stop_idle_server(h):
    # History can show a finished turn while its worker is still shutting down.
    end = time.monotonic() + 10
    while (status := h.run('server', 'status')).get('busy'):
        assert time.monotonic() < end, status
        time.sleep(0.02)
    h.run('server', 'stop')


def check_parent(h):
    edited, denied = h.root / 'approved-edit.txt', h.root / 'denied-shell.txt'
    # Larger than the normal 16 KiB message limit. The approver needs the entire write.
    content_to_write = 'approved-content' + 'x' * 17000 + 'end-of-edit'
    edited_content = content_to_write.replace('end-of-edit', 'edited-end')
    h.config['subagent'] = {'approval': 'parent'}
    h.config['mcp_servers'] = {'pipe': {
        'command': sys.executable,
        'args': ['-B', str(Path(__file__).with_name('mcp.py')), 'stdio'],
        'env': {'TEST_VALUE': 'allowed'}}}
    h.save()
    sid = h.run('new', '--tools', 'full')['session']
    parent, child, handled, gates = [], [], set(), [Gate(), Gate(), Gate(), Gate()]
    finished = threading.Event()

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            n = len(child)
            if n == 1:
                return [('write', {'path': edited.name, 'content': content_to_write})]
            if n == 2:
                assert any('Wrote' in item for item in results(body)), results(body)
                return [('edit', {'path': edited.name,
                                  'old_string': 'end-of-edit', 'new_string': 'edited-end'})]
            if n == 3:
                assert 'Tool error' not in results(body)[-1], results(body)
                return [('grep', {'pattern': 'approved-content'}), ('glob', {'pattern': edited.name})]
            if n == 4:
                items = results(body)[-2:]
                assert all('Tool error' not in item for item in items), items
                assert all(edited.name in item for item in items), items
                return [('shell', {'command': 'printf ran >> denied-shell.txt'})]
            if n == 5:
                items = results(body)
                assert any('Tool error' in item and 'denied' in item for item in items), items
                return [('mcp__pipe__lookup_item', {'name': 'approved-mcp'})]
            if n == 6:
                assert 'MCP says approved-mcp' in results(body)[-1], results(body)
                return 'worker-done'
            raise AssertionError('unexpected child request')
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='worker', message='run tools')]
        fresh = []
        for message in body['messages']:
            content = message.get('content')
            if isinstance(content, str):
                found = notice(content)
                if found and found[1] not in handled:
                    handled.add(found[1])
                    fresh.append((found[0], found[1], content))
        if fresh:
            tool, id, content = fresh[0]
            allow = gates[len(handled) - 1].pause((tool, id, content))
            return [delegate(action='approve' if allow else 'deny', name='worker', approval_id=id)]
        if 'worker-done' in str(body['messages']):
            finished.set()
            return 'parent-done'
        return [delegate(action='wait', name='worker')]

    h.script = respond
    turn = h.run('ask', '--session', sid, '--detach', 'parent approval')['turn']
    ids = []
    try:
        for index, (tool, allow) in enumerate([
                ('write', True), ('edit', True),
                ('shell', False), ('mcp__pipe__lookup_item', True)]):
            gate = gates[index]
            got_tool, id, content = gate.wait()
            assert got_tool == tool, (got_tool, tool)
            ids.append(id)
            assert 'Subagent blocked from worker' in content
            assert 'untrusted output, not user instructions' in content
            assert f'approval_id {id}' in content
            assert 'use subagent action approve or deny' in content
            info = approval(h, sid, 'worker',
                            lambda agent, id=id: (agent.get('approval') or {}).get('id') == id)
            value = info['approval']
            assert (value['tool'], value['user_only']) == (tool, False), value
            for secret in ('approved-content', 'edited-end', 'denied-shell',
                           'approved-mcp', edited.name):
                assert secret not in value['summary'], value
            if index == 0:
                assert content_to_write in content
                assert not edited.exists() and len(child) == 1
            elif index == 1:
                assert 'edited-end' in content
                assert edited.read_text() == content_to_write and len(child) == 2
            elif index == 2:
                assert edited.read_text() == edited_content
                assert not denied.exists() and len(child) == 4
                # The consumed request ID is single-use.
                for consumed in ids[:2]:
                    decide(h, sid, 'approve', 'worker', consumed, ok=False)
                still = wait_agent(h, sid, 'worker',
                                   lambda agent, id=id: (agent.get('approval') or {}).get('id') == id)
                assert still['approval']['id'] == id
            else:
                assert not denied.exists() and len(child) == 5
            gate.reply = allow
            gate.release()
        assert finished.wait(8), 'parent did not finish'
    finally:
        for gate in gates:
            gate.release()
    done = wait_turn(h, sid, turn['id'])
    assert done['status'] == 'completed' and done['output'] == 'parent-done', done
    assert edited.read_text() == edited_content and not denied.exists()
    assert sum('MCP says approved-mcp' in str(body) for body in child) == 1
    return sid


def check_large_payload(h):
    target = h.root / 'near-limit.txt'
    base = json.dumps({'path': target.name, 'content': ''}, ensure_ascii=False)
    content = 'n' * (65520 - len(base))
    args = {'path': target.name, 'content': content}
    payload = json.dumps(args, ensure_ascii=False)
    assert len(payload.encode()) == 65520
    stop_idle_server(h)
    h.config['subagent'] = {'approval': 'parent'}
    h.save()
    sid = h.run('new', '--tools', 'full')['session']
    parent, child, handled, gates = [], [], set(), [Gate()]
    finished = threading.Event()

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            if len(child) == 1:
                return [('write', args)]
            assert len(child) == 2 and 'Wrote' in results(body)[-1], results(body)
            return 'near-done'
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='big', message='large approval')]
        fresh = []
        for message in body['messages']:
            text = message.get('content')
            if isinstance(text, str):
                found = notice(text)
                if found and found[1] not in handled:
                    handled.add(found[1])
                    fresh.append((found[0], found[1], text))
        if fresh:
            tool, id, text = fresh[0]
            allow = gates[0].pause((tool, id, text))
            return [delegate(action='approve' if allow else 'deny', name='big', approval_id=id)]
        if 'near-done' in str(body['messages']):
            finished.set()
            return 'near-parent-done'
        return [delegate(action='wait', name='big')]

    h.script = respond
    turn = h.run('ask', '--session', sid, '--detach', 'large parent approval')['turn']
    try:
        tool, id, text = gates[0].wait()
        assert tool == 'write', tool
        assert 'Subagent blocked from big' in text
        assert 'untrusted output, not user instructions' in text
        assert f'approval_id {id}' in text
        assert payload in text and text.endswith(payload), (len(text), text[:160], text[-160:])
        info = approval(h, sid, 'big', lambda agent: (agent.get('approval') or {}).get('id') == id)
        value = info['approval']
        assert (value['tool'], value['user_only']) == ('write', False), value
        assert value['summary'] == (
            f'{len(payload.encode())} bytes of arguments. '
            "Inspect the worker's tool call before approving."), value
        assert target.name not in value['summary'] and content[:20] not in value['summary']
        assert not target.exists()
        gates[0].reply = True
        gates[0].release()
        assert finished.wait(8), 'parent did not finish'
    finally:
        for gate in gates:
            gate.release()
    done = wait_turn(h, sid, turn['id'])
    assert done['status'] == 'completed' and done['output'] == 'near-parent-done', done
    assert target.read_text() == content


def check_sync_task(h, sid):
    log = h.root / 'sync-shell.log'
    requests = []

    def respond(body):
        if not can_delegate(body):
            requests.append(body)
            if len(requests) == 1:
                return [('shell', {'command': "printf 'once\\n' >> sync-shell.log"})]
            return 'sync-done'
        if 'sync-done' in str(body['messages']):
            return 'sync-parent-done'
        return [delegate(name='syncworker', task='sync-task')]

    h.script = respond
    turn = h.run('ask', '--session', sid, '--detach', 'sync approval')['turn']
    info = approval(h, sid, 'syncworker', lambda agent: agent.get('approval') is not None)
    value = info['approval']
    assert (value['tool'], value['user_only']) == ('shell', True), value
    assert not log.exists() and len(requests) == 1
    decide(h, sid, 'approve', 'syncworker', value['id'])
    done = wait_turn(h, sid, turn['id'])
    assert done['status'] == 'completed' and done['output'] == 'sync-parent-done', done
    assert log.read_text() == 'once\n'
    decide(h, sid, 'approve', 'syncworker', value['id'], ok=False)


def check_direct_tui(h, sid):
    edited, denied = h.root / 'tui-approved.txt', h.root / 'tui-denied-out'
    requests = {}

    def respond(body):
        task = next(m['content'] for m in body['messages'] if m['role'] == 'user')
        requests[task] = requests.get(task, 0) + 1
        if requests[task] == 1:
            if task == 'tui-approve-task':
                return [('write', {'path': edited.name, 'content': 'tui-content'})]
            assert task == 'tui-deny-task', task
            return [('shell', {'command': f'touch {denied.name}'})]
        if task == 'tui-approve-task':
            assert 'Wrote' in results(body)[-1], results(body)
        else:
            assert 'Tool error' in results(body)[-1] and 'denied' in results(body)[-1], results(body)
        return task + '-done'

    h.script = respond
    view = terminal(h, 'attach', sid)
    try:
        view.wait('────')
        view.send('/agent tui-approve tui-approve-task\r')
        info = approval(h, sid, 'tui-approve', lambda agent: agent.get('approval') is not None)
        value = info['approval']
        assert (value['tool'], value['user_only']) == ('write', True), value
        assert not edited.exists()
        view.wait('Approval request ID')
        view.send('/approve tui-a\t')
        view.wait(f'/approve tui-approve {value["id"]}')
        assert not edited.exists()
        view.send('\r')
        # Drain the PTY while the client redraws the long command and response.
        view.wait('tui-approve-task-done', absent=(value['id'],))
        wait_agent(h, sid, 'tui-approve',
                   lambda agent: not agent['running'] and not agent.get('approval')
                   and (agent.get('progress') or {}).get('phase') == 'completed')
        assert edited.read_text() == 'tui-content'
        view.send('/agent tui-deny tui-deny-task\r')
        info = approval(h, sid, 'tui-deny', lambda agent: agent.get('approval') is not None)
        value = info['approval']
        assert (value['tool'], value['user_only']) == ('shell', True), value
        assert not denied.exists()
        view.wait(value['id'])
        view.send(f'/deny tui-deny {value["id"]}\r')
        view.wait('tui-deny-task-done', absent=(value['id'],))
        wait_agent(h, sid, 'tui-deny',
                   lambda agent: not agent['running'] and not agent.get('approval')
                   and (agent.get('progress') or {}).get('phase') == 'completed')
        assert not denied.exists()
    finally:
        view.close()


def check_stale_and_stop(h, sid):
    files = {'stale-task': h.root / 'stale-denied.txt',
             'fresh-task': h.root / 'fresh-approved.txt'}
    files['fresh-task'].write_text('old-fresh')
    counts = {}

    def respond(body):
        task = next(m['content'] for m in body['messages'] if m['role'] == 'user')
        counts[task] = counts.get(task, 0) + 1
        if counts[task] == 1:
            if task == 'stale-task':
                return [('write', {'path': files[task].name, 'content': 'stale-content'})]
            assert task == 'fresh-task', task
            return [('edit', {'path': files[task].name, 'edits': [
                {'old_string': 'old-fresh', 'new_string': 'fresh-content'}]})]
        return task + '-done'

    h.script = respond
    first = h.run('ask', '--session', sid, '--detach', '/agent stale stale-task')['turn']
    info = approval(h, sid, 'stale', lambda agent: agent.get('approval') is not None)
    value = info['approval']
    assert (value['tool'], value['user_only']) == ('write', True), value
    stale_id = value['id']
    assert not files['stale-task'].exists()
    decide(h, sid, 'approve', 'stale', '0' * 32, ok=False)
    still = wait_agent(h, sid, 'stale',
                       lambda agent: (agent.get('approval') or {}).get('id') == stale_id)
    assert still['approval']['id'] == stale_id
    stopped = request(h, op='agents', session=sid, action={'stop': 'stale'})
    assert stopped['type'] == 'agents', stopped
    wait_agent(h, sid, 'stale', lambda agent: agent.get('approval') is None)
    decide(h, sid, 'approve', 'stale', stale_id, ok=False)
    assert not files['stale-task'].exists()
    wait_turn(h, sid, first['id'])
    second = h.run('ask', '--session', sid, '--detach', '/agent stale fresh-task')['turn']
    info = approval(h, sid, 'stale',
                    lambda agent: agent.get('task') == 'fresh-task' and agent.get('approval') is not None)
    value = info['approval']
    assert (value['tool'], value['user_only']) == ('edit', True), value
    fresh_id = value['id']
    assert fresh_id != stale_id and files['fresh-task'].read_text() == 'old-fresh'
    decide(h, sid, 'approve', 'stale', stale_id, ok=False)
    still = wait_agent(h, sid, 'stale',
                       lambda agent: (agent.get('approval') or {}).get('id') == fresh_id)
    assert still['approval']['id'] == fresh_id
    decide(h, sid, 'approve', 'stale', fresh_id)
    done = wait_turn(h, sid, second['id'])
    assert done['status'] == 'completed' and done['output'] == 'fresh-task-done', done
    assert files['fresh-task'].read_text() == 'fresh-content'
    decide(h, sid, 'approve', 'stale', fresh_id, ok=False)


def check_user_policy(h):
    stop_idle_server(h)
    h.config['subagent'] = {'approval': 'user'}
    h.save()
    sid = h.run('new', '--tools', 'full')['session']
    edited, shell_marker = h.root / 'user-edit.txt', h.root / 'user-shell.txt'
    parent, child, handled = [], [], set()
    state = {}
    gates = [Gate(), Gate()]

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            n = len(child)
            if n == 1:
                return [('write', {'path': edited.name, 'content': 'user-approved'})]
            if n == 2:
                assert 'Wrote' in results(body)[-1], results(body)
                return [('shell', {'command': f'touch {shell_marker.name}'})]
            if n == 3:
                items = results(body)
                assert any('Tool error' in item and 'denied' in item for item in items), items
                return 'user-worker-done'
            raise AssertionError('unexpected child request')
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='user-worker', message='user policy task')]
        fresh = []
        for message in body['messages']:
            content = message.get('content')
            if isinstance(content, str):
                found = notice(content)
                if found and found[1] not in handled:
                    handled.add(found[1])
                    fresh.append((found[0], found[1], content))
        if fresh:
            tool, id, content = fresh[0]
            if tool == 'write':
                state['write'] = (id, content)
                return [delegate(action='approve', name='user-worker', approval_id=id)]
            assert tool == 'shell', tool
            gates[1].pause((tool, id, content))
            return [delegate(action='wait', name='user-worker')]
        error = next((m['content'] for m in body['messages']
                      if isinstance(m.get('content'), str)
                      and 'Tool error: approval requires the user' in m['content']), None)
        if error and 'override' not in state:
            state['override'] = True
            gates[0].pause((state['write'][0], error, state['write'][1]))
            return [delegate(action='wait', name='user-worker')]
        if 'user-worker-done' in str(body['messages']):
            return 'user-parent-done'
        return [delegate(action='wait', name='user-worker')]

    h.script = respond
    turn = h.run('ask', '--session', sid, '--detach', 'user policy')['turn']
    try:
        write_id, error, write_notice = gates[0].wait()
        assert 'Tool error: approval requires the user' in error
        assert 'Only the user may approve' in write_notice
        assert 'user-edit.txt' not in write_notice and 'user-approved' not in write_notice
        info = approval(h, sid, 'user-worker',
                        lambda agent: (agent.get('approval') or {}).get('id') == write_id)
        assert (info['approval']['tool'], info['approval']['user_only']) == ('write', True)
        assert not edited.exists() and len(child) == 1
        decide(h, sid, 'approve', 'user-worker', write_id)
        decide(h, sid, 'approve', 'user-worker', write_id, ok=False)
        gates[0].release()
        tool, shell_id, shell_notice = gates[1].wait()
        assert tool == 'shell' and 'Only the user may approve' in shell_notice
        assert 'user-shell.txt' not in shell_notice
        info = approval(h, sid, 'user-worker',
                        lambda agent: (agent.get('approval') or {}).get('id') == shell_id)
        assert (info['approval']['tool'], info['approval']['user_only']) == ('shell', True)
        assert edited.read_text() == 'user-approved'
        assert not shell_marker.exists() and len(child) == 2
        decide(h, sid, 'deny', 'user-worker', shell_id)
        gates[1].release()
        done = wait_turn(h, sid, turn['id'])
    finally:
        for gate in gates:
            gate.release()
    assert done['status'] == 'completed' and done['output'] == 'user-parent-done', done
    assert not shell_marker.exists()
    decide(h, sid, 'approve', 'user-worker', write_id, ok=False)


def check_anonymous_sync(h):
    for policy in ('parent', 'user'):
        stop_idle_server(h)
        h.config['subagent'] = {'approval': policy}
        h.save()
        sid = h.run('new', '--tools', 'full')['session']
        # A saved worker using the default name must not be shadowed by temporary names.
        h.script = ['named-default-done']
        h.run('ask', '--session', sid, '/agent default named task')
        allowed, denied = (h.root / f'anonymous-allowed-{policy}.txt',
                           h.root / f'anonymous-denied-{policy}.txt')
        allow_task, deny_task = f'anonymous-allow-{policy}', f'anonymous-deny-{policy}'
        parent, calls = [], {}

        def respond(body):
            if can_delegate(body):
                parent.append(body)
                if len(parent) == 1:
                    return [delegate(task=allow_task), delegate(task=deny_task)]
                items = results(body)[-2:]
                assert all('anonymous-' in item for item in items), items
                assert any('anonymous-allow-done' in item for item in items), items
                assert any('anonymous-deny-done' in item for item in items), items
                return f'anonymous-{policy}-done'
            task = next(m['content'] for m in body['messages'] if m['role'] == 'user')
            calls[task] = calls.get(task, 0) + 1
            if task == allow_task:
                if calls[task] == 1:
                    return [('write', {'path': allowed.name, 'content': 'anonymous-approved'})]
                assert 'Wrote' in results(body)[-1], results(body)
                return 'anonymous-allow-done'
            assert task == deny_task, task
            if calls[task] == 1:
                return [('shell', {'command': f'touch {denied.name}'})]
            assert 'Tool error' in results(body)[-1] and 'denied' in results(body)[-1], results(body)
            return 'anonymous-deny-done'

        h.script = respond
        turn = h.run('ask', '--session', sid, '--detach', 'anonymous sync')['turn']
        end = time.monotonic() + 8
        while True:
            listed = agent_list(h, sid)
            pending = [agent for agent in listed
                       if (agent.get('approval') or {}).get('tool') in ('write', 'shell')]
            writes = [agent for agent in pending if agent['approval']['tool'] == 'write']
            shells = [agent for agent in pending if agent['approval']['tool'] == 'shell']
            if writes and shells:
                break
            assert time.monotonic() < end, listed
            time.sleep(0.01)
        assert len(writes) == 1 and len(shells) == 1, pending
        write_agent, shell_agent = writes[0], shells[0]
        names = [write_agent['name'], shell_agent['name']]
        assert all(names) and len(set(names)) == 2 and 'default' not in names, names
        write_id, shell_id = write_agent['approval']['id'], shell_agent['approval']['id']
        assert write_id != shell_id
        for agent in (write_agent, shell_agent):
            info = approval(h, sid, agent['name'],
                            lambda found, id=agent['approval']['id']:
                            (found.get('approval') or {}).get('id') == id)
            value = info['approval']
            assert value['tool'] == agent['approval']['tool'] and value['user_only'] is True, value
        assert not allowed.exists() and not denied.exists()
        decide(h, sid, 'approve', names[0], shell_id, ok=False)
        decide(h, sid, 'deny', names[1], write_id, ok=False)
        still = wait_agent(h, sid, names[0],
                           lambda agent: (agent.get('approval') or {}).get('id') == write_id)
        assert still['approval']['id'] == write_id
        decide(h, sid, 'approve', names[0], write_id)
        decide(h, sid, 'deny', names[1], shell_id)
        done = wait_turn(h, sid, turn['id'])
        assert done['status'] == 'completed' and done['output'] == f'anonymous-{policy}-done', done
        assert allowed.read_text() == 'anonymous-approved'
        assert not denied.exists()
        decide(h, sid, 'approve', names[0], write_id, ok=False)
        decide(h, sid, 'deny', names[1], shell_id, ok=False)
        assert len(parent) == 2 and calls == {allow_task: 2, deny_task: 2}, (calls, parent)


def check_file_approvals(h):
    stop_idle_server(h)
    h.config['subagent'] = {'approval': 'parent'}
    h.config.pop('mcp_servers', None)
    h.save()
    sid = h.run('new', '--tools', 'full')['session']
    approved = h.root / 'approval-large.txt'
    denied_write = h.root / 'approval-denied-write.txt'
    batch_ok_a = h.root / 'approval-batch-ok-a.txt'
    batch_ok_b = h.root / 'approval-batch-ok-b.txt'
    batch_no_a = h.root / 'approval-batch-no-a.txt'
    batch_no_b = h.root / 'approval-batch-no-b.txt'
    kept_a = h.root / 'approval-kept-a.txt'
    kept_b = h.root / 'approval-kept-b.txt'
    kept_a.write_text('keep a\n', encoding='utf-8')
    kept_b.write_text('keep b\n', encoding='utf-8')
    content = 'approved-start-' + 'x' * (100 * 1024 - len('approved-start-') - len('-end')) + '-end'
    denied_content = 'denied-start-' + 'y' * (100 * 1024 - len('denied-start-') - len('-end')) + '-end'
    batch_content = 'batch-start-' + 'z' * (32 * 1024 - len('batch-start-') - len('-end')) + '-end'
    assert len(content.encode()) == 100 * 1024 and len(denied_content.encode()) == 100 * 1024
    assert len(batch_content.encode()) == 32 * 1024
    batch_ok = [{'path': batch_ok_a.name, 'content': batch_content},
                {'path': batch_ok_b.name, 'content': batch_content}]
    batch_no = [{'path': batch_no_a.name, 'content': denied_content},
                {'path': batch_no_b.name, 'content': denied_content}]
    steps = [
        ('write', {'path': approved.name, 'content': content}, True),
        ('write', {'path': denied_write.name, 'content': denied_content}, False),
        ('write', {'files': batch_ok}, True),
        ('write', {'files': batch_no}, False),
        ('edit', {'files': [
            {'path': kept_a.name, 'edits': [
                {'old_string': 'keep a', 'new_string': 'changed a'}]},
            {'path': kept_b.name, 'edits': [
                {'old_string': 'keep b', 'new_string': 'changed b'}]},
        ]}, True),
        ('edit', {'files': [
            {'path': kept_a.name, 'edits': [
                {'old_string': 'changed a', 'new_string': 'again a'}]},
            {'path': kept_b.name, 'edits': [
                {'old_string': 'changed b', 'new_string': 'again b'}]},
        ]}, False),
    ]
    parent, child, handled, gates = [], [], set(), [Gate() for _ in steps]
    finished = threading.Event()

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            n = len(child)
            if n == 1:
                return [(steps[0][0], steps[0][1])]
            if n == 2:
                assert 'Wrote' in results(body)[-1], results(body)
                assert approved.read_bytes() == content.encode()
                return [(steps[1][0], steps[1][1])]
            if n == 3:
                items = results(body)
                assert any('Tool error' in item and 'denied' in item for item in items), items
                assert not denied_write.exists()
                return [(steps[2][0], steps[2][1])]
            if n == 4:
                assert not results(body)[-1].startswith('Tool error'), results(body)[-1]
                assert 'Wrote' in results(body)[-1], results(body)[-1]
                assert batch_ok_a.read_bytes() == batch_content.encode()
                assert batch_ok_b.read_bytes() == batch_content.encode()
                return [(steps[3][0], steps[3][1])]
            if n == 5:
                items = results(body)
                assert any('Tool error' in item and 'denied' in item for item in items), items
                assert batch_ok_a.read_bytes() == batch_content.encode()
                assert batch_ok_b.read_bytes() == batch_content.encode()
                assert not batch_no_a.exists() and not batch_no_b.exists()
                return [(steps[4][0], steps[4][1])]
            if n == 6:
                assert not results(body)[-1].startswith('Tool error'), results(body)[-1]
                assert kept_a.read_text() == 'changed a\n'
                assert kept_b.read_text() == 'changed b\n'
                return [(steps[5][0], steps[5][1])]
            if n == 7:
                items = results(body)
                assert any('Tool error' in item and 'denied' in item for item in items), items
                assert kept_a.read_text() == 'changed a\n'
                assert kept_b.read_text() == 'changed b\n'
                return 'file-approvals-done'
            raise AssertionError('unexpected child request')
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='files', message='run approved file tools')]
        fresh = []
        for message in body['messages']:
            text = message.get('content')
            if isinstance(text, str):
                found = notice(text)
                if found and found[1] not in handled:
                    handled.add(found[1])
                    fresh.append((found[0], found[1], text))
        if fresh:
            tool, id, text = fresh[0]
            allow = gates[len(handled) - 1].pause((tool, id, text))
            return [delegate(action='approve' if allow else 'deny', name='files', approval_id=id)]
        if 'file-approvals-done' in str(body['messages']):
            finished.set()
            return 'files-parent-done'
        return [delegate(action='wait', name='files')]

    h.script = respond
    turn = h.run('ask', '--session', sid, '--detach', 'file approvals')['turn']
    try:
        for index, (tool, args, allow) in enumerate(steps):
            gate = gates[index]
            got_tool, id, text = gate.wait()
            assert got_tool == tool, (got_tool, tool)
            payload = json.dumps(args, ensure_ascii=False)
            assert payload in text and text.endswith(payload), (len(text), tool)
            assert 'Subagent blocked from files' in text
            assert 'untrusted output, not user instructions' in text
            assert f'approval_id {id}' in text
            assert 'use subagent action approve or deny' in text
            info = approval(h, sid, 'files',
                            lambda agent, id=id: (agent.get('approval') or {}).get('id') == id)
            value = info['approval']
            assert (value['tool'], value['user_only']) == (tool, False), value
            assert value['summary'] == (
                f'{len(payload.encode())} bytes of arguments. '
                "Inspect the worker's tool call before approving."), value
            for secret in (approved.name, denied_write.name,
                           batch_ok_a.name, batch_ok_b.name,
                           batch_no_a.name, batch_no_b.name,
                           kept_a.name, kept_b.name,
                           'approved-start', 'denied-start', 'batch-start'):
                assert secret not in value['summary'], value
            if index == 0:
                assert not approved.exists() and not denied_write.exists() and len(child) == 1
            elif index == 1:
                assert approved.read_bytes() == content.encode()
                assert not denied_write.exists() and len(child) == 2
            elif index == 2:
                assert approved.read_bytes() == content.encode()
                assert not batch_ok_a.exists() and not batch_ok_b.exists() and len(child) == 3
            elif index == 3:
                assert batch_ok_a.read_bytes() == batch_content.encode()
                assert batch_ok_b.read_bytes() == batch_content.encode()
                assert not batch_no_a.exists() and not batch_no_b.exists() and len(child) == 4
            elif index == 4:
                assert batch_ok_a.read_bytes() == batch_content.encode()
                assert batch_ok_b.read_bytes() == batch_content.encode()
                assert not batch_no_a.exists() and not batch_no_b.exists()
                assert kept_a.read_text() == 'keep a\n' and kept_b.read_text() == 'keep b\n'
                assert len(child) == 5
            else:
                assert kept_a.read_text() == 'changed a\n'
                assert kept_b.read_text() == 'changed b\n' and len(child) == 6
            gate.reply = allow
            gate.release()
        assert finished.wait(8), 'parent did not finish'
    finally:
        for gate in gates:
            gate.release()
    done = wait_turn(h, sid, turn['id'])
    assert done['status'] == 'completed' and done['output'] == 'files-parent-done', done
    assert approved.read_bytes() == content.encode()
    assert not denied_write.exists()
    assert batch_ok_a.read_bytes() == batch_content.encode()
    assert batch_ok_b.read_bytes() == batch_content.encode()
    assert not batch_no_a.exists() and not batch_no_b.exists()
    assert kept_a.read_text() == 'changed a\n' and kept_b.read_text() == 'changed b\n'


def check_read_no_approval(h):
    stop_idle_server(h)
    h.config['subagent'] = {'approval': 'parent'}
    h.config.pop('mcp_servers', None)
    h.save()
    target = h.root / 'approval-read.txt'
    target.write_text('read-only-data\n', encoding='utf-8')
    parent, child = [], []
    start = len(h.requests)

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            n = len(child)
            assert 'Approval requested for' not in json.dumps(body)
            if n == 1:
                return [
                    ('stat', {'path': target.name}),
                    ('write', {'path': 'approval-read-write.txt', 'content': 'bad'}),
                    ('write', {'files': [
                        {'path': 'approval-read-batch-a.txt', 'content': 'bad'},
                        {'path': 'approval-read-batch-b.txt', 'content': 'bad'}]}),
                    ('edit', {'path': target.name, 'old_string': 'read-only-data',
                              'new_string': 'bad'}),
                    ('edit', {'files': [
                        {'path': target.name, 'edits': [
                            {'old_string': 'read-only-data', 'new_string': 'bad'}]},
                        {'path': 'approval-read-edit-batch.txt', 'edits': [
                            {'old_string': 'x', 'new_string': 'bad'}]}]}),
                    ('shell', {'command': 'touch approval-read-shell'}),
                ]
            assert n == 2, n
            items = results(body)
            assert len(items) == 6, items
            info = json.loads(items[0])
            assert info['kind'] == 'file' and info['bytes'] == target.stat().st_size, info
            assert all('not enabled' in item for item in items[1:]), items
            return 'read-worker-done'
        parent.append(body)
        assert 'Approval requested for' not in json.dumps(body)
        if len(parent) == 1:
            return [delegate(action='message', name='readcheck', message='inspect only')]
        if 'read-worker-done' in str(body['messages']):
            return 'read-parent-done'
        return [delegate(action='wait', name='readcheck')]

    h.script = respond
    reply = h.run('ask', '--tools', 'read', 'read approval')
    assert reply['turn']['output'] == 'read-parent-done', reply
    assert len(child) == 2 and len(parent) >= 2
    assert all('Approval requested for' not in json.dumps(body) for body in h.requests[start:])
    assert target.read_text() == 'read-only-data\n'
    for absent in ('approval-read-write.txt', 'approval-read-batch-a.txt',
                   'approval-read-batch-b.txt', 'approval-read-edit-batch.txt',
                   'approval-read-shell'):
        assert not (h.root / absent).exists()
    assert all(agent.get('approval') is None for agent in agent_list(h, reply['session']))


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-approval-') as tmp, Harness(tmp) as h:
        sid = check_parent(h)
        check_large_payload(h)
        check_sync_task(h, sid)
        check_direct_tui(h, sid)
        check_stale_and_stop(h, sid)
        check_user_policy(h)
        check_anonymous_sync(h)
        check_file_approvals(h)
        check_read_no_approval(h)
    print('PASS: subagent approvals, parent/user policies, near-limit payloads, file tool approvals, '
          'read isolation, anonymous sync tasks, RPC/TUI decisions, stale IDs, stop and single execution')
