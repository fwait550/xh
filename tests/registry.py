"""Exercise the local model registry and connection selection through a stub."""
import contextlib
import json
import tempfile
import threading
from http.server import ThreadingHTTPServer

from terminal import Terminal
from tools import READ_TOOLS, Handler as BaseHandler, Harness as BaseHarness, ModelTraffic, can_delegate, delegate, names

MODEL, MINI, LAB, OTHER = 'demo/solver', 'mini', 'lab', 'other'
SOLVER = {'context_window': 10000, 'max_output_tokens': 2048, 'supports_tool_use': True,
          'reasoning_efforts': {'high': {'reasoning_effort': 'strong', 'temperature': 0.2}}}
MINI_META = {'supports_tool_use': False,
             'reasoning_efforts': {'low': {'reasoning_effort': 'small', 'top_p': 0.9}}}


class Handler(BaseHandler):
    def do_GET(self):
        assert self.path == '/v1/models'
        body = json.dumps({'data': self.server.app.catalog}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        self.server.app.meta.append({'path': self.path, 'auth': self.headers.get('Authorization')})
        super().do_POST()


class Harness(BaseHarness):
    def __init__(self, tmp):
        super().__init__(tmp)
        self.meta = []
        self.server.server_close()
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.app = self
        self.url = f'http://127.0.0.1:{self.server.server_port}/v1'


class Gateway(ModelTraffic):
    def __init__(self, models):
        super().__init__()
        self.models, self.meta = set(models), []
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.app = self
        self.url = f'http://127.0.0.1:{self.server.server_port}/v1'
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.release.set(); self.server.shutdown(); self.server.server_close()


def connection(url, metadata, key=None, protocol=None):
    return {'base_url': url, 'model_metadata': metadata,
            **({'api_key_env': key} if key else {}),
            **({'protocol': protocol} if protocol else {})}


def configure(h, settings, providers, models):
    h.config, h.providers = settings, providers
    h.models = set(models)
    h.save()


def delegate_script(parent, workers, task, final='done'):
    def respond(body):
        if not can_delegate(body):
            workers.append(body)
            return 'worker-report'
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='worker', message=task)]
        if len(parent) == 2:
            return [delegate(action='wait', name='worker')]
        return final
    return respond


def check_example(h):
    configure(h, {'provider': LAB, 'model': MODEL, 'effort': 'high', 'mode': 'read',
                  'subagent': {'provider': LAB, 'model': MINI, 'effort': 'low'}},
              {LAB: connection(h.url, {MODEL: SOLVER, MINI: MINI_META})}, {MODEL, MINI})
    parent, workers = [], []
    h.script = delegate_script(parent, workers, 'task')
    assert h.run('ask', 'example task')['turn']['output'] == 'done'
    assert len(parent) == 3 and len(workers) == 1
    first = parent[0]
    assert first['model'] == MODEL and first.get('reasoning_effort') == 'strong'
    assert first.get('max_completion_tokens') == 2048 and 'max_tokens' not in first
    assert names(first) == READ_TOOLS and all(m['auth'] is None for m in h.meta)
    for request in parent:
        assert request['temperature'] == 0.2 and 'top_p' not in request
    worker = workers[0]
    assert worker['model'] == MINI and worker.get('reasoning_effort') == 'small'
    assert worker['top_p'] == 0.9 and 'temperature' not in worker
    assert not worker.get('tools') and not can_delegate(worker)


def check_inherit(h):
    configure(h, {'provider': LAB, 'model': MODEL, 'effort': 'high', 'mode': 'read'},
              {LAB: connection(h.url, {MODEL: SOLVER})}, {MODEL})
    parent, workers = [], []
    h.script = delegate_script(parent, workers, 'task')
    assert h.run('ask', 'inherit task')['turn']['output'] == 'done'
    assert len(workers) == 1 and workers[0]['model'] == MODEL
    assert workers[0].get('reasoning_effort') == 'strong' and names(workers[0]) == READ_TOOLS


