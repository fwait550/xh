"""Windows smoke test: native xh.exe with a loopback OpenAI completion model.

Run on Windows: python -B tests/windows_smoke.py target/release/xh.exe
Other platforms exit 0 so tests/*.py can still run on Linux CI.
"""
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

if sys.platform != 'win32':
    print('SKIP: windows_smoke.py only runs on Windows')
    sys.exit(0)

MODEL, LAB, TOKEN = 'demo/windows', 'lab', 'inherited-9f3a'
BINARY = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/release/xh.exe').resolve()
assert BINARY.is_file() and BINARY.suffix.lower() == '.exe', BINARY

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_POST(self):
        app = self.server.app
        body = json.loads(self.rfile.read(int(self.headers.get('Content-Length') or 0)))
        if self.path != '/v1/chat/completions' or body.get('model') != MODEL or body.get('stream') is not True:
            return self.send_error(400)
        with app.lock:
            app.requests.append(body)
            req_no, response = len(app.requests), app.script.pop(0)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        self.close_connection = True
        def emit(delta, reason=None):
            frame = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
            self.wfile.write(b'data: ' + json.dumps(frame, ensure_ascii=False).encode() + b'\n\n')
        try:
            if isinstance(response, str):
                emit({'content': response}, 'stop')
            else:
                for i, (name, args) in enumerate(response):
                    raw = json.dumps(args, ensure_ascii=False)
                    cut = len(raw) // 2
                    emit({'tool_calls': [{'index': i, 'type': 'function', 'id': f'call-{req_no}-{i}',
                                          'function': {'name': name, 'arguments': raw[:cut]}}]})
                    emit({'tool_calls': [{'index': i, 'function': {'arguments': raw[cut:]}}]})
                emit({}, 'tool_calls')
            self.wfile.write(b'data: [DONE]\n\n')
        except OSError:
            pass

class Model:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests, self.script = [], []
        self.httpd = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.httpd.daemon_threads = True
        self.httpd.app = self
        self.url = f'http://127.0.0.1:{self.httpd.server_port}/v1'
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()
    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()

