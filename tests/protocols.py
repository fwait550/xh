"""Exercise the model protocols through loopback stubs."""
import json
import os
import signal
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal import BINARY
from tools import EDIT_TOOLS, READ_TOOLS

TOKEN = 'protocol-test-token'
PRIVATE = 'private-thought-1'
SIGNATURE = 'sig-thought-1'
PARENT_TOKEN = 'parent-protocol-token'
CHILD_TOKEN = 'child-protocol-token'
PARENT_THOUGHT = 'parent-private-thought'
PARENT_SIGNATURE = 'sig-parent-thought'
CHILD_THOUGHT = 'child-private-thought'
CHILD_SIGNATURE = 'sig-child-thought'
EFFORTS = {
    'anthropic-messages': {'thinking': {'type': 'enabled', 'budget_tokens': 1024}, 'temperature': 0.35},
    'openai-responses': {'reasoning': {'effort': 'high', 'summary': 'detailed'}, 'temperature': 0.4},
    'google-gemini': {'generationConfig': {'thinkingConfig': {'thinkingBudget': 1024, 'includeThoughts': True},
                                           'temperature': 0.25}},
    'google-interactions': {'generation_config': {'thinking_level': 'high', 'temperature': 0.2}},
    'openai-completion': {'reasoning_effort': 'high'},
}
CALL_IDS = {
    'anthropic-messages': 'toolu-1',
    'openai-responses': 'call-1',
    'google-gemini': None,
}


def spec_calls(spec):
    if spec['kind'] == 'text':
        return []
    if 'calls' in spec:
        return spec['calls']
    return [{
        'call_id': spec.get('call_id'),
        'item_id': spec.get('item_id'),
        'name': spec['name'],
        'args': spec.get('args', {}),
    }]


def sse_headers(handler):
    handler.send_response(200)
    handler.send_header('Content-Type', 'text/event-stream')
    handler.end_headers()


def sse_send(handler, data, event=None):
    prefix = f'event: {event}\n'.encode() if event else b''
    handler.wfile.write(prefix + b'data: ' + json.dumps(data, ensure_ascii=False).encode() + b'\n\n')
    handler.wfile.flush()


def send_json(handler, data):
    payload = json.dumps(data, ensure_ascii=False).encode()
    handler.send_response(200)
    handler.send_header('Content-Type', 'application/json')
    handler.send_header('Content-Length', str(len(payload)))
    handler.end_headers()
    handler.wfile.write(payload)
    handler.wfile.flush()


def anthropic(handler, spec, fmt):
    inp, out = spec.get('usage', (0, 0))
    kind, thought, signature = spec['kind'], spec.get('thought'), spec['signature']
    calls = spec_calls(spec)
    if fmt == 'json':
        content = []
        if thought is not None:
            content.append({'type': 'thinking', 'thinking': thought, 'signature': signature})
        if kind == 'text':
            content.append({'type': 'text', 'text': spec['text']})
            stop = 'end_turn'
        else:
            for index, call in enumerate(calls):
                content.append({'type': 'tool_use',
                                'id': call.get('call_id') or f'toolu_{index + 1}',
                                'name': call['name'], 'input': call['args']})
            stop = 'tool_use'
        send_json(handler, {
            'id': 'msg_json', 'type': 'message', 'role': 'assistant', 'model': 'demo',
            'content': content, 'stop_reason': stop, 'stop_sequence': None,
            'usage': {'input_tokens': inp, 'output_tokens': out},
        })
        return
    sse_headers(handler)
    sse_send(handler, {
        'type': 'message_start',
        'message': {'id': 'msg_1', 'type': 'message', 'role': 'assistant', 'model': 'demo',
                    'content': [], 'stop_reason': None, 'stop_sequence': None,
                    'usage': {'input_tokens': inp, 'output_tokens': 0}},
    }, 'message_start')
    index = 0
    if thought is not None:
        sse_send(handler, {'type': 'content_block_start', 'index': index,
                           'content_block': {'type': 'thinking', 'thinking': '', 'signature': ''}}, 'content_block_start')
        sse_send(handler, {'type': 'content_block_delta', 'index': index,
                           'delta': {'type': 'thinking_delta', 'thinking': thought}}, 'content_block_delta')
        sse_send(handler, {'type': 'content_block_delta', 'index': index,
                           'delta': {'type': 'signature_delta', 'signature': signature}}, 'content_block_delta')
        sse_send(handler, {'type': 'content_block_stop', 'index': index}, 'content_block_stop')
        index += 1
    if kind == 'text':
        sse_send(handler, {'type': 'content_block_start', 'index': index,
                           'content_block': {'type': 'text', 'text': ''}}, 'content_block_start')
        sse_send(handler, {'type': 'content_block_delta', 'index': index,
                           'delta': {'type': 'text_delta', 'text': spec['text']}}, 'content_block_delta')
        sse_send(handler, {'type': 'content_block_stop', 'index': index}, 'content_block_stop')
        stop = 'end_turn'
    else:
        for call in calls:
            sse_send(handler, {'type': 'content_block_start', 'index': index,
                               'content_block': {'type': 'tool_use',
                                                 'id': call.get('call_id') or f'toolu_{index + 1}',
                                                 'name': call['name'], 'input': {}}}, 'content_block_start')
            args = json.dumps(call['args'], ensure_ascii=False)
            if kind == 'interrupt':
                sse_send(handler, {'type': 'content_block_delta', 'index': index,
                                   'delta': {'type': 'input_json_delta', 'partial_json': args}}, 'content_block_delta')
                sse_send(handler, {'type': 'content_block_stop', 'index': index}, 'content_block_stop')
                return
            cut = len(args) // 2
            for part in (args[:cut], args[cut:]):
                sse_send(handler, {'type': 'content_block_delta', 'index': index,
                                   'delta': {'type': 'input_json_delta', 'partial_json': part}}, 'content_block_delta')
            sse_send(handler, {'type': 'content_block_stop', 'index': index}, 'content_block_stop')
            index += 1
        stop = 'tool_use'
    sse_send(handler, {'type': 'message_delta',
                       'delta': {'stop_reason': stop, 'stop_sequence': None},
                       'usage': {'output_tokens': out}}, 'message_delta')
    sse_send(handler, {'type': 'message_stop'}, 'message_stop')


