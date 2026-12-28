"""Per-turn model request budgets and turn.stats against a scripted loopback model."""
import json
import subprocess
import tempfile

from terminal import BINARY
from tools import Harness, MODEL, can_delegate, delegate, results

STATS_KEYS = {
    'max_requests', 'requests', 'worker_requests', 'failed_requests',
    'request_bytes', 'peak_request_bytes', 'model_ms', 'elapsed_ms',
    'tokens', 'usage_reports', 'tool_calls', 'worker_tools', 'failed_tools',
    'tool_ms', 'first_tool_ms', 'first_delegation_ms', 'first_edit_ms',
    'tools', 'compacted_bytes', 'duplicate_results',
    'input_tokens', 'cached_tokens', 'cache_input_tokens', 'input_reports', 'cache_reports',
}


def instrument(h):
    h.emit_usage = True
    h.cached_input = 40


def reset(h):
    h.reset_metrics()


def run_cli(h, *args, timeout=20):
    return subprocess.run([str(BINARY), *args], cwd=h.root, env=h.env,
                          capture_output=True, timeout=timeout)


def check_stats(stats, limit):
    assert STATS_KEYS <= set(stats), STATS_KEYS - set(stats)
    assert stats['max_requests'] == limit, stats
    for key in ('requests', 'worker_requests', 'failed_requests', 'request_bytes',
                'peak_request_bytes', 'model_ms', 'elapsed_ms', 'usage_reports',
                'tool_calls', 'worker_tools', 'failed_tools', 'tool_ms',
                'compacted_bytes', 'duplicate_results'):
        assert type(stats[key]) is int and stats[key] >= 0, (key, stats[key])
    tokens = stats['tokens']
    assert tokens is None or (type(tokens) is int and tokens >= 0), stats
    for key in ('first_tool_ms', 'first_delegation_ms', 'first_edit_ms'):
        value = stats[key]
        assert value is None or (type(value) is int and 0 <= value <= stats['elapsed_ms']), (
            key, value, stats)
    assert isinstance(stats['tools'], dict)
    assert all(type(k) is str and type(v) is int and v >= 0 for k, v in stats['tools'].items())
    assert stats['requests'] >= stats['worker_requests']
    assert stats['requests'] >= stats['failed_requests']
    assert stats['requests'] >= stats['usage_reports']
    assert stats['request_bytes'] >= stats['peak_request_bytes'] >= 0
    assert stats['tool_calls'] == sum(stats['tools'].values()), stats
    assert stats['tool_calls'] >= stats['worker_tools']
    assert stats['tool_calls'] >= stats['failed_tools']


