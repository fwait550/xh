"""Probe subagent progress without leaking model text, arguments, paths or results."""
import json
import tempfile
import threading
import time

from models import request
from tools import Handler, Harness, MODEL, PRIVATE, can_delegate, delegate

PROGRESS_KEYS = {
    'phase', 'tools_started', 'tools_finished', 'tools_failed',
    'current_tool', 'last_tool', 'output_bytes', 'model_requests',
    'context_tokens', 'last_activity_ms',
}


def stream(self):
    app = self.server.app
    body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
    assert self.path == '/v1/chat/completions' and body['model'] == MODEL and body['stream']
    app.requests.append(body)
    try:
        response = app.script(body) if callable(app.script) else app.script.pop(0)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        events = []

        def emit(delta, reason=None):
            frame = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
            events.append('data: ' + json.dumps(frame, ensure_ascii=False) + '\n\n')

        if isinstance(response, str):
            emit({'content': response}, 'stop')
        else:
            emit({'reasoning_content': PRIVATE})
            for i, (name, args) in enumerate(response):
                emit({'tool_calls': [{'index': i, 'type': 'function',
                                      'id': f'call-{len(app.requests)}-{i}',
                                      'function': {'name': name,
                                                   'arguments': json.dumps(args, ensure_ascii=False)}}]})
            emit({}, 'tool_calls')
        events.append('data: ' + json.dumps({'choices': [], 'usage': {'total_tokens': 321}}) + '\n\n')
        events.append('data: [DONE]\n\n')
        self.wfile.write(''.join(events).encode())
    except (BrokenPipeError, ConnectionResetError, OSError):
        pass


def agents(h, sid):
    reply = request(h, op='agents', session=sid, action='status')
    assert reply['type'] == 'agents', reply
    return {agent['name']: agent for agent in reply['agents']}


def wait_agent(h, sid, name, predicate, timeout=6):
    end = time.monotonic() + timeout
    while True:
        found = agents(h, sid).get(name)
        if found is not None and predicate(found):
            return found
        assert time.monotonic() < end, found
        time.sleep(0.01)


