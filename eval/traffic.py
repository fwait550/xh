"""Measure request traffic for three read-script variants and tool modes.

Run: python3 -B eval/traffic.py target/release/xh
"""
import json
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / 'tests'))

from efficiency import (  # noqa: E402
    Harness,
    NEW_READ,
    OLD_READ,
    assert_append_only,
    big_text,
    body_bytes,
    read_script,
    request_sizes,
    results,
    setup_reads,
)
from tools import calls  # noqa: E402

EXPECTED = {
    'original': (17, 16),
    'grouped': (9, 16),
    'selected': (4, 9),
}
SELECTED_OPS = [0, 2, 4, 5, 7, 8, 9, 10, 12]


def script_ops():
    script = read_script()
    assert script[-1] == 'complete'
    ops = []
    for group in script[:-1]:
        assert len(group) == 1
        ops.append(group[0])
    assert len(ops) == 16
    return ops


def variant_scripts(ops):
    return {
        'original': [[op] for op in ops] + ['complete'],
        'grouped': [
            ops[:1], ops[1:3], ops[3:6], ops[6:9],
            ops[9:10], ops[10:11], ops[11:13], ops[13:],
        ] + ['complete'],
        'selected': [
            [ops[i] for i in [0, 2, 4, 5, 7, 8]],
            ops[9:10],
            [ops[10], ops[12]],
        ] + ['complete'],
    }


def run_variant(name, script):
    with tempfile.TemporaryDirectory(prefix=f'xh-traffic-{name}-') as tmp, Harness(tmp) as h:
        setup_reads(h)
        h.script = script
        reply = h.run('ask', '--mode', 'full', 'read the files')
        assert reply['turn']['output'] == 'complete'

        requests = h.requests
        sizes = request_sizes(h)
        latest = requests[-1]
        contents = results(latest)
        tool_calls = calls(latest)
        folds = [i for i, content in enumerate(contents)
                 if content.startswith('[xh compacted ')]

        expected_requests, expected_tools = EXPECTED[name]
        assert len(requests) == expected_requests, (name, len(requests))
        assert len(tool_calls) == expected_tools, (name, len(tool_calls))

        stats = reply['turn']['stats']
        assert reply['turn']['status'] == 'completed' and stats['failed_tools'] == 0
        assert stats['requests'] == len(requests), (name, stats)
        assert stats['tool_calls'] == len(tool_calls), (name, stats)
        assert stats['request_bytes'] == sum(sizes), (name, stats, sum(sizes))
        assert stats['peak_request_bytes'] == max(sizes), (name, stats, max(sizes))
        assert stats['duplicate_results'] == len(folds), (name, stats, folds)
        assert (stats['compacted_bytes'] > 0) == bool(folds), (name, stats)
        assert_append_only(requests, name)
        assert (h.root / 'f0.txt').read_text(encoding='utf-8') == big_text('f0', NEW_READ)

        return {
            'variant': name,
            'requests': len(requests),
            'tools': len(tool_calls),
            'total_bytes': sum(sizes),
            'peak_bytes': max(sizes),
            'folds': len(folds),
            'calls': tool_calls,
            'contents': contents,
        }


def check_variants(records):
    original, grouped, selected = (records[name] for name in ('original', 'grouped', 'selected'))
    assert original['calls'] == grouped['calls']
    assert original['contents'] == grouped['contents']
    assert original['folds'] == grouped['folds'] == len(original['calls']) - len(SELECTED_OPS)

    assert selected['calls'] == [original['calls'][i] for i in SELECTED_OPS]
    assert selected['contents'] == [original['contents'][i] for i in SELECTED_OPS]
    assert selected['folds'] == 0
    assert OLD_READ in selected['contents'][0] and NEW_READ not in selected['contents'][0]
    assert NEW_READ in selected['contents'][7] and OLD_READ not in selected['contents'][7]


def run_mode(mode):
    with tempfile.TemporaryDirectory(prefix=f'xh-traffic-mode-{mode}-') as tmp, Harness(tmp) as h:
        h.script = ['done']
        reply = h.run('ask', '--mode', mode, 'read the files')
        assert reply['turn']['output'] == 'done'
        assert len(h.requests) == 1
        first = h.requests[0]
        assert h.request_sizes[0] == body_bytes(first)
        system = [message for message in first['messages'] if message.get('role') == 'system']
        tools = first.get('tools', [])
        return {
            'mode': mode,
            'first_request_bytes': h.request_sizes[0],
            'system_bytes': sum(body_bytes(message) for message in system),
            'tools_bytes': body_bytes(tools),
        }


def main():
    ops = script_ops()
    records = {}
    for name, script in variant_scripts(ops).items():
        records[name] = run_variant(name, script)
        print(json.dumps({key: value for key, value in records[name].items()
                          if key not in ('calls', 'contents')}, ensure_ascii=False))
    check_variants(records)
    for mode in ('read', 'edit', 'full'):
        print(json.dumps(run_mode(mode), ensure_ascii=False))


if __name__ == '__main__':
    main()
