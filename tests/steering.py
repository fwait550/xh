"""PTY regression: Enter steers a running wait, Alt+Enter queues, Alt+Up withdraws."""
import json
import os
import select
import tempfile
import threading
import time

from models import configure, request
from terminal import Terminal
from tools import Harness, can_delegate, delegate


def pump(term, pred, what):
    end = time.monotonic() + 6
    while not pred(term.screen.text()):
        if not select.select([term.fd], [], [], max(0, end - time.monotonic()))[0]:
            raise AssertionError(f'{what}:\n{term.screen.text()}')
        chunk = os.read(term.fd, 65536)
        term.screen.feed(chunk)
        term.seen += chunk


def draft(term):
    lines = term.screen.text().splitlines()
    rules = [i for i, line in enumerate(lines)
             if line.strip() and set(line.strip()) == {'─'}]
    return lines[rules[-1] - 1].strip()


def check(h, explicit, direct=False):
    configure(h)
    release = threading.Event()
    child_started = threading.Event()
    report_seen = threading.Event()
    unexpected = []
    parent = []

    def respond(body):
        text = json.dumps(body['messages'], ensure_ascii=False)
        if not can_delegate(body):
            child_started.set()
            assert release.wait(12)
            return 'child-report-77'
        if 'child-report-77' in text:
            assert 'dir-scout-2' in text, text
            report_seen.set()
            return 'FINAL-OK-88'
        if 'queued-task-73' in text:
            unexpected.append(body)
            return 'UNEXPECTED-QUEUED'
        if '你好' in text:
            if explicit and len(parent)==2:
                assert 'Answer the user in text first' in text
                parent.append(body)
                return [delegate(action='wait', name='dir-scout-2')]
            return 'HELLO'
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='dir-scout-2', message='scout-task-91')]
        assert len(parent) == 2, text
        return [delegate(action='wait', name='dir-scout-2')] if explicit else 'MAIN-WAIT'

    h.script = respond
    sid = h.run('new', '--tools', 'read')['session']
    a, b = (Terminal(h.env, 'attach', sid, size=(45, 120)) for _ in range(2))
    try:
        for view in (a, b):
            view.wait('────')
        a.send('/agent dir-scout-2 scout-task-91\r' if direct else 'launch-main\r')
        assert child_started.wait(5)
        for view in (a, b):
            view.wait_status('Running', 'agent dir-scout-2 · message · running' if direct else 'agent dir-scout-2 · wait · running' if explicit else 'MAIN-WAIT', absent=('HELLO', 'FINAL-OK-88'))

        # Plain Enter during the blocked implicit wait steers the running turn.
        a.send('你好\r')
        for view in (a, b):
            view.wait('你好')
        for view in (a, b):
            view.wait('HELLO', absent=('FINAL-OK-88',))
        assert not release.is_set()
        assert not unexpected, unexpected

        # Alt+Enter explicitly queues while running; both terminals see the queue.
        b.send('queued-task-73\x1b\r')
        for view in (a, b):
            view.wait('queued-task-73', '1 queued', absent=('UNEXPECTED-QUEUED',))
        assert draft(b) == '', draft(b)

        # Alt+Up with an empty draft withdraws the last queued message without running it.
        b.send('\x1b[1;3A')
        pump(b, lambda _: 'queued-task-73' in draft(b), 'withdraw into B draft')
        for view in (a, b):
            view.wait(absent=('1 queued',))
        assert not unexpected, unexpected
        assert 'queued-task-73' not in draft(a)

        # Releasing the blocked child delivers its report and lets the parent finish.
        release.set()
        assert report_seen.wait(5)
        for view in (a, b):
            view.wait_status(None, 'FINAL-OK-88', absent=('UNEXPECTED-QUEUED',))
        assert 'queued-task-73' in draft(b)
        bodies = json.dumps(h.requests, ensure_ascii=False)
        assert 'queued-task-73' not in bodies and not unexpected, unexpected
        assert 'child-report-77' in bodies and '你好' in bodies
        turns = h.run('history', sid)['turns']
        assert len(turns)==1 and [g['prompt'] for g in turns[0]['guidance']]==['你好']
        assert turns[0]['output'].count('HELLO')==1
        a.detach()
        b.detach()
    finally:
        release.set()
        for view in (a, b):
            view.close()
    print('PASS: running Enters steer, Alt+Enter queues, Alt+Up withdraws, report sync and finish')


def generation(h):
    started, release = threading.Event(), threading.Event()
    sid=h.run('new')['session']

    def respond(body):
        last=body['messages'][-1]['content']
        if last=='start':
            started.set()
            assert release.wait(10)
            return 'stale-output'
        return 'updated-answer' if last=='new-direction' else 'fork-reply'

    h.script=respond
    view=Terminal(h.env,'attach',sid)
    try:
        view.wait('────')
        view.send('start\r')
        assert started.wait(4)
        view.send('new-direction\r')
        view.wait_status(None, 'updated-answer', absent=('Queued', 'stale-output'))
        view.detach()
    finally:
        release.set()
        view.close()
    turn=h.run('history',sid)['turns'][0]
    assert turn['output']=='updated-answer'
    update=turn['guidance'][0]
    route={'model':h.config['provider']['model'],'endpoint':h.url+'/chat/completions'}
    assert request(h,session=sid,op='steer',id=update['id'],prompt='new-direction',route=route)['type']=='accepted'
    h.run('server','stop')
    assert h.run('history',sid)['turns']==[turn]
    tree=request(h,op='tree',session=sid)
    assert request(h,op='navigate',session=sid,seq=tree['seq'],target=turn['id']+':g0')['draft']=='new-direction'
    h.run('ask','--session',sid,'other')
    assert 'new-direction' not in str(h.requests[-1]['messages'])
    tree=request(h,op='tree',session=sid)
    ids={n['id'] for n in tree['nodes']}
    assert all(not n.get('parent') or n['parent'] in ids for n in tree['nodes'])
    print('PASS: steering during generation, durable input, lost acknowledgement and branch before user update')


if __name__ == '__main__':
    for explicit in (True, False):
        with tempfile.TemporaryDirectory(prefix='xh-steer-') as tmp, Harness(tmp) as harness:
            check(harness, explicit)
    with tempfile.TemporaryDirectory(prefix='xh-direct-') as tmp, Harness(tmp) as harness:
        check(harness, False, direct=True)
    with tempfile.TemporaryDirectory(prefix='xh-stream-') as tmp, Harness(tmp) as harness:
        generation(harness)
