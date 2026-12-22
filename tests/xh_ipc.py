"""Authenticated loopback helpers shared by xh service IPC tests.

The service publishes ``XH_HOME/server.json`` with its loopback port, pid and
per-process 32-byte token (64 lowercase hex characters).  A connection starts
with a binary nonce/HMAC handshake and then carries the original newline-delimited
JSON frames.
"""
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import stat
from dataclasses import dataclass
from pathlib import Path

HOST = '127.0.0.1'
SERVER_FILE = 'server.json'
NONCE_BYTES = 32
TOKEN_BYTES = 32
_TOKEN = re.compile(r'[0-9a-f]{64}\Z')
_ROLES = (b'client', b'server')


class ServerFileError(ValueError):
    pass


class AuthenticationError(ConnectionError):
    pass


@dataclass(frozen=True)
class Endpoint:
    port: int
    pid: int
    token: str
    key: bytes


def load(profile):
    """Read and strictly validate server.json, returning its endpoint."""
    path = Path(profile) / SERVER_FILE
    try:
        document = json.loads(path.read_text(encoding='utf-8'))
        mode = stat.S_IMODE(path.stat().st_mode)
    except (OSError, UnicodeError, ValueError) as error:
        raise ServerFileError(f'cannot read {path}: {error}') from error
    if os.name != 'nt' and mode != 0o600:
        raise ServerFileError(f'{path} must have mode 0600')
    if not isinstance(document, dict):
        raise ServerFileError('server.json must contain an object')
    port, pid, token = document.get('port'), document.get('pid'), document.get('token')
    if type(port) is not int or not 1 <= port <= 65535:
        raise ServerFileError(f'invalid server port: {port!r}')
    if type(pid) is not int or pid <= 0:
        raise ServerFileError(f'invalid server pid: {pid!r}')
    if not isinstance(token, str) or _TOKEN.fullmatch(token) is None:
        raise ServerFileError('server token must be 64 lowercase hex characters')
    return Endpoint(port, pid, token, bytes.fromhex(token))


def publish(profile, port, *, pid=None, token=None, extra=None):
    """Write a server.json document for a stub/fake service in a test."""
    if pid is None:
        pid = os.getpid()
    if token is None:
        token = secrets.token_hex(TOKEN_BYTES)
    document = {'port': port, 'pid': pid, 'token': token}
    if extra:
        document.update(extra)
    profile = Path(profile)
    profile.mkdir(mode=0o700, exist_ok=True)
    path = profile / SERVER_FILE
    path.write_bytes(json.dumps(document, separators=(',', ':')).encode('utf-8'))
    path.chmod(0o600)
    return Endpoint(port, pid, token, bytes.fromhex(token))


def proof(key, role, client_nonce, server_nonce):
    if role not in _ROLES:
        raise ValueError('role must be b"client" or b"server"')
    assert len(client_nonce) == NONCE_BYTES and len(server_nonce) == NONCE_BYTES
    assert len(key) == TOKEN_BYTES
    return hmac.new(key, role + client_nonce + server_nonce, hashlib.sha256).digest()


def recv_exact(sock, size):
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise EOFError(f'connection closed after {len(data)} of {size} bytes')
        data.extend(chunk)
    return bytes(data)


def dial(endpoint, timeout=5):
    """Open an unauthenticated TCP connection to an endpoint."""
    return socket.create_connection((HOST, endpoint.port), timeout=timeout)


def client_handshake(sock, key, *, client_nonce=None):
    """Authenticate the client side; returns (client_nonce, server_nonce).

    No HMAC reply or JSON frame is sent until the server proof was verified.
    """
    client_nonce = os.urandom(NONCE_BYTES) if client_nonce is None else client_nonce
    if len(client_nonce) != NONCE_BYTES:
        raise ValueError('client nonce must be 32 bytes')
    sock.sendall(client_nonce)
    response = recv_exact(sock, 2 * NONCE_BYTES)
    server_nonce, received = response[:NONCE_BYTES], response[NONCE_BYTES:]
    expected = proof(key, b'server', client_nonce, server_nonce)
    if not hmac.compare_digest(received, expected):
        raise AuthenticationError('server handshake proof did not match')
    sock.sendall(proof(key, b'client', client_nonce, server_nonce))
    return client_nonce, server_nonce


def server_handshake(sock, key):
    """Authenticate the service side; returns (client_nonce, server_nonce)."""
    client_nonce = recv_exact(sock, NONCE_BYTES)
    server_nonce = os.urandom(NONCE_BYTES)
    sock.sendall(server_nonce + proof(key, b'server', client_nonce, server_nonce))
    received = recv_exact(sock, NONCE_BYTES)
    expected = proof(key, b'client', client_nonce, server_nonce)
    if not hmac.compare_digest(received, expected):
        raise AuthenticationError('client handshake proof did not match')
    return client_nonce, server_nonce


def open_endpoint(endpoint, *, timeout=5, key=None):
    """Authenticate to a known endpoint and return the ready socket."""
    sock = dial(endpoint, timeout=timeout)
    try:
        client_handshake(sock, endpoint.key if key is None else key)
        return sock
    except BaseException:
        sock.close()
        raise


def connect(profile, *, timeout=5, key=None):
    """Load server.json, authenticate and return the ready socket."""
    endpoint = load(profile)
    return open_endpoint(endpoint, timeout=timeout, key=key)


def send_json(sock, fields):
    sock.sendall(json.dumps(fields, ensure_ascii=False).encode('utf-8') + b'\n')


def read_json(reader):
    line = reader.readline()
    if not line:
        raise EOFError('service closed before sending a JSON frame')
    return json.loads(line)


def stream(profile, fields, *, timeout=6):
    """Open an authenticated socket and send a streaming JSON request."""
    sock = connect(profile, timeout=timeout)
    try:
        send_json(sock, fields)
        return sock
    except BaseException:
        sock.close()
        raise


def request(profile, *, timeout=5, **fields):
    """Perform one authenticated JSON request/reply exchange."""
    with connect(profile, timeout=timeout) as sock:
        send_json(sock, fields)
        with sock.makefile('rb') as reader:
            return read_json(reader)
