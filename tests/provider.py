"""End-to-end test for provider streaming through a loopback fake gateway.

Run: python3 -B tests/provider.py target/debug/xh
"""
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal import Terminal
from xh_ipc import request as ipc_request, stream

MODEL = 'fixture-model'
FAKE_KEY = 'xh-fake-key-7c41d9'
ERROR_BODY = 'UPSTREAM_ERROR_BODY_9f2a7c'


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *args):
        pass

    def do_POST(self):
        gw = self.server.gateway
        length = int(self.headers.get('Content-Length') or 0)
        body = json.loads(self.rfile.read(length) or b'{}')
        with gw.lock:
            gw.requests.append({
                'method': self.command,
                'path': self.path,
                'auth': self.headers.get('Authorization'),
                'body': body,
            })
            mode, chunks = gw.mode, list(gw.chunks)
            first, release, done = gw.first_delta, gw.release, gw.hold_done
        if self.path != '/v1/chat/completions':
            self.send_error(404)
            return
        if mode in ('json', 'unauthorized', 'redirect'):
            code = {'json': 200, 'unauthorized': 401, 'redirect': 307}[mode]
            if mode == 'json':
                payload = json.dumps({'choices': [{'message': {'content': 'plain JSON'}, 'finish_reason': 'stop'}]}).encode()
            else:
                payload = json.dumps({'error': {'message': ERROR_BODY}}).encode()
            self.send_response(code)
            if mode == 'redirect':
                self.send_header('Location', '/do-not-follow')
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.send_header('Connection', 'close')
            self.end_headers()
            self.close_connection = True
            self.wfile.write(payload)
            self.wfile.flush()
            return

        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Transfer-Encoding', 'chunked')
        self.send_header('Connection', 'close')
        self.end_headers()
        self.close_connection = True

        def chunk(data):
            self.wfile.write(f'{len(data):X}\r\n'.encode() + data + b'\r\n')
            self.wfile.flush()

        def event(content=None, finish=None, first=False):
            delta = {}
            if first:
                delta['role'] = 'assistant'
            if content is not None:
                delta['content'] = content
            obj = {'id': 'chatcmpl-test', 'object': 'chat.completion.chunk', 'created': 0,
                   'model': MODEL,
                   'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
            data = json.dumps(obj, ensure_ascii=False, separators=(',', ':')).encode()
            return b'data: ' + data + b'\n\n'

        def send(payload, split=False):
            cut = next((i + 1 for i, b in enumerate(payload) if b > 127), len(payload)) if split else len(payload)
            chunk(payload[:cut])
            if cut < len(payload):
                chunk(payload[cut:])

        try:
            if mode == 'interrupt':
                send(event(chunks[0] if chunks else '部分', first=True))
                return
            for index, text in enumerate(chunks):
                send(event(text, first=index == 0), split=index == 1)
            if mode == 'hold':
                first.set()
                release.wait(timeout=12)
            send(event(finish='stop'))
            chunk(b'data: [DONE]\n\n')
            chunk(b'')
        except OSError:
            pass
        finally:
            if mode == 'hold':
                done.set()


class Gateway:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests = []
        self.mode = 'normal'
        self.chunks = []
        self.first_delta = threading.Event()
        self.release = threading.Event()
        self.hold_done = threading.Event()
        self.httpd = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.httpd.daemon_threads = True
        self.httpd.gateway = self
        self.port = self.httpd.server_address[1]
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def configure(self, mode='normal', chunks=()):
        with self.lock:
            self.mode = mode
            self.chunks = list(chunks)
            if mode == 'hold':
                self.first_delta = threading.Event()
                self.release = threading.Event()
                self.hold_done = threading.Event()

    def close(self):
        self.release.set()
        self.httpd.shutdown()
        self.httpd.server_close()


def conversation(body):
    return [(m['role'], m['content']) for m in body['messages'] if m['role'] in ('user', 'assistant')]


def check(home, binary):
    gateway = Gateway()
    profile = Path(home) / 'profile'
    profile.mkdir(mode=0o700)
    settings = {'provider': 'lab', 'model': MODEL, 'mode': 'read'}
    models = {'providers': {'lab': {
        'base_url': f'http://127.0.0.1:{gateway.port}/v1',
        'api_key_env': 'XH_TEST_KEY',
        'model_metadata': {MODEL: {'reasoning_efforts': {}}, 'other-model': {'reasoning_efforts': {}}},
    }}}
    (profile / 'settings.json').write_text(json.dumps(settings, separators=(',', ':')))
    (profile / 'models.json').write_text(json.dumps(models, separators=(',', ':')))
    env = {
        'HOME': home,
        'XH_HOME': str(profile),
        'XH_TEST_KEY': FAKE_KEY,
        'TERM': 'xterm-256color',
        'LANG': 'C.UTF-8',
    }

    def run(*args, timeout=8):
        return subprocess.run([binary, *args], env=env, capture_output=True, timeout=timeout)

    def ok(*args, timeout=8):
        result = run(*args, timeout=timeout)
        assert result.returncode == 0, (
            f'xh {args} exited {result.returncode}: {result.stderr.decode(errors="replace")}'
        )
        return result

    def ask(*args):
        result = ok('ask', '--json', *args)
        reply = json.loads(result.stdout)
        assert reply['type'] == 'turn', reply
        return reply

    def fail(*args):
        result = run(*args)
        assert result.returncode != 0, f'expected failure: {result.stdout!r} {result.stderr!r}'
        output = result.stdout + result.stderr
        assert FAKE_KEY.encode() not in output, 'credential echoed in error output'
        assert ERROR_BODY.encode() not in output, 'upstream error body echoed'
        return result

    try:
        created = json.loads(ok('new', '--json').stdout)
        assert created['type'] == 'created', created
        session = created['session']
        status = json.loads(ok('server', 'status', '--json').stdout)
        assert status['type'] == 'server' and status['running'] is True and status['pid'], status
        pid = status['pid']
        assert status['model'] == MODEL
        viewer = Terminal(env, 'attach', session, binary=binary)
        try:
            viewer.wait(MODEL, '────')
            assert b'No model configured' not in viewer.seen, 'first frame used the wrong model label'
            viewer.send('/status\r')
            viewer.wait('1 connected', MODEL)
            assert not gateway.requests
            viewer.detach()
        finally:
            viewer.close()

        # Normal Chinese SSE response, split across SSE events and HTTP chunks.
        gateway.configure('normal', ['你好，', '这是', '假模型。'])
        prompt1 = '第一问：你好'
        first = ask('--session', session, '--request-id', 'turn-1', prompt1)
        answer1 = '你好，这是假模型。'
        assert first['session'] == session and first['turn']['id'] == 'turn-1'
        assert first['turn']['status'] == 'completed' and first['turn']['output'] == answer1
        assert len(gateway.requests) == 1
        req = gateway.requests[0]
        assert req['method'] == 'POST' and req['path'] == '/v1/chat/completions'
        assert req['auth'] == f'Bearer {FAKE_KEY}'
        assert req['body']['model'] == MODEL and req['body']['stream'] is True
        assert conversation(req['body']) == [('user', prompt1)]

        # Reusing the request ID returns the saved turn without another POST.
        again = ask('--session', session, '--request-id', 'turn-1', prompt1)
        assert again['turn']['id'] == 'turn-1' and again['turn']['status'] == 'completed'
        assert again['turn']['output'] == answer1
        assert len(gateway.requests) == 1

        # Multi-turn context includes the earlier prompt and assistant answer.
        gateway.configure('normal', ['暗号', '是', '蓝鲸。'])
        prompt2 = '第二问：暗号是什么？'
        second = ask('--session', session, '--request-id', 'turn-2', prompt2)
        answer2 = '暗号是蓝鲸。'
        assert second['turn']['status'] == 'completed' and second['turn']['output'] == answer2
        assert len(gateway.requests) == 2
        assert conversation(gateway.requests[1]['body']) == [
            ('user', prompt1), ('assistant', answer1), ('user', prompt2)
        ]

        # HTTP 401 must fail without echoing credentials or the upstream body.
        gateway.configure('unauthorized')
        before = len(gateway.requests)
        refused = fail('ask', '--json', '--session', session, '--request-id', 'turn-401', '触发 401')
        assert b'401' in refused.stderr and '401' in json.loads(refused.stdout)['turn']['error']
        assert len(gateway.requests) == before + 1

        # A stream cut mid-response must fail as well.
        gateway.configure('interrupt', ['半截'])
        before = len(gateway.requests)
        cut = fail('ask', '--json', '--session', session, '--request-id', 'turn-cut', '触发断流')
        partial = json.loads(cut.stdout)['turn']
        assert partial['output'] == '半截' and partial['status'] == 'interrupted', partial
        assert len(gateway.requests) == before + 1

        # Cancel a held stream, then finish the next item before releasing it.
        gateway.configure('hold', ['前半段'])
        detached = ask('--session', session, '--request-id', 'turn-cancel', '--detach', '触发取消')
        assert detached['turn']['id'] == 'turn-cancel'
        assert gateway.first_delta.wait(5), 'gateway did not start streaming'
        mid = json.loads(ok('server', 'status', '--json').stdout)
        assert mid['running'] is True and mid['pid'] == pid and mid['busy'] == 1, mid
        # Observe a committed delta before releasing the response or cancelling.
        with stream(profile, {'op': 'watch', 'session': session}, timeout=4) as watch:
            with watch.makefile('rb') as reader:
                snap = json.loads(reader.readline())['session']
                last = snap['turns'][-1]
                if not last['output']:
                    assert json.loads(reader.readline())['type'] == 'ready'
                    assert json.loads(reader.readline())['event']['text'] == '前半段'
                else:
                    assert last['output'] == '前半段'
        gateway.configure('normal', ['继续', '完成。'])
        next_args = ('--session', session, '--request-id', 'turn-next', '取消后的下一项')
        assert ask('--detach', *next_args)['turn']['status'] == 'queued'
        cancelled = json.loads(ok('cancel', session, '--turn', 'turn-cancel', '--json').stdout)
        assert cancelled['type'] == 'turn' and cancelled['turn']['status'] == 'cancelled'
        assert cancelled['turn']['output'] == '前半段'
        following = ask(*next_args)
        assert following['turn']['status'] == 'completed'
        assert following['turn']['output'] == '继续完成。'
        gateway.release.set()
        assert gateway.hold_done.wait(5), 'held stream handler did not finish'
        raw_history = ok('history', '--json', session)
        history_text = raw_history.stdout + raw_history.stderr
        assert FAKE_KEY.encode() not in history_text and ERROR_BODY.encode() not in history_text
        history = json.loads(raw_history.stdout)
        turns = {turn['id']: turn['status'] for turn in history['turns']}
        assert turns['turn-cancel'] == 'cancelled' and turns['turn-next'] == 'completed'

        assert len(gateway.requests) == 6
        convo = conversation(gateway.requests[-1]['body'])
        assert convo[:4] == [
            ('user', prompt1), ('assistant', answer1), ('user', prompt2), ('assistant', answer2)]
        assert convo[-1] == ('user', '取消后的下一项')
        assert ('user', '触发断流') in convo and ('user', '触发取消') in convo, convo
        assert any(role == 'assistant' and text.startswith('半截') and '[Turn interrupted' in text
                   for role, text in convo), convo
        assert any(role == 'assistant' and text.startswith('前半段') and '[Turn cancelled' in text
                   for role, text in convo), convo
        gateway.configure('redirect')
        assert b'307' in fail('ask', '--session', session, 'redirect').stderr
        assert len(gateway.requests) == 7
        gateway.configure('json')
        assert ask('--session', session, 'no stream')['turn']['output'] == 'plain JSON'
        assert len(gateway.requests) == 8
        for req in gateway.requests:
            assert req['method'] == 'POST' and req['path'] == '/v1/chat/completions'
            assert req['auth'] == f'Bearer {FAKE_KEY}'
            assert req['body']['model'] == MODEL and req['body']['stream'] is True
        status = json.loads(ok('server', 'status', '--json').stdout)
        assert status['running'] is True and status['pid'] == pid and status['busy'] == 0, status
        # Changing an endpoint cannot silently forward a saved conversation.
        settings['model'] = 'other-model'
        (profile / 'settings.json').write_text(json.dumps(settings))
        assert b'server stop' in fail('ask', '--session', session, 'before restart').stderr
        ok('server', 'stop')
        assert b'another provider' in fail('ask', '--session', session, 'after restart').stderr
        assert len(gateway.requests) == 8
        assert len(json.loads(ok('history', session, '--json').stdout)['turns']) == 8
        ok('server', 'stop')
        for path in profile.glob('sessions.sqlite3*'):
            data = path.read_bytes()
            assert FAKE_KEY.encode() not in data and ERROR_BODY.encode() not in data
        del env['XH_TEST_KEY']
        assert b'XH_TEST_KEY' in fail('new', '--json').stderr
        (profile / 'settings.json').write_text('{"provider":{"api_key":"' + FAKE_KEY + '"}}')
        assert b'settings.json' in fail('ask', 'not an echo').stderr
        print('PASS: SSE, context, deduplication, errors, cancel, queue, JSON, credentials and provider changes')
    finally:
        gateway.release.set()
        try:
            status = run('server', 'status', '--json')
            state = json.loads(status.stdout) if status.returncode == 0 else {}
            if state.get('running'):
                if state.get('busy'):
                    try:
                        os.kill(state['pid'], signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                else:
                    run('server', 'stop', '--json')
        finally:
            gateway.close()


def check_missing_model(home, binary):
    profile = Path(home)
    env = dict(HOME=home, XH_HOME=home, TERM='xterm-256color', LANG='C.UTF-8')

    def run(*args):
        return subprocess.run([binary, *args], env=env, capture_output=True, timeout=6)

    def reject(*args):
        result = run('ask', *args, 'unsent-private-text')
        assert result.returncode != 0 and not result.stdout, (args, result.returncode)
        assert b'unsent-private-text' not in result.stderr
        if '--json' in args:
            assert json.loads(result.stderr)['type'] == 'error'
        assert b'No model' in result.stderr and b'settings.json' in result.stderr

    try:
        reject()
        reject('--json', '--detach')
        assert not (profile / 'sessions.sqlite3').exists()
        (profile / 'settings.json').write_text('{"padding":0}')
        sid = json.loads(run('new', '--json').stdout)['session']
        assert b'No model' in run('server', 'status').stdout
        reject('--session', sid, '--json')
        for op in ('submit', 'steer'):
            reply = ipc_request(profile, op=op, route=None, session=sid, id=op,
                                prompt='unsent-private-text')
            assert reply['type'] == 'error' and 'No model' in reply['message'], reply
        viewer = Terminal(env, 'attach', sid, binary=binary)
        try:
            viewer.wait('No model', '────')
            viewer.send('keep-my-draft\r')
            viewer.wait_status(None, 'settings.json', 'keep-my-draft', absent=('Queued',))
            viewer.send('-still-here')
            viewer.wait('keep-my-draft-still-here')
            viewer.send('\x1b\r')
            viewer.wait_status(None, 'settings.json', 'keep-my-draft-still-here', absent=('Queued',))
            from images import png_bytes
            picture = profile / 'sample.png'
            picture.write_bytes(png_bytes((12, 34, 56)))
            viewer.send(f'\x15/image {picture}\r')
            viewer.wait('[Image #1]', absent=('settings.json',))
            viewer.send('caption\r')
            viewer.wait_status(None, 'settings.json', '[Image #1]', 'caption', absent=('Queued',))
            viewer.detach()
        finally:
            viewer.close()
        assert json.loads(run('history', sid, '--json').stdout)['turns'] == []
        assert json.loads(run('sessions', '--json').stdout)['sessions'] == []
        # A later configuration must never send an unbound session to a new destination.
        run('server', 'stop').check_returncode()
        gateway = Gateway()
        try:
            config = {'provider': 'lab', 'model': MODEL, 'mode': 'read'}
            (profile / 'settings.json').write_text(json.dumps(config))
            (profile / 'models.json').write_text(json.dumps({'providers': {'lab': {
                'base_url': f'http://127.0.0.1:{gateway.port}/v1',
                'model_metadata': {MODEL: {'reasoning_efforts': {}}},
            }}}))
            result = run('ask', '--session', sid, 'old session', '--json')
            assert result.returncode != 0 and b'xh new' in result.stderr
            assert not gateway.requests
            gateway.configure(chunks=['answer from configured provider'])
            fresh = json.loads(run('ask', '--json', 'new question').stdout)
            assert fresh['turn']['output'] == 'answer from configured provider'
            assert len(gateway.requests) == 1
            (profile / 'settings.json').unlink()
            reject('--session', fresh['session'], '--json')
            run('server', 'stop').check_returncode()
            viewer = Terminal(env, 'attach', fresh['session'], binary=binary)
            try:
                viewer.wait('answer from configured provider', 'No model configured', absent=(MODEL,))
                viewer.detach()
            finally:
                viewer.close()
            assert len(gateway.requests) == 1
        finally:
            gateway.close()
        print('PASS: missing model rejects CLI, socket and terminal sends, keeps drafts and history')
    finally:
        run('server', 'stop')


def main():
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/xh').resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='xh-unconfigured-') as home:
        check_missing_model(home, binary)
    with tempfile.TemporaryDirectory(prefix='xh-provider-') as home:
        check(home, binary)


if __name__ == '__main__':
    main()
