"""Exercise real xh tool calls against a scripted loopback model."""
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal import BINARY

MODEL = 'demo/solver'
OTHER = 'demo/other'
LAB = 'lab'
PRIVATE = 'private-fixture-reasoning'
READ_TOOLS = {'read', 'grep', 'glob', 'stat', 'subagent'}
EDIT_TOOLS = READ_TOOLS | {'edit', 'write'}
FULL_TOOLS = EDIT_TOOLS | {'shell'}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        app = self.server.app
        raw = self.rfile.read(int(self.headers['Content-Length']))
        body = json.loads(raw)
        assert self.path == '/v1/chat/completions' and body['model'] in app.models and body['stream']
        with app.lock:
            app.requests.append(body)
            app.request_sizes.append(len(raw))
            fail = app.fail_next > 0
            usage = None
            if fail:
                app.fail_next -= 1
            elif app.emit_usage:
                app.usage_seq += 1
                total = app.usage_step * app.usage_seq
                usage = {'prompt_tokens': total - app.usage_completion,
                         'completion_tokens': app.usage_completion,
                         'total_tokens': total}
                if app.cached_input is not None:
                    usage['prompt_tokens_details'] = {'cached_tokens': app.cached_input}
        if app.delay:
            time.sleep(app.delay)
        if fail:
            payload = json.dumps({'error': {'message': 'fixture failure'}}).encode()
            self.send_response(500)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError, OSError):
                pass
            return
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()

        def emit(delta, reason=None):
            event = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
            self.wfile.write(b'data: ' + json.dumps(event, ensure_ascii=False).encode() + b'\n\n')

        try:
            response = app.script(body) if callable(app.script) else app.script.pop(0)
            if isinstance(response, str):
                emit({'content': response}, 'stop')
            else:
                emit({'reasoning_content': PRIVATE})
                for i, (name, args) in enumerate(response):
                    data = json.dumps(args, ensure_ascii=False)
                    cut = len(data) // 2
                    emit({'tool_calls': [{'index': i, 'type': 'function',
                                          'id': f'call-{len(app.requests)}-{i}',
                                          'function': {'name': name, 'arguments': data[:cut]}}]})
                    if name == app.hold:
                        app.started.set()
                        assert app.release.wait(10)
                    emit({'tool_calls': [{'index': i, 'function': {'arguments': data[cut:]}}]})
                emit({}, 'tool_calls')
            if usage is not None:
                with app.lock:
                    app.usage_totals.append(usage['total_tokens'])
                frame = {'choices': [], 'usage': usage}
                self.wfile.write(b'data: ' + json.dumps(frame).encode() + b'\n\n')
            self.wfile.write(b'data: [DONE]\n\n')
        except (BrokenPipeError, ConnectionResetError):
            pass


class ModelTraffic:
    """Shared loopback state for the main harness and additional gateways."""
    def __init__(self):
        self.lock = threading.Lock()
        self.requests, self.script = [], []
        self.hold = None
        self.started, self.release = threading.Event(), threading.Event()
        self.fail_next = 0
        self.delay = 0.0
        self.emit_usage = False
        self.usage_step = 100
        self.usage_completion = 20
        self.cached_input = None
        self.reset_metrics()

    def reset_metrics(self):
        with self.lock:
            self.request_sizes = []
            self.usage_totals = []
            self.usage_seq = 0


class Harness(ModelTraffic):
    def __init__(self, tmp):
        super().__init__()
        self.root = Path(tmp) / 'project'
        self.profile = Path(tmp) / 'profile'
        self.profile.mkdir(mode=0o700)
        self.root.mkdir()
        self.env = dict(HOME=tmp, XH_HOME=str(self.profile), LANG='C.UTF-8', TERM='xterm-256color')
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.app = self
        self.url = f'http://127.0.0.1:{self.server.server_port}/v1'
        efforts = {level: {'reasoning_effort': level} for level in ('low', 'high', 'persistent')}
        self.config = {'provider': LAB, 'model': MODEL}
        self.providers = {LAB: {'base_url': self.url, 'model_metadata': {
            MODEL: {'default_effort': 'persistent', 'reasoning_efforts': efforts},
        }}}
        self.models = {MODEL}
        self.save()

    def save(self):
        (self.profile / 'settings.json').write_text(json.dumps(self.config))
        (self.profile / 'models.json').write_text(json.dumps({'providers': self.providers}))

    def __enter__(self):
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *args):
        self.release.set()
        try:
            status = self.run('server', 'status')
            if status['running'] and status['busy']:
                os.kill(status['pid'], signal.SIGTERM)
            else:
                self.run('server', 'stop')
        finally:
            self.server.shutdown()
            self.server.server_close()

    def run(self, *args, success=True, cwd=None):
        r = subprocess.run([BINARY, *args, '--json'], cwd=cwd or self.root, env=self.env,
                           capture_output=True, timeout=12)
        assert (r.returncode == 0) == success, (r.stdout, r.stderr)
        return json.loads(r.stdout or r.stderr)


def names(request):
    return {tool['function']['name'] for tool in request.get('tools', [])}


