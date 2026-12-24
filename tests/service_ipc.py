"""Integration regressions for authenticated loopback service IPC.

Covers wrong server/client authentication without leaking request frames or
executing operations, stale service credentials across a reused port, and
multiple concurrent CLI clients synchronizing through two live watchers.
"""
import json
import os
import secrets
import shutil
import socket
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import xh_ipc as ipc
from terminal import BINARY
from tools import Harness


def run_cli(env, cwd, *args, timeout=15):
    return subprocess.run([BINARY, *args, '--json'], cwd=cwd, env=env,
                          capture_output=True, timeout=timeout)


def rejected(result):
    """The CLI must not accept an unauthenticated service as a running one."""
    if result.returncode != 0:
        return True
    try:
        reply = json.loads(result.stdout)
    except (UnicodeError, ValueError):
        return False
    return reply.get('type') != 'server' or reply.get('running') is not True


def receive_rest(sock, timeout=1.0):
    data = bytearray()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        sock.settimeout(max(0.01, deadline - time.monotonic()))
        try:
            chunk = sock.recv(4096)
        except (socket.timeout, ConnectionResetError, BrokenPipeError):
            break
        if not chunk:
            break
        data.extend(chunk)
        if len(data) > 8192:
            break
    return bytes(data)


class FakeService:
    """A loopback listener that publishes a token but sends a bad server proof."""

    def __init__(self, key, port=0):
        self.key = key
        self.sessions = []
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        deadline = time.monotonic() + 5
        while True:
            try:
                self._listener.bind((ipc.HOST, port))
                break
            except OSError:
                if time.monotonic() >= deadline:
                    self._listener.close()
                    raise
                time.sleep(0.05)
        self._listener.listen(8)
        self._listener.settimeout(0.2)
        self.port = self._listener.getsockname()[1]
        self._thread = threading.Thread(target=self._serve, daemon=True)

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, *args):
        self._stop.set()
        self._listener.close()
        self._thread.join(timeout=3)

    def _serve(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            record = {'nonce': None, 'tail': b''}
            with conn:
                conn.settimeout(3)
                try:
                    _, headers, leftover = ipc.read_http_head(conn)
                    nonce = bytes.fromhex(headers['x-xh-nonce'])
                    record['nonce'] = nonce
                    server_nonce = os.urandom(32)
                    valid = ipc.proof(self.key, b'server', nonce, server_nonce)
                    forged = bytes([valid[0] ^ 0xFF]) + valid[1:]
                    accept = ipc.ws_accept_key(headers['sec-websocket-key'])
                    response = (
                        f'HTTP/1.1 101 Switching Protocols\r\n'
                        f'Upgrade: websocket\r\n'
                        f'Connection: Upgrade\r\n'
                        f'Sec-WebSocket-Accept: {accept}\r\n'
                        f'X-XH-Nonce: {server_nonce.hex()}\r\n'
                        f'X-XH-Proof: {forged.hex()}\r\n'
                        f'\r\n'
                    )
                    conn.sendall(response.encode('ascii'))
                    record['tail'] = leftover + receive_rest(conn, timeout=0.75)
                except (OSError, EOFError, KeyError, ValueError) as error:
                    record['error'] = str(error)
            with self._lock:
                self.sessions.append(record)


class Watcher:
    """Streaming authenticated watch client used to verify multi-client sync."""

    def __init__(self, h, session):
        self.sock = ipc.stream(h.profile, {'op': 'watch', 'session': session,
                                           'after': None, 'interactive': True}, timeout=8)
        self.sock.settimeout(None)
        self.file = self.sock.makefile('rb')
        self.cond = threading.Condition()
        self.ready = False
        self.finished = set()
        self.closed = False
        self._thread = threading.Thread(target=self._read, daemon=True)
        self._thread.start()

    def _read(self):
        try:
            while True:
                line = self.file.readline()
                if not line:
                    break
                message = json.loads(line)
                with self.cond:
                    if message.get('type') == 'ready':
                        self.ready = True
                    elif (message.get('type') == 'event'
                          and message.get('event', {}).get('kind') == 'finished'):
                        self.finished.add(message['event']['id'])
                    self.cond.notify_all()
        except (OSError, ValueError):
            pass

    def wait(self, predicate, what, timeout=12):
        deadline = time.monotonic() + timeout
        with self.cond:
            while not predicate(self):
                left = deadline - time.monotonic()
                if left <= 0:
                    raise AssertionError(f'{what}: ready={self.ready}, finished={self.finished}')
                self.cond.wait(left)

    def close(self):
        if self.closed:
            return
        self.closed = True
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self._thread.join(timeout=2)
        self.file.close()
        self.sock.close()


def check_wrong_authentication(h):
    h.run('server', 'start')
    endpoint = ipc.load(h.profile)
    assert 1 <= endpoint.port <= 65535 and endpoint.pid > 0
    status = h.run('server', 'status')
    assert status['running'] is True and status['pid'] == endpoint.pid, status
    raw = (h.profile / ipc.SERVER_FILE).read_bytes()
    sid = h.run('new')['session']
    h.script = ['secret answer']
    h.run('ask', '--session', sid, 'secret prompt')
    before_ids = [row['id'] for row in h.run('sessions')['sessions']]

    # Wrong client proof must not execute a dangerous request.
    with ipc.dial(endpoint) as sock:
        ws, client_nonce, server_nonce = ipc.client_handshake(
            sock, endpoint.key, port=endpoint.port, send_client_proof=False)
        expected = ipc.proof(endpoint.key, b'client', client_nonce, server_nonce)
        ws.send_binary(bytes([expected[0] ^ 1]) + expected[1:])
        try:
            ws.send_json({'op': 'stop'})
        except OSError:
            pass
        data = receive_rest(sock)
        assert b'"stopped"' not in data, data
    status = h.run('server', 'status')
    assert status['running'] is True and status['pid'] == endpoint.pid, status
    assert [row['id'] for row in h.run('sessions')['sessions']] == before_ids
    assert h.run('history', sid)['turns'][-1]['output'] == 'secret answer'

    # A token that does not unlock the running service is rejected before a
    # history request is answered, without replacing the service.
    document = json.loads(raw)
    other_token = secrets.token_hex(32)
    assert other_token != document['token']
    document['token'] = other_token
    (h.profile / ipc.SERVER_FILE).write_text(json.dumps(document), encoding='utf-8')
    try:
        result = run_cli(h.env, h.root, 'history', sid)
        assert result.returncode != 0, result.stdout
    finally:
        (h.profile / ipc.SERVER_FILE).write_bytes(raw)
    status = h.run('server', 'status')
    assert status['running'] is True and status['pid'] == endpoint.pid, status
    assert h.run('history', sid)['turns'][-1]['output'] == 'secret answer'

    # The client verifies the server proof before sending its own proof or any
    # JSON frame, and uses fresh client nonces for separate processes.
    forged_profile = h.root.parent / 'forged-profile'
    forged_profile.mkdir(mode=0o700)
    for name in ('settings.json', 'models.json'):
        target = forged_profile / name
        shutil.copyfile(h.profile / name, target)
        target.chmod(0o600)
    forged_key = os.urandom(32)
    with FakeService(forged_key) as fake:
        ipc.publish(forged_profile, fake.port, pid=os.getpid(), token=forged_key.hex())
        env = dict(h.env, XH_HOME=str(forged_profile))
        results = [run_cli(env, h.root, 'server', 'status') for _ in range(2)]
        assert all(rejected(result) for result in results), [
            (result.returncode, result.stdout, result.stderr) for result in results]
    for record in fake.sessions:
        assert record['tail'] == b'', record
    nonces = [record['nonce'] for record in fake.sessions if record['nonce'] is not None]
    assert all(len(nonce) == 32 for nonce in nonces)
    assert len(set(nonces)) == len(nonces)

    h.run('server', 'stop')
    print('PASS: wrong client/server authentication, fresh nonces and no leaked request frames')


def check_port_reuse_no_leak(h):
    h.run('server', 'start')
    sid = h.run('new')['session']
    h.script = ['seed answer']
    h.run('ask', '--session', sid, 'seed')
    old = ipc.load(h.profile)
    path = h.profile / ipc.SERVER_FILE
    saved = path.read_bytes()
    h.run('server', 'stop')

    # Put the old manifest back while an unrelated listener owns the old port.
    # Whatever happens (refusal or failed verification), the stale token must
    # not leak a request frame to the new owner of that port.
    with FakeService(old.key, port=old.port) as fake:
        path.write_bytes(saved)
        path.chmod(0o600)
        result = run_cli(h.env, h.root, 'server', 'status')
        assert rejected(result), (result.returncode, result.stdout, result.stderr)
        assert fake.port == old.port
    for record in fake.sessions:
        assert record['tail'] == b'', record
    path.unlink(missing_ok=True)

    # A fresh service must rotate the token. Old credentials fail before any
    # JSON (e.g. stop) is accepted, whether or not the OS reused the port.
    h.run('server', 'start')
    new = ipc.load(h.profile)
    assert new.port != old.port or new.token != old.token
    assert new.token != old.token and new.pid != old.pid
    status = h.run('server', 'status')
    assert status['running'] is True and status['pid'] == new.pid, status
    sock = ipc.dial(new)
    try:
        failed = False
        try:
            ipc.client_handshake(sock, old.key)
        except ipc.AuthenticationError:
            failed = True
        assert failed, 'the old token authenticated against the new service'
    finally:
        sock.close()

    before_ids = [row['id'] for row in h.run('sessions')['sessions']]
    sock = ipc.dial(new)
    try:
        ws, client_nonce, server_nonce = ipc.client_handshake(
            sock, new.key, port=new.port, send_client_proof=False)
        ws.send_binary(ipc.proof(old.key, b'client', client_nonce, server_nonce))
        try:
            ws.send_json({'op': 'stop'})
        except OSError:
            pass
        data = receive_rest(sock)
        assert b'"stopped"' not in data, data
    finally:
        sock.close()
    status = h.run('server', 'status')
    assert status['running'] is True and status['pid'] == new.pid, status
    assert [row['id'] for row in h.run('sessions')['sessions']] == before_ids
    assert h.run('history', sid)['turns'][0]['output'] == 'seed answer'

    h.run('server', 'stop')
    print('PASS: stale credentials and port reuse do not leak or execute requests')


def check_multi_cli_sync(h):
    # Multiple first clients can all observe a missing record before any one
    # of their detached children has acquired the profile lock.
    with ThreadPoolExecutor(max_workers=8) as pool:
        starts = list(pool.map(lambda _: h.run('server', 'start'), range(8)))
    endpoint = ipc.load(h.profile)
    assert {s['pid'] for s in starts} == {endpoint.pid}, starts
    # A stalled handshake must not delay another client's request.
    with ipc.dial(endpoint) as pending:
        pending.sendall(b'x')
        assert h.run('server', 'status')['pid'] == endpoint.pid
    sid = h.run('new')['session']
    h.script = ['seed answer']
    assert h.run('ask', '--session', sid, 'seed')['turn']['output'] == 'seed answer'
    viewers = [Watcher(h, sid) for _ in range(2)]
    try:
        for viewer in viewers:
            viewer.wait(lambda v: v.ready, 'watch ready')
        row = next(row for row in h.run('sessions')['sessions'] if row['id'] == sid)
        assert row['connected'] == 2, row

        def ask(prompt):
            result = subprocess.run(
                [BINARY, 'ask', '--session', sid, '--detach', prompt, '--json'],
                cwd=h.root, env=h.env, capture_output=True, timeout=12)
            assert result.returncode == 0, (result.stdout, result.stderr)
            return json.loads(result.stdout)['turn']

        h.script = ['parallel a', 'parallel b']
        with ThreadPoolExecutor(max_workers=2) as pool:
            turns = list(pool.map(ask, ['parallel prompt a', 'parallel prompt b']))
        ids = {turn['id'] for turn in turns}
        assert len(ids) == 2, turns
        for viewer in viewers:
            viewer.wait(lambda v: ids <= v.finished, 'both CLI turns synchronized')

        deadline = time.monotonic() + 10
        while True:
            turns = h.run('history', sid)['turns']
            if len(turns) == 3 and all(turn['status'] == 'completed' for turn in turns):
                break
            assert time.monotonic() < deadline, turns
            time.sleep(0.05)
        assert {turn['output'] for turn in turns} == {
            'seed answer', 'parallel a', 'parallel b'}
    finally:
        for viewer in viewers:
            viewer.close()

    deadline = time.monotonic() + 10
    while True:
        row = next(row for row in h.run('sessions')['sessions'] if row['id'] == sid)
        if row['connected'] == 0:
            break
        assert time.monotonic() < deadline, row
        time.sleep(0.05)
    h.run('server', 'stop')
    print('PASS: multiple concurrent CLI clients synchronize with two live watchers')


if __name__ == '__main__':
    for name, check in (('wrong-auth', check_wrong_authentication),
                        ('port-reuse', check_port_reuse_no_leak),
                        ('multi-cli', check_multi_cli_sync)):
        with tempfile.TemporaryDirectory(prefix=f'xh-{name}-') as tmp, Harness(tmp) as harness:
            check(harness)