def check_persistence(h):
    instrument(h)
    h.delay = 0.03
    (h.root / 'notes.txt').write_text('note content\n')
    reset(h)
    h.script = [
        [('write', {'path': 'made.txt', 'content': 'made'}),
         ('read', {'path': 'notes.txt'}), ('read', {'path': 'missing.txt'})],
        [('shell', {'command': 'sleep 0.05; printf shell-ok'})],
        'done',
    ]
    reply = h.run('ask', '--mode', 'full', '--max-requests', '5', 'basic task')
    turn, sid = reply['turn'], reply['session']
    assert turn['status'] == 'completed' and turn['output'] == 'done'
    assert (h.root / 'made.txt').read_text() == 'made'
    assert turn.get('error') is None and turn['max_requests'] == 5
    stats = turn['stats']
    check_stats(stats, 5)
    assert stats['requests'] == 3 and stats['worker_requests'] == 0
    assert stats['failed_requests'] == 0
    assert stats['request_bytes'] == sum(h.request_sizes) > 0
    assert stats['peak_request_bytes'] == max(h.request_sizes)
    assert stats['tokens'] == sum(h.usage_totals) == 600
    assert stats['usage_reports'] == stats['input_reports'] == stats['cache_reports'] == 3
    assert stats['input_tokens'] == stats['cache_input_tokens'] == 540
    assert stats['cached_tokens'] == 120
    assert stats['reuse_pairs'] == 2
    assert stats['previous_input_tokens'] == 80 + 180
    assert stats['reused_input_tokens'] == 40 + 40
    assert stats['peak_reuse_gap'] == 140
    phases = stats['phases']
    assert set(phases) == {'edit', 'post_edit', 'answer'}, phases
    assert sum(p['model_ms'] for p in phases.values()) == stats['model_ms']
    for phase, expected_input in [('edit', 80), ('post_edit', 180), ('answer', 280)]:
        usage = phases[phase]
        assert usage['requests'] == usage['input_reports'] == usage['output_reports'] == 1
        assert usage['input_tokens'] == expected_input and usage['cached_tokens'] == 40
        assert usage['output_tokens'] == 20 and usage['reasoning_tokens'] is None
        assert usage['reasoning_reports'] == 0
    assert turn['context_tokens'] == h.usage_totals[-1] == 300
    assert stats['tool_calls'] == 4 and stats['worker_tools'] == 0
    assert stats['failed_tools'] == 1
    assert stats['tools'] == {'write': 1, 'read': 2, 'shell': 1}, stats['tools']
    assert stats['first_tool_ms'] == stats['first_edit_ms'] is not None, stats
    assert stats['first_delegation_ms'] is None, stats
    assert stats['tool_ms'] >= 30, stats
    assert stats['model_ms'] >= 50, stats
    assert stats['elapsed_ms'] >= stats['model_ms'] and stats['elapsed_ms'] >= stats['tool_ms']
    assert stats['compacted_bytes'] == 0 and stats['duplicate_results'] == 0
    assert 'note content' not in json.dumps(stats)

    before = len(h.requests)
    same = h.run('ask', '--session', sid, '--request-id', turn['id'],
                 '--max-requests', '5', 'basic task')
    assert same == reply and len(h.requests) == before
    hist = next(t for t in h.run('history', sid)['turns'] if t['id'] == turn['id'])
    assert hist['stats'] == stats and hist['max_requests'] == 5

    h.run('server', 'stop')
    hist = next(t for t in h.run('history', sid)['turns'] if t['id'] == turn['id'])
    assert hist['stats'] == stats and hist['max_requests'] == 5
    same = h.run('ask', '--session', sid, '--request-id', turn['id'],
                 '--max-requests', '5', 'basic task')
    assert same == reply and len(h.requests) == before

    reset(h)
    h.script = ['second']
    second = h.run('ask', '--session', sid, 'second question')['turn']
    assert second['status'] == 'completed' and second['output'] == 'second'
    assert 'max_requests' not in second
    stats2 = second['stats']
    check_stats(stats2, None)
    assert stats2['requests'] == 1 and stats2['usage_reports'] == 1
    assert stats2['worker_requests'] == stats2['failed_requests'] == 0
    assert stats2['tokens'] == 100 and second['context_tokens'] == 100
    assert stats2['tool_calls'] == 0 and stats2['tools'] == {}
    assert stats2['worker_tools'] == stats2['failed_tools'] == 0
    assert stats2['first_tool_ms'] is None and stats2['first_edit_ms'] is None
    assert stats2['first_delegation_ms'] is None
    assert stats2['request_bytes'] == sum(h.request_sizes)
    assert stats2['peak_request_bytes'] == max(h.request_sizes)
    print('PASS: stats fields, latest context tokens, per-turn reset, idempotence, history and restart')


def check_compaction_stats(h):
    instrument(h)
    reset(h)
    content = ''.join(f'line {i:04d} 内容 marker\n' for i in range(400))
    (h.root / 'big.txt').write_text(content, encoding='utf-8')
    h.script = [[('read', {'path': 'big.txt'})],
                [('read', {'path': 'big.txt'})], 'done']
    result = h.run('ask', '--mode', 'read', 'compact task')
    turn = result['turn']
    assert turn['status'] == 'completed' and turn['output'] == 'done'
    stats = turn['stats']
    check_stats(stats, None)
    assert stats['requests'] == 3
    assert stats['duplicate_results'] == 1, stats
    assert stats['compacted_bytes'] > 0, stats
    assert stats['tool_calls'] == 2 and stats['tools'] == {'read': 2}
    assert stats['first_tool_ms'] is not None and stats['first_edit_ms'] is None
    assert stats['first_delegation_ms'] is None
    sid = result['session']
    h.script = ['ok']
    idle = h.run('ask', '--session', sid, 'continue')['turn']['stats']
    assert idle['tool_calls'] == idle['duplicate_results'] == idle['compacted_bytes'] == 0
    # A fresh read may reuse an earlier result, even spelling out the default first line.
    h.script = [[('read', {'path': 'big.txt', 'start_line': 1})], 'done']
    reread = h.run('ask', '--session', sid, 'read again')['turn']['stats']
    assert reread['tool_calls'] == reread['duplicate_results'] == 1
    assert reread['compacted_bytes'] > 0
    assert 'duplicate' in results(h.requests[-1])[-1]
    (h.root / 'big.txt').write_text('changed\n' + content, encoding='utf-8')
    h.script = [[('read', {'path': 'big.txt'})], 'updated']
    changed = h.run('ask', '--session', sid, 'check change')['turn']['stats']
    assert changed['duplicate_results'] == 0 and 'changed' in results(h.requests[-1])[-1]
    print('PASS: only new duplicate results are counted and changed files are read again')