def main():
    temp = tempfile.TemporaryDirectory(prefix='xh-win-')
    tmp = Path(temp.name)
    profile, root = tmp / 'xh home 配置', tmp / 'work space 项目'
    model, env = None, None
    try:
        profile.mkdir()
        root.mkdir()
        (root / '.xh' / 'agents').mkdir(parents=True)
        (root / '.xh' / 'agents' / 'reviewer.md').write_text(
            '---\ndescription: Reviewer\ntools: [read]\nmcp_servers: []\n---\nreviewer-role-marker\n', encoding='utf-8')
        model = Model()
        env = dict(os.environ)
        env.update({'XH_HOME': str(profile), 'XH_WIN_SMOKE_TOKEN': TOKEN})
        providers = {'providers': {LAB: {'protocol': 'openai-completion', 'base_url': model.url,
                                         'model_metadata': {MODEL: {'reasoning_efforts': {}}}}}}
        (profile / 'settings.json').write_text(json.dumps({'provider': LAB, 'model': MODEL}), encoding='utf-8')
        (profile / 'models.json').write_text(json.dumps(providers), encoding='utf-8')
        def data(*args, success=True):
            r = subprocess.run([str(BINARY), *args, '--json'], cwd=root, env=env, capture_output=True,
                               timeout=40, encoding='utf-8', errors='replace')
            assert (r.returncode == 0) == success, (args, r.returncode, r.stdout, r.stderr)
            return json.loads(r.stdout or r.stderr)
        def ask(*args, success=True):
            reply = data('ask', *args, success=success)
            assert reply['type'] == 'turn', reply
            return reply['turn']
        def names(request):
            return {tool['function']['name'] for tool in request.get('tools', [])}
        file_name = '笔记 文件.txt'
        created = data('new', '--mode', 'full')
        assert created['type'] == 'created', created
        sid = created['session']
        assert 'reviewer' in data('agents')
        model.script = [
            [('write', {'path': file_name, 'content': '第一版 value\nkeep line\n'})],
            [('edit', {'path': file_name, 'old_string': '第一版', 'new_string': '第二版'})],
            [('read', {'path': file_name}), ('glob', {'pattern': '*.txt', 'path': '.'}),
             ('grep', {'pattern': '第二版', 'path': '.'})],
            [('shell', {'command': 'Write-Output "shell:$env:XH_WIN_SMOKE_TOKEN"; '
                                  'Write-Output (Test-Path -LiteralPath \'笔记 文件.txt\')'})],
            'tools-complete']
        turn = ask('--session', sid, '--request-id', 'smoke-tools', 'run file and shell tools')
        assert turn['status'] == 'completed' and turn['output'] == 'tools-complete', turn
        assert [s['name'] for s in turn['tools']] == ['write', 'edit', 'read', 'glob', 'grep', 'shell']
        assert all(s['status'] == 'done' for s in turn['tools']), [
            m['content'] for m in model.requests[-1]['messages'] if m.get('role') == 'tool']
        assert len(model.requests) == 5 and {'read', 'write', 'edit', 'glob', 'grep', 'shell'} <= names(model.requests[0])
        assert (root / file_name).read_text(encoding='utf-8').replace('\r\n', '\n') == '第二版 value\nkeep line\n'
        checks = [m['content'] for m in model.requests[-1]['messages'] if m['role'] == 'tool']
        assert len(checks) == 6 and all(not c.startswith('Tool error') for c in checks), checks
        assert '第二版 value' in checks[2] and 'keep line' in checks[2], checks[2]
        assert file_name in checks[3] and '第二版' in checks[4] and file_name in checks[4], checks[3:5]
        assert f'shell:{TOKEN}' in checks[5] and 'True' in checks[5], checks[5]
        status = data('server', 'status')
        assert status['type'] == 'server' and status['running'] is True and status['model'] == MODEL, status
        assert isinstance(status['pid'], int) and status['busy'] == 0 and status['connected'] == 0, status
        first_pid = status['pid']
        second = 'nested/other.txt'
        model.script = [
            [('write', {'files': [{'path': second, 'content': 'first'},
                                  {'path': 'nested/附注.txt', 'content': '笔记'}]})],
            [('edit', {'files': [
                {'path': file_name, 'edits': [{'old_string': 'keep line', 'new_string': 'last line'}]},
                {'path': second, 'edits': [{'old_string': 'first', 'new_string': 'second'}]}]})],
            [('stat', {'path': second})],
            'batch-complete']
        batch = ask('--session', sid, 'batch write, edit and inspect')
        assert [s['status'] for s in batch['tools']] == ['done'] * 3, [
            m['content'] for m in model.requests[-1]['messages'] if m.get('role') == 'tool']
        assert 'last line' in (root / file_name).read_text(encoding='utf-8')
        assert (root / second).read_text(encoding='utf-8') == 'second'
        assert (root / 'nested/附注.txt').read_text(encoding='utf-8') == '笔记'
        assert not list(root.rglob('.xh-tmp-*'))
        (root / '.env').write_text('fixture-env', encoding='utf-8')
        (root.parent / 'outside').write_text('fixture-parent', encoding='utf-8')
        os.link(root / file_name, root / 'alias.txt')
        paths = ['.env', 'alias.txt', '../outside', str(profile / 'settings.json')]
        model.script = [[('read', {'path': p}) for p in paths], 'paths-complete']
        accessed = ask('--session', sid, 'read project and external files')
        assert [s['status'] for s in accessed['tools']] == ['done'] * len(paths)
        results = [m['content'] for m in model.requests[-1]['messages'] if m['role'] == 'tool']
        for result, marker in zip(results[-4:], ['fixture-env', 'last line', 'fixture-parent', MODEL], strict=True):
            assert marker in result, result
        data('server', 'stop')
        assert data('server', 'status')['running'] is False
        model.script = ['reviewer-ok']
        agent = ask('--session', sid, '/agent reviewer inspect workspace')
        assert agent['status'] == 'completed' and agent['output'] == 'reviewer-ok', agent
        child = model.requests[-1]
        assert names(child) == {'read'} and 'reviewer-role-marker' in child['messages'][0]['content']
        assert 'inspect workspace' in str(child['messages'])
        model.script = ['remembered-ok']
        follow = ask('--session', sid, '--request-id', 'smoke-follow', 'continue after restart')
        assert follow['status'] == 'completed' and follow['output'] == 'remembered-ok', follow
        restarted = data('server', 'status')
        assert restarted['running'] is True and restarted['pid'] != first_pid, restarted
        context = str(model.requests[-1]['messages'])
        assert 'run file and shell tools' in context and 'tools-complete' in context
        model.script = ['reviewer-second']
        agent2 = ask('--session', sid, '/agent reviewer continue')
        assert agent2['status'] == 'completed' and agent2['output'] == 'reviewer-second', agent2
        child2 = model.requests[-1]
        assert names(child2) == {'read'} and 'reviewer-role-marker' in child2['messages'][0]['content']
        assert 'reviewer-ok' in str(child2['messages']) and 'inspect workspace' in str(child2['messages'])
        before = len(model.requests)
        model.script = [[('read', {'path': file_name})], [('read', {'path': file_name})], 'must-not-run']
        budget = ask('--session', sid, '--request-id', 'smoke-budget', '--max-requests', '2',
                     'budget check', success=False)
        assert budget['status'] == 'interrupted', budget
        assert 'Model request budget exhausted' in (budget.get('error') or ''), budget
        assert budget['max_requests'] == 2 and budget['stats']['requests'] == 2, budget['stats']
        assert budget['stats']['max_requests'] == 2 and budget['stats']['tools'] == {'read': 2}
        assert len(model.requests) == before + 2 and model.script == ['must-not-run'], model.script
        data('server', 'stop')
        assert data('server', 'status')['running'] is False
        turns = {t['id']: t for t in data('history', sid)['turns']}
        assert turns['smoke-tools']['output'] == 'tools-complete'
        assert turns['smoke-follow']['output'] == 'remembered-ok'
        assert turns['smoke-budget']['status'] == 'interrupted' and turns['smoke-budget']['max_requests'] == 2
        assert 'Model request budget exhausted' in (turns['smoke-budget'].get('error') or '')
        print('PASS: native exe tools, PowerShell env, restart, history, budget and named agent')
    finally:
        try:
            if env:
                result = subprocess.run([str(BINARY), 'server', 'status', '--json'], cwd=root, env=env,
                                        capture_output=True, timeout=15, encoding='utf-8')
                state = json.loads(result.stdout) if result.returncode == 0 else {}
                if state.get('running'):
                    stopped = subprocess.run([str(BINARY), 'server', 'stop', '--json'], cwd=root, env=env,
                                             capture_output=True, timeout=15, encoding='utf-8')
                    if stopped.returncode != 0 and state.get('pid'):
                        os.kill(state['pid'], signal.SIGTERM)
                    time.sleep(0.2)
        except Exception:
            pass
        if model:
            model.close()
        temp.cleanup()


if __name__ == '__main__':
    main()
