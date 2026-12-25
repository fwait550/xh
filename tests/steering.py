"""PTY regression: Enter steers a running wait, Alt+Enter queues, Alt+Up withdraws."""
import base64
import json
import os
import select
import sqlite3
import struct
import tempfile
import threading
import time
import zlib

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
        marker = 'MAIN-WAIT'
        if direct or explicit:
            action = 'message' if direct else 'wait'
            marker = f'agent dir-scout-2 · {action} · running'
        for view in (a, b):
            view.wait_status('Waiting', marker, absent=('HELLO', 'FINAL-OK-88'))

        # Plain Enter during the blocked implicit wait steers the running turn.
        a.send('你好\r')
        for view in (a, b):
            view.wait('你好')
        for view in (a, b):
            view.wait_status('Waiting', 'HELLO', absent=('FINAL-OK-88',))
        assert not release.is_set()
        assert not unexpected, unexpected

        # Alt+Enter explicitly queues while running; both terminals see the queue.
        b.send('queued-task-73\x1b\r')
        for view in (a, b):
            view.wait_status('Waiting', 'queued-task-73', '1 queued', absent=('UNEXPECTED-QUEUED',))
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
    route={'provider':'lab','model':h.config['model'],'endpoint':h.url+'/chat/completions'}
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


def concurrent_output(h):
    from timing import install, tool_call
    from tools import MODEL
    child, release, finish = (threading.Event() for _ in range(3))

    def respond(body, emit):
        if not can_delegate(body):
            child.set()
            assert release.wait(15)
            emit({'content': 'worker-result'}, 'stop')
        elif 'worker-result' in str(body['messages']):
            emit({'content': 'combined-summary'}, 'stop')
        elif body['messages'][-1]['role'] == 'tool':
            assert child.wait(5)
            emit({'content': 'parent-still-writing'})
            assert finish.wait(15)
            emit({}, 'stop')
        else:
            tool_call(emit, *delegate(action='message', name='reader', message='look'))

    install(respond)
    sid = h.run('new')['session']
    a = Terminal(h.env, 'attach', sid)
    late = None
    try:
        a.wait(MODEL)
        a.send('start\r')
        a.wait_status('Generating', 'parent-still-writing')
        finish.set()
        a.wait_status('Waiting', 'parent-still-writing')
        late = Terminal(h.env, 'attach', sid)
        late.wait_status('Waiting', 'parent-still-writing')
        late.send('\x18\x1b[B\r')
        late.wait_status('Working', '@reader', 'look')
        late.send('\x18\x1b[A\r')
        late.wait_status('Waiting', 'parent-still-writing')
        release.set()
        for view in (a, late):
            view.wait_status(None, 'combined-summary')
            view.detach()
    finally:
        finish.set()
        release.set()
        a.close()
        if late:
            late.close()
    print('PASS: background delegation, active generation, waiting, late join and focused view')