def check_cache_reuse(h):
    instrument(h)
    reset(h)
    h.usage_step = 85_000
    # Simulate a warm prefix, one cold reply, missing cache detail and recovery.
    # The handler snapshots usage before dispatching each scripted reply.
    cached = [0, 84_980, 0, None, 340_000]
    h.cached_input = cached[0]
    (h.root / 'note').write_text('same small result\n')

    def script(body):
        index = len(h.requests) - 1
        if index:
            before = h.requests[index - 1]['messages']
            assert body['messages'][:len(before)] == before
        if index == len(cached) - 1:
            return 'complete'
        h.cached_input = cached[index + 1]
        return [('read', {'path': 'note'})]

    h.script = script
    result = h.run('ask', '--mode', 'read', 'cache reuse')
    stats = result['turn']['stats']
    assert len(h.requests) == stats['requests'] == 5
    assert stats['reuse_pairs'] == 3
    assert stats['previous_input_tokens'] == 84_980 + 169_980 + 339_980
    assert stats['reused_input_tokens'] == 84_980 + 339_980
    assert stats['peak_reuse_gap'] == 169_980
    assert stats['cache_reports'] == 4 and stats['input_reports'] == 5
    history = run_cli(h, 'history', result['session'], '--stats')
    assert history.returncode == 0, history.stderr
    assert 'previous input reuse 71.4% (3 pairs, peak gap 169980 tokens)' in history.stdout.decode()
    assert len(h.requests) == 5
    print('PASS: cache loss, missing details and recovery without replaying billed requests')


def check_context_pressure(h):
    # Reply 5 crosses 200k. Keep the fresh read and avoid another sweep on reply 6.
    instrument(h)
    reset(h)
    h.usage_step = 40_000
    h.script = []
    for index in range(6):
        path = f'page-{index}.txt'
        (h.root / path).write_text(f'page-{index} ' + 'x' * 18_000)
        h.script.append([('read', {'path': path})])
    h.script.append('complete')
    turn = h.run('ask', '--mode', 'read', 'read pages')['turn']
    assert turn['status'] == 'completed' and turn['stats']['requests'] == 7
    messages = [request['messages'] for request in h.requests]
    changed = [i for i in range(1, len(messages))
               if messages[i][:len(messages[i - 1])] != messages[i - 1]]
    assert changed == [5], changed
    # The sweep invalidates that pair only. The next request can reuse the new prefix.
    stats = turn['stats']
    assert stats['reuse_pairs'] == 5
    assert stats['previous_input_tokens'] == sum(i * 40_000 - 20 for i in (1, 2, 3, 4, 6))
    assert stats['reused_input_tokens'] == 200
    assert stats['peak_reuse_gap'] == 239_940
    results = [m['content'] for m in messages[5] if m['role'] == 'tool']
    assert results[0].startswith('[xh compacted read: older output]')
    assert 'page-4 ' + 'x' * 18_000 in results[-1]
    print('PASS: stable history across ordinary tool requests, one sweep at 200k')