def responses(handler, spec, fmt):
    inp, out = spec.get('usage', (0, 0))
    kind, thought, signature = spec['kind'], spec.get('thought'), spec['signature']
    calls = spec_calls(spec)
    reasoning = None
    if thought is not None:
        reasoning = {'id': 'rs_1', 'type': 'reasoning',
                     'summary': [{'type': 'summary_text', 'text': thought}],
                     'encrypted_content': signature}
    if fmt == 'json':
        output = [reasoning] if reasoning else []
        if kind == 'text':
            output.append({'id': 'msg_1', 'type': 'message', 'status': 'completed', 'role': 'assistant',
                           'content': [{'type': 'output_text', 'text': spec['text'], 'annotations': []}]})
        else:
            for index, call in enumerate(calls):
                output.append({
                    'id': call.get('item_id') or f'fc_{index + 1}',
                    'type': 'function_call',
                    'call_id': call.get('call_id') or f'call-{index + 1}',
                    'name': call['name'],
                    'arguments': json.dumps(call['args'], ensure_ascii=False),
                    'status': 'completed',
                })
        send_json(handler, {
            'id': 'resp_json', 'object': 'response', 'status': 'completed', 'model': 'demo',
            'output': output,
            'usage': {'input_tokens': inp, 'output_tokens': out, 'total_tokens': inp + out},
        })
        return
    sse_headers(handler)
    sse_send(handler, {'type': 'response.created',
                       'response': {'id': 'resp_1', 'object': 'response', 'status': 'in_progress',
                                    'model': 'demo', 'output': []}}, 'response.created')
    output, output_index = [], 0
    if reasoning:
        sse_send(handler, {'type': 'response.output_item.added', 'output_index': output_index,
                           'item': {'id': 'rs_1', 'type': 'reasoning', 'summary': []}}, 'response.output_item.added')
        sse_send(handler, {'type': 'response.reasoning_summary_text.delta', 'item_id': 'rs_1',
                           'output_index': output_index, 'summary_index': 0,
                           'delta': thought}, 'response.reasoning_summary_text.delta')
        sse_send(handler, {'type': 'response.output_item.done', 'output_index': output_index,
                           'item': reasoning}, 'response.output_item.done')
        output.append(reasoning)
        output_index += 1
    if kind == 'text':
        part = {'type': 'output_text', 'text': spec['text'], 'annotations': []}
        message = {'id': 'msg_1', 'type': 'message', 'status': 'completed',
                   'role': 'assistant', 'content': [part]}
        sse_send(handler, {'type': 'response.output_item.added', 'output_index': output_index,
                           'item': {'id': 'msg_1', 'type': 'message', 'status': 'in_progress',
                                    'role': 'assistant', 'content': []}}, 'response.output_item.added')
        sse_send(handler, {'type': 'response.content_part.added', 'item_id': 'msg_1',
                           'output_index': output_index, 'content_index': 0,
                           'part': {'type': 'output_text', 'text': '', 'annotations': []}}, 'response.content_part.added')
        sse_send(handler, {'type': 'response.output_text.delta', 'item_id': 'msg_1',
                           'output_index': output_index, 'content_index': 0,
                           'delta': spec['text']}, 'response.output_text.delta')
        sse_send(handler, {'type': 'response.output_text.done', 'item_id': 'msg_1',
                           'output_index': output_index, 'content_index': 0,
                           'text': spec['text']}, 'response.output_text.done')
        sse_send(handler, {'type': 'response.content_part.done', 'item_id': 'msg_1',
                           'output_index': output_index, 'content_index': 0,
                           'part': part}, 'response.content_part.done')
        sse_send(handler, {'type': 'response.output_item.done', 'output_index': output_index,
                           'item': message}, 'response.output_item.done')
        output.append(message)
        output_index += 1
    else:
        for index, call in enumerate(calls):
            item_id = call.get('item_id') or f'fc_{index + 1}'
            call_id = call.get('call_id') or f'call-{index + 1}'
            args = json.dumps(call['args'], ensure_ascii=False)
            item = {'id': item_id, 'type': 'function_call', 'call_id': call_id,
                    'name': call['name'], 'arguments': args, 'status': 'completed'}
            sse_send(handler, {'type': 'response.output_item.added', 'output_index': output_index,
                               'item': {'id': item_id, 'type': 'function_call', 'call_id': call_id,
                                        'name': call['name'], 'arguments': '', 'status': 'in_progress'}},
                     'response.output_item.added')
            cut = len(args) // 2
            for part in (args[:cut], args[cut:]):
                sse_send(handler, {'type': 'response.function_call_arguments.delta', 'item_id': item_id,
                                   'output_index': output_index, 'delta': part},
                         'response.function_call_arguments.delta')
            sse_send(handler, {'type': 'response.function_call_arguments.done', 'item_id': item_id,
                               'output_index': output_index, 'arguments': args},
                     'response.function_call_arguments.done')
            sse_send(handler, {'type': 'response.output_item.done', 'output_index': output_index,
                               'item': item}, 'response.output_item.done')
            if kind == 'interrupt':
                return
            output.append(item)
            output_index += 1
    sse_send(handler, {'type': 'response.completed',
                       'response': {'id': 'resp_1', 'object': 'response', 'status': 'completed',
                                    'model': 'demo', 'output': output,
                                    'usage': {'input_tokens': inp, 'output_tokens': out,
                                              'total_tokens': inp + out}}}, 'response.completed')


