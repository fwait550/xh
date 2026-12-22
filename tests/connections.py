"""Exercise a named model connection with a local stub. No real provider is used."""
import json
import os
import socket
import subprocess
import tempfile
import threading
from pathlib import Path

import xh_ipc as ipc
from provider import Gateway
from terminal import BINARY, Terminal


MUTATING_OPS = {
    'create', 'start', 'submit', 'steer', 'watch', 'browse', 'select',
    'set_tools', 'delete', 'withdraw', 'cancel', 'compact', 'cancel_compaction',
    'agents', 'tree', 'navigate', 'observe',
}


class StubService:
    """A private loopback stub with a missing or wrong service protocol."""

    def __init__(self, profile, protocol):
        self.protocol = protocol
        self._profile = Path(profile)
        self._frames = []
        self._closed = threading.Event()
        self._lock = threading.Lock()
        self._listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._listener.bind((ipc.HOST, 0))
        self._listener.listen(16)
        self._listener.settimeout(0.1)
        port = self._listener.getsockname()[1]
        self.endpoint = ipc.publish(profile, port, pid=os.getpid())
        self._thread = threading.Thread(target=self._accept, daemon=True)
        self._thread.start()

    def _accept(self):
        while not self._closed.is_set():
            try:
                conn, _ = self._listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn):
        conn.settimeout(None)
        try:
            ipc.server_handshake(conn, self.endpoint.key)
        except (OSError, EOFError, ipc.AuthenticationError):
            conn.close()
            return
        with conn, conn.makefile('rb') as reader:
            while True:
                line = reader.readline()
                if not line:
                    return
                try:
                    frame = json.loads(line)
                except ValueError:
                    frame = {'raw': line.decode('utf-8', 'replace')}
                if not isinstance(frame, dict):
                    frame = {'raw': frame}
                op = frame.get('op')
                with self._lock:
                    self._frames.append(frame)
                if op == 'status':
                    reply = {'type': 'server', 'running': True, 'pid': self.endpoint.pid,
                             'connected': 0, 'busy': 0}
                    if self.protocol is not None:
                        reply['protocol'] = self.protocol
                elif op == 'stop':
                    reply = {'type': 'server', 'running': False, 'pid': None,
                             'connected': 0, 'busy': 0}
                elif op == 'history':
                    reply = {'type': 'history', 'session': frame.get('session', ''),
                             'turns': []}
                elif op == 'list':
                    reply = {'type': 'sessions', 'sessions': []}
                else:
                    # Never hand out a shell environment or accept work.
                    reply = {'type': 'error',
                             'message': 'stub received unexpected request'}
                    conn.sendall(json.dumps(reply).encode() + b'\n')
                    return
                conn.sendall(json.dumps(reply).encode() + b'\n')

    def clear(self):
        with self._lock:
            self._frames.clear()

    def frames(self):
        with self._lock:
            return list(self._frames)

    def close(self):
        self._closed.set()
        self._listener.close()
        self._thread.join(timeout=1)
        (self._profile / ipc.SERVER_FILE).unlink(missing_ok=True)


def run_in(target_env, *args, ok=True):
    result = subprocess.run([BINARY, *args, '--json'], env=target_env,
                            capture_output=True, timeout=8)
    assert (result.returncode == 0) == ok, (result.returncode, result.stderr)
    return json.loads(result.stdout if ok else result.stderr)


def expect_blocked(stub, target_env, *args, pty=False):
    stub.clear()
    if pty:
        terminal = Terminal(target_env, *args, size=(25, 200))
        try:
            terminal.wait('xh server stop', timeout=6)
            assert terminal.process.wait(timeout=3) != 0, terminal.seen
        finally:
            terminal.close()
    else:
        error = run_in(target_env, *args, ok=False)
        assert error.get('type') == 'error', error
        assert 'xh server stop' in error.get('message', ''), error
    frames = stub.frames()
    assert frames, 'client never queried service status'
    assert all(isinstance(frame, dict) and frame.get('op') == 'status'
               for frame in frames), frames


def check_service_protocol(root, profile, env, run, source_settings, source_models,
                           original_settings, original_models):
    run('server', 'stop')
    source_settings.write_bytes(original_settings)
    source_models.write_bytes(original_models)
    started = run('server', 'start')
    assert started.get('type') == 'server' and started.get('running') is True, started
    status = run('server', 'status')
    assert status.get('type') == 'server' and status.get('running') is True, status
    protocol = status.get('protocol')
    assert isinstance(protocol, int) and not isinstance(protocol, bool) and protocol > 0, status
    raw = ipc.request(profile, op='status')
    assert raw.get('type') == 'server' and raw.get('running') is True, raw
    assert raw.get('protocol') == protocol, raw

    stub_profile = root / 'protocol-profile'
    stub_profile.mkdir(mode=0o700)
    (stub_profile / 'settings.json').write_bytes(original_settings)
    (stub_profile / 'models.json').write_bytes(original_models)
    stub_env = dict(env, XH_HOME=str(stub_profile))
    stub = StubService(stub_profile, None)
    sid = 'a' * 32
    try:
        for wrong in (None, protocol + 1):
            stub.protocol = wrong
            for args in (
                ('ask', 'test'),
                ('ask', '--session', sid, 'blocked'),
                ('new',),
            ):
                expect_blocked(stub, stub_env, *args)
            for args in (
                ('new',),
                ('attach', sid),
                ('resume', sid),
                ('resume',),
            ):
                expect_blocked(stub, stub_env, *args, pty=True)
            for args, expected_op, verify in (
                (('server', 'status'), 'status',
                 lambda reply: reply.get('type') == 'server'
                 and reply.get('running') is True),
                (('history', sid), 'history',
                 lambda reply: reply.get('type') == 'history'
                 and reply.get('turns') == []),
                (('sessions',), 'list',
                 lambda reply: reply.get('type') == 'sessions'
                 and reply.get('sessions') == []),
                (('server', 'stop'), 'stop',
                 lambda reply: reply.get('type') == 'server'
                 and reply.get('running') is False),
            ):
                stub.clear()
                reply = run_in(stub_env, *args)
                assert verify(reply), reply
                frames = stub.frames()
                assert any(frame.get('op') == expected_op for frame in frames), frames
                assert all(isinstance(frame, dict) and 'op' in frame
                           and frame['op'] not in MUTATING_OPS
                           for frame in frames), frames
    finally:
        stub.close()
    print('PASS: service protocol preflight, legacy read-only operations and real status')


