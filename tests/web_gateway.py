#!/usr/bin/env python3
"""End-to-end checks for the Axum Web gateway in an isolated XH_HOME."""
import base64, gzip, hashlib, http.client, json, os, re, socket, struct, sys, tempfile, time, urllib.parse
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent))
from tools import Harness, READ_TOOLS, names
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"; SAFE = re.compile(r"^[A-Za-z0-9_-]+$"); OMIT = object()

def endpoint(url):
    prefix = "http://127.0.0.1:"
    assert url.startswith(prefix) and url[len(prefix):].isdigit(), url
    port = int(url[len(prefix):])
    assert 0 < port < 65536 and url == f"{prefix}{port}", url
    return f"127.0.0.1:{port}", port

def call(port, method, path, body=OMIT, *, headers=None):
    hdrs = dict(headers or {}); data = None
    if body is not OMIT:
        data = json.dumps(body).encode(); hdrs.setdefault("Content-Type", "application/json")
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request(method, path, body=data, headers=hdrs)
        res = conn.getresponse()
        return res.status, {k.lower(): v for k, v in res.getheaders()}, res.read()
    finally:
        conn.close()

js = json.loads

def headers(origin, token=None, *, origin_hdr=True, xh="1", host=None):
    out = {"Host": host or origin.split("://", 1)[1]}
    if origin_hdr is True: out["Origin"] = origin
    elif origin_hdr: out["Origin"] = origin_hdr
    if xh is not None: out["X-XH"] = xh
    if token is not None: out["Cookie"] = f"xh={token}"
    return out

def post(port, origin, token, path, body, **kw):
    return call(port, "POST", path, body, headers=headers(origin, token, **kw))

def me(port, host, token=OMIT, origin_hdr=None):
    hdrs = {"Host": host}
    if origin_hdr is not None: hdrs["Origin"] = origin_hdr
    if token is not OMIT: hdrs["Cookie"] = f"xh={token}"
    return call(port, "GET", "/api/v1/me", headers=hdrs)

def web(h, action, *args):
    reply = h.run("web", action, *args); assert reply["type"] == "web", reply; return reply["data"]

def code_cli(h, *args):
    data = web(h, "pair", *args); assert data["expires_in"] == 120 and data["running"] is True, data
    code = data["code"]; assert isinstance(code, str) and len(code) >= 40 and SAFE.fullmatch(code), data
    return code, data["url"]

def pair_ok(port, origin, code, name):
    st, hdr, raw = post(port, origin, None, "/api/v1/pair", {"code": code, "name": name})
    cookie = hdr.get("set-cookie")
    assert st == 200 and js(raw) == {"paired": True} and cookie and "; " in cookie, (st, raw, cookie)
    assert "no-store" in hdr.get("cache-control", ""), hdr
    parts = [part.strip() for part in cookie.split(";")]
    attrs = {p.split("=", 1)[0].lower(): p.split("=", 1)[1] if "=" in p else True for p in parts[1:]}
    assert parts[0].startswith("xh=") and "xh=" not in raw.decode(), parts
    assert attrs.get("max-age") == "2592000" and attrs.get("path") == "/api/v1", attrs
    assert attrs.get("httponly") is True and attrs.get("samesite", "").lower() == "strict", attrs
    assert "secure" not in attrs, attrs
    token = parts[0][3:]
    assert len(token) >= 32 and SAFE.fullmatch(token), parts
    return token

def ws_open(port, origin, path, token=None, *, origin_hdr=True, host=None):
    sock = socket.create_connection(("127.0.0.1", port), timeout=5)
    sock.settimeout(5)
    nonce = base64.b64encode(os.urandom(16)).decode()
    lines = [f"GET {path} HTTP/1.1", f"Host: {host or f'127.0.0.1:{port}'}", "Upgrade: websocket",
             "Connection: Upgrade", f"Sec-WebSocket-Key: {nonce}", "Sec-WebSocket-Version: 13"]
    if origin_hdr is True: lines.append(f"Origin: {origin}")
    elif origin_hdr: lines.append(f"Origin: {origin_hdr}")
    if token is not None: lines.append(f"Cookie: xh={token}")
    sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
    raw = b""
    try:
        while b"\r\n\r\n" not in raw:
            chunk = sock.recv(4096); assert chunk, "WebSocket handshake closed early"; raw += chunk
    except BaseException:
        sock.close(); raise
    head, _, rest = raw.partition(b"\r\n\r\n")
    rows = head.decode("latin1").split("\r\n"); status = int(rows[0].split()[1])
    hs = {r.split(":", 1)[0].strip().lower(): r.split(":", 1)[1].strip() for r in rows[1:] if ":" in r}
    if status != 101:
        sock.close(); return status, None
    expected = base64.b64encode(hashlib.sha1((nonce + GUID).encode()).digest()).decode()
    assert hs.get("sec-websocket-accept") == expected, hs
    return status, WS(sock, rest)

