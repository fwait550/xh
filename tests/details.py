"""Expansion belongs to a terminal, never to the saved turn or CLI snapshot."""
import json
import tempfile
from models import request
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
            v.wait_status(None, 'final-answer', 'read notes.txt', absent=hidden)
        a.send('draft-a\x14')
        a.wait('draft-a', PRIVATE, 'final-answer', absent=('tool-output-marker',))
        for index, sequence in enumerate(('\x1b[116;6u', '\x1b[116:84;6u')):
            token = f'-t{index}'
            a.send(sequence + token)
            a.wait(token, PRIVATE, 'final-answer', absent=('tool-output-marker',))
        a.send('\x0f')
        a.wait('notes.txt', 'tool-output-marker', 'still visible', PRIVATE, 'final-answer')
        for index, sequence in enumerate(('\x1b[111;6u', '\x1b[111:79;6u', '\x1b[79;5u')):
            token = f'-o{index}'
            a.send(sequence + token)
            a.wait(token, 'tool-output-marker', 'still visible', PRIVATE, 'final-answer')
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
        history = h.run('history', sid)
        assert all(s not in json.dumps(history) for s in private)
        turns = [t['id'] for t in history['turns']]
        assert not list(h.profile.glob('previews.sqlite3*'))
        h.run('server', 'stop')
        h.run('sessions')
        rows = request(h, op='details', session=sid, turns=turns)['rows']
        texts = [row['text'] for row in rows]
        assert any('tool-output-marker' in text for text in texts), rows
        assert any(PRIVATE in text for text in texts), rows
        # Details belong to the session and disappear with it.
        seq = request(h, op='tree', session=sid)['seq']
        assert request(h, op='delete', session=sid, seq=seq)['type'] == 'deleted'
        assert request(h, op='details', session=sid, turns=turns)['rows'] == []
        assert request(h, op='tree', session=sid)['type'] == 'error'
        print('PASS: independent Ctrl+T / Ctrl+O, sanitized details, reattach, history privacy')
    finally:
        a.close()
        b.close()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-details-') as tmp, Harness(tmp) as harness:
        check(harness)