def delegate(**options):
    return ('subagent', options)


def schema(request, name):
    tool = next((tool['function'] for tool in request.get('tools', [])
                 if tool['function']['name'] == name), None)
    return tool['parameters'] if tool else None


def properties(request, name):
    found = schema(request, name)
    return found['properties'] if found else None


def can_delegate(request):
    action = (properties(request, 'subagent') or {}).get('action', {})
    return 'wait' in action.get('enum', [])


def results(request):
    messages = request['messages']
    calls = [c['id'] for m in messages for c in m.get('tool_calls', [])]
    tools = [m for m in messages if m['role'] == 'tool']
    assert [t['tool_call_id'] for t in tools] == calls
    return [t['content'] for t in tools]


def calls(request):
    return [(call['function']['name'], json.loads(call['function']['arguments']))
            for m in request['messages'] if m['role'] == 'assistant'
            for call in m.get('tool_calls', [])]


def check_defaults(h):
    for configured, flag, expected in [
        (None, None, READ_TOOLS),
        ('edit', None, EDIT_TOOLS),
        ('full', None, FULL_TOOLS),
        ('full', 'read', READ_TOOLS),
        ('read', 'edit', EDIT_TOOLS),
        ('read', 'full', FULL_TOOLS),
    ]:
        if configured is not None:
            h.config['mode'] = configured
            h.save()
        h.script = ['scope checked']
        h.run('ask', *(['--mode', flag] if flag else []), 'check scope')
        assert names(h.requests[-1]) == expected, (configured, flag, names(h.requests[-1]))
    h.config.pop('mode')
    h.save()
    print('PASS: default read, settings, and explicit per-session overrides')


def check(h):
    file = h.root / 'notes.txt'
    command = 'printf "ran\\n" >> count; printf "shell-result"'
    h.script = [[('write', {'path': file.name, 'content': 'first 内容\nkeep line\n'})],
                [('edit', {'path': file.name, 'old_string': 'first', 'new_string': 'second'})],
                [('read', {'path': file.name}), ('read', {'path': '.'}),
                 ('grep', {'pattern': 'second', 'path': '.'}), ('glob', {'pattern': '*', 'path': '.'})],
                [('shell', {'command': command})], 'complete']
    reply = h.run('ask', '--tools', 'full', 'test')
    assert reply['turn']['output'] == 'complete' and file.read_text() == 'second 内容\nkeep line\n'
    assert len(h.requests) == 5
    assert names(h.requests[0]) == FULL_TOOLS
    messages = h.requests[-1]['messages']
    assert all(m['reasoning_content'] == PRIVATE for m in messages if m['role'] == 'assistant')
    contents = results(h.requests[-1])
    assert 'second 内容' in contents[2] and 'keep line' in contents[2]
    assert 'notes.txt' in contents[3]
    assert 'notes.txt' in contents[4] and 'second 内容' in contents[4]
    assert 'notes.txt' in contents[5]
    assert 'shell-result' in contents[6]
    assert [s['status'] for s in reply['turn']['tools']] == ['done'] * 7
    assert PRIVATE not in json.dumps(reply)
    same = h.run('ask', '--session', reply['session'], '--request-id', reply['turn']['id'], 'test')
    assert same == reply and len(h.requests) == 5 and (h.root / 'count').read_text() == 'ran\n'
    before = h.requests[-1]
    expected_calls = calls(before)
    expected_results = results(before)
    assert len(expected_calls) == 7 and len(expected_results) == 7
    h.script = ['second answer']
    second = h.run('ask', '--session', reply['session'], 'continue', cwd=h.profile)
    assert second['turn']['output'] == 'second answer' and len(h.requests) == 6
    replay = h.requests[-1]
    assert calls(replay) == expected_calls and results(replay) == expected_results
    assert all(m['reasoning_content'] == PRIVATE for m in replay['messages']
               if m['role'] == 'assistant' and m.get('tool_calls'))
    assert (h.root / 'count').read_text() == 'ran\n'
    history = h.run('history', reply['session'])
    assert PRIVATE not in json.dumps(second) and PRIVATE not in json.dumps(history)
    assert 'shell-result' not in json.dumps(history)
    h.run('server', 'stop')
    h.requests.clear()
    h.script = ['restarted answer']
    restarted = h.run('ask', '--session', reply['session'], 'after restart')
    assert restarted['turn']['output'] == 'restarted answer' and len(h.requests) == 1
    replay = h.requests[-1]
    assert calls(replay) == expected_calls and results(replay) == expected_results
    assert all(m['reasoning_content'] == PRIVATE for m in replay['messages']
               if m['role'] == 'assistant' and m.get('tool_calls'))
    assert (h.root / 'count').read_text() == 'ran\n'
    assert PRIVATE not in json.dumps(restarted)
    assert PRIVATE not in json.dumps(h.run('history', reply['session']))

    h.script = [[('shell', {'command': 'touch forbidden'}),
                 ('write', {'path': 'bad', 'content': 'bad'}),
                 ('edit', {'path': 'bad', 'old_string': 'bad', 'new_string': 'worse'}),
                 ('write', {'files': [{'path': file.name, 'content': 'changed'}]})], 'denied']
    read = h.run('ask', '--tools', 'read', 'read only')
    assert all(s['status'] == 'failed' for s in read['turn']['tools'])
    assert names(h.requests[-1]) == READ_TOOLS
    assert not (h.root / 'forbidden').exists() and not (h.root / 'bad').exists()
    assert file.read_text() == 'second 内容\nkeep line\n'

    h.hold = 'shell'
    h.script = [[('shell', {'command': 'touch never'})]]
    pending = h.run('ask', '--tools', 'full', '--detach', 'partial')
    assert h.started.wait(5)
    cancelled = h.run('cancel', pending['session'])
    assert cancelled['turn']['status'] == 'cancelled'
    h.release.set()
    h.run('ask', '--session', pending['session'], '--request-id', pending['turn']['id'], 'partial', success=False)
    assert not (h.root / 'never').exists()
    print('PASS: split calls, reasoning, file creation and replacement, shell, read-only scope, cancellation and deduplication')


