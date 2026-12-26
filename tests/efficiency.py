"""Regression and baseline benchmark for main and subagent context efficiency.

Run: python3 -B tests/efficiency.py target/release/xh
     python3 -B tests/efficiency.py --benchmark target/release/xh
"""
import copy
import json
import sys
import tempfile

BENCHMARK = False


def configure_argv():
    global BENCHMARK
    binary = None
    for arg in sys.argv[1:]:
        if arg == '--benchmark':
            BENCHMARK = True
        elif arg.startswith('-'):
            raise SystemExit(f'unknown option: {arg}')
        elif binary is None:
            binary = arg
        else:
            raise SystemExit('usage: python3 -B tests/efficiency.py [--benchmark] [path/to/xh]')
    # terminal.py resolves BINARY from sys.argv[1] at import time.
    sys.argv = [sys.argv[0]] + ([binary] if binary else [])


configure_argv()
from tools import Harness, delegate, can_delegate, results  # noqa: E402

OLD_READ = 'OLD_READ_SENTINEL_F0'
NEW_READ = 'NEW_READ_SENTINEL_F0'
OLD_HANDOFF = 'OLD_HANDOFF_SENTINEL_42'
NEW_HANDOFF = 'NEW_HANDOFF_SENTINEL_42'
CONTENT_MARKER = 'HANDOFF-CONTENT-ONLY-MARKER-a91c'
CMD_TOKEN = 'SENSITIVE-CMD-TOKEN-b72e'
CMD_OUTPUT = 'SENSITIVE-CMD-OUTPUT-c83f'
PARENT_CONTENT = 'PARENT-CONTENT-MARKER-5a0'
UNRELATED_CONTENT = 'UNRELATED-CONTENT-MARKER-9f1'
PARENT_COMMAND = 'PARENT-SENSITIVE-CMD-TOKEN-91ab'


def big_text(tag, sentinel='', content_marker=''):
    lines = []
    for i in range(1, 101):
        if i == 50 and sentinel:
            middle = sentinel
        elif i == 25 and content_marker:
            middle = content_marker
        else:
            middle = f'payload-{tag}-{i:03d}'
        lines.append(f'line {i:03d} {tag} 中文内容 {middle} ' + '数据' * 9 + f' end-{i:03d}')
    return '\n'.join(lines) + '\n'


def write_big(path, tag, sentinel='', content_marker=''):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(big_text(tag, sentinel, content_marker), encoding='utf-8')


def setup_reads(h):
    for i in range(7):
        write_big(h.root / f'f{i}.txt', f'f{i}', OLD_READ if i == 0 else '')


def read_script():
    before = ['f0.txt', 'f0.txt', 'f1.txt', 'f1.txt', 'f2.txt', 'f3.txt',
              'f2.txt', 'f4.txt', 'f6.txt']
    after = ['f0.txt', 'f0.txt', 'f5.txt', 'f5.txt', 'f6.txt', 'f0.txt']
    assert len(before) + len(after) == 15
    script = [[('read', {'path': path})] for path in before]
    script.append([('edit', {'path': 'f0.txt', 'old_string': OLD_READ, 'new_string': NEW_READ})])
    script.extend([[('read', {'path': path})] for path in after])
    script.append('complete')
    return script


def body_bytes(request):
    return len(json.dumps(request, ensure_ascii=False, separators=(',', ':')).encode('utf-8'))


def request_sizes(h):
    assert len(h.request_sizes) == len(h.requests)
    return h.request_sizes


def assert_append_only(requests, label):
    assert requests, label
    first = requests[0]
    system = [message for message in first['messages'] if message.get('role') == 'system']
    tools = first.get('tools')
    previous = first['messages']
    for index, request in enumerate(requests[1:], 1):
        assert [message for message in request['messages']
                if message.get('role') == 'system'] == system, (label, index, 'system')
        assert request.get('tools') == tools, (label, index, 'tools')
        messages = request['messages']
        assert messages[:len(previous)] == previous, (label, index, 'prefix')
        previous = messages


def assistant_text(request):
    parts = []
    for message in request['messages']:
        content = message.get('content')
        if message.get('role') == 'assistant' and isinstance(content, str):
            parts.append(content)
    return '\n'.join(parts)