def check_budget_exhaustion(h):
    instrument(h)
    reset(h)
    h.script = [
        [('shell', {'command': 'printf x >> count'})],
        [('shell', {'command': 'printf y >> count'})],
        'unexpected-third',
    ]
    reply = h.run('ask', '--mode', 'full', '--max-requests', '2',
                  'budget task', success=False)
    turn, sid = reply['turn'], reply['session']
    assert turn['status'] == 'interrupted'
    assert 'Model request budget exhausted' in (turn.get('error') or ''), turn
    assert len(h.requests) == 2 and (h.root / 'count').read_text() == 'xy'
    initial, last = [request['messages'] for request in h.requests]
    assert initial == last[:len(initial)]
    assert 'At most 2 requests remain' in initial[-1]['content']
    assert 'Last shared model request' in last[-1]['content']
    stats = turn['stats']
    check_stats(stats, 2)
    assert stats['requests'] == 2 and stats['worker_requests'] == 0
    assert stats['failed_requests'] == 0
    assert stats['request_bytes'] == sum(h.request_sizes)
    assert stats['peak_request_bytes'] == max(h.request_sizes)
    assert stats['tokens'] == sum(h.usage_totals) == 300 and stats['usage_reports'] == 2
    assert turn['context_tokens'] == h.usage_totals[-1]
    assert stats['tool_calls'] == 2 and stats['worker_tools'] == 0
    assert stats['failed_tools'] == 0 and stats['tools'] == {'shell': 2}
    assert stats['first_tool_ms'] is not None and stats['first_edit_ms'] is None
    assert stats['first_delegation_ms'] is None

    before = len(h.requests)
    same = h.run('ask', '--session', sid, '--request-id', turn['id'],
                 '--max-requests', '2', 'budget task', success=False)
    assert same == reply and len(h.requests) == before
    assert (h.root / 'count').read_text() == 'xy'
    hist = next(t for t in h.run('history', sid)['turns'] if t['id'] == turn['id'])
    assert hist['stats'] == stats and hist['error'] == turn['error']

    h.run('server', 'stop')
    hist = next(t for t in h.run('history', sid)['turns'] if t['id'] == turn['id'])
    assert hist['stats'] == stats and hist['error'] == turn['error']
    same = h.run('ask', '--session', sid, '--request-id', turn['id'],
                 '--max-requests', '2', 'budget task', success=False)
    assert same == reply and len(h.requests) == before
    conflict = h.run('ask', '--session', sid, '--request-id', turn['id'],
                     '--max-requests', '3', 'budget task', success=False)
    assert 'another request budget' in str(conflict) and len(h.requests) == before
    assert (h.root / 'count').read_text() == 'xy'

    reset(h)
    h.script = ['fresh']
    fresh = h.run('ask', '--session', sid, 'fresh task')['turn']
    assert fresh['status'] == 'completed' and fresh['output'] == 'fresh'
    assert fresh['stats']['requests'] == 1 and fresh['stats']['max_requests'] is None
    assert fresh['stats']['tool_calls'] == 0
    print('PASS: exhausted budget interrupts before HTTP, no duplicate side effects, persisted stats')


def check_limits(h):
    instrument(h)
    for bad in ('0', '-1', 'abc', '4294967296'):
        result = run_cli(h, 'ask', f'--max-requests={bad}', 'never sent')
        assert result.returncode != 0, (bad, result.stdout, result.stderr)
        assert b'max-requests' in result.stderr.lower() or b'invalid' in result.stderr.lower(), result.stderr
    assert not h.requests

    h.script = ['off-mode']
    off = h.run('ask', '--mode', 'off', '--max-requests', '1', 'no tools')['turn']
    assert off['output'] == 'off-mode' and off['stats']['requests'] == 1
    assert 'Last shared model request' in h.requests[-1]['messages'][-1]['content']
    assert not h.requests[-1].get('tools')
    h.run('server', 'stop')
    h.requests.clear()

    base = json.loads(json.dumps(h.config))
    for bad in (0, -1, 1.5, '2'):
        h.config = json.loads(json.dumps(base))
        h.config['max_requests'] = bad
        h.save()
        result = run_cli(h, 'ask', 'never sent')
        assert result.returncode != 0, (bad, result.stdout, result.stderr)
        message = (result.stdout + result.stderr).lower()
        assert b'max_requests' in message or b'settings.json' in message, (bad, message)
    assert not h.requests
    h.config = json.loads(json.dumps(base))
    h.save()
    (h.root / 'note.txt').write_text('note\n')

    # settings=3, --max-requests=5 -> effective limit 3.
    h.config['max_requests'] = 3
    h.save()
    reset(h)
    h.script = [[('read', {'path': 'note.txt'})],
                [('read', {'path': 'note.txt'})], 'limit-finished']
    turn = h.run('ask', '--max-requests', '5', 'settings min')['turn']
    assert turn['status'] == 'completed' and turn['output'] == 'limit-finished'
    assert turn['max_requests'] == 3 and turn['stats']['max_requests'] == 3
    assert turn['stats']['requests'] == 3

    # settings=5, --max-requests=2 -> effective limit 2.
    h.run('server', 'stop')
    h.config['max_requests'] = 5
    h.save()
    reset(h)
    h.script = [[('read', {'path': 'note.txt'})], 'flag-finished']
    turn = h.run('ask', '--max-requests', '2', 'flag min')['turn']
    assert turn['status'] == 'completed' and turn['output'] == 'flag-finished'
    assert turn['max_requests'] == 2 and turn['stats']['max_requests'] == 2
    assert turn['stats']['requests'] == 2

    # Unset settings and flag -> unlimited, max_requests omitted on the turn.
    h.run('server', 'stop')
    h.config.pop('max_requests')
    h.save()
    reset(h)
    h.script = [[('read', {'path': 'note.txt'})], 'plain-finished']
    turn = h.run('ask', 'unlimited')['turn']
    assert turn['status'] == 'completed' and turn['output'] == 'plain-finished'
    assert 'max_requests' not in turn and turn['stats']['max_requests'] is None
    assert turn['stats']['requests'] == 2
    print('PASS: positive CLI/settings limits, minimum precedence and unlimited default')


