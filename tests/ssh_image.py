"""Simulated SSH PTY checks for the raw input owner and OSC 5522 image paste.

Run: python3 -B tests/ssh_image.py .build/debug/xh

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

from images import png_bytes
from large_images import padded_png, send_bytes
from terminal import Terminal
from tools import Harness

PNG = png_bytes((45,156,210))
MIME = base64.b64encode(b"image/png")
MODE_QUERY = b"\x1b[?5522$p"
READ_REQUEST = b"\x1b]5522;type=read;aW1hZ2UvcG5n\x1b\\"
REQUEST = MODE_QUERY + READ_REQUEST
MODE_SUPPORTED = b"\x1b[?5522;2$y"
MODE_UNSUPPORTED = b"\x1b[?5522;0$y"
IMAGE_URI = "data:image/png;base64,"


def packet(status, payload=b"", mime=None, bel=False):
    out = b"\x1b]5522;type=read:status=" + status.encode()
    if mime is not None:
        out += b":mime=" + mime
    out += b";" + payload + (b"\x07" if bel else b"\x1b\\")
    return out


def data_packet(chunk, bel=False):
    return packet("DATA", base64.b64encode(chunk), MIME, bel=bel)


def full_reply(png=PNG):
    return (
        MODE_SUPPORTED
        + packet("OK")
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
    for marker in ("type=read", "status=DATA", "status=OK", "aW1hZ2UvcG5n", "[?5522", *extra):
        assert marker not in text, (marker, text)


def test_raw_owner_keys_paste_resize_and_no_auto_query(h):
    sid = new_session(h)
    term = Terminal(h.env, "attach", sid, size=(28, 110))
    try:
        term.wait("────")
        assert REQUEST not in term.seen, "attach must not query the terminal"
        nonblock_before = fcntl.fcntl(term.slave, fcntl.F_GETFL) & os.O_NONBLOCK

        term.send("abc")
        term.wait("  abc")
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
        term.detach()
    finally:
        term.close()


def test_shift_paste_prefers_text_and_discards_late_replies(h):
    term = Terminal(h.env, 'attach', new_session(h))
    request = MODE_QUERY + b'\x1b]5522;type=read;' + base64.b64encode(b'text/plain image/png') + b'\x1b\\'
    mime = base64.b64encode(b'text/plain')
    text = '第一行\r\nsecond'.encode()
    reply = MODE_SUPPORTED + packet('OK') + data_packet(PNG)
    for part in (text[:2], text[2:]):
        reply += packet('DATA', base64.b64encode(part), mime)
    reply += packet('DONE')
    try:
        term.wait('────')
        term.send('left\x1b[118;6u')
        pump(term, lambda: request in term.seen)
        send(term, reply + b'!')
        term.wait('  left第一行\n  second!', absent=('[Image #',))
        term.send('\x1b[118:86;6u')
        pump(term, lambda: term.seen.count(request) == 2)
        send(term, b'\x03' + reply + b'after-clear')
        term.wait('  after-clear', absent=('第一行', 'second!', '[Image #'))
        term.send('\x1b[118;6u')
        pump(term, lambda: term.seen.count(request) == 3)
        send(term, full_reply())
        term.wait('after-clear[Image #1]')
        assert not h.requests
        term.detach()
    finally:
        term.close()


def test_ctrl_v_main_chat_only_and_success_synthesis(h):
    sid = new_session(h)
    term = Terminal(h.env, "attach", sid, size=(30, 120))
    try:
        term.wait("────")
        assert REQUEST not in term.seen

        # Ctrl+V outside the main chat must not query the terminal.
        term.send("/agents\r")
        term.wait("Agents", "main")
        term.seen = b""
        send(term, b"\x16")
        drain(term, 0.15)
        assert REQUEST not in term.seen, "agents list must not start image paste"
        term.send("\x18")
        term.wait(absent=("Agents",))

        # Main chat: exactly one explicit Ctrl+V request, input keeps flowing.
        term.seen = b""
        send(term, b"\x16")
        pump(term, lambda: REQUEST in term.seen)
        assert term.seen.count(MODE_QUERY) == 1
        send(term, b"\x16")
        drain(term, 0.1)
        assert term.seen.count(MODE_QUERY) == 1, "duplicate Ctrl+V must not request again"

        term.send("typed")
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
        term.send("\x15")
        h.script=['received']
        send(term,b"\x16")
        pump(term,lambda:term.seen.count(MODE_QUERY)==2)
        send(term,full_reply()+b"go\r")
        term.wait_status(None, 'received')
        content=h.requests[-1]['messages'][-1]['content']
        assert content[0]['text']=='[Image #1]go'
        assert content[1]['image_url']['url']==IMAGE_URI+base64.b64encode(PNG).decode()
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
        term.seen = b""
        send(term, b"\x16")
        pump(term, lambda: REQUEST in term.seen)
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

        # Mid-packet timeout: late body and BEL must be discarded.
        term.send("\x15")
        before = term.seen.count(MODE_QUERY)
        send(term, b"\x16")
        pump(term, lambda: term.seen.count(MODE_QUERY) == before + 1)
        partial = (
            b"\x1b]5522;type=read:status=DATA:mime="
            + MIME
            + b";QUJD"
        )
        send(term, MODE_SUPPORTED + partial)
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
        before = term.seen.count(MODE_QUERY)
        send(term, b"\x16")
        pump(term, lambda: term.seen.count(MODE_QUERY) == before + 1)
        send(term, MODE_SUPPORTED)
        send(term, b"\x1b")
        term.wait("use /image", absent=("safe2",))
        send(term, b"]5522;type=read:status=OK\x07")
        drain(term, 0.1)
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.send("safe3")
        term.wait("  safe3")
        term.detach()
    finally:
        term.close()


def test_large_image_retains_dimensions_and_input_order(h):
    sid = new_session(h)
    term = Terminal(h.env, "attach", sid, size=(30, 120))
    try:
        term.wait("────")
        term.seen = b""
        send(term, b"\x16")
        pump(term, lambda: REQUEST in term.seen)
        send(term, MODE_SUPPORTED + packet("OK"))
        original = padded_png(1_700_000, 'SSH')
        for offset in range(0, len(original), 3072):
            send(term, data_packet(original[offset:offset + 3072]))
        send(term, packet("DONE") + b"after")
        term.wait("[Image #1]after", "1×1")
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        h.script = ['large-received']
        term.send('\r')
        term.wait_status(None, 'large-received')
        content = h.requests[-1]['messages'][-1]['content']
        assert content[0]['text'] == '[Image #1]after'
        assert content[1]['image_url']['url'] == IMAGE_URI + base64.b64encode(original).decode()
        # Malformed image data must not become a paste or a command.
        before = term.seen.count(REQUEST)
        send(term, b"\x16")
        pump(term, lambda: term.seen.count(REQUEST) > before)
        send(term, full_reply(b"not a png") + b"limitok")
        term.wait("  limitok", absent=("[Image #2]",))
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.detach()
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
    finally:
        term.close()


def test_oversized_packet_keeps_next_key(h):
    term = Terminal(h.env, "attach", new_session(h), size=(30, 120))
    try:
        term.wait("────")
        send(term, b"\x16")
        pump(term, lambda: REQUEST in term.seen)
        send(term, MODE_SUPPORTED + packet("OK"))
        send(term, packet("DATA", b"x" * 9000, MIME) + packet("DONE"))
        term.wait("use /image", absent=("64 MiB",))
        assert_no_protocol_text(term.screen.text(), IMAGE_URI)
        term.send("limitok")
        term.wait("  limitok")
        term.detach()
    finally:
        term.close()


def main():
    tests = [
        test_raw_owner_keys_paste_resize_and_no_auto_query,
        test_shift_paste_prefers_text_and_discards_late_replies,
        test_ctrl_v_main_chat_only_and_success_synthesis,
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
