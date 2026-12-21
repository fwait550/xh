"""Exercise the live session list and guarded deletion in a disposable profile."""
import json
import socket
import sqlite3
import tempfile
from models import configure, request
from tools import Harness


def check(h):
    configure(h)
    other = h.root.parent / 'other'
    other.mkdir()
    a = h.run('new', '--tools', 'off', '--title', 'Off here')['session']
    b = h.run('new', '--tools', 'read', '--title', 'Other project', cwd=other)['session']
    assert h.run('sessions')['sessions'] == h.run('resume')['sessions'] == []
    h.script = ['off reply', 'other reply']
    for sid in [a, b]:
        h.run('ask', '--session', sid, 'seed')
    rows = h.run('sessions')['sessions']
    assert [(s['id'], s.get('directory')) for s in rows] == [(b, str(other.resolve())), (a, str(h.root.resolve()))]
    assert h.run('resume')['sessions'] == rows

    def delete(seq):
        return request(h, op='delete', session=b, seq=seq)

    with socket.socket(socket.AF_UNIX) as feed:
        feed.settimeout(5)
        feed.connect(str(h.profile / 'xh.sock'))
        feed.sendall(b'{"op":"browse"}\n')
        with feed.makefile('rb') as reader:
            def until(predicate):
                for _ in range(32):
                    msg = json.loads(reader.readline())
                    assert msg['type'] == 'sessions'
                    found = next((s for s in msg['sessions'] if s['id'] == b), None)
                    if predicate(found):
                        return found
                raise AssertionError('missing session state')
            until(lambda s: s and s['connected'] == 0)
            with socket.socket(socket.AF_UNIX) as viewer:
                viewer.settimeout(5)
                viewer.connect(str(h.profile / 'xh.sock'))
                viewer.sendall(json.dumps(dict(op='watch', session=b)).encode() + b'\n')
                until(lambda s: s['connected'] == 1)
                assert 'connected' in delete(0)['message']
            until(lambda s: s['connected'] == 0)
            h.hold = 'read'
            h.script = [[('read', {'path': '.'})], 'first result', 'worker answer']
            h.run('ask', '--session', b, '--detach', 'inspect')
            assert h.started.wait(4)
            until(lambda s: s['running'])
            h.run('ask', '--session', b, '--detach', '/agent reader check')
            running = until(lambda s: s['queued'] == 1)
            assert delete(running['seq'])['type'] == 'error'
            h.release.set()
            idle = until(lambda s: not s['running'] and not s['queued'])
            assert delete(0)['type'] == 'error'
            tree = request(h, op='tree', session=b)
            assert request(h, op='navigate', session=b, seq=tree['seq'], target=tree['active'])['type'] == 'navigated'
            current = until(lambda s: s['seq'] > idle['seq'])
            assert delete(idle['seq'])['type'] == 'error'
            assert delete(current['seq']) == {'type': 'deleted', 'session': b}
            until(lambda s: s is None)
            assert delete(current['seq'])['type'] == 'error'
    h.run('server', 'stop')
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        assert not db.execute('PRAGMA foreign_key_check').fetchall()
        assert db.execute('SELECT id FROM sessions').fetchall() == [(a,)]
        for table in ('turns', 'events', 'agents', 'session_choices', 'session_routes', 'session_workspaces', 'parents', 'heads'):
            assert db.execute(f'SELECT count(*) FROM {table} WHERE session=?', (b,)).fetchone() == (0,)
    assert h.run('history', b, success=False)['type'] == 'error'
    assert h.run('sessions')['sessions'][0]['directory'] == str(h.root.resolve())
    assert other.is_dir()
    print('PASS: project metadata, live sessions, busy and stale deletion guards, branch and worker cleanup')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-sessions-') as tmp, Harness(tmp) as harness:
        check(harness)