def gemini(handler, spec, fmt):
    inp, out = spec.get('usage', (0, 0))
    kind, thought, signature = spec['kind'], spec.get('thought'), spec['signature']
    calls = spec_calls(spec)
    thought_part = None
    if thought is not None:
        thought_part = {'text': thought, 'thought': True, 'thoughtSignature': signature}
    if kind == 'text':
        final_parts = [{'text': spec['text']}]
    else:
        final_parts = []
        for call in calls:
            final_parts.append({
                'functionCall': {'name': call['name'], 'args': call['args']},
                'thoughtSignature': call.get('signature') or f'{signature}-call',
            })
    usage = {'promptTokenCount': inp, 'candidatesTokenCount': out, 'totalTokenCount': inp + out}
    if fmt == 'json':
        parts = ([thought_part] if thought_part else []) + final_parts
        send_json(handler, {
            'candidates': [{'content': {'role': 'model', 'parts': parts},
                            'finishReason': 'STOP', 'index': 0}],
            'usageMetadata': usage, 'modelVersion': 'demo',
        })
        return
    sse_headers(handler)
    if thought_part:
        sse_send(handler, {'candidates': [{'content': {'role': 'model', 'parts': [thought_part]}, 'index': 0}]})
    if kind == 'interrupt':
        sse_send(handler, {'candidates': [{'content': {'role': 'model', 'parts': final_parts}, 'index': 0}],
                           'usageMetadata': usage})
        return
    sse_send(handler, {'candidates': [{'content': {'role': 'model', 'parts': final_parts},
                                       'finishReason': 'STOP', 'index': 0}],
                       'usageMetadata': usage, 'modelVersion': 'demo'})


def interactions(handler, spec, fmt):
    sse_headers(handler)
    sse_send(handler, {'event_type': 'step.start', 'index': 0,
                       'step': {'type': 'model_output'}})
    sse_send(handler, {'event_type': 'step.delta', 'index': 0,
                       'delta': {'type': 'text', 'text': spec['text']}})
    sse_send(handler, {'event_type': 'step.stop', 'index': 0})
    sse_send(handler, {'event_type': 'interaction.completed',
                       'interaction': {'id': 'int_1', 'status': 'completed'}})


def completion(handler, spec, fmt):
    inp, out = spec.get('usage', (0, 0))
    kind, thought = spec['kind'], spec.get('thought')
    calls = spec_calls(spec)
    usage = {'prompt_tokens': inp, 'completion_tokens': out, 'total_tokens': inp + out}
    if fmt == 'json':
        if kind == 'text':
            message = {'role': 'assistant', 'content': spec['text']}
        else:
            message = {
                'role': 'assistant', 'content': None,
                'tool_calls': [{
                    'id': call.get('call_id') or f'call-{index + 1}',
                    'type': 'function',
                    'function': {'name': call['name'],
                                 'arguments': json.dumps(call['args'], ensure_ascii=False)},
                } for index, call in enumerate(calls)],
            }
        if thought is not None:
            message['reasoning_content'] = thought
        send_json(handler, {
            'choices': [{'index': 0, 'message': message,
                         'finish_reason': 'stop' if kind == 'text' else 'tool_calls'}],
            'usage': usage,
        })
        return
    sse_headers(handler)

    def emit(delta, reason=None, include_usage=False):
        event = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
        if include_usage:
            event['usage'] = usage
        sse_send(handler, event)

    if thought is not None:
        emit({'role': 'assistant', 'reasoning_content': thought})
    if kind == 'text':
        emit({'content': spec['text']})
        emit({}, 'stop', include_usage=True)
    else:
        for index, call in enumerate(calls):
            args = json.dumps(call['args'], ensure_ascii=False)
            cut = len(args) // 2
            emit({'tool_calls': [{
                'index': index, 'type': 'function',
                'id': call.get('call_id') or f'call-{index + 1}',
                'function': {'name': call['name'], 'arguments': args[:cut]},
            }]})
            if kind == 'interrupt':
                return
            emit({'tool_calls': [{'index': index, 'function': {'arguments': args[cut:]}}]})
        emit({}, 'tool_calls', include_usage=True)
    handler.wfile.write(b'data: [DONE]\n\n')
    handler.wfile.flush()


ENCODERS = {
    'anthropic-messages': anthropic,
    'openai-responses': responses,
    'google-gemini': gemini,
    'google-interactions': interactions,
    'openai-completion': completion,
}
NATIVE_PROTOCOLS = ('anthropic-messages', 'openai-responses', 'google-gemini')


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        gateway = self.server.gateway
        length = int(self.headers.get('Content-Length') or 0)
        body = json.loads(self.rfile.read(length) or b'{}')
        with gateway.lock:
            gateway.requests.append({
                'path': self.path,
                'headers': {k.lower(): v for k, v in self.headers.items()},
                'body': body,
            })
            spec = gateway.script.pop(0)
            fmt = gateway.format
        try:
            ENCODERS[gateway.protocol](self, spec, fmt)
        except OSError:
            pass


