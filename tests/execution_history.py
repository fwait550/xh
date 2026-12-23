"""Formal execution history replay across turns, restarts and model switches."""
import json
import subprocess
import tempfile

from protocols import EFFORTS, Gateway, Harness, assert_replay
from terminal import BINARY
from xh_ipc import request as ipc_request

THOUGHT = 'private-execution-history-thought'
SIGNATURE = 'sig-execution-history'
CALL_SPECS = [
    {'call_id': 'exec-call-1', 'item_id': 'fc_exec_1', 'name': 'read',
     'args': {'path': 'notes.txt'}},
    {'call_id': 'exec-call-2', 'item_id': 'fc_exec_2', 'name': 'read',
     'args': {'path': 'second.txt'}},
]
EXPECTED_CALLS = [(call['name'], call['args']) for call in CALL_SPECS]


def text_of(value):
    if isinstance(value, str):
        return value
    if isinstance(value, list):
        return '\n'.join(part.get('text', '') if isinstance(part, dict) else str(part)
                         for part in value)
    return json.dumps(value, ensure_ascii=False)


def extract_history(protocol, body):
    calls, results, replay = [], [], False
    if protocol == 'openai-completion':
        for message in body['messages']:
            if message.get('role') == 'assistant':
                if message.get('tool_calls') and message.get('reasoning_content') is not None:
                    replay = True
                for call in message.get('tool_calls', []):
                    calls.append({'id': call['id'], 'name': call['function']['name'],
                                  'args': json.loads(call['function']['arguments'])})
            elif message.get('role') == 'tool':
                results.append({'id': message['tool_call_id'], 'content': message['content']})
    elif protocol == 'anthropic-messages':
        for message in body['messages']:
            blocks = message.get('content', [])
            if isinstance(blocks, str):
                continue
            for block in blocks:
                if message.get('role') == 'assistant':
                    if block.get('type') == 'thinking':
                        replay = True
                    elif block.get('type') == 'tool_use':
                        calls.append({'id': block['id'], 'name': block['name'],
                                      'args': block['input']})
                elif block.get('type') == 'tool_result':
                    results.append({'id': block['tool_use_id'],
                                    'content': text_of(block.get('content'))})
    elif protocol == 'openai-responses':
        for item in body['input']:
            kind = item.get('type')
            if kind == 'reasoning':
                replay = True
            elif kind == 'function_call':
                calls.append({'id': item['call_id'], 'name': item['name'],
                              'args': json.loads(item['arguments'])})
            elif kind == 'function_call_output':
                results.append({'id': item['call_id'], 'content': text_of(item.get('output'))})
    elif protocol == 'google-gemini':
        for message in body['contents']:
            for part in message.get('parts', []):
                if part.get('thought') or 'thoughtSignature' in part:
                    replay = True
                if 'functionCall' in part:
                    call = part['functionCall']
                    calls.append({'id': call.get('id'), 'name': call['name'],
                                  'args': call.get('args', {})})
                elif 'functionResponse' in part:
                    response = part['functionResponse']
                    value = response.get('response', {})
                    if isinstance(value, dict):
                        value = value.get('result', value.get('error', value))
                    results.append({'id': response.get('id'), 'name': response.get('name'),
                                    'content': text_of(value)})
    else:
        raise AssertionError(f'unknown protocol {protocol}')
    return calls, results, replay


def check_history(protocol, request, expect_replay):
    body = request['body']
    calls, results, replay = extract_history(protocol, body)
    assert [(call['name'], call['args']) for call in calls] == EXPECTED_CALLS, calls
    assert len(results) == 2, results
    assert 'fixture-content' in results[0]['content'], results[0]
    assert 'second-content' in results[1]['content'], results[1]
    assert all('mutated-after-history' not in result['content'] for result in results)
    if protocol == 'google-gemini':
        assert [result.get('name') for result in results] == [call['name'] for call in calls]
    assert [call['id'] for call in calls] == [result['id'] for result in results]
    serialized = json.dumps(body, ensure_ascii=False)
    if expect_replay:
        assert replay, f'{protocol} replay missing'
        assert THOUGHT in serialized, protocol
        if protocol != 'openai-completion':
            assert SIGNATURE in serialized, protocol
        assert_replay(protocol, body, CALL_SPECS, SIGNATURE, THOUGHT)
    else:
        assert not replay, f'{protocol} incompatible replay leaked'
        assert THOUGHT not in serialized and SIGNATURE not in serialized


def model_of(protocol, request):
    if protocol == 'google-gemini':
        path = request['path']
        assert '/models/' in path, path
        return path.split('/models/', 1)[1].split(':', 1)[0]
    return request['body'].get('model')


