"""Authenticated loopback WebSocket helpers shared by xh service IPC tests.

The service publishes ``XH_HOME/server.json`` with its loopback port, pid and
per-process 32-byte token (64 lowercase hex characters). A connection starts
with an HTTP/1.1 WebSocket upgrade to ``/api/v1/ipc`` carrying mutual HMAC
authentication headers (``X-XH-Nonce``, ``X-XH-Proof``), followed by a 32-byte
binary client-proof WebSocket frame and UTF-8 JSON text frames.
"""
import base64
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import stat
import struct
from dataclasses import dataclass
from pathlib import Path

HOST = '127.0.0.1'
IPC_PATH = '/api/v1/ipc'
SERVER_FILE = 'server.json'
NONCE_BYTES = 32
TOKEN_BYTES = 32
WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
OPCODE_CONT = 0x0
OPCODE_TEXT = 0x1
OPCODE_BINARY = 0x2
OPCODE_CLOSE = 0x8
OPCODE_PING = 0x9
OPCODE_PONG = 0xA
_TOKEN = re.compile(r'[0-9a-f]{64}\Z')
_HEX32 = re.compile(r'[0-9a-fA-F]{64}\Z')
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


def ws_accept_key(ws_key):
    digest = hashlib.sha1((ws_key + WS_GUID).encode('ascii')).digest()
    return base64.b64encode(digest).decode('ascii')


def read_http_head(sock, max_bytes=16384):
    """Read an HTTP/1.1 head and return (start_line, headers, leftover_bytes)."""
    buf = bytearray()
    while True:
        marker = buf.find(b'\r\n\r\n')
        if marker != -1:
            head = bytes(buf[:marker]).decode('iso-8859-1')
            leftover = bytes(buf[marker + 4:])
            lines = head.split('\r\n')
            start_line = lines[0]
            headers = {}
            for line in lines[1:]:
                if ':' in line:
                    name, value = line.split(':', 1)
                    headers[name.strip().lower()] = value.strip()
            return start_line, headers, leftover
        if len(buf) >= max_bytes:
            raise ValueError('HTTP header section too large')
        chunk = sock.recv(4096)
        if not chunk:
            raise EOFError('connection closed before end of HTTP headers')
        buf.extend(chunk)


def ws_encode_frame(opcode, payload, *, mask):
    if isinstance(payload, str):
        payload = payload.encode('utf-8')
    length = len(payload)
    header = bytearray([0x80 | (opcode & 0x0F)])
    mask_bit = 0x80 if mask else 0x00
    if length < 126:
        header.append(mask_bit | length)
    elif length <= 0xFFFF:
        header.append(mask_bit | 126)
        header.extend(struct.pack('!H', length))
    else:
        header.append(mask_bit | 127)
        header.extend(struct.pack('!Q', length))
    if mask:
        mask_key = os.urandom(4)
        header.extend(mask_key)
        masked = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))
        return bytes(header) + masked
    return bytes(header) + payload


class _WSReader:
    """Line-oriented reader adapter over a WSConnection for test compatibility."""

    def __init__(self, conn):
        self._conn = conn

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()

    def readline(self):
        payload = self._conn.recv_text()
        if payload is None:
            return b''
        return payload + b'\n'

    def close(self):
        pass