def check_other_worker_default(h):
    remote = Gateway({MINI})
    try:
        alt = dict(connection(remote.url, {'aaa': {}, MINI: dict(MINI_META, default_effort='low')}), default_model=MINI)
        # Incomplete subagent settings (provider without model/effort) must fail without fallback.
        configure(h, {'provider': LAB, 'model': MODEL, 'mode': 'read', 'effort': 'high',
                      'subagent': {'provider': OTHER}},
                  {LAB: connection(h.url, {MODEL: SOLVER}), OTHER: alt}, {MODEL})
        bad = h.run('doctor', 'models', success=False)
        assert 'missing model' in json.dumps(bad).lower(), bad
        configure(h, {'provider': LAB, 'model': MODEL, 'mode': 'read', 'effort': 'high',
                      'subagent': {'provider': OTHER, 'model': MINI, 'effort': 'low'}},
                  {LAB: connection(h.url, {MODEL: SOLVER}), OTHER: alt}, {MODEL})
        assert h.run('doctor', 'models')['ok']
        remote.script = ['remote worker answer']
        reply = h.run('ask', '/agent reader use the other connection')
        assert 'remote worker answer' in reply['turn']['output'] and not h.requests
        child, = remote.requests
        assert (child['model'], child['reasoning_effort']) == (MINI, 'small')
    finally:
        remote.close()


def check_discovered_efforts(h):
    h.catalog = [{'id': MODEL, 'reasoning_levels': ['careful', 'quick']},
                 {'id': MINI, 'supported_reasoning_levels': [{'effort': 'tiny'}]}]
    configure(h, {'provider': LAB, 'model': MODEL, 'effort': 'careful',
                  'subagent': {'provider': LAB, 'model': MINI, 'effort': 'tiny'}},
              {LAB: dict(connection(h.url, {}), fetch_models=True)}, {MODEL, MINI})
    h.run('models', 'refresh', '--provider', LAB)
    parent, workers = [], []
    h.script = delegate_script(parent, workers, 'task')
    assert h.run('ask', 'catalog task')['turn']['output'] == 'done'
    assert [r['reasoning_effort'] for r in parent] == ['careful'] * 3
    assert [(r['model'], r['reasoning_effort']) for r in workers] == [(MINI, 'tiny')]


def check_provider_restart(h):
    other = Gateway({MODEL})
    try:
        h.env.update(LAB_KEY='lab-key', OTHER_KEY='other-key')
        lab = connection(h.url, {MODEL: {'reasoning_efforts': {'high': {'reasoning_effort': 'lab-strong'}}}},
                         key='LAB_KEY')
        alt = connection(other.url, {MODEL: {'reasoning_efforts': {'high': {'reasoning_effort': 'other-strong'}}}},
                         key='OTHER_KEY', protocol='openai-completion')
        settings = {'provider': LAB, 'model': MODEL, 'effort': 'high', 'mode': 'read',
                    'subagent': {'provider': OTHER, 'model': MODEL, 'effort': 'high'}}
        configure(h, settings, {LAB: lab, OTHER: alt}, {MODEL})
        parent, workers = [], []
        h.script = delegate_script(parent, workers, 'task')
        other.script = ['worker-report']
        reply = h.run('ask', 'provider task')
        sid = reply['session']
        assert reply['turn']['output'] == 'done' and len(other.requests) == 1
        assert parent[0]['model'] == MODEL and parent[0].get('reasoning_effort') == 'lab-strong'
        worker = other.requests[0]
        assert worker['model'] == MODEL and worker.get('reasoning_effort') == 'other-strong'
        assert len(h.meta) == len(parent) == 3 and len(other.meta) == 1
        assert all(m['auth'] == 'Bearer lab-key' for m in h.meta) and all(
            m['auth'] == 'Bearer other-key' for m in other.meta)
        h.run('server', 'stop')
        parent.clear(); workers.clear(); h.requests.clear(); h.meta.clear()
        other.requests.clear(); other.meta.clear()
        h.script = delegate_script(parent, workers, 'follow', 'follow-done')
        other.script = ['follow-report']
        assert h.run('ask', '--session', sid, 'after restart')['turn']['output'] == 'follow-done'
        assert len(other.requests) == 1 and other.requests[0]['model'] == MODEL
        assert other.requests[0].get('reasoning_effort') == 'other-strong'
        h.requests.clear(); h.meta.clear(); other.requests.clear(); other.meta.clear()
        configure(h, {'provider': OTHER, 'model': MODEL, 'effort': 'high', 'mode': 'read'},
                  {LAB: lab, OTHER: alt}, {MODEL})
        result = h.run('ask', '--session', sid, 'before restart', success=False)
        assert 'server stop' in json.dumps(result).lower(), result
        h.run('server', 'stop')
        result = h.run('ask', '--session', sid, 'after switch', success=False)
        assert 'another provider' in json.dumps(result).lower(), result
        assert not other.requests and not h.requests
        assert len(h.run('history', sid)['turns']) == 2
        other.script = ['recovered answer']
        with contextlib.chdir(h.root):
            t = Terminal(h.env, 'attach', sid)
        try:
            t.wait('────', 'Select a model with /model')
            t.send(f'/model [{OTHER}] {MODEL}\r')
            t.wait(f'{OTHER} · {MODEL}', 'follow-done')
            t.send('/effort high\r')
            t.wait(f'{OTHER} · {MODEL} · high', 'follow-done')
            t.send('recovered\r')
            t.wait('recovered answer')
            t.detach()
        finally:
            t.close()
        assert [turn['prompt'] for turn in h.run('history', sid)['turns']] == [
            'provider task', 'after restart', 'recovered']
        assert not h.requests and len(other.requests) == 1
        assert other.requests[0]['model'] == MODEL
        assert other.requests[0].get('reasoning_effort') == 'other-strong'
        assert other.meta[-1]['auth'] == 'Bearer other-key'
        h.run('server', 'stop')
        other.requests.clear(); other.meta.clear()
        other.script = ['recovered after restart']
        assert h.run('ask', '--session', sid, 'continue')['turn']['output'] == 'recovered after restart'
        assert not h.requests and len(other.requests) == 1
        assert other.requests[0]['model'] == MODEL
        assert other.requests[0].get('reasoning_effort') == 'other-strong'
        other.requests.clear(); other.meta.clear()
        other.script = ['new connection']
        fresh = h.run('ask', 'new session')
        assert fresh['session'] != sid and fresh['turn']['output'] == 'new connection'
        assert len(other.requests) == 1 and other.requests[0]['model'] == MODEL
    finally:
        other.close()