class Gateway:
    def __init__(self, protocol):
        self.protocol = protocol
        self.requests, self.script = [], []
        self.format = 'sse'
        self.lock = threading.Lock()
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.gateway = self
        self.url = f'http://127.0.0.1:{self.server.server_port}/v1'
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def provider_config(url, protocol, key_env, effort):
    return {
        'protocol': protocol,
        'api_key_env': key_env,
        'base_url': url,
        'model_metadata': {'demo': {
            'max_output_tokens': 4096,
            'supports_tool_use': True,
            'reasoning_efforts': {'high': effort},
        }},
    }


class Harness:
    def __init__(self, tmp, gateway=None, protocol=None, effort=None, *, settings=None, providers=None, env=None):
        self.root = Path(tmp) / 'project'
        self.profile = Path(tmp) / 'profile'
        self.profile.mkdir(mode=0o700)
        self.root.mkdir()
        (self.root / 'notes.txt').write_text('fixture-content\n')
        self.env = {'HOME': tmp, 'XH_HOME': str(self.profile), 'TEST_TOKEN': TOKEN,
                    'LANG': 'C.UTF-8', 'TERM': 'xterm-256color'}
        if env:
            self.env.update(env)
        if settings is None:
            settings = {'provider': 'test', 'model': 'demo', 'effort': 'high', 'mode': 'read'}
        (self.profile / 'settings.json').write_text(json.dumps(settings))
        if providers is None:
            providers = {'test': provider_config(gateway.url, protocol, 'TEST_TOKEN', effort)}
        path = self.profile / 'models.json'
        path.write_text(json.dumps({'providers': providers}))
        path.chmod(0o600)

    def ask(self, *args, success=True):
        result = subprocess.run([BINARY, 'ask', *args, '--json'], cwd=self.root, env=self.env,
                                capture_output=True, timeout=20)
        assert (result.returncode == 0) == success, (result.stdout, result.stderr)
        return json.loads(result.stdout or result.stderr)

    def stop(self):
        status = subprocess.run([BINARY, 'server', 'status', '--json'], cwd=self.root, env=self.env,
                                capture_output=True, timeout=10)
        state = json.loads(status.stdout or b'{}') if status.returncode == 0 else {}
        if state.get('running'):
            if state.get('busy'):
                try:
                    os.kill(state['pid'], signal.SIGTERM)
                except ProcessLookupError:
                    pass
            else:
                subprocess.run([BINARY, 'server', 'stop', '--json'], cwd=self.root, env=self.env,
                               capture_output=True, timeout=10)


def tool_names(protocol, body):
    if protocol == 'anthropic-messages':
        return [tool['name'] for tool in body.get('tools', [])]
    if protocol in ('openai-responses', 'google-interactions'):
        return [tool['name'] for tool in body.get('tools', []) if tool.get('type') == 'function']
    return [decl['name'] for tool in body.get('tools', [])
            for decl in tool.get('functionDeclarations', [])]


def check_request(protocol, request, effort, token=TOKEN, expected=READ_TOOLS):
    headers, body = request['headers'], request['body']
    if protocol != 'google-gemini':
        assert body['model'] == 'demo'
    else:
        assert 'model' not in body
    if protocol == 'anthropic-messages':
        assert request['path'] == '/v1/messages'
        assert headers.get('x-api-key') == token
        assert headers.get('anthropic-version') == '2023-06-01'
        assert body['stream'] is True and body['max_tokens'] == 4096
        assert body.get('thinking') == effort['thinking']
    elif protocol == 'openai-responses':
        assert request['path'] == '/v1/responses'
        assert headers.get('authorization') == f'Bearer {token}'
        assert body['stream'] is True and body['max_output_tokens'] == 4096
        assert body.get('reasoning') == effort['reasoning']
        assert all(tool['strict'] is False for tool in body['tools'])
    else:
        assert request['path'] == '/v1/models/demo:streamGenerateContent?alt=sse'
        assert headers.get('x-goog-api-key') == token
        config = body['generationConfig']
        assert config.get('maxOutputTokens') == 4096
        assert config == {**effort['generationConfig'], 'maxOutputTokens': 4096}
        declarations = [decl for tool in body.get('tools', []) for decl in tool.get('functionDeclarations', [])]
        assert declarations and all(isinstance(decl.get('parametersJsonSchema'), dict)
                                    and 'parameters' not in decl for decl in declarations), declarations
        read = next(decl for decl in declarations if decl['name'] == 'read')['parametersJsonSchema']
        assert read.get('type') == 'object' and read.get('additionalProperties') is False, read
        assert 'path' in read.get('properties', {}), read
    if protocol != 'google-gemini':
        assert body['temperature'] == effort['temperature']
    assert set(tool_names(protocol, body)) == expected, tool_names(protocol, body)


def check_echo(protocol, body, signature, thought):
    if protocol == 'anthropic-messages':
        blocks = [block for message in body['messages'] if message['role'] == 'assistant'
                  for block in message['content'] if isinstance(block, dict)]
        thinking = next((block for block in blocks if block.get('type') == 'thinking'), None)
        assert thinking and thinking.get('thinking') == thought and thinking.get('signature') == signature, thinking
        assert any(block.get('type') == 'tool_use' and block.get('name') == 'read' for block in blocks), blocks
    elif protocol == 'openai-responses':
        items = body['input'] if isinstance(body['input'], list) else []
        reasoning = next((item for item in items if isinstance(item, dict) and item.get('type') == 'reasoning'), None)
        assert reasoning and reasoning.get('id') == 'rs_1'
        assert reasoning.get('encrypted_content') == signature, reasoning
        assert thought in json.dumps(items, ensure_ascii=False), items
        call = next((item for item in items if isinstance(item, dict) and item.get('type') == 'function_call'), None)
        assert call and call.get('call_id') == CALL_IDS[protocol] and call.get('name') == 'read', call
    else:
        model = [content for content in body['contents'] if content.get('role') == 'model']
        parts = [part for content in model for part in content['parts']]
        assert any(part.get('thought') is True and part.get('text') == thought for part in parts), parts
        assert any(part.get('thoughtSignature') == signature for part in parts), parts
        assert any(part.get('thoughtSignature') == signature + '-call' for part in parts), parts
        assert any('functionCall' in part and part['functionCall'].get('name') == 'read' for part in parts), parts