class WSConnection:
    """Minimal RFC 6455 WebSocket wrapper over a blocking TCP socket."""

    def __init__(self, sock, *, server=False, initial_buf=b''):
        self._sock = sock
        self._server = server
        self._buf = bytearray(initial_buf)

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()

    def _read_exact(self, size):
        while len(self._buf) < size:
            chunk = self._sock.recv(max(4096, size - len(self._buf)))
            if not chunk:
                return None
            self._buf.extend(chunk)
        data = bytes(self._buf[:size])
        del self._buf[:size]
        return data

    def send_frame(self, opcode, payload):
        self._sock.sendall(ws_encode_frame(opcode, payload, mask=not self._server))

    def send_binary(self, data):
        self.send_frame(OPCODE_BINARY, data)

    def send_text(self, text):
        self.send_frame(OPCODE_TEXT, text)

    def send_json(self, fields):
        self.send_text(json.dumps(fields, ensure_ascii=False).encode('utf-8'))

    def recv_frame(self):
        """Return (opcode, payload) for the next data frame, or None on close/EOF."""
        message = bytearray()
        message_opcode = None
        while True:
            head = self._read_exact(2)
            if head is None:
                return None
            b0, b1 = head[0], head[1]
            fin = bool(b0 & 0x80)
            opcode = b0 & 0x0F
            masked = bool(b1 & 0x80)
            length = b1 & 0x7F
            if length == 126:
                ext = self._read_exact(2)
                if ext is None:
                    return None
                length = struct.unpack('!H', ext)[0]
            elif length == 127:
                ext = self._read_exact(8)
                if ext is None:
                    return None
                length = struct.unpack('!Q', ext)[0]
            mask_key = None
            if masked:
                mask_key = self._read_exact(4)
                if mask_key is None:
                    return None
            payload = self._read_exact(length) if length else b''
            if payload is None:
                return None
            if mask_key is not None:
                payload = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))
            if opcode == OPCODE_CLOSE:
                return None
            if opcode == OPCODE_PING:
                try:
                    self.send_frame(OPCODE_PONG, payload)
                except OSError:
                    pass
                continue
            if opcode == OPCODE_PONG:
                continue
            if opcode in (OPCODE_TEXT, OPCODE_BINARY):
                message_opcode = opcode
                message = bytearray(payload)
                if fin:
                    return message_opcode, bytes(message)
            elif opcode == OPCODE_CONT:
                if message_opcode is None:
                    raise ValueError('unexpected WebSocket continuation frame')
                message.extend(payload)
                if fin:
                    return message_opcode, bytes(message)
            else:
                raise ValueError(f'unexpected WebSocket opcode {opcode}')

    def recv_text(self):
        frame = self.recv_frame()
        if frame is None:
            return None
        opcode, payload = frame
        if opcode != OPCODE_TEXT:
            raise ValueError(f'expected text WebSocket frame, got opcode {opcode}')
        return payload

    def makefile(self, mode='rb'):
        assert 'b' in mode
        return _WSReader(self)

    def settimeout(self, timeout):
        self._sock.settimeout(timeout)

    def shutdown(self, how):
        self._sock.shutdown(how)

    def close(self):
        self._sock.close()


def dial(endpoint, timeout=5):
    """Open an unauthenticated TCP connection to an endpoint."""
    sock = socket.create_connection((HOST, endpoint.port), timeout=timeout)
    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    return sock


def client_handshake(sock, key, *, client_nonce=None, port=None, send_client_proof=True):
    """Authenticate the client side over HTTP Upgrade + WebSocket.

    Returns ``(ws_conn, client_nonce, server_nonce)``. No client proof or JSON
    frame is sent until the server proof in the 101 response is verified.
    """
    client_nonce = os.urandom(NONCE_BYTES) if client_nonce is None else client_nonce
    if len(client_nonce) != NONCE_BYTES:
        raise ValueError('client nonce must be 32 bytes')
    if port is None:
        port = sock.getpeername()[1]
    ws_key = base64.b64encode(os.urandom(16)).decode('ascii')
    request = (
        f'GET {IPC_PATH} HTTP/1.1\r\n'
        f'Host: {HOST}:{port}\r\n'
        f'Upgrade: websocket\r\n'
        f'Connection: Upgrade\r\n'
        f'Sec-WebSocket-Key: {ws_key}\r\n'
        f'Sec-WebSocket-Version: 13\r\n'
        f'X-XH-Nonce: {client_nonce.hex()}\r\n'
        f'\r\n'
    )
    sock.sendall(request.encode('ascii'))
    start_line, headers, leftover = read_http_head(sock)
    if not start_line.startswith('HTTP/1.1 101 '):
        raise AuthenticationError(f'unexpected upgrade status: {start_line!r}')
    if headers.get('sec-websocket-accept') != ws_accept_key(ws_key):
        raise AuthenticationError('invalid Sec-WebSocket-Accept header')
    server_nonce_hex = headers.get('x-xh-nonce', '')
    server_proof_hex = headers.get('x-xh-proof', '')
    if _HEX32.fullmatch(server_nonce_hex) is None or _HEX32.fullmatch(server_proof_hex) is None:
        raise AuthenticationError('missing or malformed server handshake headers')
    server_nonce = bytes.fromhex(server_nonce_hex)
    received = bytes.fromhex(server_proof_hex)
    expected = proof(key, b'server', client_nonce, server_nonce)
    if not hmac.compare_digest(received, expected):
        raise AuthenticationError('server handshake proof did not match')
    ws = WSConnection(sock, server=False, initial_buf=leftover)
    if send_client_proof:
        ws.send_binary(proof(key, b'client', client_nonce, server_nonce))
    return ws, client_nonce, server_nonce