def check(home):
    root = Path(home)
    profile = root / 'profile'
    profile.mkdir(mode=0o700)
    gateway = Gateway()
    fx = root / 'fx-profile'
    fx.mkdir(mode=0o700)
    (fx / 'settings.json').write_text(json.dumps({'providers': {'magpie': {
        'base_url': f'http://127.0.0.1:{gateway.port}/v1',
        'model_metadata': {'demo/fx-only': {}},
    }}}))
    token = 'connection-secret-token'
    env = dict(HOME=home, XH_HOME=str(profile), FX_HOME=str(fx),
               TEST_TOKEN=token, LANG='C.UTF-8', TERM='xterm-256color')
    metadata = {'demo/solver': {
        'context_window': 10000,
        'max_output_tokens': 2048,
        'supports_tool_use': True,
        'reasoning_efforts': {'high': {'reasoning_effort': 'strong'}},
    }}
    models = {'providers': {'lab': {
        'base_url': f'http://127.0.0.1:{gateway.port}/v1',
        'api_key_env': 'TEST_TOKEN',
        'model_metadata': metadata,
    }}}
    settings = {'provider': 'lab', 'model': 'demo/solver', 'effort': 'high', 'mode': 'read'}
    source_settings = profile / 'settings.json'
    source_models = profile / 'models.json'
    source_settings.write_text(json.dumps(settings))
    source_models.write_text(json.dumps(models))
    original_settings = source_settings.read_bytes()
    original_models = source_models.read_bytes()

    def run(*args, ok=True):
        r = subprocess.run([BINARY, *args, '--json'], env=env, capture_output=True, timeout=8)
        assert (r.returncode == 0) == ok, (r.returncode, r.stderr)
        return json.loads(r.stdout if ok else r.stderr)

    try:
        gateway.configure(chunks=['local fixture'])
        reply = run('ask', 'test')
        assert reply['turn']['output'] == 'local fixture'
        request, = gateway.requests
        assert request['body']['model'] == 'demo/solver'
        assert request['body']['reasoning_effort'] == 'strong'
        assert request['auth'] == f'Bearer {token}' and request['path'] == '/v1/chat/completions'
        assert token not in json.dumps(reply)
        assert token not in json.dumps(run('history', reply['session']))
        for db in profile.glob('sessions.sqlite3*'):
            assert token.encode() not in db.read_bytes()
        assert source_settings.read_bytes() == original_settings
        assert source_models.read_bytes() == original_models
        # The server runs in the profile. The tool root is always the directory
        # where the session was created, even when another client resumes it.
        project = root / 'project'
        project.mkdir()
        created = subprocess.check_output([BINARY, 'new', '--tools', 'read', '--json'],
                                          cwd=project, env=env, timeout=8)
        sid = json.loads(created)['session']
        run('server', 'stop')
        run('server', 'start')
        with ipc.stream(profile, {'op': 'watch', 'session': sid}, timeout=5) as viewer:
            with viewer.makefile('rb') as reader:
                assert json.loads(reader.readline())['type'] == 'snapshot'
                ws = json.loads(reader.readline())['workspace']
                assert ws['mode'] == 'read' and Path(ws['root']) == project.resolve()
        assert '--mode' in run('ask', '--mode', 'full', '--session', sid, 'ignored', ok=False)['message']
        project.rename(root / 'original')
        project.mkdir()
        assert 'replaced' in run('ask', '--session', sid, 'blocked', ok=False)['message']
        assert len(gateway.requests) == 1
        run('server', 'stop')
        provider = models['providers']['lab']
        provider['model_metadata'].clear()
        source_models.write_text(json.dumps(models))
        error = run('ask', 'test', ok=False)
        assert error.get('type') == 'error' and (
            'demo/solver' in error['message'] or 'unavailable' in error['message'].lower()), error
        assert len(gateway.requests) == 1
        settings['provider'] = 'missing'
        source_settings.write_text(json.dumps(settings))
        error = run('ask', 'test', ok=False)
        assert error.get('type') == 'error', error
        assert len(gateway.requests) == 1
        print('PASS: named connection, model/effort mapping, workspace safety and no fx fallback')
        check_service_protocol(root, profile, env, run, source_settings, source_models,
                               original_settings, original_models)
    finally:
        run('server', 'stop')
        gateway.close()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-connection-') as home:
        check(home)