def check_cli_stats(h):
    instrument(h)
    reset(h)
    h.script = ['hello-stats']
    result = run_cli(h, 'ask', '--stats', '--max-requests', '3', 'stats question')
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert result.stdout == b'hello-stats\n', result.stdout
    err = result.stderr.decode()
    assert 'requests 1 (main 1, worker 0)' in err, err
    assert 'budget 1/3' in err and 'failed requests 0' in err, err
    assert 'tools 0' in err and 'tokens 100' in err, err
    assert 'phases answer 1 req/' in err and '20 out' in err, err
    assert 'cache hit 50.0% (40/80 cached input tokens, 40 uncached)' in err, err
    assert 'requests' not in result.stdout.decode() and 'budget' not in result.stdout.decode()

    reset(h)
    h.script = ['plain-answer']
    result = run_cli(h, 'ask', 'plain question')
    assert result.returncode == 0 and result.stdout == b'plain-answer\n'
    err = result.stderr.decode()
    assert 'requests 1 (' not in err and 'budget ' not in err, err
    sid = h.run('new')['session']
    h.script = [[delegate(name='reviewer', task='one job')], 'worker result', 'final']
    turn = h.run('ask', '--session', sid, '--max-requests', '3', 'sync job')['turn']
    stats = turn['stats']
    assert stats['requests'] == 3 and stats['worker_requests'] == 1
    assert stats['tools'] == {'subagent': 1}, stats
    assert stats['phases']['explore']['requests'] == 1
    assert stats['phases']['answer']['requests'] == 2
    assert 'worker result' in str(h.requests[-1]['messages'])
    plain = run_cli(h, 'history', sid)
    detailed = run_cli(h, 'history', sid, '--stats')
    assert plain.returncode == detailed.returncode == 0
    assert b'budget 3/3' in detailed.stdout and b'budget' not in plain.stdout
    print('PASS: synchronous worker, ask --stats on stderr, optional history --stats')


def check_failed_request(h):
    h.config['retry'] = {'max_retries': 0}
    h.save()
    instrument(h)
    h.delay = 0.03
    h.fail_next = 1
    reset(h)
    h.script = ['unused']
    reply = h.run('ask', 'failure task', success=False)
    turn = reply['turn']
    assert turn['status'] == 'interrupted'
    assert 'Model HTTP 500' in (turn.get('error') or ''), turn
    stats = turn['stats']
    check_stats(stats, None)
    assert stats['requests'] == 1 and stats['failed_requests'] == 1
    assert stats['worker_requests'] == 0 and stats['tool_calls'] == 0
    assert stats['request_bytes'] == sum(h.request_sizes) > 0
    assert stats['peak_request_bytes'] == max(h.request_sizes)
    assert stats['tokens'] is None and stats['usage_reports'] == 0
    assert stats['first_tool_ms'] is None and stats['first_edit_ms'] is None
    assert stats['first_delegation_ms'] is None
    assert stats['model_ms'] >= 10, stats
    assert 'unused' not in str(h.requests)

    reset(h)
    h.script = ['recovered']
    turn = h.run('ask', '--session', reply['session'], 'next task')['turn']
    assert turn['status'] == 'completed' and turn['output'] == 'recovered'
    assert turn['stats']['requests'] == 1 and turn['stats']['failed_requests'] == 0
    assert turn['stats']['tokens'] == 100
    print('PASS: failed model request counted once and next turn starts fresh')