def check_modes(h):
    # Enter directly through the TUI so the first change applies to a real draft.
    from empty import status_id, terminal
    from models import request
    a = terminal(h)
    b = None
    try:
        a.wait(MODEL, '────')
        sid = status_id(a)
        b = terminal(h, 'attach', sid)
        b.wait(MODEL, '────')
        b.send('/status\r')
        b.wait('2 connected', ' ·  read')
        a.send('/mode\r')
        a.wait('read', 'edit', 'full', 'current')
        a.send('\x1b[B\r')
        a.wait('Mode · edit')
        b.wait('2 connected', ' ·  edit')
        b.send('\x1b')
        b.wait(absent=('connected',))
        b.send('keep-this-draft')
        b.wait('keep-this-draft')
        assert not h.requests and not h.run('sessions')['sessions']
        h.script = ['first-answer']
        a.send('first-question\r')
        a.wait_status(None, 'first-answer')
        assert names(h.requests[-1]) == EDIT_TOOLS
        assert [s['id'] for s in h.run('sessions')['sessions']] == [sid]

        # Never promote an accepted turn, including a message still queued.
        h.hold = 'read'
        h.script = [[('read', {'path': '.'})], 'held-answer', 'queued-answer']
        a.send('hold-question\r')
        assert h.started.wait(5)
        a.send('queued-question\x1b[13;3u')
        a.wait('1 queued')
        a.send('/mode full\r')
        a.wait('Wait for running and queued tasks')
        a.send('new-draft')
        a.wait('new-draft', absent=('Wait for running and queued tasks',))
        a.send('\x15')
        a.wait(absent=('new-draft',))
        h.release.set()
        a.wait_status(None, 'queued-answer', absent=('1 queued',))
        assert len(h.requests) == 4 and all(names(r) == EDIT_TOOLS for r in h.requests)

        before = request(h, op='watch', session=sid, after=None)['session']['seq']
        a.send('/mode full\r')
        a.wait('Mode · full')
        b.wait('Mode · full', 'keep-this-draft')
        event = request(h, op='watch', session=sid, after=before)['event']
        assert event['seq'] == before + 1 and event['workspace']['mode'] == 'full', event
        a.send('/mode invalid\r')
        a.wait('Unknown mode')
        assert len(h.requests) == 4
        a.send('\x15')
        a.wait(absent=('invalid',))
        a.detach()
        b.send('\x15')
        b.detach()
    finally:
        h.release.set()
        a.close()
        if b:
            b.close()
    h.run('server', 'stop')
    h.script = ['persisted']
    h.run('ask', '--session', sid, 'persisted-question')
    assert names(h.requests[-1]) == FULL_TOOLS
    viewer = terminal(h, 'attach', sid)
    try:
        viewer.wait('persisted')
        viewer.send('/mode\t')
        viewer.wait('› full', 'current')
        viewer.send('r\t')
        viewer.wait('/mode read')
        viewer.send('\r')
        viewer.wait('Mode · read')
        h.script = [[('edit', {'path': 'blocked', 'old_string': 'a', 'new_string': 'b'}),
                     ('write', {'path': 'blocked', 'content': 'bad'}),
                     ('shell', {'command': 'touch blocked'})], 'denied']
        turn = h.run('ask', '--session', sid, 'downgraded')['turn']
        assert names(h.requests[-1]) == READ_TOOLS
        viewer.wait_status(None, 'denied')
        viewer.send('/tools edit\r')
        viewer.wait('Mode · edit')
        assert [s['status'] for s in turn['tools']] == ['failed', 'failed', 'failed']
        assert not (h.root / 'blocked').exists()
        viewer.detach()
    finally:
        viewer.close()
    print('PASS: shared /mode, draft, busy guard, persistence and actual model requests')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-tools-') as tmp, Harness(tmp) as harness:
        check(harness)
        check_defaults(harness)
    with tempfile.TemporaryDirectory(prefix='xh-modes-') as tmp, Harness(tmp) as harness:
        check_modes(harness)