def check_tool_result(protocol, body):
    if protocol == 'anthropic-messages':
        found = any(block.get('type') == 'tool_result'
                    and block.get('tool_use_id') == CALL_IDS[protocol]
                    and 'fixture-content' in json.dumps(block, ensure_ascii=False)
                    for message in body['messages'] if isinstance(message.get('content'), list)
                    for block in message['content'] if isinstance(block, dict))
        assert found, body['messages']
    elif protocol == 'openai-responses':
        items = body['input']
        output = next((item for item in items if isinstance(item, dict)
                       and item.get('type') == 'function_call_output'
                       and item.get('call_id') == CALL_IDS[protocol]), None)
        assert output and 'fixture-content' in json.dumps(output, ensure_ascii=False), output
    else:
        found = any(response.get('name') == 'read'
                    and 'fixture-content' in json.dumps(response, ensure_ascii=False)
                    for content in body['contents'] for part in content.get('parts', [])
                    for response in [part.get('functionResponse')] if isinstance(response, dict))
        assert found, body['contents']


def assert_replayed_calls(actual, expected):
    assert len(actual) == len(expected), (len(actual), len(expected))
    for index, ((name, args), (want_name, want_args)) in enumerate(zip(actual, expected)):
        assert name == want_name and args == want_args, f'replayed call {index} differs'


def assert_replay(protocol, body, calls, signature, thought):
    expected = [(call['name'], call['args']) for call in calls]
    if protocol == 'anthropic-messages':
        blocks = [block for message in body.get('messages', []) if message.get('role') == 'assistant'
                  for block in message.get('content', []) if isinstance(block, dict)]
        assert_replayed_calls(
            [(block.get('name'), block.get('input')) for block in blocks
             if block.get('type') == 'tool_use'],
            expected,
        )
        thinking = next((block for block in blocks if block.get('type') == 'thinking'), None)
        assert thinking and thinking.get('thinking') == thought, 'anthropic thinking replay mismatch'
        assert thinking.get('signature') == signature, 'anthropic thinking signature mismatch'
    elif protocol == 'openai-responses':
        items = body.get('input') if isinstance(body.get('input'), list) else []
        calls_seen = []
        for item in items:
            if isinstance(item, dict) and item.get('type') == 'function_call':
                calls_seen.append((item.get('name'), json.loads(item.get('arguments', 'null'))))
        assert_replayed_calls(calls_seen, expected)
        reasoning = next((item for item in items
                          if isinstance(item, dict) and item.get('type') == 'reasoning'), None)
        assert reasoning and reasoning.get('encrypted_content') == signature, \
            'responses reasoning signature mismatch'
        assert thought in json.dumps(reasoning, ensure_ascii=False), 'responses reasoning replay mismatch'
    elif protocol == 'google-gemini':
        parts = [part for content in body.get('contents', []) if content.get('role') == 'model'
                 for part in content.get('parts', []) if isinstance(part, dict)]
        assert_replayed_calls(
            [(part['functionCall'].get('name'), part['functionCall'].get('args'))
             for part in parts if isinstance(part.get('functionCall'), dict)],
            expected,
        )
        thinking = next((part for part in parts if part.get('thought') is True), None)
        assert thinking and thinking.get('text') == thought, 'gemini thinking replay mismatch'
        assert thinking.get('thoughtSignature') == signature, 'gemini thinking signature mismatch'
        call_parts = [part for part in parts if isinstance(part.get('functionCall'), dict)]
        assert call_parts and all(part.get('thoughtSignature', '').startswith(signature)
                                  for part in call_parts), 'gemini function signature mismatch'
    else:
        assistant = [message for message in body.get('messages', [])
                     if message.get('role') == 'assistant' and message.get('tool_calls')]
        assert len(assistant) == 1, len(assistant)
        assert_replayed_calls(
            [(call['function']['name'], json.loads(call['function']['arguments']))
             for call in assistant[0]['tool_calls']],
            expected,
        )
        assert assistant[0].get('reasoning_content') == thought, 'completion reasoning replay mismatch'