def route_endpoint(protocol, url, model):
    if protocol == 'openai-completion':
        return f'{url}/chat/completions'
    if protocol == 'anthropic-messages':
        return f'{url}/messages'
    if protocol == 'openai-responses':
        return f'{url}/responses'
    return f'{url}/models/{model}:streamGenerateContent?alt=sse'


def run_json(h, *args):
    result = subprocess.run([BINARY, *args, '--json'], cwd=h.root, env=h.env,
                            capture_output=True, timeout=15)
    assert result.returncode == 0, (result.stdout, result.stderr)
    return result.stdout.decode()


def assert_clean_display(h, sid, *replies):
    for reply in replies:
        assert THOUGHT not in json.dumps(reply) and SIGNATURE not in json.dumps(reply)
    history = run_json(h, 'history', sid)
    assert THOUGHT not in history and SIGNATURE not in history


def add_other_model(h, effort):
    path = h.profile / 'models.json'
    data = json.loads(path.read_text())
    metadata = data['providers']['test']['model_metadata']
    metadata['other'] = {**metadata['demo'], 'reasoning_efforts': {'high': effort}}
    path.write_text(json.dumps(data))
    path.chmod(0o600)


def check_protocol(protocol):
    with tempfile.TemporaryDirectory() as tmp:
        gateway = Gateway(protocol)
        h = Harness(tmp, gateway, protocol, EFFORTS[protocol])
        try:
            add_other_model(h, EFFORTS[protocol])
            (h.root / 'second.txt').write_text('second-content\n')
            gateway.script = [
                {'kind': 'tool', 'calls': CALL_SPECS,
                 'thought': THOUGHT, 'signature': SIGNATURE},
                {'kind': 'text', 'text': 'first-done', 'signature': ''},
            ]
            first = h.ask('first prompt')
            sid = first['session']
            assert first['turn']['output'] == 'first-done'
            assert len(gateway.requests) == 2
            assert model_of(protocol, gateway.requests[0]) == 'demo'
            before, _, _ = extract_history(protocol, gateway.requests[0]['body'])
            assert not before
            check_history(protocol, gateway.requests[1], expect_replay=True)
            assert_clean_display(h, sid, first)

            # Old tool results stay in history even if the live files change, and
            # replaying them must not execute the tools again.
            (h.root / 'notes.txt').write_text('mutated-after-history\n')
            (h.root / 'second.txt').write_text('mutated-after-history\n')
            gateway.requests.clear()
            gateway.script = [{'kind': 'text', 'text': 'second-done', 'signature': ''}]
            second = h.ask('--session', sid, 'second prompt')
            assert second['turn']['output'] == 'second-done'
            assert len(gateway.requests) == 1
            assert model_of(protocol, gateway.requests[0]) == 'demo'
            check_history(protocol, gateway.requests[0], expect_replay=True)
            assert_clean_display(h, sid, second)

            h.stop()
            gateway.requests.clear()
            gateway.script = [{'kind': 'text', 'text': 'third-done', 'signature': ''}]
            third = h.ask('--session', sid, 'third prompt')
            assert third['turn']['output'] == 'third-done'
            assert len(gateway.requests) == 1
            assert model_of(protocol, gateway.requests[0]) == 'demo'
            check_history(protocol, gateway.requests[0], expect_replay=True)
            assert_clean_display(h, sid, third)

            selected = ipc_request(
                h.profile, op='select', session=sid,
                route={'provider': 'test', 'model': 'demo',
                       'endpoint': route_endpoint(protocol, gateway.url, 'demo')},
                choice={'model': 'other', 'effort': 'high'},
            )
            assert selected['type'] == 'selected', selected
            gateway.requests.clear()
            gateway.script = [{'kind': 'text', 'text': 'fourth-done', 'signature': ''}]
            fourth = h.ask('--session', sid, 'after switch')
            assert fourth['turn']['output'] == 'fourth-done'
            assert len(gateway.requests) == 1
            assert model_of(protocol, gateway.requests[0]) == 'other'
            check_history(protocol, gateway.requests[0], expect_replay=False)
            assert_clean_display(h, sid, fourth)

            h.stop()
            gateway.requests.clear()
            gateway.script = [{'kind': 'text', 'text': 'fifth-done', 'signature': ''}]
            fifth = h.ask('--session', sid, 'after switched restart')
            assert fifth['turn']['output'] == 'fifth-done'
            assert len(gateway.requests) == 1
            assert model_of(protocol, gateway.requests[0]) == 'other'
            check_history(protocol, gateway.requests[0], expect_replay=False)
            assert_clean_display(h, sid, fifth)
        finally:
            h.stop()
            gateway.close()
    print(f'PASS: {protocol} execution history replay, pairing, no re-execution and model switch')


def main():
    for protocol in ('anthropic-messages', 'openai-responses', 'google-gemini',
                     'openai-completion'):
        check_protocol(protocol)


if __name__ == '__main__':
    main()
