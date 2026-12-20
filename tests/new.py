"""TUI /new switches this terminal only; old work, project folder and UI text stay intact."""
import re
import tempfile
import threading

from models import configure
from terminal import Terminal
from tools import Harness, MODEL


def current_id(view):
    view.send('/status\r')
    view.wait('1 connected')
    row = next(line for line in view.screen.text().splitlines() if '1 connected' in line)
    sid = re.search(r'\b[a-f0-9]{32}\b', row)[0]
    view.send('\x1b')
    view.wait(absent=('1 connected',))
    return sid, row


def check(h):
    started, release = threading.Event(), threading.Event()
    configure(h)
    h.config['tools'] = 'full'
    h.save()
    old = h.run('new', '--tools', 'off', '--title', 'old-session')['session']
    h.script = ['old-marker']
    h.run('ask', '--session', old, 'old-question')
    a, b = Terminal(h.env, 'attach', old), Terminal(h.env, 'attach', old)
    try:
        for view in (a, b):
            view.wait('old-marker')

        def respond(body):
            assert body['messages'][-1]['content'] == 'hold-task'
            started.set()
            assert release.wait(8)
            return 'task-done'

        h.script = respond
        h.run('ask', '--session', old, '--detach', 'hold-task')
        assert started.wait(5)
        for view in (a, b):
            view.wait('hold-task')

        a.send('/n\t')
        a.wait('\n  /new\n', absent=('Tab complete',))
        upstream = len(h.requests)
        a.send('\r')
        a.wait('New session started', absent=('old-marker', 'hold-task'))
        assert len(h.requests) == upstream
        rows = h.run('sessions')['sessions']
        assert len(rows) == 1 and rows[0]['id'] == old and rows[0]['running'], rows
        fresh, status = current_id(a)
        assert old != fresh and ' ·  full' not in status
        assert str(h.root.resolve()) in a.screen.text().splitlines()[-2]
        assert not h.run('history', fresh)['turns']
        b.wait('old-marker', 'hold-task', absent=('New session started',))
        b.send('/status\r')
        b.wait('1 connected', 'old-session')
        b.send('\x1b')
        b.wait(absent=('1 connected',))

        a.send('/resume\r')
        a.wait('Resume session', 'Current folder', 'old-session', absent=('New session',))
        a.send('old-session\r')
        a.wait('old-marker', 'hold-task',
               absent=('New session started', 'Resume session'))

        release.set()
        for view in (a, b):
            view.wait('task-done', absent=('Working', 'Running'))
        turns = h.run('history', old)['turns']
        assert turns[-1]['status'] == 'completed' and turns[-1]['output'] == 'task-done'
        assert [s['id'] for s in h.run('sessions')['sessions']] == [old]
        assert len(h.requests) == upstream
        a.detach()
        b.detach()
    finally:
        release.set()
        a.close()
        b.close()
    print('PASS: /new completion, new empty session, folder metadata, isolated terminal and /resume recovery')


def check_workspace(h):
    root = h.root / 'other'
    root.mkdir()
    sid = h.run('new', '--tools', 'read', cwd=root)['session']
    a = Terminal(h.env, 'attach', sid)
    count = len(h.requests)
    try:
        a.wait(MODEL, 'persistent')
        a.send('\x10')
        a.wait('group/example-2', ' · low')
        a.send('/new\r')
        a.wait('New session started', 'group/example-2', ' · low')
        fresh, status = current_id(a)
        assert sid != fresh and ' ·  read' in status
        assert str(root.resolve()) in a.screen.text().splitlines()[-2]
        assert fresh not in [s['id'] for s in h.run('sessions')['sessions']]
        root.rename(h.root / 'previous')
        root.mkdir()
        a.send('/new\r')
        a.wait('workspace moved or replaced')
        assert current_id(a)[0] == fresh
        assert len(h.requests) == count
        a.detach()
    finally:
        a.close()
    print('PASS: /new keeps the selected model and workspace, rejecting a replaced directory')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-new-') as tmp, Harness(tmp) as harness:
        check(harness)
        check_workspace(harness)