def check_large_write(h, gateway, protocol, effort):
    gateway.requests.clear()
    gateway.format = 'sse'
    content = 'row\n' * (18 * 1024)
    args = {'path': 'large-write.txt', 'content': content}
    assert len(json.dumps(args, ensure_ascii=False)) > 64 * 1024
    signature, thought = 'sig-large', 'large-thought'
    gateway.script = [
        {'kind': 'tool', 'call_id': CALL_IDS.get(protocol) or 'call-large-1',
         'item_id': 'fc_large', 'name': 'write', 'args': args,
         'thought': thought, 'signature': signature, 'usage': (100, 10)},
        {'kind': 'text', 'text': 'large-write-done', 'thought': 'after-large',
         'signature': 'sig-after-large', 'usage': (120, 15)},
    ]
    reply = h.ask('--mode', 'edit', 'write a large file')
    assert reply['turn']['status'] == 'completed' and reply['turn']['output'] == 'large-write-done', reply
    assert [(step['name'], step['status']) for step in reply['turn'].get('tools', [])] == [('write', 'done')]
    assert (h.root / 'large-write.txt').read_text() == content
    assert len(gateway.requests) == 2
    if protocol == 'openai-completion':
        first = gateway.requests[0]
        assert first['path'] == '/v1/chat/completions' and first['body']['stream'] is True
        assert first['body']['model'] == 'demo'
        assert first['body'].get('reasoning_effort') == 'high'
    else:
        for request in gateway.requests:
            check_request(protocol, request, effort, expected=EDIT_TOOLS)
    assert_replay(protocol, gateway.requests[1]['body'], [{'name': 'write', 'args': args}], signature, thought)
    assert thought not in json.dumps(reply, ensure_ascii=False)
    assert signature not in json.dumps(reply, ensure_ascii=False)


def check_oversized_batch(h, gateway, protocol, effort, fmt='sse'):
    gateway.requests.clear()
    gateway.format = fmt
    paths = [f'oversized/file-{index}.txt' for index in range(5)]
    content = 'x' * (900 * 1024)
    calls = [{'name': 'write', 'args': {'path': path, 'content': content}} for path in paths]
    total = sum(len(json.dumps(call['args'], ensure_ascii=False)) for call in calls)
    assert total > 4 * 1024 * 1024
    gateway.script = [{'kind': 'calls', 'calls': calls,
                       'thought': 'too-large-thought', 'signature': 'sig-too-large',
                       'usage': (100, 10)}]
    failed = h.ask('--mode', 'edit', 'write oversized batch', success=False)
    turn = failed['turn']
    assert turn['status'] == 'interrupted', turn
    error = turn.get('error') or ''
    if protocol == 'openai-responses' and fmt == 'sse':
        # Deltas, arguments.done, output_item.done and response.completed each
        # carry a full copy, reaching the stream ceiling before batch admission.
        assert 'Model stream exceeded limit' in error, error
    else:
        assert 'split' in error and '4 MiB' in error, error
    assert not turn.get('tools'), turn.get('tools')
    for path in paths:
        assert not (h.root / path).exists(), path
    assert not (h.root / 'oversized').exists(), 'oversized batch touched the workspace'
    assert len(gateway.requests) == 1
    if protocol != 'openai-completion':
        check_request(protocol, gateway.requests[0], effort, expected=EDIT_TOOLS)


def check_anthropic_write_batch(h, gateway, effort):
    gateway.requests.clear()
    gateway.format = 'sse'
    content = 'x' * (62 * 1024)
    paths = [f'batch/file-{index:02d}.txt' for index in range(17)]
    calls = [{'call_id': f'toolu_batch_{index}', 'name': 'write',
              'args': {'path': path, 'content': content}}
             for index, path in enumerate(paths)]
    signature, thought = 'sig-batch', 'batch-thought'
    gateway.script = [
        {'kind': 'calls', 'calls': calls, 'thought': thought,
         'signature': signature, 'usage': (100, 10)},
        {'kind': 'text', 'text': 'batch-done', 'thought': 'after-batch',
         'signature': 'sig-after-batch', 'usage': (120, 30)},
    ]
    reply = h.ask('--mode', 'edit', 'write the batch')
    assert reply['turn']['status'] == 'completed' and reply['turn']['output'] == 'batch-done', reply
    steps = reply['turn'].get('tools', [])
    assert [(step['name'], step['status']) for step in steps] == [('write', 'done')] * 17
    for path in paths:
        assert (h.root / path).read_text() == content, path
    assert len(gateway.requests) == 2
    for request in gateway.requests:
        check_request('anthropic-messages', request, effort, expected=EDIT_TOOLS)
    second = gateway.requests[1]['body']
    assert_replay('anthropic-messages', second, calls, signature, thought)
    blocks = [block for message in second['messages'] if message['role'] == 'assistant'
              for block in message['content'] if isinstance(block, dict)]
    assert [block.get('id') for block in blocks if block.get('type') == 'tool_use'] == \
        [call['call_id'] for call in calls]
    assert len(json.dumps(second['messages'], ensure_ascii=False)) > 1024 * 1024
    assert signature not in json.dumps(reply, ensure_ascii=False)
    assert thought not in json.dumps(reply, ensure_ascii=False)


def check_compaction(h, gateway, sid):
    from models import request
    gateway.script = [{'kind': 'text', 'text': text, 'signature': SIGNATURE,
                       'thought': PRIVATE, 'usage': (22, 9)}
                      for text in ('second', 'third', 'compact-marker', 'resumed')]
    for prompt in ('question-2', 'question-3'):
        h.ask('--session', sid, prompt)
    assert request(h, op='compact', session=sid)['type'] == 'compaction'
    # An ordinary turn submitted during compaction waits for the summary.
    assert h.ask('--session', sid, 'continue')['turn']['output'] == 'resumed'
    compact, resumed = [r['body'] for r in gateway.requests[-2:]]
    assert 'tools' not in compact and 'use tool' in str(compact) and 'question-3' not in str(compact)
    history = json.dumps(resumed)
    assert 'compact-marker' in history and 'question-2' in history and 'use tool' not in history
    assert SIGNATURE not in history and PRIVATE not in history
    if gateway.protocol == 'anthropic-messages':
        assert resumed['messages'][0]['role'] == 'user'
    if gateway.protocol == 'google-gemini':
        assert resumed['contents'][0]['role'] == 'user'


