"""Live request statistics, cancellation, tool guidance and command output fidelity."""
import json
import os
import tempfile

from empty import terminal
from tools import Harness, results


def live(h):
    h.hold = 'stat'
    h.script = [[('stat', {'path': '.'})], 'unexpected']
    reply = h.run('ask', '--max-requests', '4', '--detach', 'paused request')
    session, turn = reply['session'], reply['turn']['id']
    assert h.started.wait(5)
    before = h.run('history', session)['turns'][-1]
    assert before['id'] == turn and before['status'] == 'running'
    stats = before['stats']
    assert stats['requests'] == 1 and stats['max_requests'] == 4, stats
    assert stats['failed_requests'] == stats['tool_calls'] == 0, stats
    assert stats['request_bytes'] == sum(h.request_sizes)
    ui = terminal(h, 'attach', session)
    try:
        ui.wait('paused request')
        ui.send('/stats\r')
        ui.wait('requests 1/4', 'tools 0', 'elapsed')
        cancelled = h.run('cancel', session, '--turn', turn)['turn']
        assert cancelled['status'] == 'cancelled'
        final = cancelled['stats']
        assert final['requests'] == final['failed_requests'] == 1, final
        assert final['elapsed_ms'] >= stats['elapsed_ms']
        assert final['model_ms'] >= stats['model_ms']
        assert len(h.requests) == 1, 'inspecting stats must never call the model'
    finally:
        h.release.set()
        ui.close()
    h.run('server', 'stop')
    assert h.run('history', session)['turns'][-1]['stats'] == final
    print('PASS: live history and /stats, cancellation during streaming, persistence without model requests')


def guidance(h):
    h.config['shell_path'] = '/bin/sh'
    h.env['PATH'] = '/usr/bin:/bin'
    h.save()
    (h.root / 'sample').write_text('unchanged\n')
    # A deterministic check-only formatter. It must not be invoked to fix files automatically.
    formatter = h.root / 'rustfmt'
    formatter.write_text('#!/bin/sh\nprintf "Diff in main.rs:1:\\n-fn main(){}\\n+fn main() {}\\n"\nexit 1\n')
    formatter.chmod(0o700)
    h.env['PATH'] = str(h.root) + os.pathsep + h.env['PATH']
    commands = ['cat sample', 'printf abc | cat', 'rustfmt --check main.rs', 'printf x >> count']
    h.script = [[('shell', {'command': cmd, 'profile': 'clean'}) for cmd in commands], 'done']
    turn = h.run('ask', '--mode', 'full', 'check the tools')['turn']
    assert [s['status'] for s in turn['tools']] == ['done', 'done', 'failed', 'done']
    simple, pipe, check, write = results(h.requests[-1])
    assert 'exit code: 0' in simple and 'unchanged' in simple and '`read`' in simple
    assert 'abc' in pipe and '[xh]' not in pipe
    assert 'Diff in main.rs' in check and 'exit code: 1' in check and 'rustfmt' in check and '[xh]' in check
    assert '[xh]' not in write and (h.root / 'count').read_text() == 'x'
    assert len(h.requests) == 2 and turn['stats']['tools'] == {'shell': 4}
    assert not (h.root / 'main.rs').exists()
    assert 'sample' not in json.dumps(turn['stats'])
    print('PASS: dedicated file and formatter hints keep the approved command and its status')


if __name__ == '__main__':
    for case in (live, guidance):
        with tempfile.TemporaryDirectory(prefix='xh-stats-') as tmp, Harness(tmp) as harness:
            case(harness)