def server_handshake(sock, key):
    """Authenticate the service side over HTTP Upgrade + WebSocket."""
    start_line, headers, leftover = read_http_head(sock)
    parts = start_line.split(' ')
    if len(parts) < 2 or parts[0] != 'GET' or parts[1] != IPC_PATH:
        sock.sendall(b'HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n')
        raise AuthenticationError(f'unexpected request line: {start_line!r}')
    ws_key = headers.get('sec-websocket-key')
    nonce_hex = headers.get('x-xh-nonce', '')
    if not ws_key or _HEX32.fullmatch(nonce_hex) is None:
        sock.sendall(b'HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n')
        raise AuthenticationError('missing or malformed client nonce')
    client_nonce = bytes.fromhex(nonce_hex)
    server_nonce = os.urandom(NONCE_BYTES)
    server_proof = proof(key, b'server', client_nonce, server_nonce)
    response = (
        f'HTTP/1.1 101 Switching Protocols\r\n'
        f'Upgrade: websocket\r\n'
        f'Connection: Upgrade\r\n'
        f'Sec-WebSocket-Accept: {ws_accept_key(ws_key)}\r\n'
        f'X-XH-Nonce: {server_nonce.hex()}\r\n'
        f'X-XH-Proof: {server_proof.hex()}\r\n'
        f'\r\n'
    )
    sock.sendall(response.encode('ascii'))
    ws = WSConnection(sock, server=True, initial_buf=leftover)
    frame = ws.recv_frame()
    if frame is None:
        raise EOFError('client closed before sending client proof')
    opcode, received = frame
    if opcode != OPCODE_BINARY or len(received) != NONCE_BYTES:
        raise AuthenticationError('invalid client proof frame')
    expected = proof(key, b'client', client_nonce, server_nonce)
    if not hmac.compare_digest(received, expected):
        raise AuthenticationError('client handshake proof did not match')
    return ws


def open_endpoint(endpoint, *, timeout=5, key=None):
    """Authenticate to a known endpoint and return the ready WSConnection."""
    sock = dial(endpoint, timeout=timeout)
    try:
        ws, _, _ = client_handshake(sock, endpoint.key if key is None else key, port=endpoint.port)
        return ws
    except BaseException:
        sock.close()
        raise


def connect(profile, *, timeout=5, key=None):
    """Load server.json, authenticate and return the ready WSConnection."""
    endpoint = load(profile)
    return open_endpoint(endpoint, timeout=timeout, key=key)


def send_json(conn, fields):
    conn.send_json(fields)


def read_json(reader):
    line = reader.readline()
    if not line:
        raise EOFError('service closed before sending a JSON frame')
    return json.loads(line)


def stream(profile, fields, *, timeout=6):
    """Open an authenticated WebSocket and send a streaming JSON request."""
    ws = connect(profile, timeout=timeout)
    try:
        ws.send_json(fields)
        return ws
    except BaseException:
        ws.close()
        raise


def request(profile, *, timeout=5, **fields):
    """Perform one authenticated JSON request/reply exchange."""
    with connect(profile, timeout=timeout) as ws:
        ws.send_json(fields)
        with ws.makefile('rb') as reader:
            return read_json(reader)