def check_file_operations(h, gateway, effort):
    gateway.requests.clear()
    gateway.format = 'sse'
    calls = [
        ('write', {'path': 'app/main.txt', 'content': 'x\ny\nx\n'}),
        ('glob', {'pattern': 'app/**/*.txt'}),
        ('grep', {'pattern': 'y', 'path': 'app', 'include': '*.txt'}),
        ('edit', {'path': 'app/main.txt', 'edits': [
            {'old_string': 'x', 'new_string': '改', 'replace_all': True},
            {'old_string': 'y', 'new_string': 'done'},
        ]}),
    ]
    gateway.script = [dict(kind='tool', call_id=f'call-{i}', item_id=f'fc_{i}', name=name,
                           args=args, signature=f'sig-{i}')
                      for i, (name, args) in enumerate(calls)]
    gateway.script.append(dict(kind='text', text='updated', signature='sig-end'))
    reply = h.ask('--mode', 'edit', 'update file')
    assert [(s['name'], s['status']) for s in reply['turn']['tools']] == [(k, 'done') for k, _ in calls]
    assert (h.root / 'app/main.txt').read_text() == '改\ndone\n改\n'
    assert 'app/main.txt:2:y' in json.dumps(gateway.requests[-1]['body'])
    assert len(gateway.requests) == len(calls) + 1
    for request in gateway.requests:
        check_request(gateway.protocol, request, effort, expected=EDIT_TOOLS)


def check(protocol):
    effort = EFFORTS[protocol]
    call_id = CALL_IDS[protocol]
    gateway = Gateway(protocol)
    try:
        with tempfile.TemporaryDirectory(prefix=f'xh-{protocol}-') as tmp:
            h = Harness(tmp, gateway, protocol, effort)
            try:
                gateway.format = 'sse'
                gateway.script = [
                    {'kind': 'tool', 'call_id': call_id, 'item_id': 'fc_1', 'name': 'read',
                     'args': {'path': 'notes.txt'}, 'thought': PRIVATE, 'signature': SIGNATURE,
                     'usage': (100, 10)},
                    {'kind': 'text', 'text': 'done', 'thought': 'second-thought',
                     'signature': 'sig-second', 'usage': (120, 30)},
                ]
                reply = h.ask('use tool')
                assert reply['turn']['status'] == 'completed' and reply['turn']['output'] == 'done'
                assert reply['turn']['context_tokens'] == 150
                stats = reply['turn']['stats']
                assert stats['requests'] == stats['usage_reports'] == 2 and stats['tokens'] == 260, stats
                assert stats['tools'] == {'read': 1} and not stats['failed_requests']
                assert [step['name'] for step in reply['turn']['tools']] == ['read']
                assert reply['turn']['tools'][0]['status'] == 'done'
                assert len(gateway.requests) == 2
                for request in gateway.requests:
                    check_request(protocol, request, effort)
                check_echo(protocol, gateway.requests[1]['body'], SIGNATURE, PRIVATE)
                check_tool_result(protocol, gateway.requests[1]['body'])
                assert PRIVATE not in json.dumps(reply, ensure_ascii=False)
                assert SIGNATURE not in json.dumps(reply, ensure_ascii=False)
                check_compaction(h, gateway, reply['session'])

                gateway.requests.clear()
                gateway.format = 'json'
                gateway.script = [
                    {'kind': 'text', 'text': 'plain JSON', 'thought': PRIVATE,
                     'signature': 'sig-json', 'usage': (40, 10)},
                ]
                reply = h.ask('json please')
                assert reply['turn']['status'] == 'completed' and reply['turn']['output'] == 'plain JSON'
                assert reply['turn']['context_tokens'] == 50 and not reply['turn'].get('tools')
                stats = reply['turn']['stats']
                assert stats['requests'] == stats['usage_reports'] == 1 and stats['tokens'] == 50, stats
                assert len(gateway.requests) == 1
                check_request(protocol, gateway.requests[0], effort)
                assert PRIVATE not in json.dumps(reply, ensure_ascii=False)

                check_file_operations(h, gateway, effort)
                gateway.requests.clear()
                (h.root / 'blocked.txt').write_text('before')
                gateway.script = [
                    {'kind': 'interrupt', 'call_id': call_id, 'item_id': 'fc_cut', 'name': 'edit',
                     'args': {'path': 'blocked.txt', 'old_string': 'before', 'new_string': 'bad'},
                     'thought': PRIVATE, 'signature': 'sig-cut'},
                ]
                result = h.ask('--mode', 'edit', 'cut', success=False)
                turn = result['turn']
                assert turn['status'] == 'interrupted' and not turn.get('tools'), turn
                assert (h.root / 'blocked.txt').read_text() == 'before'
                assert len(gateway.requests) == 1
                check_request(protocol, gateway.requests[0], effort, expected=EDIT_TOOLS)
                assert {'edit', 'write'} <= set(tool_names(protocol, gateway.requests[0]['body']))

                check_large_write(h, gateway, protocol, effort)
                check_oversized_batch(h, gateway, protocol, effort)
                if protocol == 'openai-responses':
                    check_oversized_batch(h, gateway, protocol, effort, fmt='json')
                if protocol == 'anthropic-messages':
                    check_anthropic_write_batch(h, gateway, effort)
            finally:
                h.stop()
        print(f'PASS: {protocol} URL, auth, tools, usage, thinking/signature, JSON, SSE, interruption, '
              'large write, write batch limits')
    finally:
        gateway.close()