def check_capabilities(h):
    from images import png_bytes
    meta = {MODEL: {'supports_vision': False}, MINI: MINI_META}
    conn = dict(connection(h.url, meta), send_tool_choice=False, stream_usage=False)
    configure(h, {'provider': LAB, 'model': MODEL}, {LAB: conn}, meta)
    (h.root / 'local.png').write_bytes(png_bytes((9, 8, 7)))
    h.script = [[('read', {'path': 'local.png'})]]
    rejected = h.run('ask', 'read an image', success=False)['turn']
    assert rejected['status'] == 'interrupted' and 'images' in rejected['error']
    first, = h.requests
    assert names(first) == READ_TOOLS
    assert 'tool_choice' not in first and 'stream_options' not in first
    assert 'image_url' not in json.dumps(first)

    h.run('server', 'stop')
    configure(h, {'provider': LAB, 'model': MINI, 'mode': 'full'}, {LAB: conn}, meta)
    h.script = [[('write', {'path': 'unwanted.txt', 'content': 'no'})]]
    rejected = h.run('ask', 'text only', success=False)['turn']
    assert rejected['status'] == 'interrupted' and not rejected.get('tools')
    assert not names(h.requests[-1]) and not (h.root / 'unwanted.txt').exists()

    h.run('server', 'stop')
    conn['model_metadata'][MINI] = {'reasoning_efforts': {'bad': {'model': MODEL}}}
    h.save()
    error = h.run('doctor', 'models', success=False)
    assert f'providers.{LAB}.model_metadata.{MINI}.reasoning_efforts.bad.model' in error['message']
    assert len(h.requests) == 2


def check_validation(h):
    level = 'probe'

    def rejected(protocol, entry, path):
        model = MINI if protocol.startswith('google-') else MODEL
        base = f'providers.{LAB}.model_metadata.{model}.reasoning_efforts.{level}'
        configure(h, {'provider': LAB, 'model': model, 'effort': level, 'mode': 'read'},
                  {LAB: connection(h.url, {model: {'reasoning_efforts': {level: entry}}},
                                   protocol=protocol)}, {model})
        result = h.run('ask', 'must be rejected', success=False)
        assert result.get('type') == 'error', result
        expected = f'{base}.{path}' if path else base
        assert expected in result.get('message', ''), (expected, result)
        assert not h.requests and not h.meta, (h.requests, h.meta)

    for entry in ('not-an-object', ['not-an-object'], 42, True, None):
        rejected('openai-completion', entry, '')
    cases = [
        ('openai-completion', {'model': 'other'}, 'model'),
        ('openai-completion', {'messages': []}, 'messages'),
        ('openai-completion', {'tools': []}, 'tools'),
        ('openai-completion', {'tool_choice': 'none'}, 'tool_choice'),
        ('openai-completion', {'stream': False}, 'stream'),
        ('openai-completion', {'stream_options': {'include_usage': False}}, 'stream_options'),
        ('openai-responses', {'input': []}, 'input'),
        ('google-interactions', {'generation_config': {'thinking_level': 'high', 'tool_choice': 'none'}},
         'generation_config.tool_choice'),
        ('google-gemini', {'toolConfig': {'functionCallingConfig': {'mode': 'NONE'}}},
         'toolConfig.functionCallingConfig.mode'),
    ]
    for value in (None, []):
        cases.append(('google-interactions', {'generation_config': value}, 'generation_config'))
        cases.append(('google-gemini', {'toolConfig': value}, 'toolConfig'))
    for protocol, entry, path in cases:
        rejected(protocol, entry, path)