def check(h):
    (h.root / 'notes.txt').write_text('tool-result-secret')
    sid = h.run('new', '--tools', 'read')['session']
    long_task = 'inspect ' + 'x' * 200 + '\nSECOND-LINE-SECRET'
    final = 'child final 内容'

    def reader(body):
        last = body['messages'][-1]
        if last['role'] == 'user':
            assert last['content'] == long_task
            return [('read', {'path': 'notes.txt'})]
        assert last['role'] == 'tool' and 'tool-result-secret' in last['content']
        return final

    h.script = reader
    before = int(time.time() * 1000)
    h.run('ask', '--session', sid, '/agent reader ' + long_task)
    after = int(time.time() * 1000)
    info = agents(h, sid)['reader']
    p = info['progress']
    assert info['running'] is False and info['queued'] == 0
    assert info['task'] == long_task.split('\n')[0][:160] and len(info['task']) == 160
    assert before <= info['started_at_ms'] <= after
    assert set(p) == PROGRESS_KEYS
    assert p['phase'] == 'completed'
    assert (p['tools_started'], p['tools_finished'], p['tools_failed']) == (1, 1, 0)
    assert p['current_tool'] is None and p['last_tool'] == {'name': 'read', 'status': 'done'}
    assert p['output_bytes'] == len(final.encode()) and p['model_requests'] == 2
    assert p['context_tokens'] == 321
    assert info['started_at_ms'] <= p['last_activity_ms'] <= after
    raw = json.dumps(info, ensure_ascii=False)
    for secret in (PRIVATE, 'tool-result-secret', 'notes.txt', 'SECOND-LINE-SECRET', final):
        assert secret not in raw, (secret, raw)
    assert '%' not in raw and 'percent' not in raw.lower()

    def failer(body):
        last = body['messages'][-1]
        if last['role'] == 'user':
            return [('read', {'path': 'missing-secret-file'})]
        return 'failed answer'

    h.script = failer
    h.run('ask', '--session', sid, '/agent failer fail task')
    p = agents(h, sid)['failer']['progress']
    assert (p['tools_started'], p['tools_finished'], p['tools_failed']) == (1, 0, 1)
    assert p['last_tool'] == {'name': 'read', 'status': 'failed'} and p['phase'] == 'completed'
    assert p['output_bytes'] == len('failed answer'.encode()) and p['model_requests'] == 2
    assert 'missing-secret-file' not in json.dumps(agents(h, sid)['failer'])

    started, release = threading.Event(), threading.Event()

    def holder(body):
        last = body['messages'][-1]
        if last['role'] == 'user':
            assert last['content'] == 'holder task'
            started.set()
            assert release.wait(10)
            return [('read', {'path': 'notes.txt'})]
        return 'holder final'

    h.script = holder
    h.run('ask', '--session', sid, '--detach', '/agent holder holder task')
    assert started.wait(5)
    info = wait_agent(h, sid, 'holder', lambda a: a['progress']['phase'] == 'calling_model')
    p = info['progress']
    assert info['running'] and info['queued'] == 0 and info['task'] == 'holder task'
    assert p['phase'] == 'calling_model' and p['model_requests'] == 0 and p['tools_started'] == 0
    assert p['current_tool'] is None and p['last_tool'] is None
    assert p['output_bytes'] == 0 and p['context_tokens'] is None
    old_started = info['started_at_ms']
    stopped = request(h, op='agents', session=sid, action={'stop': 'holder'})
    assert stopped['type'] == 'agents'
    info = wait_agent(h, sid, 'holder', lambda a: a['progress']['phase'] == 'interrupted')
    assert info['running'] is False and info['queued'] == 0 and info['task'] == 'holder task'
    assert info['progress']['current_tool'] is None
    release.set()
    h.script = lambda body: 'new answer'
    h.run('ask', '--session', sid, '/agent holder new task')
    info = agents(h, sid)['holder']
    p = info['progress']
    assert info['task'] == 'new task' and info['started_at_ms'] >= old_started
    assert p['phase'] == 'completed' and p['tools_started'] == 0 and p['last_tool'] is None
    assert p['model_requests'] == 1 and p['context_tokens'] == 321
    assert p['output_bytes'] == len('new answer'.encode())
    duration = info['elapsed_ms']
    assert info['state'] == 'completed' and duration >= 0
    closed = request(h, op='agents', session=sid, action={'close': 'holder'})
    assert closed['type'] == 'agents' and all(a['name'] != 'holder' for a in closed['agents'])
    archive, = (a for a in closed['agents'] if a.get('archived_name') == 'holder')
    assert archive['elapsed_ms'] == duration and archive['state'] == 'completed'
    h.script = lambda body: 'after close answer'
    h.run('ask', '--session', sid, '/agent holder after close')
    info = agents(h, sid)['holder']
    assert info['task'] == 'after close' and info['progress']['phase'] == 'completed'
    assert info['progress']['model_requests'] == 1 and info['progress']['tools_started'] == 0

    qstarted, qrelease = threading.Event(), threading.Event()

    def queue(body):
        last = body['messages'][-1]
        if can_delegate(body):
            if last['role'] == 'tool':
                return 'parent waiting'
            assert last['content'] == 'queue start'
            return [delegate(action='message', name='queue', message='first task'),
                    delegate(action='message', name='queue', message='second task')]
        if last['role'] == 'user':
            assert last['content'] == 'first task'
            qstarted.set()
            assert qrelease.wait(10)
            return 'first answer'
        return 'second answer'

    h.script = queue
    turn = h.run('ask', '--session', sid, '--detach', 'queue start')['turn']
    assert qstarted.wait(5)
    info = wait_agent(h, sid, 'queue',
                      lambda a: a['running'] and a['queued'] == 1
                      and a['progress']['phase'] == 'calling_model')
    assert info['task'] == 'first task' and info['started_at_ms'] is not None
    request(h, op='agents', session=sid, action={'stop': 'queue'})
    info = wait_agent(h, sid, 'queue',
                      lambda a: not a['running'] and a['queued'] == 0
                      and a['progress']['phase'] == 'interrupted')
    assert info['task'] == 'first task'
    qrelease.set()
    h.run('ask', '--session', sid, '--request-id', turn['id'], 'queue start')

    h.script = lambda body: 'saved answer'
    h.run('ask', '--session', sid, '/agent history-agent saved task first line\nignored second')
    seen = []

    def main_status(body):
        last = body['messages'][-1]
        if last['role'] == 'tool':
            seen.append(json.loads(last['content']))
            return 'status checked'
        if last['content'] == 'filter status':
            return [delegate(action='status', name='failer')]
        assert last['content'] == 'all status'
        return [delegate(action='status')]

    h.script = main_status
    h.run('ask', '--session', sid, 'filter status')
    h.run('ask', '--session', sid, 'all status')
    assert len(seen) == 2 and [a['name'] for a in seen[0]] == ['failer']
    assert {'reader', 'failer', 'history-agent'} <= {a['name'] for a in seen[1]}
    raw = json.dumps(seen[1], ensure_ascii=False)
    for secret in (PRIVATE, 'tool-result-secret', 'notes.txt', 'SECOND-LINE-SECRET',
                   'missing-secret-file', 'child final 内容', 'failed answer'):
        assert secret not in raw, (secret, raw)

    h.run('server', 'stop')
    h.run('server', 'start')
    roster = agents(h, sid)
    assert roster[archive['name']]['elapsed_ms'] == duration
    assert roster[archive['name']]['archived_name'] == 'holder'
    assert roster['holder']['task'] == 'after close'
    restored = roster['history-agent']
    assert restored['running'] is False and restored['queued'] == 0
    assert restored['task'] == 'saved task first line'
    assert restored.get('progress') is None and restored.get('started_at_ms') is None
    assert 'ignored second' not in json.dumps(restored)
    print('PASS: agent progress phases, tools, usage, privacy, filtering, stop/close, queue and restore')


if __name__ == '__main__':
    Handler.do_POST = stream
    with tempfile.TemporaryDirectory(prefix='xh-agent-status-') as tmp, Harness(tmp) as harness:
        check(harness)