def check_cross_protocol():
    parent = Gateway('openai-responses')
    child = Gateway('google-gemini')
    try:
        with tempfile.TemporaryDirectory(prefix='xh-protocols-cross-') as tmp:
            providers = {
                'parent': provider_config(parent.url, 'openai-responses', 'PARENT_TOKEN',
                                          EFFORTS['openai-responses']),
                'child': provider_config(child.url, 'google-gemini', 'CHILD_TOKEN',
                                         EFFORTS['google-gemini']),
            }
            settings = {'provider': 'parent', 'model': 'demo', 'effort': 'high', 'mode': 'read',
                        'subagent': {'provider': 'child', 'model': 'demo', 'effort': 'high'}}
            h = Harness(tmp, settings=settings, providers=providers,
                        env={'PARENT_TOKEN': PARENT_TOKEN, 'CHILD_TOKEN': CHILD_TOKEN})
            try:
                parent.format = 'sse'
                parent.script = [
                    {'kind': 'tool', 'call_id': 'call_parent_1', 'item_id': 'fc_parent_1',
                     'name': 'subagent', 'args': {'task': 'child-task-marker'},
                     'thought': PARENT_THOUGHT, 'signature': PARENT_SIGNATURE, 'usage': (100, 10)},
                    {'kind': 'text', 'text': 'parent-done', 'thought': 'parent-thought-2',
                     'signature': 'sig-parent-2', 'usage': (120, 30)},
                ]
                child.format = 'sse'
                child.script = [
                    {'kind': 'text', 'text': 'child-report-marker', 'thought': CHILD_THOUGHT,
                     'signature': CHILD_SIGNATURE, 'usage': (50, 5)},
                ]
                reply = h.ask('delegate cross protocol')
                assert reply['turn']['status'] == 'completed' and reply['turn']['output'] == 'parent-done'
                assert reply['turn']['context_tokens'] == 150
                assert [step['name'] for step in reply['turn']['tools']] == ['subagent']
                assert reply['turn']['tools'][0]['status'] == 'done'
                assert len(parent.requests) == 2 and len(child.requests) == 1
                first, second = parent.requests
                worker = child.requests[0]
                check_request('openai-responses', first, EFFORTS['openai-responses'], PARENT_TOKEN)
                check_request('openai-responses', second, EFFORTS['openai-responses'], PARENT_TOKEN)
                check_request('google-gemini', worker, EFFORTS['google-gemini'], CHILD_TOKEN)
                worker_blob = json.dumps(worker, ensure_ascii=False)
                assert 'child-task-marker' in worker_blob
                assert PARENT_THOUGHT not in worker_blob and PARENT_SIGNATURE not in worker_blob
                assert PARENT_TOKEN not in worker_blob
                second_blob = json.dumps(second, ensure_ascii=False)
                parent_blob = json.dumps(parent.requests, ensure_ascii=False)
                assert 'child-report-marker' in second_blob
                assert PARENT_SIGNATURE in second_blob
                assert CHILD_THOUGHT not in parent_blob and CHILD_SIGNATURE not in parent_blob
                assert CHILD_TOKEN not in parent_blob
                assert PARENT_TOKEN not in json.dumps(child.requests, ensure_ascii=False)
                assert PARENT_SIGNATURE not in json.dumps(reply, ensure_ascii=False)
                assert CHILD_SIGNATURE not in json.dumps(reply, ensure_ascii=False)
            finally:
                h.stop()
        print('PASS: cross-protocol Responses parent + Gemini child task, reasoning and credential isolation')
    finally:
        child.close()
        parent.close()


def check_interactions():
    protocol = 'google-interactions'
    effort = EFFORTS[protocol]
    gateway = Gateway(protocol)
    try:
        with tempfile.TemporaryDirectory(prefix=f'xh-{protocol}-') as tmp:
            h = Harness(tmp, gateway, protocol, effort)
            try:
                gateway.script = [{'kind': 'text', 'text': 'interactions-done'}]
                reply = h.ask('inspect notes')
                assert reply['turn']['status'] == 'completed' and reply['turn']['output'] == 'interactions-done'
                assert len(gateway.requests) == 1
                request = gateway.requests[0]
                headers, body = request['headers'], request['body']
                assert request['path'] == '/v1/interactions:createPerUserQuota'
                assert headers.get('authorization') == f'Bearer {TOKEN}'
                assert body['model'] == 'demo' and body['store'] is False and body['stream'] is True
                assert body['input'][0]['type'] == 'user_input'
                assert body['input'][0]['content'][0] == {'type': 'text', 'text': 'inspect notes'}
                assert set(tool_names(protocol, body)) == READ_TOOLS, tool_names(protocol, body)
                assert all(tool['type'] == 'function' and isinstance(tool.get('parameters'), dict)
                           for tool in body['tools'])
                assert body['generation_config'] == {
                    **effort['generation_config'], 'max_output_tokens': 4096, 'tool_choice': 'auto'}
            finally:
                h.stop()
        print('PASS: google-interactions path, auth, messages, tools, stream, generation_config merge')
    finally:
        gateway.close()


def check_completion_writes():
    protocol = 'openai-completion'
    effort = EFFORTS[protocol]
    gateway = Gateway(protocol)
    try:
        with tempfile.TemporaryDirectory(prefix=f'xh-{protocol}-') as tmp:
            h = Harness(tmp, gateway, protocol, effort)
            try:
                check_large_write(h, gateway, protocol, effort)
                check_oversized_batch(h, gateway, protocol, effort)
            finally:
                h.stop()
        print('PASS: openai-completion large write and oversized batch rejection')
    finally:
        gateway.close()


if __name__ == '__main__':
    for name in NATIVE_PROTOCOLS:
        check(name)
    check_interactions()
    check_completion_writes()
    check_cross_protocol()