def check_protocol(h):
    for bad in ('openai-chat-completions', 'openai-completions'):
        h.run('server', 'stop')
        configure(h, {'provider': LAB, 'model': MODEL, 'effort': 'high', 'mode': 'read'},
                  {LAB: connection(h.url, {MODEL: SOLVER}, protocol=bad)}, {MODEL})
        result = h.run('ask', 'rejected', success=False)
        assert result.get('type') == 'error' and 'protocol' in json.dumps(result).lower(), result
        assert not h.requests


def check_pty(h):
    other = Gateway({MODEL})
    try:
        configure(h, {'provider': LAB, 'model': MODEL, 'effort': 'high', 'mode': 'read'},
                  {LAB: connection(h.url, {MODEL: SOLVER}),
                   OTHER: connection(other.url, {MODEL: SOLVER})}, {MODEL})
        h.script = lambda body: {
            'original-private': 'localresponse', 'lab-again': 'lab-again-response',
        }[body['messages'][-1]['content']]
        other.script = lambda body: {
            'next': 'otherresponse', 'after-new': 'new-response',
            'other-again': 'other-again-response', 'new-again': 'new-again-response',
        }[body['messages'][-1]['content']]
        from empty import status_id
        with contextlib.chdir(h.root):
            t = Terminal(h.env)
        try:
            t.wait('lab · demo/solver')
            t.send('original-private\r')
            t.wait('localresponse')
            lab_sid = status_id(t)
            t.send(f'/model [{OTHER}] {MODEL}\r')
            t.wait('other · demo/solver', 'localresponse')
            same_sid = status_id(t)
            assert same_sid == lab_sid
            t.send('next\r')
            t.wait('otherresponse')
            t.send('/new\r')
            t.wait('New session started', 'other · demo/solver', absent=('otherresponse',))
            new_sid = status_id(t)
            assert new_sid != lab_sid
            t.send('after-new\r')
            t.wait('new-response')
            t.detach()
        finally:
            t.close()
        assert len(h.requests) == 1 and len(other.requests) == 2
        assert 'original-private' in str(other.requests[0]) and 'otherresponse' not in str(other.requests[1])
        assert {s['id'] for s in h.run('sessions')['sessions']} >= {lab_sid, new_sid}
        assert [t['prompt'] for t in h.run('history', lab_sid)['turns']] == ['original-private', 'next']
        assert [t['prompt'] for t in h.run('history', new_sid)['turns']] == ['after-new']
        h.run('server', 'stop')
        h.requests.clear(); h.meta.clear(); other.requests.clear(); other.meta.clear()
        assert h.run('ask', '--session', lab_sid, 'other-again')['turn']['output'] == 'other-again-response'
        assert h.run('ask', '--session', new_sid, 'new-again')['turn']['output'] == 'new-again-response'
        assert len(h.requests) == 0
        assert len(other.requests) == 2 and all(r['model'] == MODEL for r in other.requests)
        assert [t['prompt'] for t in h.run('history', lab_sid)['turns']] == ['original-private', 'next', 'other-again']
        assert [t['prompt'] for t in h.run('history', new_sid)['turns']] == ['after-new', 'new-again']
    finally:
        other.close()


if __name__ == '__main__':
    checks = [('example', check_example), ('inherit', check_inherit),
              ('other-worker-default', check_other_worker_default),
              ('discovered-efforts', check_discovered_efforts),
              ('provider', check_provider_restart), ('protocol', check_protocol),
              ('pty', check_pty), ('capabilities', check_capabilities),
              ('validation', check_validation)]
    for name, check in checks:
        with tempfile.TemporaryDirectory(prefix=f'xh-registry-{name}-') as tmp, Harness(tmp) as h:
            check(h)
    print('PASS: named connections, model selection, inheritance, credential isolation, tools and protocol')