def assert_worker_context(request, retained):
    text = json.dumps(request['messages'], ensure_ascii=False)
    for marker in retained:
        assert marker in text, marker
    # The path is absent from the Q/A markers, so an assistant message proves
    # the structured handoff summary was replayed rather than raw tool traffic.
    summary = assistant_text(request)
    assert 'src/handoff.py' in summary, summary
    assert 'read lines' in summary, summary
    for secret in (OLD_HANDOFF, NEW_HANDOFF, CONTENT_MARKER, CMD_TOKEN, CMD_OUTPUT):
        assert secret not in text, secret


def check_reads(h):
    setup_reads(h)
    h.script = read_script()
    reply = h.run('ask', '--mode', 'full', 'read the files')
    requests = h.requests
    assert reply['turn']['output'] == 'complete'
    assert len(requests) == 17, len(requests)
    assert [step['status'] for step in reply['turn']['tools']] == ['done'] * 16

    assert_append_only(requests, 'reads')

    # The edit really ran. The first old read and the first fresh read after
    # the edit both stay complete and in their original positions.
    assert (h.root / 'f0.txt').read_text(encoding='utf-8') == big_text('f0', NEW_READ)
    latest = requests[-1]
    contents = results(latest)
    assert len(contents) == 16

    # Original tool call ids stay in the same order with no removed messages.
    calls = [call['id'] for message in latest['messages'] for call in message.get('tool_calls', [])]
    tool_messages = [message for message in latest['messages'] if message['role'] == 'tool']
    assert [message['tool_call_id'] for message in tool_messages] == calls
    assert len(calls) == len(set(calls)) == 16

    duplicate_positions = {1: 0, 3: 2, 6: 4, 11: 10, 13: 12, 14: 8, 15: 10}
    full_reads = {0: OLD_READ, 2: 'payload-f1-001', 4: 'payload-f2-001',
                  5: 'payload-f3-001', 7: 'payload-f4-001',
                  8: 'payload-f6-001', 10: NEW_READ, 12: 'payload-f5-001'}
    assert [i for i, content in enumerate(contents)
            if content.startswith('[xh compacted ')] == list(duplicate_positions)
    for position, content in enumerate(contents):
        if position in duplicate_positions:
            assert content == '[xh compacted read: duplicate, see earlier result] Re-read only if needed.', \
                (position, content[:160])
        elif position in full_reads:
            assert full_reads[position] in content and '[…]' not in content, position
            assert 8_000 <= len(content.encode('utf-8')) <= 13_000, position
    assert OLD_READ not in contents[10] and NEW_READ not in contents[0]

    stats = reply['turn']['stats']
    assert stats['requests'] == len(requests)
    assert stats['compacted_bytes'] > 0
    assert stats['duplicate_results'] == len(duplicate_positions), stats['duplicate_results']

    # Restore duplicate payloads from their first real read result to compare
    # the append-only history with an uncompacted request of the same shape.
    raw_request = copy.deepcopy(latest)
    by_id = {call_id: index for index, call_id in enumerate(calls)}
    for message in raw_request['messages']:
        if message.get('role') == 'tool':
            position = by_id[message['tool_call_id']]
            message['content'] = contents[duplicate_positions.get(position, position)]
    raw_bytes = body_bytes(raw_request)
    sizes = request_sizes(h)
    peak = max(sizes)
    assert peak <= raw_bytes * 2 // 3, (peak, raw_bytes)
    assert stats['peak_request_bytes'] == peak, (stats['peak_request_bytes'], peak)
    assert stats['request_bytes'] == sum(sizes), (stats['request_bytes'], sum(sizes))
    print('PASS: 15 interleaved large reads keep first/edited output and compact only later duplicates')