class WS:
    def __init__(self, sock, buffered):
        self.sock, self.buf, self.closed = sock, bytearray(buffered), False
    def _read(self, size, deadline):
        while len(self.buf) < size:
            left = deadline - time.monotonic()
            assert left > 0, "timed out reading WebSocket"
            self.sock.settimeout(left); chunk = self.sock.recv(4096)
            assert chunk, "WebSocket closed by server"; self.buf.extend(chunk)
        data = bytes(self.buf[:size]); del self.buf[:size]; return data
    def _frame(self, deadline):
        first, second = self._read(2, deadline)
        assert first & 0x70 == 0 and second & 0x80 == 0, "bad server frame"
        n = second & 0x7F
        if n == 126: n = struct.unpack("!H", self._read(2, deadline))[0]
        elif n == 127: n = struct.unpack("!Q", self._read(8, deadline))[0]
        return bool(first & 0x80), first & 0x0F, self._read(n, deadline)
    def _send(self, op, payload=b""):
        n = len(payload)
        if n < 126: head = bytearray((0x80 | op, 0x80 | n))
        elif n < 65536: head = bytearray([0x80 | op, 0x80 | 126]); head.extend(struct.pack("!H", n))
        else: head = bytearray([0x80 | op, 0x80 | 127]); head.extend(struct.pack("!Q", n))
        mask = os.urandom(4); self.sock.sendall(bytes(head) + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))
    def recv(self, timeout=8):
        deadline, fragmented, pieces = time.monotonic() + timeout, False, bytearray()
        while True:
            fin, op, payload = self._frame(deadline)
            if op == 9: self._send(10, payload); continue
            if op == 10: continue
            if op == 8: raise ConnectionError("WebSocket closed by server")
            if op == 1:
                assert not fragmented, "unexpected WebSocket text frame"
                if fin: return json.loads(payload)
                fragmented, pieces = True, bytearray(payload)
            elif op == 0:
                assert fragmented, "unexpected WebSocket continuation"
                pieces.extend(payload)
                if fin: return json.loads(bytes(pieces))
            else: raise AssertionError(f"unexpected WebSocket opcode {op}")
    def close(self):
        if self.closed: return
        self.closed = True
        try: self._send(8, struct.pack("!H", 1000))
        except OSError: pass
        self.sock.close()

def wait(ws, kind, predicate=lambda msg: True, timeout=8):
    deadline = time.monotonic() + timeout
    while True:
        left = deadline - time.monotonic(); assert left > 0, f"timed out waiting for {kind}"
        message = ws.recv(left)
        if message.get("type") == kind and predicate(message): return message

def events(ws, session_id, timeout=12):
    deadline, out = time.monotonic() + timeout, []
    while True:
        left = deadline - time.monotonic(); assert left > 0, f"timed out waiting for events, saw {out}"
        message = ws.recv(left)
        if message.get("type") != "event" or message.get("session") != session_id: continue
        event = message["event"]
        row = (event.get("seq"), event.get("kind"), event.get("id"), event.get("status"))
        out.append(row)
        if row[1] == "finished":
            assert row[3] == "completed", event
            return out

