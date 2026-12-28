"""Simulated SSH PTY checks for raw input and OSC 5522 paste events.

Run: python3 -B tests/ssh_image.py target/release/xh

The child gets a private PTY (no controlling terminal, stdin is the PTY slave)
and SSH environment markers, so it exercises the /dev/fd/0 fallback without
touching the developer's terminal or clipboard. All images are synthetic.
"""
import base64
import fcntl
import os
import select
import signal
import tempfile
import termios
import time

from images import composer, png_bytes
from kitty_ssh import QUERY as GRAPHICS_QUERY
from large_images import padded_png, send_bytes
from terminal import Terminal
from tools import Harness

PNG = png_bytes((45, 156, 210))
PNG_MIME = b"image/png"
TEXT = b"text/plain"
UTF8 = b"text/plain;charset=utf-8"
OSC = b"\x1b]5522;"
ST = b"\x1b\\"
MODE_ON = b"\x1b[?5522h"
MODE_OFF = b"\x1b[?5522l"
MODE_QUERY = b"\x1b[?5522$p"
TEXT_REQUEST = MODE_QUERY + OSC + b"type=read;" + base64.b64encode(TEXT + b" " + PNG_MIME) + ST
MODE_SUPPORTED = b"\x1b[?5522;2$y"
MODE_UNSUPPORTED = b"\x1b[?5522;0$y"
IMAGE_URI = "data:image/png;base64,"


def packet(status, payload=None, *, mime=None, extra=b"", bel=False):
    out = OSC + b"type=read:status=" + status.encode()
    if mime is not None:
        out += b":mime=" + base64.b64encode(mime)
    out += extra
    if payload is not None:
        out += b";" + payload
    return out + (b"\x07" if bel else ST)


def data_packet(chunk, mime=PNG_MIME, **options):
    return packet("DATA", base64.b64encode(chunk), mime=mime, **options)


def full_reply(png=PNG):
    return (
        packet("OK")
        + data_packet(png[:8])
        + data_packet(png[8:], bel=True)
        + packet("DONE")
    )


def send(term, payload):
    send_bytes(term, payload)