def image_and_skill_steering(h):
    def chunk(kind, data):
        body = kind + data
        return struct.pack('>I', len(data)) + body + struct.pack('>I', zlib.crc32(body) & 0xffffffff)

    header = struct.pack('>IIBBBBB', 1, 1, 8, 6, 0, 0, 0)
    pixels = zlib.compress(bytes((0, 255, 0, 0, 255)))
    png = b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', header) + chunk(b'IDAT', pixels) + chunk(b'IEND', b'')
    pic_b64 = base64.b64encode(png).decode()
    pic_uri = f'data:image/png;base64,{pic_b64}'

    configure(h)
    (h.root / 'pic.png').write_bytes(png)
    skill_dir = h.root / '.xh' / 'skills' / 'demo'
    skill_dir.mkdir(parents=True)
    (skill_dir / 'SKILL.md').write_text(
        '---\nname: demo\ndescription: demo-skill\n---\nSKILL-BODY-SECRET-42\n'
    )

    started, release = threading.Event(), threading.Event()
    steered_bodies, queued_bodies = [], []

    def respond(body):
        last = body['messages'][-1]
        content = last['content']
        if content == 'hold-start':
            started.set()
            assert release.wait(12)
            return 'stale-hold'
        if isinstance(content, list):
            steered_bodies.append(body)
            return 'STEERED-IMAGE-SKILL-OK'
        if content == 'queued-later':
            queued_bodies.append(body)
            return 'QUEUED-AFTER-OK'
        raise AssertionError(f'unexpected message: {last!r}')

    h.script = respond
    sid = h.run('new', '--tools', 'read')['session']
    view = Terminal(h.env, 'attach', sid, size=(45, 120))
    try:
        view.wait('demo/solver')
        view.send('hold-start\r')
        assert started.wait(5)
        view.wait_status('Working')

        # Alt+Enter queues a follow-up turn.
        view.send('queued-later\x1b\r')
        view.wait_status('Working', 'queued-later', '1 queued')
        pump(view, lambda _: draft(view) == '', 'clear draft after Alt+Enter')

        # Attach an image and type /skill demo, then press plain Enter to steer mid-turn.
        view.send('/image pic.png\r')
        pump(view, lambda _: '[Image #1]' in draft(view), 'attach pic.png into composer')
        view.send('/skill demo check-image\r')
        view.wait_status(
            None,
            'STEERED-IMAGE-SKILL-OK',
            'QUEUED-AFTER-OK',
            absent=('1 queued', 'stale-hold'),
        )
        view.detach()
    finally:
        release.set()
        view.close()

    assert len(steered_bodies) == 1, steered_bodies
    steered_msg = steered_bodies[0]['messages'][-1]['content']
    texts = [p['text'] for p in steered_msg if p.get('type') == 'text']
    urls = [p['image_url']['url'] for p in steered_msg if p.get('type') == 'image_url']
    assert urls == [pic_uri], urls
    assert any(
        '/skill demo check-image' in t
        and 'Requested skill demo' in t
        and 'SKILL-BODY-SECRET-42' in t
        for t in texts
    ), texts
    assert 'queued-later' not in json.dumps(steered_bodies[0], ensure_ascii=False)

    assert len(queued_bodies) == 1, queued_bodies
    queued_dump = json.dumps(queued_bodies[0], ensure_ascii=False)
    assert 'image_url' not in queued_dump and pic_b64 not in queued_dump
    assert 'SKILL-BODY-SECRET-42' not in queued_dump

    turns = h.run('history', sid)['turns']
    assert len(turns) == 2, turns
    assert turns[0]['output'] == 'STEERED-IMAGE-SKILL-OK'
    assert [g['prompt'] for g in turns[0]['guidance']] == ['[Image #1]/skill demo check-image']
    assert any(s['name'] == 'skill' and s['status'] == 'done' for s in turns[0]['tools'])
    assert turns[1]['prompt'] == 'queued-later'
    assert turns[1]['output'] == 'QUEUED-AFTER-OK'

    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        for table in ('pending_images', 'turn_images', 'turn_image_digests'):
            assert db.execute(f'SELECT count(*) FROM {table}').fetchone()[0] == 0, table
        leaked_events = db.execute(
            'SELECT count(*) FROM events WHERE payload LIKE ?',
            (f'%{pic_b64[:24]}%',),
        ).fetchone()[0]
        assert leaked_events == 0
        leaked_exec = db.execute(
            'SELECT count(*) FROM turn_executions WHERE payload LIKE ? OR payload LIKE ?',
            (f'%{pic_b64[:24]}%', '%SKILL-BODY-SECRET-42%'),
        ).fetchone()[0]
        assert leaked_exec == 0
    print('PASS: mid-turn Enter steers image + /skill bypassing Alt+Enter queue with zero stored image bytes')


