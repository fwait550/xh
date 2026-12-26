"""Recover unstarted work and unconsumed reports without repeating an effect."""
import os
import re
import signal
import sqlite3
import tempfile
import threading
import time

from agent_status import agents, wait_agent
from models import request
from tools import Harness, can_delegate, delegate, results


def send(name, task, key):
    return delegate(action='message', name=name, message=task, message_id=key)


def crash(h):
    effect = h.root / 'effect'
    sid = h.run('new', '--mode', 'full')['session']
    held = threading.Event()
    release = threading.Event()
    parent = []

    def before(body):
        if can_delegate(body):
            parent.append(body)
            if len(parent) == 1:
                return [send('editor', 'already running', 'first'),
                        send('editor', 'still queued', 'second'),
                        send('reader', 'done before crash', 'third')]
            assert release.wait(10)
            return 'lost answer'
        if body['messages'][-1]['role'] == 'tool':
            held.set()
            assert release.wait(10)
            return 'lost result'
        task = body['messages'][-1]['content']
        if task == 'already running':
            return [('shell', {'command': 'echo once >> effect'})]
        assert task == 'done before crash', task
        return 'saved-report-marker'

    h.script = before
    try:
        h.run('ask', '--session', sid, '--detach', 'before crash')
        assert held.wait(5)
        deadline = time.monotonic() + 5
        while True:
            workers = agents(h, sid)
            if workers.get('reader', {}).get('state') == 'completed':
                break
            assert time.monotonic() < deadline, workers
            time.sleep(0.01)
        assert workers['editor']['queued'] == 1
        assert effect.read_text() == 'once\n'
        os.kill(h.run('server', 'status')['pid'], signal.SIGKILL)
        while h.run('server', 'status')['running']:
            assert time.monotonic() < deadline
            time.sleep(0.01)
    finally:
        release.set()

    parent.clear()
    resumed = []

    def after(body):
        if not can_delegate(body):
            resumed.append(body['messages'][-1]['content'])
            return 'queued-result'
        parent.append(body)
        if len(parent) == 1:
            text = str(body['messages'])
            assert 'state=interrupted' in text and 'saved-report-marker' in text, text
            assert 'work_id=' in text and 'report_id=' in text
            return [delegate(action='wait', name='editor')]
        assert 'queued-result' in str(body['messages'])
        return 'recovered'

    h.script = after
    result = h.run('ask', '--session', sid, 'resume')
    assert result['turn']['output'] == 'recovered'
    assert resumed == ['still queued'], resumed
    assert effect.read_text() == 'once\n'
    h.run('server', 'stop')
    h.script = [[send('editor', 'still queued', 'second'),
                 send('editor', 'changed task', 'second')], 'deduplicated']
    reply = h.run('ask', '--session', sid, 'repeat admission')
    assert reply['turn']['output'] == 'deduplicated'
    assert 'Recovered subagent report' not in str(h.requests[-2]['messages'])
    duplicate, conflict = results(h.requests[-1])[-2:]
    assert 'Already accepted' in duplicate and 'different task' in conflict
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        records = db.execute('SELECT message_id,state,report FROM agent_work ORDER BY message_id').fetchall()
        assert records == [('first', 'interrupted', None), ('second', 'completed', None),
                           ('third', 'completed', None)], records
    print('PASS: interrupted effect runs once, pending report and queued task survive a crash, retries deduplicate')

    # A partial batch must not discard an existing worker's history.
    h.script = [[delegate(action='close', agents=['editor', 'missing'])], 'invalid batch']
    h.run('ask', '--session', sid, 'batch invalid')
    assert results(h.requests[-1])[-1].startswith('Tool error')
    assert set(agents(h, sid)) == {'editor', 'reader'}
    h.script = [[delegate(action='close', agents=['editor', 'reader'])], 'closed']
    h.run('ask', '--session', sid, 'batch close')
    archived = agents(h, sid)
    assert {a['archived_name'] for a in archived.values()} == {'editor', 'reader'}
    assert all(name.startswith('archive-') for name in archived)
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        assert db.execute("SELECT count(*) FROM agent_work WHERE report IS NOT NULL OR state IN ('running','queued')").fetchone() == (0,)
    print('PASS: batch close validates every name and archives history without pending work')