def drain(term, seconds=0.12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        remaining = deadline - time.monotonic()
        if select.select([term.fd], [], [], max(0.0, min(remaining, 0.05)))[0]:
            chunk = os.read(term.fd, 65536)
            term.screen.feed(chunk)
            term.seen += chunk


def pump(term, predicate, timeout=4.0):
    deadline = time.monotonic() + timeout
    while True:
        if predicate():
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise AssertionError(
                f"timed out; screen:\n{term.screen.text()}\nseen tail={term.seen[-200:]!r}"
            )
        if select.select([term.fd], [], [], min(remaining, 0.05))[0]:
            chunk = os.read(term.fd, 65536)
            term.screen.feed(chunk)
            term.seen += chunk


def harness(tmp):
    h = Harness(tmp)
    h.env.update(
        SSH_CONNECTION="127.0.0.1 12345 127.0.0.1 22",
        SSH_TTY="/dev/pts/0",
    )
    return h


def new_session(h):
    return h.run("new", "--tools", "read")["session"]


def assert_no_protocol_text(text, *extra):
    for marker in (
        "type=read", "status=", "pw=", "loc=primary", "mime=", "Lg==", "[?5522",
        "_Ga=q,", "f=24;AAAA", "_Gi=", "EINVAL: late",
        "aW1hZ2UvcG5n", "dGV4dC9wbGFp", "UGFzdGUgZXZlbnQ=", "paste-token-", "cGFzdGUtdG9rZW4t",
        *extra,
    ):
        assert marker not in text, (marker, text)


def start_paste(term, label, selected=PNG_MIME, *, offered=None, primary=False, kitty=False):
    """Send the terminal's MIME list and check exactly one authorized follow-up read."""
    pw = b"pw=" + base64.b64encode(b"paste-token-" + label)
    loc = b":loc=primary" if primary else b""
    # XT puts loc before pw on OK only. Kitty can repeat pw and use BEL.
    metadata = b":" + pw + loc if kitty else loc + b":" + pw
    repeated = b":" + pw if kitty else b""
    listing = packet("OK", extra=metadata, bel=kitty)
    listing += data_packet(offered or selected, b".", extra=repeated, bel=kitty)
    before = len(term.seen)
    send(term, listing)
    drain(term, 0.05)
    assert OSC not in term.seen[before:], "read before list DONE"
    send(term, packet("DONE", extra=repeated, bel=kitty))
    pump(term, lambda: ST in term.seen[before:].partition(OSC)[2])
    output = term.seen[before:]
    assert MODE_QUERY not in output and output.count(OSC) == 1, output
    request = output.split(OSC, 1)[1].split(ST, 1)[0]
    header, payload = request.split(b";", 1)
    fields = [b"type=read", b"name=" + base64.b64encode(b"Paste event"), pw]
    if primary:
        fields.append(b"loc=primary")
    assert sorted(header.split(b":")) == sorted(fields), request
    assert payload == base64.b64encode(selected), request
    assert_no_protocol_text(term.screen.text(), pw[3:].decode())


def test_raw_owner_keys_paste_resize_and_no_auto_query(h):
    sid = new_session(h)
    env = dict(h.env, TERM="xterm-256color")
    for key in ("TERM_PROGRAM", "KITTY_WINDOW_ID", "TMUX", "STY"):
        env.pop(key, None)
    term = Terminal(env, "attach", sid, size=(28, 110))
    try:
        # An unanswered graphics query must not delay the first frame or read the clipboard.
        term.wait("────")
        queries = GRAPHICS_QUERY.findall(term.seen)
        assert len(queries) == 1, term.seen[:160]
        assert_no_protocol_text(term.screen.text())
        assert term.seen.count(MODE_ON) == 1 and MODE_OFF not in term.seen
        assert MODE_QUERY not in term.seen and OSC not in term.seen
        nonblock_before = fcntl.fcntl(term.slave, fcntl.F_GETFL) & os.O_NONBLOCK

        # Split ST past the decoder timeout, then deliver keys with its last byte.
        send(term, b"\x1b_Gi=" + queries[0] + b";EINVAL: late\x1b")
        drain(term, 1.3)
        send(term, b"\\abc")
        term.wait("  abc")
        assert_no_protocol_text(term.screen.text())
        term.send("你好")
        term.wait("  abc你好")
        term.send("\x7f")
        term.wait("  abc你")
        term.send("\x1b[D")
        term.send("X")
        term.wait("  abcX你")
        term.send("\x15")
        term.wait(absent=("abcX你",))

        send(term, "\x1b[200~粘贴中文\x1b[201~".encode())
        term.wait(" 粘贴中文", absent=("200~", "201~"))

        before = len(term.seen)
        term.screen.resize(30, 90)
        termios.tcsetwinsize(term.slave, (30, 90))
        term.process.send_signal(signal.SIGWINCH)
        pump(term, lambda: len(term.seen) > before and "粘贴中文" in term.screen.text())
        assert term.screen.cols == 90

        nonblock_after = fcntl.fcntl(term.slave, fcntl.F_GETFL) & os.O_NONBLOCK
        assert nonblock_after == nonblock_before, "inherited O_NONBLOCK changed"
        assert MODE_OFF not in term.seen
        term.detach()
        assert term.seen.count(MODE_ON) == term.seen.count(MODE_OFF) == 1
        assert term.seen.count(b"\x1b_G") == 1
        assert MODE_QUERY not in term.seen and OSC not in term.seen
        assert not h.requests
    finally:
        term.close()


def test_shift_paste_prefers_text_and_discards_late_replies(h):
    term = Terminal(h.env, 'attach', new_session(h))
    text = '第一行\r\nsecond'.encode()
    reply = MODE_SUPPORTED + packet('OK') + data_packet(PNG)
    for part in (text[:2], text[2:]):
        reply += data_packet(part, TEXT)
    reply += packet('DONE')
    try:
        term.wait('────')
        term.send('left\x1b[118;6u')
        pump(term, lambda: TEXT_REQUEST in term.seen)
        send(term, reply + b'!')
        term.wait('  left第一行\n  second!', absent=('[Image #',))
        term.send('\x1b[118:86;6u')
        pump(term, lambda: term.seen.count(TEXT_REQUEST) == 2)
        send(term, b'\x03' + reply + b'after-clear')
        term.wait('  after-clear', absent=('第一行', 'second!', '[Image #'))
        term.send('\x1b[118;6u')
        pump(term, lambda: term.seen.count(TEXT_REQUEST) == 3)
        send(term, MODE_SUPPORTED + full_reply())
        term.wait('after-clear[Image #1]')
        assert term.seen.count(MODE_QUERY) == term.seen.count(OSC) == 3
        assert_no_protocol_text(term.screen.text())
        assert not h.requests
        term.detach()
    finally:
        term.close()


def test_ctrl_v_ignored_in_agents_and_chat(h):
    term = Terminal(h.env, "attach", new_session(h))
    try:
        term.wait("────")
        term.send("/agents\r")
        term.wait("Agents", "main")
        send(term, b"\x16\x1b[118;5u")
        term.send("\x18")
        term.wait(absent=("Agents",))

        # Both encodings are ignored and normal bracketed paste is still input.
        send(term, b"left\x16middle\x1b[118;5u\x1b[200~right\x1b[201~!")
        term.wait("  leftmiddleright!", absent=("[Image #", "use /image", "118;5u"))
        assert composer(term) == "leftmiddleright!"
        assert_no_protocol_text(term.screen.text())
        term.detach()
        assert MODE_QUERY not in term.seen and OSC not in term.seen
        assert not h.requests
    finally:
        term.close()


def test_native_paste_text_priority_and_primary(h):
    term = Terminal(h.env, "attach", new_session(h))
    try:
        term.wait("────")
        term.send("left")
        start_paste(term, b"kitty", UTF8, offered=b"\n".join([PNG_MIME, TEXT, UTF8]),
                    primary=True, kitty=True)
        text = "第一行\r\nsecond".encode()
        send(term, packet("OK", extra=b":loc=primary") + data_packet(text[:2], UTF8)
             + data_packet(text[2:], UTF8) + packet("DONE") + b"!")
        term.wait("  left第一行\n  second!", absent=("[Image #",))
        assert_no_protocol_text(term.screen.text())

        # XT authorizes the primary selection but omits loc on the read reply.
        start_paste(term, b"xt", TEXT, offered=PNG_MIME + b" " + TEXT, primary=True)
        send(term, packet("OK") + data_packet(b"plain", TEXT) + packet("DONE") + b"?")
        term.wait("  second!plain?", absent=("[Image #",))
        assert composer(term) == "left第一行\nsecond!plain?"
        assert_no_protocol_text(term.screen.text())
        term.detach()
        assert MODE_QUERY not in term.seen and term.seen.count(OSC) == 2
        assert not h.requests
    finally:
        term.close()


def test_invalid_paste_lists_do_not_read(h):
    term = Terminal(h.env, "attach", new_session(h))
    try:
        term.wait("────")
        grant = packet("OK", extra=b":pw=c2VjcmV0MTIz")
        # A mismatched grant and an unsupported list must never prompt a read.
        send(term, grant + data_packet(TEXT, b".", extra=b":pw=b3RoZXI=") + packet("DONE"))
        term.send("before")
        term.wait("  before")
        send(term, grant + data_packet(b"text/html image/jpeg", b".") + packet("DONE"))
        term.send("after")
        term.wait("  beforeafter", absent=("[Image #",))
        assert composer(term) == "beforeafter"
        assert_no_protocol_text(term.screen.text(), "c2VjcmV0MTIz", "b3RoZXI=")
        term.detach()
        assert MODE_QUERY not in term.seen and OSC not in term.seen
        assert not h.requests
    finally:
        term.close()


def test_native_paste_image_and_success_synthesis(h):
    term = Terminal(h.env, "attach", new_session(h), size=(30, 120))
    try:
        term.wait("────")
        start_paste(term, b"fragmented")
        send(term, b"\x16\x1b[118;5utyped")
        term.wait("  typed")
        reply = full_reply()
        previous = 0
        for cut in (3, 17, len(reply) // 2, len(reply)):
            send(term, reply[previous:cut])
            previous = cut
            time.sleep(0.005)
        term.wait("typed[Image #1]")
        text = term.screen.text()
        assert base64.b64encode(PNG).decode() not in text and IMAGE_URI not in text, text
        assert_no_protocol_text(text)
        assert "typed" in text
        assert not h.requests
        term.send("\x15")
        h.script = ["received"]
        start_paste(term, b"submit", kitty=True)
        send(term, full_reply() + b"go\r")
        term.wait_status(None, "received")
        assert len(h.requests) == 1
        content = h.requests[-1]["messages"][-1]["content"]
        assert content[0]["text"] == "[Image #1]go"
        assert content[1]["image_url"]["url"] == IMAGE_URI + base64.b64encode(PNG).decode()
        assert MODE_QUERY not in term.seen and term.seen.count(OSC) == 2
        term.send("\x15after")
        term.wait("  after")
        term.detach()
    finally:
        term.close()


def test_failure_hint_timeout_and_late_data_isolation(h):
    sid = new_session(h)
    term = Terminal(h.env, "attach", sid, size=(30, 120))
    try:
        term.wait("────")
        # The direct Ctrl+Shift+V fallback still queries mode support.
        term.send("\x1b[118;6u")
        pump(term, lambda: TEXT_REQUEST in term.seen)
        send(term, MODE_UNSUPPORTED)
        term.wait("use /image")
        assert IMAGE_URI not in term.screen.text()

        # A complete late reply after the failure must not become input.
        send(term, full_reply())
        drain(term, 0.12)
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.send("safe")
        term.wait("  safe")
        assert "use /image" not in term.screen.text()

        # An explicit denial on an authorized request must not retry or leak.
        term.send("\x15")
        start_paste(term, b"denied")
        send(term, packet("EPERM"))
        term.wait("use /image", absent=("EPERM", "[Image #"))
        assert_no_protocol_text(term.screen.text())
        term.send("ok")
        term.wait("  ok", absent=("use /image",))

        # Mid-packet timeout: late body and BEL must be discarded.
        term.send("\x15")
        start_paste(term, b"timeout")
        partial = data_packet(b"ABC", bel=True)[:-1]
        send(term, packet("OK") + partial)
        drain(term, 0.2)
        assert "use /image" not in term.screen.text()
        term.wait("use /image")
        send(term, b"REVG\x07")
        drain(term, 0.1)
        assert_no_protocol_text(term.screen.text(), "QUJD", "REVG", IMAGE_URI)
        term.send("safe2")
        term.wait("  safe2")
        send(term, full_reply())
        drain(term, 0.1)
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)

        # Escape cancels an active read and drops its late continuation.
        term.send("\x15")
        start_paste(term, b"escape")
        send(term, b"\x1b")
        term.wait("use /image", absent=("safe2",))
        send(term, b"]5522;type=read:status=OK\x07")
        drain(term, 0.1)
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.send("safe3")
        term.wait("  safe3")
        start_paste(term, b"recovered")
        send(term, full_reply())
        term.wait("safe3[Image #1]", absent=("use /image",))
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.detach()
        assert term.seen.count(MODE_QUERY) == 1 and term.seen.count(OSC) == 5
        assert not h.requests
    finally:
        term.close()


def test_large_image_retains_dimensions_and_input_order(h):
    sid = new_session(h)
    term = Terminal(h.env, "attach", sid, size=(30, 120))
    try:
        term.wait("────")
        start_paste(term, b"large")
        send(term, packet("OK"))
        original = padded_png(1_700_000, 'SSH')
        for offset in range(0, len(original), 3072):
            send(term, data_packet(original[offset:offset + 3072]))
        send(term, packet("DONE") + b"after")
        term.wait("[Image #1]after", "1×1")
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        assert not h.requests
        h.script = ['large-received']
        term.send('\r')
        term.wait_status(None, 'large-received')
        content = h.requests[-1]['messages'][-1]['content']
        assert content[0]['text'] == '[Image #1]after'
        assert content[1]['image_url']['url'] == IMAGE_URI + base64.b64encode(original).decode()
        # Malformed image data must not become a paste or a command.
        start_paste(term, b"malformed")
        send(term, full_reply(b"not a png") + b"limitok")
        term.wait("  limitok", absent=("[Image #2]",))
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.detach()
        assert MODE_QUERY not in term.seen and term.seen.count(OSC) == 2
        assert len(h.requests) == 1
    finally:
        term.close()


def test_large_png_bracketed_paste_and_next_key(h):
    term = Terminal(h.env, "attach", new_session(h), size=(30, 120))
    try:
        term.wait("────")
        encoded = base64.b64encode(padded_png(1_700_000, 'SSH-URL'))
        send(term, b"\x1b[200~" + IMAGE_URI.encode() + encoded + b"\x1b[201~next")
        term.wait("[Image #1]next", "1×1")
        assert encoded[:40] not in term.seen
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.detach()
        assert MODE_QUERY not in term.seen and OSC not in term.seen
        assert not h.requests
    finally:
        term.close()


def test_oversized_packet_keeps_next_key(h):
    term = Terminal(h.env, "attach", new_session(h), size=(30, 120))
    try:
        term.wait("────")
        start_paste(term, b"oversized")
        send(term, packet("OK"))
        send(term, packet("DATA", b"x" * 9000, mime=PNG_MIME) + packet("DONE"))
        term.wait("use /image", absent=("64 MiB",))
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.send("limitok")
        term.wait("  limitok")
        term.detach()
        assert MODE_QUERY not in term.seen and term.seen.count(OSC) == 1
        assert not h.requests
    finally:
        term.close()


def main():
    tests = [
        test_raw_owner_keys_paste_resize_and_no_auto_query,
        test_shift_paste_prefers_text_and_discards_late_replies,
        test_ctrl_v_ignored_in_agents_and_chat,
        test_native_paste_text_priority_and_primary,
        test_invalid_paste_lists_do_not_read,
        test_native_paste_image_and_success_synthesis,
        test_failure_hint_timeout_and_late_data_isolation,
        test_large_image_retains_dimensions_and_input_order,
        test_large_png_bracketed_paste_and_next_key,
        test_oversized_packet_keeps_next_key,
    ]
    for test in tests:
        with tempfile.TemporaryDirectory(prefix="xh-ssh-") as tmp, harness(tmp) as h:
            test(h)
            print(f"PASS: {test.__name__}")
        # Harness __exit__ stops the server; keep the summary concise.
    print(f"PASS: {len(tests)} simulated SSH PTY scenarios")


if __name__ == "__main__":
    main()
