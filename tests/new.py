"""TUI /new switches this terminal only; old work, project folder and UI text stay intact."""
import tempfile
import threading

from models import configure
from terminal import Terminal
from tools import Harness, MODEL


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
        assert len(rows) == 2, rows
        before = next(row for row in rows if row['id'] == old)
        after = next(row for row in rows if row['id'] != old)
        assert before['running'] and not after.get('running'), rows
        assert before['directory'] == after['directory'] == str(h.root.resolve()), rows
        assert h.run('history', after['id'])['turns'] == []

        a.send('/status\r')
        a.wait('1 connected')
        assert ' ·  full' not in a.screen.text()
        a.send('\x1b')
        a.wait(absent=('1 connected',))
        b.wait('old-marker', 'hold-task', absent=('New session started',))
        b.send('/status\r')
        b.wait('1 connected', 'old-session')
        b.send('\x1b')
        b.wait(absent=('1 connected',))

        a.send('/resume\r')
        a.wait('Resume session', 'Current folder', 'old-session')
        a.send('old-session\r')
        a.wait('old-marker', 'hold-task',
               absent=('New session started', 'Resume session'))

        release.set()
        for view in (a, b):
            view.wait('task-done', absent=('Working', 'Running'))
        turns = h.run('history', old)['turns']
        assert turns[-1]['status'] == 'completed' and turns[-1]['output'] == 'task-done'
        assert h.run('history', after['id'])['turns'] == []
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
        fresh = h.run('sessions')['sessions'][0]
        assert fresh['id'] != sid and fresh['directory'] == str(root.resolve())
        a.send('/status\r')
        a.wait('1 connected', ' ·  read')
        root.rename(h.root / 'previous')
        root.mkdir()
        a.send('/new\r')
        a.wait('workspace moved or replaced')
        assert h.run('sessions')['sessions'][0]['id'] == fresh['id']
        assert len(h.requests) == count
        a.detach()
    finally:
        a.close()
    print('PASS: /new keeps the selected model and workspace, rejecting a replaced directory')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-new-') as tmp, Harness(tmp) as harness:
        check(harness)
        check_workspace(harness)