def queued_direct(h):
    effect = h.root / 'effect'
    sid = h.run('new', '--mode', 'full')['session']
    held = threading.Event()
    release = threading.Event()
    parent = []

    def before(body):
        if can_delegate(body):
            parent.append(body)
            if len(parent) == 1:
                return [send('editor', 'already running', 'first'),
                        send('editor', 'still queued', 'second'),
                        send('editor', 'also queued', 'third')]
            assert release.wait(10)
            return 'lost answer'
        last = body['messages'][-1]
        if last['role'] == 'tool':
            held.set()
            assert release.wait(10)
            return 'lost result'
        task = last['content']
        if task == 'already running':
            return [('shell', {'command': 'echo once >> effect'})]
        assert task in ('still queued', 'also queued'), task
        return 'saved-report-marker'

    h.script = before
    try:
        h.run('ask', '--session', sid, '--detach', 'before crash')
        assert held.wait(5)
        deadline = time.monotonic() + 5
        while True:
            workers = agents(h, sid)
            if workers.get('editor', {}).get('queued') == 2:
                break
            assert time.monotonic() < deadline, workers
            time.sleep(0.01)
        assert effect.read_text() == 'once\n'
        os.kill(h.run('server', 'status')['pid'], signal.SIGKILL)
        while h.run('server', 'status')['running']:
            assert time.monotonic() < deadline
            time.sleep(0.01)
    finally:
        release.set()

    parent.clear()
    children = []

    def after(body):
        if can_delegate(body):
            parent.append(body)
            text = str(body['messages'])
            if ('state=interrupted' in text
                    and 'queued-final-marker' in text
                    and 'also-queued-final-marker' in text):
                return 'normal-parent-answer'
            return 'delivery-pending'
        last = body['messages'][-1]
        assert last['role'] == 'user', body['messages']
        task = last['content']
        children.append(task)
        if task == 'still queued':
            return 'queued-final-marker'
        if task == 'also queued':
            return 'also-queued-final-marker'
        if task == 'new task':
            return 'new-task-marker'
        assert task == 'follow-up', task
        return 'follow-up-marker'

    h.script = after
    direct = h.run('ask', '--session', sid, '/agent editor new task')
    assert direct['turn']['status'] == 'completed', direct
    assert direct['turn']['output'] == 'new-task-marker', direct
    assert children == ['still queued', 'also queued', 'new task'], children
    assert effect.read_text() == 'once\n'

    normal = h.run('ask', '--session', sid, 'normal message')
    assert normal['turn']['output'].endswith('normal-parent-answer'), normal
    messages = str([body['messages'] for body in parent])
    assert 'state=interrupted' in messages and 'already running' in messages, messages
    assert 'queued-final-marker' in messages and 'still queued' in messages, messages
    assert 'also-queued-final-marker' in messages and 'also queued' in messages, messages

    children.clear()
    follow = h.run('ask', '--session', sid, '/agent editor follow-up')
    assert follow['turn']['status'] == 'completed', follow
    assert follow['turn']['output'] == 'follow-up-marker', follow
    assert children == ['follow-up'], children
    assert effect.read_text() == 'once\n'
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        records = db.execute('SELECT message_id,state,report FROM agent_work ORDER BY rowid').fetchall()
        assert records[0] == ('first', 'interrupted', None), records
        assert records[1:3] == [('second', 'completed', None), ('third', 'completed', None)], records
        assert len(records) == 5 and all(state == 'completed' for _, state, _ in records[3:]), records
    h.run('server', 'stop')
    print('PASS: direct /agent recovers older queued work first, keeps reports and does not repeat effects')