def check_sync(h, origin, host, port, session_id, full_token, view_token):
    path = "/api/v1/ws?" + urllib.parse.urlencode({"session": session_id})
    for token, options, expected in [
        (full_token, {"origin_hdr": None}, 403), (full_token, {"origin_hdr": f"http://localhost:{port}"}, 403),
        (full_token, {"host": f"localhost:{port}"}, 403), (None, {}, 401), ("invalid-token", {}, 401),
    ]:
        status, sock = ws_open(port, origin, path, token, **options)
        assert status == expected and sock is None, (options, status, expected)
    first = second = None
    try:
        status, first = ws_open(port, origin, path, full_token); assert status == 101
        ready = wait(first, "ready")
        assert ready.get("session") == session_id and ready.get("connected", 0) >= 1, ready
        status, second = ws_open(port, origin, path, view_token); assert status == 101
        ready = wait(second, "ready")
        assert ready.get("session") == session_id and ready.get("connected") == 2, ready
        presence = wait(first, "presence", lambda msg: msg.get("connected") == 2)
        assert presence.get("session") == session_id, presence
        h.script = ["sync reply"]
        reply = h.run("ask", "--session", session_id, "watch sync")
        turn = reply.get("turn", {})
        assert turn.get("status") == "completed" and "sync reply" in turn.get("output", ""), reply
        assert names(h.requests[-1]) == READ_TOOLS, names(h.requests[-1])
        full_events, view_events = events(first, session_id), events(second, session_id)
        assert full_events == view_events, (full_events, view_events)
        queued = [event for event in full_events if event[1] == "queued"]
        finished = [event for event in full_events if event[1] == "finished"]
        assert queued and finished and queued[0][2] == finished[-1][2], full_events
        assert [event[0] for event in full_events] == sorted({event[0] for event in full_events})
    finally:
        for sock in (first, second):
            if sock is not None: sock.close()

def unreachable(port):
    for _ in range(50):
        try: probe = socket.create_connection(("127.0.0.1", port), timeout=0.1)
        except OSError: return
        probe.close(); time.sleep(0.05)
    raise AssertionError(f"port {port} still accepts connections after web stop")

