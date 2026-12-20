"""Expansion belongs to a terminal, never to the saved turn or CLI snapshot."""
import json
import tempfile
from terminal import Terminal
from tools import Harness, PRIVATE


def check(h):
    (h.root / 'notes.txt').write_text('tool-output-marker\n中文\n\x1b[2Jstill visible')
    sid = h.run('new', '--tools', 'read')['session']
    a, b = (Terminal(h.env, 'attach', sid) for _ in range(2))
    try:
        a.wait('────')
        b.wait('────')
        h.script = [[('read', {'path': 'notes.txt'})], 'final-answer']
        a.send('inspect\r')
        hidden = (PRIVATE, 'tool-output-marker')
        for v in a, b:
            v.wait('final-answer', 'read notes.txt', absent=('Working', *hidden))
        a.send('draft-a\x14')
        a.wait('draft-a', PRIVATE, 'final-answer', absent=('tool-output-marker',))
        a.send('\x0f')
        a.wait('notes.txt', 'tool-output-marker', 'still visible', PRIVATE, 'final-answer')
        b.send('draft-b')
        b.wait('draft-b', 'final-answer', absent=hidden)
        a.send('\x14')
        a.wait('draft-a', 'tool-output-marker', 'final-answer', absent=(PRIVATE,))
        a.send('\x0f')
        a.wait('draft-a', 'final-answer', absent=hidden)
        a.detach()
        c = Terminal(h.env, 'attach', sid)
        try:
            c.wait('final-answer', absent=hidden)
            c.send('\x0f\x14')
            c.wait('tool-output-marker', PRIVATE, 'final-answer')
            c.detach()
        finally:
            c.close()
        b.detach()
        private = (*hidden, 'notes.txt')
        assert all(s not in json.dumps(h.run('history', sid)) for s in private)
        for db in h.profile.glob('sessions.sqlite3*'):
            assert all(s.encode() not in db.read_bytes() for s in private)
        print('PASS: independent Ctrl+T / Ctrl+O, sanitized details, reattach, history privacy')
    finally:
        a.close()
        b.close()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-details-') as tmp, Harness(tmp) as harness:
        check(harness)
