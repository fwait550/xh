"""Regression: scripted models sending non-object tool arguments get corrected."""

import json
import tempfile

from tools import Handler, Harness, calls, can_delegate, delegate, results


class TextToolHandler(Handler):
    def do_POST(self):
        app = self.server.app
        raw = self.rfile.read(int(self.headers['Content-Length']))
        with app.lock:
            app.requests.append(json.loads(raw))
            app.request_sizes.append(len(raw))
        events = [{'choices': [{'index': 0, 'delta': {'content': 'visible-answer'}}]}]
        for i, (name, args) in enumerate(app.script.pop(0)):
            events.append(
                {
                    'choices': [
                        {
                            'index': 0,
                            'delta': {
                                'tool_calls': [
                                    {
                                        'index': i,
                                        'type': 'function',
                                        'id': f'call-{i}',
                                        'function': {'name': name, 'arguments': json.dumps(args)},
                                    }
                                ]
                            },
                        }
                    ]
                }
            )
        events.append({'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'tool_calls'}]})
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        try:
            self.wfile.write(
                b''.join(b'data: ' + json.dumps(e).encode() + b'\n\n' for e in events) + b'data: [DONE]\n\n'
            )
        except (BrokenPipeError, ConnectionResetError):
            pass


def write(path, content):
    return ('write', {'path': path, 'content': content})


def read(path):
    return ('read', {'path': path})


def correction(previous, current):
    assert current['messages'][: len(previous['messages'])] == previous['messages']
    added = current['messages'][len(previous['messages']) :]
    assert len(added) == 1 and added[0]['role'] == 'user', added
    content = added[0].get('content')
    assert isinstance(content, str) and content


def stopped(turn):
    assert turn['status'] != 'completed' and turn.get('error'), turn
    return turn


def ask(h, max_requests, prompt, success=True):
    h.requests.clear()
    args = ['ask', '--mode', 'edit', '--max-requests', str(max_requests), prompt]
    return h.run(*args, success=success)['turn']


def check_main(h):
    h.emit_usage = True
    h.cached_input = 40
    h.script = [
        [
            write('invalid.txt', 'must-not-run'),
            ('write', ['list-arguments']),
            ('write', 'string-arguments'),
        ],
        [write('good.txt', 'ok')],
        'done',
    ]
    turn = ask(h, 3, 'main correction')
    assert turn['status'] == 'completed' and turn['output'] == 'done', turn
    req = h.requests
    assert len(req) == 3
    correction(req[0], req[1])
    assert not any(m['role'] == 'tool' for m in req[1]['messages'])
    assert not (h.root / 'invalid.txt').exists() and (h.root / 'good.txt').read_text() == 'ok'
    stats = turn['stats']
    assert turn['max_requests'] == stats['max_requests'] == 3
    assert (stats['requests'], stats['worker_requests'], stats['tool_calls'], stats['failed_tools']) == (
        3,
        0,
        1,
        0,
    )
    assert stats['tools'] == {'write': 1}, stats
    assert stats['failed_requests'] == 1 and stats['usage_reports'] == 3
    assert stats['tokens'] == sum(h.usage_totals) == 600
    assert stats['cached_tokens'] == 120 and stats['input_tokens'] == 540
    invalid = stats['phases']['invalid_arguments']
    assert invalid['requests'] == 1 and invalid['input_tokens'] == 80
    assert invalid['output_tokens'] == 20 and invalid['cached_tokens'] == 40
    assert sum(p['model_ms'] for p in stats['phases'].values()) == stats['model_ms']
    assert stats['reuse_pairs'] == 1 and stats['previous_input_tokens'] == 180


def check_text_blocks_correction(h):
    h.server.RequestHandlerClass = TextToolHandler
    h.script = [[write('mixed.txt', 'must-not-run'), ('write', ['list-arguments'])]]
    turn = stopped(ask(h, 5, 'text with invalid tools', success=False))
    assert len(h.requests) == 1 and not (h.root / 'mixed.txt').exists()
    stats = turn['stats']
    assert (stats['requests'], stats['tool_calls'], stats['tools']) == (1, 0, {})


def check_subagent(h):
    state = {'parent': 0, 'worker': 0}
    replies = [
        [write('worker-invalid.txt', 'must-not-run'), ('write', 'string-arguments')],
        [write('worker-good.txt', 'ok')],
        'worker-report',
    ]

    def script(body):
        if can_delegate(body):
            state['parent'] += 1
            return [delegate(task='worker task')] if state['parent'] == 1 else 'main-done'
        state['worker'] += 1
        if state['worker'] == 2:
            assert not any(m['role'] == 'tool' for m in body['messages'])
        return replies[state['worker'] - 1]

    h.script = script
    turn = ask(h, 5, 'subagent correction')
    assert turn['status'] == 'completed' and turn['output'] == 'main-done', turn
    req = h.requests
    assert len(req) == 5 and can_delegate(req[0])
    assert not can_delegate(req[1]) and not can_delegate(req[2])
    correction(req[1], req[2])
    assert not (h.root / 'worker-invalid.txt').exists() and (h.root / 'worker-good.txt').read_text() == 'ok'
    stats = turn['stats']
    assert turn['max_requests'] == stats['max_requests'] == 5
    assert (
        stats['requests'],
        stats['worker_requests'],
        stats['tool_calls'],
        stats['worker_tools'],
        stats['failed_tools'],
    ) == (5, 3, 2, 1, 0)
    assert stats['tools'] == {'subagent': 1, 'write': 1}, stats
    assert state == {'parent': 2, 'worker': 3}, state


def check_stops(h):
    # Exhausted budget leaves no room for the correction request.
    h.script = [[('write', ['bad'])]]
    turn = stopped(ask(h, 1, 'no budget for correction', success=False))
    assert len(h.requests) == 1
    stats = turn['stats']
    assert (stats['max_requests'], stats['requests'], stats['tool_calls'], stats['tools']) == (1, 1, 0, {})
    # The correction request itself consumes the original request budget.
    h.script = [[('write', ['bad'])], [write('corrected.txt', 'ok')], [write('never.txt', 'must-not-run')]]
    turn = stopped(ask(h, 2, 'budget after correction', success=False))
    assert len(h.requests) == 2
    correction(h.requests[0], h.requests[1])
    assert (h.root / 'corrected.txt').read_text() == 'ok' and not (h.root / 'never.txt').exists()
    stats = turn['stats']
    assert (stats['max_requests'], stats['requests'], stats['tool_calls'], stats['tools']) == (
        2,
        2,
        1,
        {'write': 1},
    )
    # A second invalid response immediately after the correction stops.
    h.script = [[('write', ['bad'])], [('write', ['still-bad'])], [write('never.txt', 'must-not-run')]]
    turn = stopped(ask(h, 5, 'repeated invalid tools', success=False))
    assert len(h.requests) == 2
    correction(h.requests[0], h.requests[1])
    assert not (h.root / 'never.txt').exists()
    stats = turn['stats']
    assert (stats['max_requests'], stats['requests'], stats['tool_calls'], stats['tools']) == (5, 2, 0, {})


def check_two_corrections(h):
    h.emit_usage = True
    h.cached_input = 40
    (h.root / 'note.txt').write_text('note\n')
    # A valid tool round separates two independent correction allowances.
    h.script = [
        [('write', ['bad-first'])],
        [read('note.txt')],
        [('write', 'bad-second')],
        [write('good.txt', 'ok')],
        'done',
    ]
    turn = ask(h, 5, 'two corrections')
    assert turn['status'] == 'completed' and turn['output'] == 'done', turn
    req = h.requests
    assert len(req) == 5
    correction(req[0], req[1])
    correction(req[2], req[3])
    assert not any(m['role'] == 'tool' for m in req[1]['messages'])
    # The second correction keeps the earlier valid read result, not invalid calls.
    assert calls(req[3]) == [('read', {'path': 'note.txt'})]
    assert len(results(req[3])) == 1 and 'note' in results(req[3])[0]
    assert not (h.root / 'bad-first').exists() and not (h.root / 'bad-second').exists()
    assert (h.root / 'good.txt').read_text() == 'ok'
    stats = turn['stats']
    assert turn['max_requests'] == stats['max_requests'] == 5
    assert stats['phases']['invalid_arguments']['requests'] == stats['failed_requests'] == 2
    assert stats['reuse_pairs'] == 1 and stats['previous_input_tokens'] == 380
    assert (stats['requests'], stats['tool_calls'], stats['tools']) == (5, 2, {'read': 1, 'write': 1})
    # A third independent invalid batch in the same turn is not corrected.
    h.script = [
        [('write', ['bad-first'])],
        [read('note.txt')],
        [('write', 'bad-second')],
        [read('note.txt')],
        [('write', ['bad-third'])],
        [write('never.txt', 'must-not-run')],
    ]
    turn = stopped(ask(h, 8, 'correction limit', success=False))
    req = h.requests
    assert len(req) == 5
    correction(req[0], req[1])
    correction(req[2], req[3])
    assert calls(req[4]) == [('read', {'path': 'note.txt'})] * 2
    assert not (h.root / 'never.txt').exists()
    stats = turn['stats']
    assert (stats['max_requests'], stats['requests'], stats['tool_calls'], stats['tools']) == (
        8,
        5,
        2,
        {'read': 2},
    )


if __name__ == '__main__':
    checks = [
        ('main', check_main),
        ('text', check_text_blocks_correction),
        ('subagent', check_subagent),
        ('stops', check_stops),
        ('two-corrections', check_two_corrections),
    ]
    for name, check in checks:
        with tempfile.TemporaryDirectory(prefix=f'xh-correction-{name}-') as tmp, Harness(tmp) as h:
            check(h)
        print(f'PASS: {name}')
    print('PASS: all tool correction checks')