def check_workers_share_budget(h):
    instrument(h)
    reset(h)
    (h.root / 'worker-note.txt').write_text('worker note\n')
    state = {'parent': 0, 'worker': 0}

    def anonymous(body):
        if not can_delegate(body):
            state['worker'] += 1
            if state['worker'] == 1:
                return [('read', {'path': 'worker-note.txt'})]
            return 'anonymous-result'
        state['parent'] += 1
        if state['parent'] == 1:
            return [delegate(task='anonymous task')]
        return 'unexpected-parent-request'

    h.script = anonymous
    reply = h.run('ask', '--max-requests', '3', 'shared anonymous budget', success=False)
    turn = reply['turn']
    assert 'Model request budget exhausted' in (turn.get('error') or ''), turn
    assert len(h.requests) == 3
    stats = turn['stats']
    check_stats(stats, 3)
    assert stats['requests'] == 3 and stats['worker_requests'] == 2
    assert stats['input_tokens'] == stats['cache_input_tokens'] == 540
    assert stats['cache_reports'] == 3 and stats['cached_tokens'] == 120
    # The worker's first request must not be paired with the parent's request.
    assert stats['reuse_pairs'] == 1 and stats['previous_input_tokens'] == 180
    assert stats['reused_input_tokens'] == 40 and stats['peak_reuse_gap'] == 140
    assert stats['failed_requests'] == 0
    assert stats['tool_calls'] == 2 and stats['worker_tools'] == 1
    assert stats['tools'] == {'subagent': 1, 'read': 1}, stats['tools']
    assert 0 <= stats['first_tool_ms'] <= stats['first_delegation_ms'] <= stats['elapsed_ms'], stats
    assert stats['first_edit_ms'] is None, stats
    assert state == {'parent': 1, 'worker': 2}, state

    reset(h)
    before = len(h.requests)

    def parallel(body):
        if not can_delegate(body):
            return 'worker-finished'
        tools = [m for m in body['messages'] if m.get('role') == 'tool']
        if not tools:
            return [delegate(action='message', name=f'worker{i}', message=f'task{i}')
                    for i in range(3)]
        if len(tools) == 3:
            return [delegate(action='wait', name=f'worker{i}') for i in range(3)]
        return 'unexpected-extra-parent-request'

    h.script = parallel
    reply = h.run('ask', '--max-requests', '5', 'shared named parallel budget', success=False)
    turn = reply['turn']
    assert 'Model request budget exhausted' in (turn.get('error') or ''), turn
    assert len(h.requests) - before == 5
    stats = turn['stats']
    check_stats(stats, 5)
    assert stats['requests'] == 5 and stats['worker_requests'] == 3
    assert stats['failed_requests'] == 0
    assert stats['tool_calls'] == 6 and stats['worker_tools'] == 0
    assert stats['tools'] == {'subagent': 6}, stats['tools']
    assert 0 <= stats['first_tool_ms'] <= stats['first_delegation_ms'] <= stats['elapsed_ms'], stats
    assert stats['first_edit_ms'] is None, stats
    assert stats['tokens'] == sum(h.usage_totals) and stats['usage_reports'] == 5
    assert stats['request_bytes'] == sum(h.request_sizes)
    assert stats['peak_request_bytes'] == max(h.request_sizes)

    # A larger concurrent burst must never exceed the shared budget. Which
    # contender reaches the HTTP server is deliberately not asserted.
    reset(h)
    before = len(h.requests)

    def burst(body):
        if not can_delegate(body):
            return 'burst-child'
        if not any(m.get('role') == 'tool' for m in body['messages']):
            return [delegate(action='message', name=f'burst{i}', message=f'job{i}')
                    for i in range(6)]
        return 'burst-parent'

    h.script = burst
    reply = h.run('ask', '--max-requests', '4', 'parallel burst budget', success=False)
    turn = reply['turn']
    stats = turn['stats']
    check_stats(stats, 4)
    assert 'Model request budget exhausted' in (turn.get('error') or ''), turn
    assert 1 <= stats['requests'] <= 4, stats
    assert len(h.requests) - before <= stats['requests'] <= 4
    assert stats['worker_requests'] <= stats['requests']
    assert stats['failed_requests'] <= stats['requests']
    print('PASS: main, anonymous, named asynchronous and parallel workers share one turn budget')


if __name__ == '__main__':
    checks = [
        ('persistence', check_persistence),
        ('compaction', check_compaction_stats),
        ('reuse', check_cache_reuse),
        ('pressure', check_context_pressure),
        ('budget', check_budget_exhaustion),
        ('limits', check_limits),
        ('cli-stats', check_cli_stats),
        ('failed-request', check_failed_request),
        ('workers', check_workers_share_budget),
    ]
    for name, check in checks:
        with tempfile.TemporaryDirectory(prefix=f'xh-metrics-{name}-') as tmp, Harness(tmp) as harness:
            instrument(harness)
            check(harness)
    print('PASS: all metrics integration checks')
