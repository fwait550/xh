"""Interleaved reasoning and tools share a tree until text or user input."""
import json
import re
import os
import tempfile
from grouped import click, ordered
from markdown import styled_runs
from models import request
from terminal import Terminal
from tools import Harness, PRIVATE


def check(h):
    root = h.root
    (root / 'reader.rs').write_text('pub fn read() {\n    run();\n}\n')
    (root / 'config.rs').write_text('const OLD: usize = 2;\nfn main() {}\n')
    sid = h.run('new', '--tools', 'full')['session']
    h.script = [[('read', {'path': 'reader.rs'})],
                [('edit', {'path': 'config.rs', 'old_string': 'const OLD: usize = 2;',
                          'new_string': 'const NEW: usize = 3;'})],
                [('shell', {'command': 'printf test-passed'})], 'completed-work']
    h.run('ask', '--session', sid, 'inspect')
    (root / 'config.rs').write_text('unrelated-newer-version')
    original_calls = len(h.requests)
    a, b = (Terminal(dict(h.env, COLORTERM='truecolor'), 'attach', sid, size=(55, 108)) for _ in range(2))
    try:
        for v in (a, b):
            v.wait('completed-work', 'read reader.rs', 'edit config.rs', 'shell printf', absent=(PRIVATE,))
        text = a.screen.text()
        assert text.count('▾') == 1 and text.count('Thinking…') == 3, text
        ordered(text, '▾', '├─ Thinking…', '├─ read reader.rs', '├─ Thinking…',
                '├─ edit config.rs', '├─ Thinking…', '└─ shell printf', 'completed-work')
        assert '+1' in text and '-1' in text and 'const OLD' not in text and 'const NEW' not in text, text
        click(a, 'edit config.rs')
        a.wait('const OLD', 'const NEW', absent=(PRIVATE, 'unrelated-newer-version'))
        rows = a.screen.text().splitlines()
        assert any('│' in row and '-' in row and 'const OLD' in row for row in rows), rows
        assert any('│' in row and '+' in row and 'const NEW' in row for row in rows), rows
        click(a, 'Thinking…')
        a.wait(PRIVATE, 'const NEW')
        assert a.screen.text().count(PRIVATE) == 1
        click(a, '▾')
        a.wait('▸', 'completed-work', absent=('reader.rs', 'const NEW', PRIVATE, 'Thinking…', 'shell printf'))
        b.send('observer')
        b.wait('observer', '▾', 'read reader.rs', 'Thinking…', absent=('const OLD', PRIVATE))
        click(a, '▸')
        a.wait('▾', 'const OLD', PRIVATE, 'Thinking…')
        a.send('\x0f')
        a.wait('run();', 'const OLD', 'stdout:', PRIVATE)
        assert a.screen.text().count(PRIVATE) == 1
        assert any('pub' in body and style for style, body in styled_runs(a.seen))
        a.send('\x14')
        a.wait('run();', PRIVATE, absent=('Thinking…',))
        assert a.screen.text().count(PRIVATE) == 3
        a.send('\x0f')
        a.wait('read reader.rs', PRIVATE, absent=('run();', 'const NEW', 'stdout:'))
        a.send('\x14')
        a.wait('Thinking…', '▾', absent=(PRIVATE,))
        for v in (a, b):
            v.detach()
    finally:
        a.close()
        b.close()
    assert len(h.requests) == original_calls
    history = h.run('history', sid)
    for tag in ('const OLD', 'const NEW', 'run();', PRIVATE):
        assert tag not in json.dumps(history), tag
    turns = [t['id'] for t in history['turns']]
    assert not list(h.profile.glob('previews.sqlite3*'))
    h.run('server', 'stop')
    h.run('sessions')
    rows = request(h, op='details', session=sid, turns=turns)['rows']
    assert any(PRIVATE in row['text'] for row in rows), rows
    assert any('run();' in row['text'] for row in rows), rows
    for req in h.requests:
        for message in req['messages']:
            if message['role'] == 'tool':
                result = json.dumps(message, ensure_ascii=False)
                assert 'const OLD' not in result and 'const NEW' not in result, message
    print('PASS: chronological tool and thought tree, preserved folds, independent viewers, edit snapshot and privacy')


def silent_tool(h):
    from images import pump
    os.mkfifo(h.root / 'gate')
    h.script = [[('shell', {'command': 'read line < gate'})], 'done-signal']
    sid = h.run('new', '--tools', 'full')['session']
    view = Terminal(h.env, 'attach', sid, size=(28, 92))
    def running_clock():
        return re.search(r'shell read line < gate · running +[1-9]\d*\.\ds$', view.screen.text(), re.M)
    try:
        view.wait('────')
        view.send('execute\r')
        view.wait('shell read line < gate · running')
        pump(view, running_clock, 'elapsed time changes during silent command')
        fd = os.open(h.root / 'gate', os.O_WRONLY | os.O_NONBLOCK)
        with os.fdopen(fd, 'w') as gate:
            gate.write('finish\n')
        view.wait_status(None, 'exit 0', 'done-signal', absent=('· running',))
        line = next(row for row in view.screen.text().splitlines() if 'shell read' in row)
        assert re.search(r'exit 0 +[1-9]\d*\.\ds$', line), line
        view.detach()
    finally:
        view.close()
    print('PASS: elapsed time updates on a silent command and stops at completion')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-activity-') as tmp, Harness(tmp) as h:
        check(h)
        silent_tool(h)