def check_worker(h):
    write_big(h.root / 'src' / 'handoff.py', 'handoff', OLD_HANDOFF, CONTENT_MARKER)
    sid = h.run('new', '--mode', 'full')['session']
    task1 = 'FIRST-TASK-MARKER update the module'
    start = len(h.requests)
    h.script = [
        [('read', {'path': 'src/handoff.py'})],
        [('edit', {'path': 'src/handoff.py', 'old_string': OLD_HANDOFF, 'new_string': NEW_HANDOFF})],
        [('read', {'path': 'src/handoff.py'})],
        [('shell', {'command': f"printf '%s' '{CMD_OUTPUT}' > shell-ran.txt; printf '%s' '{CMD_TOKEN}'"})],
        'FIRST-ANSWER-MARKER',
    ]
    reply = h.run('ask', '--session', sid, f'/agent builder {task1}')
    assert reply['turn']['output'] == 'FIRST-ANSWER-MARKER'
    first = h.requests[start:]
    assert len(first) == 5, len(first)
    assert (h.root / 'src' / 'handoff.py').read_text(encoding='utf-8') == big_text(
        'handoff', NEW_HANDOFF, CONTENT_MARKER)
    assert (h.root / 'shell-ran.txt').read_text(encoding='utf-8') == CMD_OUTPUT
    latest_read = results(first[3])[-1]
    assert NEW_HANDOFF in latest_read and OLD_HANDOFF not in latest_read
    assert CONTENT_MARKER in latest_read
    assert CMD_TOKEN in results(first[4])[-1]

    h.script = ['SECOND-ANSWER-MARKER']
    task2 = 'SECOND-TASK-MARKER follow up'
    reply = h.run('ask', '--session', sid, f'/agent builder {task2}')
    assert reply['turn']['output'] == 'SECOND-ANSWER-MARKER'
    assert_worker_context(h.requests[-1], [task1, 'FIRST-ANSWER-MARKER', task2])

    h.run('server', 'stop')
    h.script = ['THIRD-ANSWER-MARKER']
    task3 = 'THIRD-TASK-MARKER after restart'
    reply = h.run('ask', '--session', sid, f'/agent builder {task3}')
    assert reply['turn']['output'] == 'THIRD-ANSWER-MARKER'
    assert_worker_context(h.requests[-1], [task1, 'FIRST-ANSWER-MARKER', task2,
                                           'SECOND-ANSWER-MARKER', task3])

    h.script = ['OTHER-ANSWER-MARKER']
    other_task = 'OTHER-TASK-MARKER inspect'
    reply = h.run('ask', '--session', sid, f'/agent other {other_task}')
    assert reply['turn']['output'] == 'OTHER-ANSWER-MARKER'
    text = json.dumps(h.requests[-1]['messages'], ensure_ascii=False)
    assert other_task in text
    for marker in (task1, 'FIRST-ANSWER-MARKER', 'src/handoff.py', OLD_HANDOFF,
                   NEW_HANDOFF, CONTENT_MARKER, CMD_TOKEN, CMD_OUTPUT):
        assert marker not in text, marker

    h.script = [[delegate(action='close', name='builder')], 'closed']
    closed = h.run('ask', '--session', sid, 'close builder')
    assert closed['turn']['output'] == 'closed'
    h.script = ['REBUILT-ANSWER-MARKER']
    rebuilt_task = 'REBUILT-TASK-MARKER fresh'
    reply = h.run('ask', '--session', sid, f'/agent builder {rebuilt_task}')
    assert reply['turn']['output'] == 'REBUILT-ANSWER-MARKER'
    text = json.dumps(h.requests[-1]['messages'], ensure_ascii=False)
    assert rebuilt_task in text
    for marker in (task1, 'FIRST-ANSWER-MARKER', task2, 'SECOND-ANSWER-MARKER', task3,
                   'THIRD-ANSWER-MARKER', 'src/handoff.py', OLD_HANDOFF, NEW_HANDOFF,
                   CONTENT_MARKER, CMD_TOKEN, CMD_OUTPUT):
        assert marker not in text, marker
    print('PASS: same-name worker retains Q/A and path summary across follow-up and restart; names and close isolate it')