def sync_subagent_steering(h):
    configure(h)
    fast_done = threading.Event()
    slow_started = threading.Event()
    release_slow = threading.Event()
    steered_reply_sent = threading.Event()
    report_received = threading.Event()

    def respond(body):
        text = json.dumps(body['messages'], ensure_ascii=False)
        if not can_delegate(body):
            last = body['messages'][-1]['content']
            if last == 'fast-sync-task':
                fast_done.set()
                return 'fast-sync-answer-11'
            if last == 'slow-sync-task':
                slow_started.set()
                assert release_slow.wait(12), 'slow sync worker was not released'
                return 'slow-sync-answer-22'
            raise AssertionError(f'unexpected worker task: {last!r}')
        if 'slow-sync-answer-22' in text:
            assert 'slow_worker' in text, text
            report_received.set()
            return 'SYNC-FINAL-OK-99'
        if '看看子代理' in text:
            assert 'fast-sync-answer-11' in text, text
            assert 'Subagent slow_worker continues in the background' in text, text
            assert not release_slow.is_set()
            steered_reply_sent.set()
            return 'SYNC-STEER-REPLY-55'
        return [
            delegate(name='fast_worker', task='fast-sync-task'),
            delegate(name='slow_worker', task='slow-sync-task'),
        ]

    h.script = respond
    sid = h.run('new', '--tools', 'read')['session']
    view = Terminal(h.env, 'attach', sid, size=(45, 120))
    try:
        view.wait('────')
        view.send('run-sync-batch\r')
        assert fast_done.wait(5), 'fast sync worker did not finish'
        assert slow_started.wait(5), 'slow sync worker did not start'
        view.wait_status('Waiting', 'agent slow_worker · running', absent=('SYNC-STEER-REPLY-55',))

        # Plain Enter steers immediately even while a synchronous subagent in the batch is still running.
        view.send('看看子代理\r')
        assert steered_reply_sent.wait(5), 'main agent did not answer steering while sync subagent was running'
        view.wait_status('Waiting', 'SYNC-STEER-REPLY-55', absent=('SYNC-FINAL-OK-99',))
        assert not release_slow.is_set()

        # Releasing the backgrounded worker delivers its report and completes the turn cleanly.
        release_slow.set()
        assert report_received.wait(5), 'backgrounded sync subagent report did not arrive'
        view.wait_status(None, 'SYNC-FINAL-OK-99')
        view.detach()
    finally:
        release_slow.set()
        view.close()

    turns = h.run('history', sid)['turns']
    assert len(turns) == 1, turns
    assert [g['prompt'] for g in turns[0]['guidance']] == ['看看子代理']
    assert 'SYNC-STEER-REPLY-55' in turns[0]['output']
    assert 'SYNC-FINAL-OK-99' in turns[0]['output']
    assert all(s['status'] == 'done' for s in turns[0]['tools']), turns[0]['tools']
    print('PASS: plain Enter steers during synchronous subagent batch, moving slow workers to background without losing progress')


if __name__ == '__main__':
    for explicit in (True, False):
        with tempfile.TemporaryDirectory(prefix='xh-steer-') as tmp, Harness(tmp) as harness:
            check(harness, explicit)
    with tempfile.TemporaryDirectory(prefix='xh-direct-') as tmp, Harness(tmp) as harness:
        check(harness, False, direct=True)
    with tempfile.TemporaryDirectory(prefix='xh-sync-steer-') as tmp, Harness(tmp) as harness:
        sync_subagent_steering(harness)
    with tempfile.TemporaryDirectory(prefix='xh-stream-') as tmp, Harness(tmp) as harness:
        generation(harness)
    with tempfile.TemporaryDirectory(prefix='xh-img-skill-') as tmp, Harness(tmp) as harness:
        image_and_skill_steering(harness)
    with tempfile.TemporaryDirectory(prefix='xh-parallel-') as tmp, Harness(tmp) as harness:
        concurrent_output(harness)
