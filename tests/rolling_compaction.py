"""Exercise mid-turn checkpoints using the local fake gateway, never a live model."""
import sqlite3
import tempfile

from compact import Harness, all_text, compact_rpc, markers, messages_text


def configure(h, batches, *, manual=False):
    if manual:
        h.manual_only()
    sid = h.run('new')['session']
    gateway = h.gateway
    gateway.usage = {'prompt_tokens': 54_000, 'completion_tokens': 100}
    for i in range(batches):
        (h.root / f'file{i}').write_text((f'marker{i}' * 11 + '\n') * 158)
    gateway.script = [[('read', {'path': f'file{i}'})] for i in range(batches)] + ['done']
    return sid, gateway


def check_repeated(h):
    sid, gw = configure(h, 4)
    gw.arm_compaction(responses=['CHECKPOINT-1', 'CHECKPOINT-2', 'CHECKPOINT-3'])
    turn = h.submit(sid, 'one', 'remember the original user task')
    h.wait_idle()
    assert turn['status'] == 'completed' and turn['output'] == 'done', turn['status']
    assert len(gw.normal_requests) == 5 and len(gw.compact_requests) == 3
    assert turn['stats']['requests'] == 8
    for i, req in enumerate(gw.compact_requests):
        body = all_text(req)
        assert f'marker{i}' in body and f'marker{i+1}' not in body
        if i:
            assert f'CHECKPOINT-{i}' in body and f'marker{i-1}' not in body
        assert 'tools' not in req and 'tool_choice' not in req
    for i, req in enumerate(gw.normal_requests[2:], 1):
        body = messages_text(req)
        assert f'CHECKPOINT-{i}' in body and 'remember the original user task' in body
        assert f'marker{i}' in body and f'marker{i-1}' not in body
        assert [m['role'] for m in req['messages']][-2:] == ['assistant', 'tool']
    assert len(turn['tools']) == 4
    events = markers(h, sid)
    assert [item['covered_steps'] for item in events] == [1, 2, 3], events
    assert all(item['kind'] == 'rolling' and item['turn'] == 'one' for item in events)
    h.run('server', 'stop')
    h.run('server', 'start')
    assert markers(h, sid) == events
    for i, item in enumerate(events, 1):
        assert h.rpc(op='compaction_summary', session=sid, id=item['id'])['summary'] == f'CHECKPOINT-{i}'
    gw.usage = {'prompt_tokens': 500, 'completion_tokens': 20}
    gw.script = ['followed up']
    h.submit(sid, 'follow', 'continue')
    resumed = messages_text(gw.normal_requests[-1])
    assert 'CHECKPOINT-3' in resumed and 'marker3' in resumed and 'marker0' not in resumed
    assert 'remember the original user task' in resumed and 'done' in resumed
    assert len(h.rpc(op='get', session=sid, id='one')['turn']['tools']) == 4
    # Only the last checkpoint for a turn was persisted before schema v4.
    h.run('server', 'stop')
    with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
        db.executescript('DROP TABLE compaction_markers; PRAGMA user_version=3;')
    h.run('server', 'start')
    legacy, = markers(h, sid)
    assert legacy['kind'] == 'rolling' and legacy['covered_steps'] == 3
    assert h.rpc(op='compaction_summary', session=sid, id=legacy['id'])['summary'] == 'CHECKPOINT-3'


def check_handoff(h):
    sid, gw = configure(h, 3)
    gw.arm_compaction(responses=['draft checkpoint', 'src/job.rs changed, verify timeout test'])
    h.submit(sid, 'work', 'fix the queue without adding dependencies')
    h.wait_idle()
    gw.usage = {'prompt_tokens': 500, 'completion_tokens': 20}
    for i in range(2):
        gw.script = ['kept verbatim']
        h.submit(sid, f'next{i}', f'recent prompt {i}')
    gw.arm_compaction(responses=['handoff complete'])
    assert compact_rpc(h, sid)['type'] == 'compaction'
    h.wait_idle()
    body = all_text(gw.compact_requests[-1])
    assert body.count('src/job.rs changed, verify timeout test') == 1
    assert 'fix the queue without adding dependencies' in body and 'done' in body
    for omitted in ('draft checkpoint', 'marker0', 'marker1', 'recent prompt', 'kept verbatim'):
        assert omitted not in body, omitted


def check_cancel(h):
    sid, gw = configure(h, 2)
    gate = gw.arm_compaction(responses=['LATE-CHECKPOINT'], hold=True)
    try:
        h.rpc(op='submit', route=gw.route(), session=sid, id='cancel', prompt='continue after cancel')
        gw.wait_compactions(1)
        reply = h.rpc(op='cancel_compaction', session=sid)
        assert reply['type'] == 'compaction' and reply['state']['phase'] == 'cancelled', reply
    finally:
        gate.set()
    h.wait_idle()
    turn = h.rpc(op='get', session=sid, id='cancel')['turn']
    assert turn['status'] == 'completed' and len(turn['tools']) == 2
    body = messages_text(gw.normal_requests[-1])
    assert 'LATE-CHECKPOINT' not in body and 'marker0' in body and 'marker1' in body
    assert not markers(h, sid)
    assert len(gw.compact_requests) == 1


def check_disabled(h):
    sid, gw = configure(h, 2, manual=True)
    assert h.submit(sid, 'manual', 'no automatic compaction')['status'] == 'completed'
    assert not gw.compact_requests
    assert 'marker0' in messages_text(gw.normal_requests[-1])


def check_failure(h):
    sid, gw = configure(h, 2)
    gw.arm_compaction(responses=[''], fail=True)
    assert h.submit(sid, 'failed', 'recover after failed summary')['status'] == 'completed'
    assert len(gw.compact_requests) == 1
    assert not markers(h, sid)
    assert 'marker0' in messages_text(gw.normal_requests[-1])


if __name__ == '__main__':
    for check in (check_repeated, check_handoff, check_cancel, check_disabled, check_failure):
        with tempfile.TemporaryDirectory() as td, Harness(td, window=64_000) as harness:
            check(harness)
    print('PASS: rolling summaries, original history, restart, cancellation, disabled and failed compaction')