def check_delegation_hints(h):
    (h.root / 'src').mkdir()
    (h.root / 'src' / 'relevant.py').write_text(f'{PARENT_CONTENT} line\n', encoding='utf-8')
    (h.root / 'src' / 'unrelated.py').write_text(f'{UNRELATED_CONTENT} line\n', encoding='utf-8')
    sid = h.run('new', '--mode', 'full')['session']
    parents, workers = [], []

    def respond(body):
        if not can_delegate(body):
            workers.append(body)
            return 'SCOPED-DONE'
        parents.append(body)
        if len(parents) == 1:
            return [('read', {'path': 'src/relevant.py'}),
                    ('read', {'path': 'src/unrelated.py'}),
                    ('shell', {'command': f"printf '%s' '{PARENT_COMMAND}'"})]
        if len(parents) == 2:
            return [delegate(action='message', name='scoped',
                             message='inspect src/relevant.py and report')]
        if 'SCOPED-DONE' in str(body['messages']):
            return 'MAIN-DONE'
        return [delegate(action='wait', name='scoped')]

    h.script = respond
    reply = h.run('ask', '--session', sid, 'delegate with relevant path')
    assert reply['turn']['output'] == 'MAIN-DONE'
    assert len(workers) == 1, len(workers)
    worker = workers[0]
    text = json.dumps(worker['messages'], ensure_ascii=False)
    assert 'src/relevant.py' in text and 'src/unrelated.py' not in text
    summary = assistant_text(worker)
    assert 'src/relevant.py' in summary and 'read lines' in summary
    assert 'src/unrelated.py' not in summary
    for secret in (PARENT_CONTENT, UNRELATED_CONTENT, PARENT_COMMAND):
        assert secret not in text, secret
    print('PASS: main delegation passes only the path hints named by the subtask, not contents or commands')


def check_history_compaction(h):
    seq = 'seq 1 2000'
    changed_seq = 'cat note.txt; seq 1 1000'
    side_effect_seq = 'printf x >> side-effect.log; seq 1 2000'
    big_write = big_text('write', 'WRITE-BIG-SENTINEL') * 2
    big_edit = big_text('edit', 'EDIT-BIG-SENTINEL') * 2
    (h.root / 'big-edit.txt').write_text(big_write, encoding='utf-8')
    operations = [
        ('write', {'path': 'big-write.txt', 'content': big_write}),
        ('edit', {'path': 'big-edit.txt', 'old_string': big_write, 'new_string': big_edit}),
        ('shell', {'command': seq}),
        ('shell', {'command': seq}),
        ('shell', {'command': seq + ' | cat'}),
        ('shell', {'command': seq}),
        ('shell', {'command': seq + ' | cat'}),
        ('write', {'path': 'note.txt', 'content': 'ALPHA\n'}),
        ('shell', {'command': changed_seq}),
        ('write', {'path': 'note.txt', 'content': 'BETA\n'}),
        ('shell', {'command': changed_seq}),
        ('shell', {'command': changed_seq}),
        ('shell', {'command': side_effect_seq}),
        ('shell', {'command': side_effect_seq}),
        ('shell', {'command': 'printf done'}),
    ]
    h.script = [[operation] for operation in operations] + ['complete']
    reply = h.run('ask', '--mode', 'full', 'check duplicate and argument compaction')
    requests = h.requests
    assert reply['turn']['output'] == 'complete'
    assert len(requests) == len(operations) + 1
    assert_append_only(requests, 'history compaction')

    assert (h.root / 'big-write.txt').read_text(encoding='utf-8') == big_write
    assert (h.root / 'big-edit.txt').read_text(encoding='utf-8') == big_edit
    assert (h.root / 'note.txt').read_text(encoding='utf-8') == 'BETA\n'
    assert (h.root / 'side-effect.log').read_text(encoding='utf-8') == 'xx'

    latest = requests[-1]
    contents = results(latest)
    calls = [call for message in latest['messages'] for call in message.get('tool_calls', [])]
    call_ids = [call['id'] for call in calls]
    assert len(contents) == len(call_ids) == len(set(call_ids)) == len(operations)

    duplicate_sources = {3: 2, 5: 2, 6: 4, 11: 10, 13: 12}
    assert [i for i, content in enumerate(contents)
            if content.startswith('[xh compacted ')] == list(duplicate_sources)
    for position in duplicate_sources:
        assert contents[position] == (
            '[xh compacted shell: duplicate, see earlier result] '
            'Do not repeat commands with side effects.'), (position, contents[position][:160])
    for position, marker, minimum in ((2, '2000', 8_000), (4, '2000', 8_000),
                                      (8, 'ALPHA', 3_500), (10, 'BETA', 3_500),
                                      (12, '2000', 8_000)):
        assert marker in contents[position] and len(contents[position]) > minimum, position
    assert 'ALPHA' not in contents[10]
    assert 'done' in contents[14]

    stats = reply['turn']['stats']
    assert stats['requests'] == len(requests)
    assert stats['compacted_bytes'] > 0
    assert stats['duplicate_results'] == len(duplicate_sources), stats['duplicate_results']

    # Large write/edit arguments stay exact in their first history replay.
    for index, (name, args) in enumerate(operations[:2]):
        call_id = call_ids[index]
        first = next(request for request in requests if any(
            call['id'] == call_id for message in request['messages']
            for call in message.get('tool_calls', [])))
        assert any(message.get('role') == 'tool' and message.get('tool_call_id') == call_id
                   for message in first['messages']), call_id
        call = next(call for message in first['messages']
                    for call in message.get('tool_calls', []) if call['id'] == call_id)
        assert call['function']['name'] == name
        assert json.loads(call['function']['arguments']) == args, index

    # Restore only duplicate payloads to compare actual bytes with the same
    # request without result compaction; large arguments remain untouched.
    raw_request = copy.deepcopy(latest)
    by_id = {call_id: index for index, call_id in enumerate(call_ids)}
    for message in raw_request['messages']:
        if message.get('role') == 'tool':
            position = by_id[message['tool_call_id']]
            message['content'] = contents[duplicate_sources.get(position, position)]
    raw_bytes = body_bytes(raw_request)
    sizes = request_sizes(h)
    peak = max(sizes)
    assert peak <= raw_bytes * 4 // 5, (peak, raw_bytes)
    assert stats['peak_request_bytes'] == peak, (stats['peak_request_bytes'], peak)
    assert stats['request_bytes'] == sum(sizes), (stats['request_bytes'], sum(sizes))
    print('PASS: shell duplicates, changed output, command identity, side effects and original large arguments')


