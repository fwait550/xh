"""Check cancellation, durable admission and concurrent delegation through the CLI."""
import os
import sqlite3
import tempfile
import threading
import time

from terminal import Terminal
from tools import Harness, results, delegate, can_delegate


def parallel(h):
    barrier = threading.Barrier(2)
    sid = h.run('new', '--tools', 'read')['session']

    def respond(body):
        text = body['messages'][-1]['content']
        if text == 'parent':
            return [delegate(task='first'), delegate(task='second')]
        if text in ('first', 'second'):
            assert body['reasoning_effort'] == 'persistent'
            assert not can_delegate(body)
            barrier.wait(timeout=5)
            if text == 'first':
                # Require the second reply to commit before sending the first.
                end = time.monotonic() + 5
                while True:
                    steps = h.run('history', sid)['turns'][0]['tools']
                    assert steps[0]['status'] == 'running'
                    if steps[1]['status'] == 'done':
                        break
                    assert time.monotonic() < end, 'second child did not finish'
                    time.sleep(0.01)
            return text + '-reply'
        assert results(body) == ['first-reply', 'second-reply']
        return 'parallel-ok'

    h.script = respond
    pair = h.run('ask', '--session', sid, 'parent')['turn']
    assert pair['output'] == 'parallel-ok' and len(h.requests) == 4
    assert len(pair['tools']) == 2 and all(t['status'] == 'done' for t in pair['tools'])


def cancel_wait(h):
    started, release = threading.Event(), threading.Event()

    def respond(body):
        text = body['messages'][-1]['content']
        if text == 'launch':
            return [delegate(task='blocked')]
        started.set()
        assert release.wait(12)
        return 'stale-result'

    h.script = respond
    sid = h.run('new')['session']
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('────')
        view.send('launch\r')
        assert started.wait(5)
        view.wait_status('Waiting')
        view.send('\x1b')
        view.wait_status(None, 'Cancelled')
        release.set()
        h.script = ['fresh-answer']
        view.send('fresh-question\r')
        view.wait_status(None, 'fresh-answer', absent=('stale-result',))
        assert [t['status'] for t in h.run('history', sid)['turns']] == ['cancelled', 'completed']
        view.detach()
    finally:
        release.set()
        view.close()
    print('PASS: synchronous delegate wait clears on Esc and does not survive into the next turn')


def check(h):
    sid = h.run('new', '--tools', 'full')['session']
    h.script = [[('shell', {'command': 'sleep 60 & echo $! > child.pid; wait'})]]
    a = Terminal(h.env, 'attach', sid)
    b = Terminal(h.env, 'attach', sid)
    try:
        a.wait('group/deepseek-flash')
        b.wait('group/deepseek-flash')
        a.send('local-draft')
        b.send('start shell\r')
        for view in a, b:
            view.wait('shell sleep 60', 'wait · running')
        marker = h.root / 'child.pid'
        end = time.monotonic() + 5
        while not marker.exists() or not marker.stat().st_size:
            assert time.monotonic() < end
            time.sleep(0.01)
        pid = int(marker.read_text())
        os.kill(pid, 0)
        a.send('\x1b')
        for view in a, b:
            view.wait('shell sleep 60', 'wait · stopped', 'Cancelled', absent=(' · running',))
        assert '  local-draft' in a.screen.text() and 'local-draft' not in b.screen.text()
        while True:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                break
            assert time.monotonic() < end, 'cancelled shell descendant still present'
            time.sleep(0.01)
        a.detach()
        b.detach()
    finally:
        a.close()
        b.close()
    h.run('server', 'stop')
    assert h.run('history', sid)['turns'][0]['tools'][0]['status'] == 'stopped'
    db = sqlite3.connect(h.profile / 'sessions.sqlite3')
    try:
        db.execute("CREATE TRIGGER fail_step BEFORE UPDATE OF tools ON turns "
                   "BEGIN SELECT raise(FAIL, 'injected tool storage failure'); END")
        db.commit()
        h.script = [[('shell', {'command': 'touch forbidden'})]]
        reply = h.run('ask', '--session', sid, 'blocked tool', success=False)
        assert reply['turn']['status'] == 'interrupted' and not (h.root / 'forbidden').exists()
    finally:
        db.close()
    print('PASS: parallel delegation, ordered replies, shared progress, cancel and durable tool admission')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-progress-') as tmp, Harness(tmp) as harness:
        parallel(harness)
        check(harness)
    with tempfile.TemporaryDirectory(prefix='xh-wait-') as tmp, Harness(tmp) as harness:
        cancel_wait(harness)
