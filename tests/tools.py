"""Exercise real xh tool calls against a scripted loopback model."""
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal import BINARY

MODEL = 'group/deepseek-flash'
PRIVATE = 'private-fixture-reasoning'


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        app = self.server.app
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert self.path == '/v1/chat/completions' and body['model'] == MODEL and body['stream']
        app.requests.append(body)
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
            self.wfile.write(b'data: [DONE]\n\n')
        except (BrokenPipeError, ConnectionResetError):
            pass


class Harness:
    def __init__(self, tmp):
        self.root = Path(tmp) / 'project'
        self.profile = Path(tmp) / 'profile'
        self.profile.mkdir(mode=0o700)
        self.root.mkdir()
        self.env = dict(HOME=tmp, XH_HOME=str(self.profile), LANG='C.UTF-8', TERM='xterm-256color')
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.app = self
        self.url = f'http://127.0.0.1:{self.server.server_port}/v1'
        self.config = {'provider': {'base_url': self.url, 'model': MODEL}}
        self.requests, self.script = [], []
        self.hold = None
        self.started, self.release = threading.Event(), threading.Event()
        self.save()

    def save(self):
        (self.profile / 'settings.json').write_text(json.dumps(self.config))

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
    return ('read', {'agent': options})


def can_delegate(request):
    for tool in request.get('tools', []):
        agent = tool['function']['parameters']['properties'].get('agent')
        if isinstance(agent, dict):
            actions = agent.get('properties', {}).get('action', {}).get('enum', [])
            if 'wait' in actions:
                return True
    return False


def results(request):
    messages = request['messages']
    calls = [c['id'] for m in messages for c in m.get('tool_calls', [])]
    tools = [m for m in messages if m['role'] == 'tool']
    assert [t['tool_call_id'] for t in tools] == calls
    return [t['content'] for t in tools]


def check_defaults(h):
    for configured, flag, expected in [
        (None, None, {'read'}),
        ('edit', None, {'read', 'edit'}),
        ('full', None, {'read', 'edit', 'shell'}),
        ('full', 'read', {'read'}),
        ('read', 'edit', {'read', 'edit'}),
        ('read', 'full', {'read', 'edit', 'shell'}),
    ]:
        if configured is not None:
            h.config['tools'] = configured
            h.save()
        h.script = ['scope checked']
        h.run('ask', *(['--tools', flag] if flag else []), 'check scope')
        assert names(h.requests[-1]) == expected, (configured, flag, names(h.requests[-1]))
    h.config.pop('tools')
    h.save()
    print('PASS: default read, settings, and explicit per-session overrides')


def check(h):
    file = h.root / 'notes.txt'
    command = 'printf "ran\\n" >> count; printf "shell-result"'
    h.script = [[('edit', {'path': file.name, 'content': 'first 内容'})],
                [('edit', {'path': file.name, 'content': 'second 内容'})],
                [('read', {'path': file.name}), ('read', {'path': '.'})],
                [('shell', {'command': command})], 'complete']
    reply = h.run('ask', '--tools', 'full', 'test')
    assert reply['turn']['output'] == 'complete' and file.read_text() == 'second 内容'
    assert len(h.requests) == 5
    assert names(h.requests[0]) == {'read', 'edit', 'shell'}
    messages = h.requests[-1]['messages']
    assert all(m['reasoning_content'] == PRIVATE for m in messages if m['role'] == 'assistant')
    contents = results(h.requests[-1])
    assert 'second 内容' in contents[2] and 'notes.txt' in contents[3] and 'shell-result' in contents[4]
    assert [s['status'] for s in reply['turn']['tools']] == ['done'] * 5
    assert PRIVATE not in json.dumps(reply)
    same = h.run('ask', '--session', reply['session'], '--request-id', reply['turn']['id'], 'test')
    assert same == reply and len(h.requests) == 5 and (h.root / 'count').read_text() == 'ran\n'
    h.script = ['second answer']
    h.run('ask', '--session', reply['session'], 'continue', cwd=h.profile)
    assert PRIVATE not in json.dumps(h.requests[-1])
    for db in h.profile.glob('sessions.sqlite3*'):
        assert PRIVATE.encode() not in db.read_bytes() and b'shell-result' not in db.read_bytes()

    h.script = [[('shell', {'command': 'touch forbidden'}), ('edit', {'path': 'bad', 'content': 'bad'})], 'denied']
    read = h.run('ask', '--tools', 'read', 'read only')
    assert all(s['status'] == 'failed' for s in read['turn']['tools'])
    assert names(h.requests[-1]) == {'read'}
    assert not (h.root / 'forbidden').exists() and not (h.root / 'bad').exists()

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


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-tools-') as tmp, Harness(tmp) as harness:
        check(harness)
        check_defaults(harness)