def check_batch_and_brief(h):
    for i in range(4):
        (h.root / f'chunk{i}').write_text(f'skip\nmarker{i}\n')
    files = [dict(path=f'chunk{i}', start_line=2, end_line=2) for i in range(4)]
    cmd = 'printf start; seq 1 10000; printf last-line'
    h.script = [[('read', dict(files=files))], [('shell', dict(command=cmd, brief=True))],
                [('shell', dict(command=cmd + '; exit 3', brief=True))], 'complete']
    reply = h.run('ask', '--mode', 'full', 'inspect and verify')
    assert reply['turn']['stats']['tool_calls'] == 3
    read, success, failure = [body['messages'][-1]['content'] for body in h.requests[1:]]
    for i in range(4):
        assert f'chunk{i}' in read and f'marker{i}' in read
    assert 'skip' not in read
    assert len(success) < 2200 and 'xh brief' in success and 'last-line' in success and 'start' in success
    assert 'xh brief' not in failure and 'truncated:' in failure and 'last-line' in failure
    print('PASS: four ranges in one call, concise successful output and retained failure diagnostics')


def benchmark():
    with tempfile.TemporaryDirectory(prefix='xh-efficiency-bench-') as tmp, Harness(tmp) as h:
        setup_reads(h)
        h.script = read_script()
        reply = h.run('ask', '--mode', 'full', 'read the files')
        assert reply['turn']['output'] == 'complete'
        sizes = request_sizes(h)
        stats = reply['turn'].get('stats')
        print(f'BENCHMARK requests={len(sizes)} peak_bytes={max(sizes)} total_bytes={sum(sizes)}')
        if stats is not None:
            print(
                'STATS'
                f' requests={stats["requests"]}'
                f' peak_request_bytes={stats["peak_request_bytes"]}'
                f' request_bytes={stats["request_bytes"]}'
                f' compacted_bytes={stats["compacted_bytes"]}'
                f' duplicate_results={stats["duplicate_results"]}'
            )


if __name__ == '__main__':
    if BENCHMARK:
        benchmark()
    else:
        with tempfile.TemporaryDirectory(prefix='xh-efficiency-reads-') as tmp, Harness(tmp) as h:
            check_reads(h)
        with tempfile.TemporaryDirectory(prefix='xh-efficiency-worker-') as tmp, Harness(tmp) as h:
            check_worker(h)
        with tempfile.TemporaryDirectory(prefix='xh-efficiency-scope-') as tmp, Harness(tmp) as h:
            check_delegation_hints(h)
        with tempfile.TemporaryDirectory(prefix='xh-efficiency-history-') as tmp, Harness(tmp) as h:
            check_history_compaction(h)
        with tempfile.TemporaryDirectory(prefix='xh-efficiency-batch-') as tmp, Harness(tmp) as h:
            check_batch_and_brief(h)
