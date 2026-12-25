"""Empty interactive sessions stay in memory until the first real prompt is accepted."""
import contextlib
import re
import sqlite3
import tempfile
import threading
import time

from models import configure, request
from terminal import Terminal
from tools import Harness, MODEL


def terminal(h, *args):
    with contextlib.chdir(h.root):
        return Terminal(h.env, *args)


def status_id(view, connected='1 connected'):
    view.send('/status\r')
    view.wait(connected)
    text = view.screen.text()
    found = re.findall(r'\b[0-9a-f]{32}\b', text)
    assert len(found) == 1 and found[0] in text, text
    view.send('\x1b')
    view.wait(absent=('connected',))
    return found[0]


def db_rows(h, sql, args=()):
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        return db.execute(sql, args).fetchall()


def check(h):
    configure(h)
    old = h.run('new', '--tools', 'off', '--title', 'old-session')['session']
    h.script = ['seeded']
    h.run('ask', '--session', old, 'old question')
    h.requests.clear()
    assert h.run('sessions')['sessions'][0]['id'] == old
    release = threading.Event()
    views = []

    def spawn(*args):
        views.append(terminal(h, *args))
        return views[-1]

    try:
        a = spawn()
        a.wait(MODEL, 'persistent')
        direct = status_id(a)
        assert direct != old and not h.requests
        assert [s['id'] for s in h.run('sessions')['sessions']] == [old]
        assert h.run('resume')['sessions'] == h.run('sessions')['sessions']
        a.send('/resume\r')
        a.wait('Resume session', 'Current folder', 'old-session')
        assert direct not in a.screen.text() and 'New session' not in a.screen.text()
        a.send('\x1b')
        a.wait(absent=('Resume session',))

        b = spawn('attach', direct)
        b.wait(MODEL, 'persistent')
        assert status_id(b, '2 connected') == direct
        assert status_id(a, '2 connected') == direct
        a.send('\x1b[Z')
        a.wait(' · low', absent=(' · persistent',))
        for table, column in (('sessions', 'id'), ('session_choices', 'session'),
                              ('session_routes', 'session'), ('turns', 'session')):
            assert db_rows(h, f'SELECT count(*) FROM {table} WHERE {column}=?', (direct,)) == [(0,)]
        assert all(direct.encode() not in p.read_bytes() for p in h.profile.rglob('*') if p.is_file())
        assert not h.requests

        b.detach()
        assert status_id(a) == direct
        a.detach()
        deadline = time.monotonic() + 6
        while True:
            reply = request(h, op='history', session=direct, before=None)
            if reply['type'] == 'error':
                break
            assert time.monotonic() < deadline, reply
            time.sleep(0.05)
        assert [s['id'] for s in h.run('sessions')['sessions']] == [old]

        c = spawn('attach', old)
        c.wait(MODEL, 'persistent')
        c.send('/new\r')
        c.wait('New session started')
        fresh = status_id(c)
        assert fresh not in (old, direct)
        assert [s['id'] for s in h.run('sessions')['sessions']] == [old]
        assert h.run('resume')['sessions'] == h.run('sessions')['sessions']
        assert all(fresh.encode() not in p.read_bytes() for p in h.profile.rglob('*') if p.is_file())
        assert not h.requests

        started = threading.Event()

        def respond(body):
            assert body['messages'][-1]['content'] == 'first-input'
            started.set()
            assert release.wait(10)
            return 'late-reply'

        h.script = respond
        c.send('\x1b[Z')
        c.wait(' · low')
        c.send('first-input\r')
        assert started.wait(5)
        rows = h.run('sessions')['sessions']
        assert {s['id'] for s in rows} == {old, fresh}
        assert next(s for s in rows if s['id'] == fresh)['running']
        assert fresh in {s['id'] for s in h.run('resume')['sessions']}
        turns = h.run('history', fresh)['turns']
        assert len(turns) == 1 and turns[0]['prompt'] == 'first-input'
        assert turns[0]['choice'] == {'provider': 'lab', 'model': MODEL, 'effort': 'low'}
        assert turns[0]['status'] in ('queued', 'running') and not turns[0]['output']
        assert db_rows(h, 'SELECT count(*) FROM sessions WHERE id=?', (fresh,)) == [(1,)]
        assert db_rows(h, 'SELECT prompt,status FROM turns WHERE session=?', (fresh,)) == [
            ('first-input', turns[0]['status'])]
        release.set()
        c.wait_status(None, 'late-reply')
        assert h.run('history', fresh)['turns'][-1]['status'] == 'completed'
        c.detach()
        h.run('server', 'stop')
        assert h.run('history', fresh)['turns'][0]['output'] == 'late-reply'
        assert {s['id'] for s in h.run('sessions')['sessions']} == {old, fresh}
    finally:
        release.set()
        for view in views:
            view.close()
    print('PASS: memory-only direct and /new sessions, full status ID, ID attach, unpersisted levels, reclaim and durable first prompt')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-empty-') as tmp, Harness(tmp) as harness:
        check(harness)