def check(h):
    h.run("server", "start")
    status = web(h, "status")
    origin = status["url"]
    host, port = endpoint(origin)
    assert status["running"] is True and h.run("server", "status")["running"] is True, status
    for path, mime in (("/app.js", "text/javascript"), ("/app.css", "text/css")):
        st, hdr, raw = call(port, "GET", path, headers={"Accept-Encoding": "br, gzip"})
        assert st == 200 and hdr["content-encoding"] == "gzip" and hdr["content-type"] == mime
        assert hdr["vary"] == "Accept-Encoding" and hdr["cache-control"] == "no-store"
        for accept in ("identity", "gzip;q=0, *"):
            st, hdr, plain = call(port, "GET", path, headers={"Accept-Encoding": accept})
            assert st == 200 and "content-encoding" not in hdr and hdr["content-type"] == mime
            assert hdr["vary"] == "Accept-Encoding" and len(raw) < len(plain)
            assert gzip.decompress(raw) == plain
    # Pairing: URL-safe codes, two-minute expiry, single use, 30-day cookie.
    guard_code, guard_url = code_cli(h); assert guard_url == origin
    bad_headers = [
        {"origin_hdr": None}, {"origin_hdr": f"http://localhost:{port}"}, {"origin_hdr": f"https://127.0.0.1:{port}"},
        {"origin_hdr": origin + "/"}, {"origin_hdr": f"http://127.0.0.1:{port + 1}"},
        {"host": f"localhost:{port}"}, {"xh": None}, {"xh": "0"},
    ]
    for options in bad_headers:
        st, hdr, raw = post(port, origin, None, "/api/v1/pair", {"code": guard_code, "name": "No"}, **options)
        assert st == 403 and "set-cookie" not in hdr, (options, st, raw, hdr)
    st, hdr, raw = post(port, origin, None, "/api/v1/pair", {"code": "A" * 59, "name": "Wrong"})
    assert st == 403 and "set-cookie" not in hdr and "message" in js(raw), (st, raw, hdr)
    full_code, _ = code_cli(h); assert full_code != guard_code
    full_token = pair_ok(port, origin, full_code, "Full Browser")
    st, hdr, raw = post(port, origin, None, "/api/v1/pair", {"code": full_code, "name": "Replay"})
    assert st == 403 and "set-cookie" not in hdr, (st, raw, hdr)
    view_token = pair_ok(port, origin, code_cli(h, "--view")[0], "Viewer")
    # /me, identities and 30-day device list.
    for token in (OMIT, "not-a-token"):
        st, _, raw = me(port, host, token); assert st == 401, (token, st, raw)
    st, _, raw = me(port, host, full_token, origin_hdr=f"http://localhost:{port}"); assert st == 403, raw
    st, _, raw = me(port, host, full_token); assert st == 200, raw
    full_me = js(raw)
    assert full_me["name"] == "Full Browser" and full_me["view"] is False, full_me
    st, _, raw = me(port, host, view_token); assert st == 200, raw
    view_me = js(raw)
    assert view_me["name"] == "Viewer" and view_me["view"] is True, view_me
    full_id, view_id = full_me["id"], view_me["id"]; assert full_id != view_id
    listed = web(h, "devices")["devices"]; by_name = {device["name"]: device for device in listed}
    assert len(listed) == 2 and set(by_name) == {"Full Browser", "Viewer"}, listed
    assert by_name["Full Browser"]["id"] == full_id and not by_name["Full Browser"]["view"]
    assert by_name["Viewer"]["id"] == view_id and by_name["Viewer"]["view"]
    for device in listed: assert device["expires_at"] - device["created_at"] == 30 * 24 * 60 * 60, device
    # Directory picker: control-only, home default, sorted dirs, symlinks, parent and errors.
    home = Path(h.env["HOME"]); browse = home / "browse-fixture"
    for name in ("zeta", "beta"): (browse / name).mkdir(parents=True, exist_ok=True)
    (browse / "note.txt").write_text("not a directory")
    target = home / "linked-target"; target.mkdir(exist_ok=True)
    link = browse / "linked-dir"
    try: link.symlink_to(target, target_is_directory=True)
    except OSError: linked = False
    else: linked = True
    def directories(token=full_token, path=OMIT):
        suffix = "" if path is OMIT else "?" + urllib.parse.urlencode({"path": path})
        return call(port, "GET", "/api/v1/directories" + suffix, headers={"Host": host, **({"Cookie": f"xh={token}"} if token else {})})
    st, _, raw = directories(); assert st == 200, (st, raw)
    root_listing = js(raw)
    try:
        import pwd
        server_home = os.path.realpath(pwd.getpwuid(os.getuid()).pw_dir)
    except ImportError:
        server_home = None
    if server_home:
        assert root_listing["path"] == server_home, root_listing
    else:
        assert os.path.isabs(root_listing["path"]) and os.path.isdir(root_listing["path"]), root_listing
    root_names = [entry["name"] for entry in root_listing["directories"]]
    assert root_names == sorted(root_names), root_listing
    st, _, raw = directories(path=str(browse)); assert st == 200, (st, raw)
    listing = js(raw); assert listing["path"] == os.path.realpath(browse), listing
    assert listing["parent"] == os.path.realpath(browse.parent), listing
    expected = sorted(["beta", "zeta"] + (["linked-dir"] if linked else []))
    assert [entry["name"] for entry in listing["directories"]] == expected, listing
    for entry in listing["directories"]:
        assert entry["path"] == os.path.join(listing["path"], entry["name"]), entry
    st, _, raw = directories(path=listing["parent"]); assert st == 200 and js(raw)["path"] == listing["parent"], raw
    for path in ("relative/path", str(browse / "note.txt")):
        st, _, raw = directories(path=path); assert st == 400 and "message" in js(raw), (path, st, raw)
    st, _, raw = directories(token=None); assert st == 401, (st, raw)
    st, _, raw = directories(token=view_token); assert st == 403 and "control" in js(raw).get("message", ""), (st, raw)
    # RPC guards, auth, empty list, denied control routes/ops and create.
    for options in bad_headers:
        st, _, raw = post(port, origin, full_token, "/api/v1/rpc", {"op": "list"}, **options)
        assert st == 403, (options, st, raw)
    for token in (None, "not-a-token"):
        st, _, raw = post(port, origin, token, "/api/v1/rpc", {"op": "list"})
        assert st == 401, (token, st, raw)
    for route in ("stop", "delete", "web", "request"):
        st, _, raw = call(port, "GET", f"/api/v1/{route}", headers={"Host": host, "Cookie": f"xh={full_token}"})
        assert st == 404, (route, st, raw)
    for token in (full_token, view_token):
        st, _, raw = post(port, origin, token, "/api/v1/rpc", {"op": "list"})
        assert st == 200 and js(raw) == {"type": "sessions", "sessions": []}, (st, raw)
    st, _, raw = post(port, origin, full_token, "/api/v1/rpc", {"op": "create", "directory": str(h.root), "title": "Gateway Read", "mode": "read"})
    assert st == 200, raw
    created = js(raw); assert created["type"] == "created" and created["session"], created
    session_id = created["session"]
    st, _, raw = post(port, origin, view_token, "/api/v1/rpc", {"op": "create", "directory": str(h.root), "title": "Denied", "mode": "read"})
    assert st == 400 and "view-only" in js(raw).get("message", ""), (st, raw)
    for label, payload in [("stop", {"op": "stop"}), ("delete", {"op": "delete", "session": session_id}),
                           ("web", {"op": "web", "action": "stop"}), ("request", {"op": "request"})]:
        st, _, raw = post(port, origin, full_token, "/api/v1/rpc", payload)
        assert st == 400 and f"operation not allowed: {label}" in js(raw).get("message", ""), (label, st, raw)
    assert web(h, "status")["running"] is True
    # Two WebSocket watchers (full + view) sync with a CLI turn in read mode.
    check_sync(h, origin, host, port, session_id, full_token, view_token)
    for token in (full_token, view_token):
        st, _, raw = post(port, origin, token, "/api/v1/rpc", {"op": "list"})
        rows = js(raw).get("sessions", []) if st == 200 else []
        assert len(rows) == 1 and rows[0]["id"] == session_id and rows[0]["title"] == "Gateway Read", (st, raw)
    # A portable text copy creates a separate session without rerunning tasks.
    st, _, raw = post(port, origin, full_token, '/api/v1/rpc', {'op':'export', 'session':session_id})
    assert st == 200, raw
    archive = js(raw)['data']
    assert archive['format'] == 'xh-session' and archive['turns']
    target = {'directory':str(h.root),'mode':'read','title':'Imported'}
    st, _, raw = post(port, origin, full_token, '/api/v1/rpc', {'op':'import', 'target':target, 'data':archive})
    assert st == 200 and js(raw)['session'] != session_id, raw
    draft = {'session':session_id,'text':'draft','revision':0}
    for token, expected in [(view_token,403),(full_token,200),(full_token,400)]:
        st, _, raw = post(port, origin, token, '/api/v1/drafts', draft)
        assert st == expected, raw
    # Revocation invalidates only that device and persists.
    revoked = web(h, "revoke", view_id)
    assert revoked.get("revoked") == view_id and revoked.get("running") is True and revoked.get("url") == origin, revoked
    for st, _, raw in (me(port, host, view_token), post(port, origin, view_token, "/api/v1/rpc", {"op": "list"})):
        assert st == 401, (st, raw)
    st, _, raw = me(port, host, full_token); assert st == 200 and js(raw)["id"] == full_id, (st, raw)
    listed = web(h, "devices")["devices"]; assert len(listed) == 1 and listed[0]["id"] == full_id, listed
    # web stop/start keeps the server alive, persists devices and origin rules.
    stopped = web(h, "stop")
    assert stopped["running"] is False and web(h, "status")["running"] is False, stopped
    assert h.run("server", "status")["running"] is True
    unreachable(port)
    started = web(h, "start"); assert started["running"] is True, started
    new_origin = started["url"]; new_host, new_port = endpoint(new_origin)
    assert web(h, "status")["url"] == new_origin
    st, _, raw = me(new_port, new_host, full_token); assert st == 200 and js(raw)["id"] == full_id, (st, raw)
    st, _, raw = me(new_port, new_host, view_token); assert st == 401, (st, raw)
    for options in ({"origin_hdr": None}, {"origin_hdr": f"http://localhost:{new_port}"}, {"xh": None}, {"xh": "0"}):
        st, _, raw = post(new_port, new_origin, full_token, "/api/v1/rpc", {"op": "list"}, **options)
        assert st == 403, (options, st, raw)
    if new_origin != origin:
        st, _, raw = post(new_port, new_origin, full_token, "/api/v1/rpc", {"op": "list"}, origin_hdr=origin)
        assert st == 403, (st, raw)
    st, _, raw = post(new_port, new_origin, full_token, "/api/v1/rpc", {"op": "list"})
    assert st == 200 and session_id in [s['id'] for s in js(raw)['sessions']], (st, raw)
    listed = web(h, "devices")["devices"]; assert len(listed) == 1 and listed[0]["id"] == full_id, listed
    print("PASS: web gateway end-to-end")

if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="xh-web-gateway-") as tmp:
        with Harness(tmp) as h: check(h)