def unacknowledged(h):
    sid = h.run('new', '--mode', 'read')['session']
    parent = []
    workers = []

    def respond(body):
        if not can_delegate(body):
            workers.append(body)
            return 'completed-before-parent-error'
        parent.append(body)
        if len(parent) == 1:
            return [send('reader', 'quick read', 'request')]
        if 'completed-before-parent-error' in str(body['messages']):
            return ''  # Fail after receiving the report but before committing the answer.
        return [delegate(action='wait', name='reader')]

    h.script = respond
    failed = h.run('ask', '--session', sid, 'request report', success=False)
    assert failed['turn']['status'] == 'interrupted'
    ids = re.search(r'work_id=[a-f0-9]{32} report_id=[a-f0-9]{32}', str(parent[-1]['messages']))
    assert ids and len(workers) == 1
    h.run('server', 'stop')
    h.script = ['received', 'done']
    h.run('ask', '--session', sid, 'recover')
    assert 'Recovered subagent report from reader' in str(h.requests[-1]['messages'])
    assert ids.group() in str(h.requests[-1]['messages']) and can_delegate(h.requests[-1])
    h.run('ask', '--session', sid, 'once more')
    assert 'Recovered subagent report' not in str(h.requests[-1]['messages'])
    print('PASS: a parent failure redelivers the same report ID until acknowledgement')


def cancel(h):
    sid = h.run('new', '--mode', 'read')['session']
    parent = []

    def respond(body):
        if not can_delegate(body):
            assert body['messages'][-1]['content'] == 'first task'
            return [delegate(action='message', name='parent', kind='question', message='which file?')]
        parent.append(body)
        if len(parent) == 1:
            return [send('worker', 'first task', 'one'), send('worker', 'queued task', 'two')]
        if 'which file?' not in str(body['messages']):
            return [delegate(action='wait', name='worker')]
        h.started.set()
        assert h.release.wait(8)
        return 'discarded'

    h.script = respond
    try:
        h.run('ask', '--detach', '--session', sid, 'cancel question')
        assert h.started.wait(5)
        worker = agents(h, sid)['worker']
        assert worker['state'] == 'waiting_for_reply' and worker['queued'] == 1, worker
        assert worker['progress']['waiting_reason'] == 'question', worker
        assert h.run('cancel', sid)['turn']['status'] == 'cancelled'
        stopped = wait_agent(h, sid, 'worker', lambda a: not a['running'])
        assert stopped['state'] == 'cancelled' and stopped['queued'] == 0, stopped
    finally:
        h.release.set()
    h.run('server', 'stop')
    h.script = ['fresh answer']
    assert h.run('ask', '--session', sid, 'new task')['turn']['output'] == 'fresh answer'
    assert 'Recovered subagent report' not in str(h.requests[-1])
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        states = db.execute('SELECT state,report FROM agent_work').fetchall()
        assert states == [('cancelled', None)] * 2, states
    print('PASS: parent cancellation clears outstanding questions and queued work across restarts')


def branches(h):
    h.config['subagent'] = {'report': 'every_turn'}
    h.save()
    sid = h.run('new', '--mode', 'read')['session']
    h.script = ['seed', 'private-branch-report', 'other branch', 'back again', 'last turn']
    h.run('ask', '--session', sid, '--request-id', 'base', 'base')
    h.run('ask', '--session', sid, '--request-id', 'worker', '/agent inspector inspect')

    def jump(target):
        tree = request(h, op='tree', session=sid)
        assert request(h, op='navigate', session=sid, seq=tree['seq'], target=target)['type'] == 'navigated'

    jump('base:a')
    h.run('ask', '--session', sid, 'new branch')
    assert 'private-branch-report' not in str(h.requests[-1])
    jump('worker:a')
    h.run('ask', '--session', sid, 'original branch')
    assert 'Recovered subagent report from inspector' in str(h.requests[-1])
    h.run('ask', '--session', sid, 'again')
    assert 'Recovered subagent report' not in str(h.requests[-1])
    print('PASS: report delivery stays on the correct conversation branch and is acknowledged once')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-agent-restart-') as tmp, Harness(tmp) as h:
        crash(h)
    with tempfile.TemporaryDirectory(prefix='xh-agent-branch-') as tmp, Harness(tmp) as h:
        branches(h)
    with tempfile.TemporaryDirectory(prefix='xh-agent-cancel-') as tmp, Harness(tmp) as h:
        cancel(h)
    with tempfile.TemporaryDirectory(prefix='xh-agent-ack-') as tmp, Harness(tmp) as h:
        unacknowledged(h)
    with tempfile.TemporaryDirectory(prefix='xh-agent-direct-') as tmp, Harness(tmp) as h:
        queued_direct(h)
