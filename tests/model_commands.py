"""Exercise provider and model catalog commands against a local stub."""
import json
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal import BINARY
from xh_ipc import stream

SOLVER = {'context_window': 10000, 'max_output_tokens': 2048,
          'supports_tool_use': True, 'supports_vision': False,
          'reasoning_efforts': {'high': {'reasoning_effort': 'strong'}}}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        app = self.server.app
        app.requests.append({
            'path': self.path,
            'authorization': self.headers.get('Authorization'),
            'goog': self.headers.get('x-goog-api-key'),
        })
        if not app.script:
            self.send_response(500)
            self.end_headers()
            return
        status, body = app.script.pop(0)
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_POST(self):
        app = self.server.app
        length = int(self.headers.get('Content-Length') or 0)
        body = json.loads(self.rfile.read(length) or b'{}')
        app.posts.append({
            'authorization': self.headers.get('Authorization'),
            'body': body,
        })
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        prompt = body['messages'][-1]['content']
        if app.hold == prompt:
            app.started.set()
            if not app.release.wait(10):
                return

        def emit(delta, reason=None):
            event = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
            self.wfile.write(b'data: ' + json.dumps(event).encode() + b'\n\n')

        try:
            emit({'content': f'answer:{prompt}'}, 'stop')
            self.wfile.write(b'data: [DONE]\n\n')
        except (BrokenPipeError, ConnectionResetError):
            pass


class Stub:
    def __init__(self):
        self.requests, self.script, self.posts = [], [], []
        self.hold = None
        self.started, self.release = threading.Event(), threading.Event()
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.app = self
        self.url = f'http://127.0.0.1:{self.server.server_port}/v1'
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.release.set()
        self.server.shutdown()
        self.server.server_close()


class Harness:
    def __init__(self, tmp):
        self.profile = Path(tmp) / 'profile'
        self.profile.mkdir(mode=0o700)
        self.env = dict(HOME=tmp, XH_HOME=str(self.profile), LANG='C.UTF-8')

    def write(self, name, value):
        (self.profile / name).write_text(json.dumps(value))

    def read(self, name):
        return json.loads((self.profile / name).read_text())

    def run(self, *args, success=True, env=None, as_json=True):
        command = [BINARY, *args, *(['--json'] if as_json else [])]
        result = subprocess.run(command, env={**self.env, **(env or {})},
                                capture_output=True, timeout=12)
        assert (result.returncode == 0) == success, (result.stdout, result.stderr)
        return json.loads(result.stdout or result.stderr) if as_json else result


def provider(url, protocol='openai-completion', key=None, fetch=False, metadata=None, only=False):
    value = {'protocol': protocol, 'base_url': url, 'fetch_models': fetch,
             'model_metadata': metadata or {}}
    if key:
        value['api_key_env'] = key
    if only:
        value['only_configured_models'] = True
    return value


def configure(h, settings, providers):
    h.write('settings.json', settings)
    h.write('models.json', {'providers': providers})


def check_providers(h, stub):
    configure(h, {'provider': 'lab', 'model': 'demo'}, {
        'lab': provider(stub.url, metadata={'demo': SOLVER}),
        'cloud': provider('https://example.org/v1', protocol='anthropic-messages', key='CLOUD_KEY', fetch=True),
        'gem': provider('https://example.org/v1/gemini', protocol='google-gemini'),
    })
    env = {'CLOUD_KEY': 'cloud-secret-value'}
    listed = h.run('providers', env=env)['providers']
    assert [p['id'] for p in listed] == ['cloud', 'gem', 'lab']
    assert {p['id']: p['protocol'] for p in listed} == {
        'cloud': 'anthropic-messages', 'gem': 'google-gemini', 'lab': 'openai-completion'}
    assert listed[0]['fetch_models'] is True and listed[2]['fetch_models'] is False
    assert listed[2]['base_url'] == stub.url
    assert 'cloud-secret-value' not in json.dumps(listed)
    assert not stub.requests
    text = h.run('providers', env=env, as_json=False).stdout.decode()
    assert 'lab' in text and 'openai-completion' in text and 'cloud-secret-value' not in text


def check_models_catalog(h, stub):
    lab = provider(stub.url, key='LAB_KEY', fetch=True,
                   metadata={'demo': SOLVER, 'manual': {'context_window': 4096}})
    other = provider('https://example.org/v1', metadata={'plain': {'supports_tool_use': False}})
    configure(h, {'provider': 'lab', 'model': 'demo'}, {'lab': lab, 'other': other})
    h.write('models-cache.json', {'other': {'identity': 'stale', 'models': ['hidden']}})
    env = {'LAB_KEY': 'lab-secret-value'}

    before = h.run('models', env=env)['models']
    assert not stub.requests
    entries = {(m['provider'], m['id']): m for m in before}
    assert set(entries) == {('lab', 'demo'), ('lab', 'manual'), ('other', 'plain')}
    demo = entries[('lab', 'demo')]
    assert demo['context_window'] == 10000 and demo['max_output_tokens'] == 2048
    assert demo['supports_tool_use'] is True and demo['supports_vision'] is False
    assert demo['reasoning_efforts'] == ['high']
    only = h.run('models', '--provider', 'lab', env=env)['models']
    assert {(m['provider'], m['id']) for m in only} == {('lab', 'demo'), ('lab', 'manual')}
    assert h.run('models', '--provider', 'missing', env=env, success=False)['type'] == 'error'
    assert not stub.requests

    stub.script = [(200, {'data': [{'id': 'demo'}, {'id': 'fetched'}, {'id': 'bad model'}]})]
    refreshed = h.run('models', 'refresh', '--provider', 'lab', env=env)
    assert refreshed == {'refreshed': [{'provider': 'lab', 'models': ['demo', 'fetched']}]}
    assert stub.requests == [{
        'path': '/v1/models', 'authorization': 'Bearer lab-secret-value', 'goog': None}]
    cache = h.read('models-cache.json')
    assert cache['other'] == {'identity': 'stale', 'models': ['hidden']}
    assert cache['lab']['models'] == ['demo', 'fetched'] and cache['lab']['identity']
    assert not list(h.profile.glob('*tmp*'))
    after = h.run('models', '--provider', 'lab', env=env)['models']
    assert after == [
        {'provider': 'lab', 'id': 'demo', 'context_window': 10000,
         'max_output_tokens': 2048, 'supports_tool_use': True,
         'supports_vision': False, 'reasoning_efforts': ['high']},
        {'provider': 'lab', 'id': 'fetched',
         'supports_tool_use': True, 'supports_vision': True},
        {'provider': 'lab', 'id': 'manual', 'context_window': 4096,
         'supports_tool_use': True, 'supports_vision': True},
    ]
    text = h.run('models', env=env, as_json=False).stdout.decode()
    assert 'lab  demo' in text and 'other  plain' in text

    changed = dict(lab, base_url=stub.url + '/alt')
    h.write('models.json', {'providers': {'lab': changed, 'other': other}})
    stale = h.run('models', '--provider', 'lab', env=env)['models']
    assert [m['id'] for m in stale] == ['demo', 'manual']

    configure(h, {'provider': 'lab', 'model': 'demo'}, {
        'lab': lab, 'other': other,
        'auto': provider(stub.url, key='AUTO_KEY', fetch=True),
        'gem': provider(stub.url + '/gem', protocol='google-gemini', key='GEM_KEY', fetch=True),
    })
    h.write('models-cache.json', {'other': {'identity': 'stale', 'models': ['hidden']}})
    stub.requests.clear()
    stub.script = [
        (200, {'data': [{'id': 'auto-model'}]}),
        (200, {'models': [{'name': 'models/gemini-2'}, {'name': 'models/bad id'}]}),
        (200, {'data': [{'id': 'lab-model'}, {'id': 'lab-model'}]}),
    ]
    all_env = {'LAB_KEY': 'lab-key', 'AUTO_KEY': 'auto-key', 'GEM_KEY': 'gem-key'}
    refreshed = h.run('models', 'refresh', env=all_env)
    assert refreshed['refreshed'] == [
        {'provider': 'auto', 'models': ['auto-model']},
        {'provider': 'gem', 'models': ['gemini-2']},
        {'provider': 'lab', 'models': ['lab-model']},
    ]
    assert [(r['path'], r['authorization'], r['goog']) for r in stub.requests] == [
        ('/v1/models', 'Bearer auto-key', None),
        ('/v1/gem/models', None, 'gem-key'),
        ('/v1/models', 'Bearer lab-key', None),
    ]
    cache = h.read('models-cache.json')
    assert cache['other'] == {'identity': 'stale', 'models': ['hidden']}
    assert set(cache) == {'auto', 'gem', 'lab', 'other'}

    # A failed multi-provider refresh must leave the whole previous snapshot intact.
    stub.script = [(200, {'data': [{'id': 'new-model'}]}), (503, {})]
    assert h.run('models', 'refresh', env=all_env, success=False)['type'] == 'error'
    assert h.read('models-cache.json') == cache
    assert len(stub.requests) == 5
    stub.requests.clear()
    disabled = h.run('models', 'refresh', '--provider', 'other', env=all_env, success=False)
    assert disabled['type'] == 'error' and 'fetch_models' in disabled['message']
    missing = h.run('models', 'refresh', '--provider', 'missing', env=all_env, success=False)
    assert missing['type'] == 'error'
    assert not stub.requests


def check_first_refresh(h, stub):
    lab = dict(provider(stub.url, fetch=True), default_model='from-catalog')
    configure(h, {'provider': 'lab'}, {'lab': lab})
    assert h.run('doctor', 'models', success=False)['type'] == 'error'
    assert not stub.requests
    stub.script = [(200, {'data': [{'id': 'from-catalog'}]})]
    h.run('models', 'refresh', '--provider', 'lab')
    assert h.run('doctor', 'models') == {'ok': True}
    assert len(stub.requests) == 1


def check_refresh_limits(h, stub):
    configure(h, {'provider': 'lab', 'model': 'demo'}, {
        'lab': provider(stub.url, key='LAB_KEY', fetch=True, metadata={'demo': SOLVER}),
    })
    env = {'LAB_KEY': 'super-secret-key'}
    stub.script = [(200, {'data': [{'id': 'cached'}]})]
    h.run('models', 'refresh', '--provider', 'lab', env=env)
    cache_file = h.profile / 'models-cache.json'
    saved = cache_file.read_bytes()

    for script, marker in [
        ([(500, {'error': 'upstream-secret-body'})], 'HTTP 500'),
        ([(200, b'not-json-body')], 'invalid model list'),
        ([(200, {'models': []})], 'missing data list'),
        ([(200, b'{"data":[]}' + b' ' * (2 * 1024 * 1024 + 1))], 'too large'),
        ([(200, {'data': [{'id': f'm{i}'} for i in range(1001)]})], 'too many'),
    ]:
        stub.script = script
        result = h.run('models', 'refresh', '--provider', 'lab', env=env, success=False)
        text = json.dumps(result)
        assert result['type'] == 'error' and marker in result['message'], result
        assert 'upstream-secret-body' not in text and 'not-json-body' not in text
        assert 'super-secret-key' not in text
        assert cache_file.read_bytes() == saved

    stub.requests.clear()
    missing = h.run('models', 'refresh', '--provider', 'lab', success=False)
    assert missing['type'] == 'error' and 'LAB_KEY' in missing['message']
    assert not stub.requests


def check_reasoning_levels(h, stub):
    providers = {
        'comp': provider(stub.url, fetch=True, metadata={
            'alpha': {'context_window': 1111},
            'manual': {'context_window': 4096, 'default_effort': 'custom', 'reasoning_efforts': {
                'high': {'reasoning_effort': 'strong'},
                'custom': {'temperature': 0.6}}},
            'empty': {'reasoning_efforts': {}},
        }),
        'filtered': provider(stub.url + '/f', fetch=True, only=True,
                             metadata={'keep': {'context_window': 2048}}),
        'resp': provider(stub.url + '/r', protocol='openai-responses', fetch=True),
    }
    configure(h, {'provider': 'comp', 'model': 'alpha', 'effort': 'high'}, providers)
    stub.script = [
        (200, {'data': [
            {'id': 'alpha', 'reasoning_levels': ['low', 'high', 'low', 'bad level', '', 'x' * 33],
             'supported_reasoning_levels': [{'effort': 'max'}]},
            {'id': 'manual', 'reasoning_levels': ['low']},
            {'id': 'empty', 'reasoning_levels': ['low']},
            {'id': 'fallback', 'supported_reasoning_levels': [
                {'effort': 'low'}, {'effort': 'bad level'}, {'effort': 'high'},
                {'effort': 'low'}, {'other': 'x'}]},
            {'id': 'cleared', 'reasoning_levels': [],
             'supported_reasoning_levels': [{'effort': 'high'}]},
        ]}),
        (200, {'data': [
            {'id': 'keep', 'reasoning_levels': ['low', 'high']},
            {'id': 'drop', 'reasoning_levels': ['high']},
        ]}),
        (200, {'data': [{'id': 'resp-model', 'reasoning_levels': ['minimal', 'medium']}]}),
    ]
    h.run('models', 'refresh')
    assert [r['path'] for r in stub.requests] == ['/v1/models', '/v1/f/models', '/v1/r/models']
    listed = h.run('models')['models']
    entries = {(m['provider'], m['id']): m for m in listed}
    assert set(entries) == {
        ('comp', 'alpha'), ('comp', 'manual'), ('comp', 'empty'), ('comp', 'fallback'),
        ('comp', 'cleared'), ('filtered', 'keep'), ('resp', 'resp-model')}
    assert entries[('comp', 'alpha')]['context_window'] == 1111
    assert entries[('comp', 'alpha')]['reasoning_efforts'] == ['low', 'high']
    assert entries[('comp', 'manual')]['context_window'] == 4096
    assert entries[('comp', 'manual')]['reasoning_efforts'] == ['high', 'custom']
    assert 'reasoning_efforts' not in entries[('comp', 'empty')]
    assert entries[('comp', 'fallback')]['reasoning_efforts'] == ['low', 'high']
    assert 'reasoning_efforts' not in entries[('comp', 'cleared')]
    assert entries[('filtered', 'keep')]['context_window'] == 2048
    assert entries[('filtered', 'keep')]['reasoning_efforts'] == ['low', 'high']
    assert entries[('resp', 'resp-model')]['reasoning_efforts'] == ['minimal', 'medium']

    assert h.run('doctor', 'models') == {'ok': True}
    configure(h, {'provider': 'comp', 'model': 'alpha', 'effort': 'missing'}, providers)
    assert h.run('doctor', 'models', success=False)['type'] == 'error'

    h.write('settings.json', {'provider': 'comp', 'model': 'alpha'})
    stub.script = [(200, {'data': [
        {'id': 'alpha', 'reasoning_levels': ['low']},
        {'id': 'manual', 'reasoning_levels': ['medium']},
        {'id': 'empty', 'reasoning_levels': ['low']},
        {'id': 'fallback'},
        {'id': 'cleared', 'reasoning_levels': ['high']},
    ]})]
    h.run('models', 'refresh', '--provider', 'comp')
    after = {m['id']: m for m in h.run('models', '--provider', 'comp')['models']}
    assert set(after) == {'alpha', 'manual', 'empty', 'fallback', 'cleared'}
    assert after['alpha']['context_window'] == 1111
    assert after['alpha']['reasoning_efforts'] == ['low']
    assert after['manual']['context_window'] == 4096
    assert after['manual']['reasoning_efforts'] == ['high', 'custom']
    assert 'reasoning_efforts' not in after['empty']
    assert 'reasoning_efforts' not in after['fallback']
    assert after['cleared']['reasoning_efforts'] == ['high']
    assert h.run('doctor', 'models') == {'ok': True}

    # The manual default still supplies only its configured parameters after both refreshes.
    h.write('settings.json', {'provider': 'comp', 'model': 'manual'})
    try:
        h.run('ask', 'manual default')
        post, = stub.posts
        assert post['body']['temperature'] == 0.6 and 'reasoning_effort' not in post['body']
    finally:
        h.run('server', 'stop')


def check_doctor(h, stub):
    providers = {'lab': provider(stub.url, key='LAB_KEY', metadata={'demo': SOLVER})}
    configure(h, {'provider': 'lab', 'model': 'demo'}, providers)
    env = {'LAB_KEY': 'doctor-secret-key'}
    assert h.run('doctor', 'models', env=env) == {'ok': True}
    assert not stub.requests
    text = h.run('doctor', 'models', env=env, as_json=False).stdout.decode()
    assert 'OK' in text and 'doctor-secret-key' not in text

    configure(h, {'provider': 'missing', 'model': 'demo'}, providers)
    assert h.run('doctor', 'models', env=env, success=False)['type'] == 'error'

    configure(h, {'provider': 'lab', 'model': 'bad model'}, providers)
    assert h.run('doctor', 'models', env=env, success=False)['type'] == 'error'

    configure(h, {'provider': 'lab', 'model': 'demo'}, providers)
    missing = h.run('doctor', 'models', success=False)
    assert missing['type'] == 'error' and 'LAB_KEY' in missing['message']

    invalid = h.run('doctor', 'models', env={'LAB_KEY': 'bad key value'}, success=False)
    assert invalid['type'] == 'error' and 'bad key value' not in json.dumps(invalid)

    (h.profile / 'settings.json').unlink()
    assert h.run('doctor', 'models', env=env, success=False)['type'] == 'error'


def open_watch(profile, session):
    sock = stream(profile, {'op': 'watch', 'session': session}, timeout=5)
    return sock, sock.makefile('rb')


def read_ready(reader):
    for _ in range(40):
        line = reader.readline()
        if not line:
            break
        message = json.loads(line)
        if message.get('type') == 'ready':
            return message
    raise AssertionError('service did not send a ready reply')


def watch_ready(profile, session):
    sock, reader = open_watch(profile, session)
    try:
        return read_ready(reader)
    finally:
        reader.close()
        sock.close()


def check_live_refresh(h, stub):
    lab = dict(provider(stub.url, key='LAB_KEY', fetch=True), default_model='demo')
    configure(h, {'provider': 'lab', 'model': 'demo'}, {'lab': lab})
    env = {'LAB_KEY': 'lab-secret-value'}
    try:
        # Start with a catalog-only model so a later refresh can remove it.
        stub.script = [(200, {'data': [{'id': 'demo'}]})]
        h.run('models', 'refresh', '--provider', 'lab', env=env)
        created = h.run('new', env=env)
        assert created['type'] == 'created' and created['session'], created
        status = h.run('server', 'status', env=env)
        assert status['running'] is True and status['pid'], status
        pid = status['pid']

        stub.requests.clear()
        stub.script = [(200, {'data': [{'id': 'demo'}, {'id': 'fetched'}]})]
        refreshed = h.run('models', 'refresh', '--provider', 'lab', env=env)
        assert refreshed == {'refreshed': [{'provider': 'lab', 'models': ['demo', 'fetched']}]}
        # The service has no LAB_KEY in its environment; it must reuse frozen auth.
        assert stub.requests == [{
            'path': '/v1/models', 'authorization': 'Bearer lab-secret-value', 'goog': None}]
        status = h.run('server', 'status', env=env)
        assert status['running'] is True and status['pid'] == pid, status

        working = h.run('new', env=env)
        session = working['session']
        sock, reader = open_watch(h.profile, session)
        try:
            ready = read_ready(reader)
            assert ready['provider'] == 'lab' and ready['model'] == 'demo', ready
            assert {model['id'] for model in ready['models']} == {'demo', 'fetched'}, ready

            stub.posts.clear()
            stub.hold = 'active'
            stub.started = threading.Event()
            stub.release = threading.Event()
            pending = h.run('ask', '--session', session, '--detach', 'active', env=env)
            turn_id = pending['turn']['id']
            assert stub.started.wait(5), 'model request did not start'

            stub.script = [
                (200, {'data': [{'id': 'demo'}, {'id': 'fetched'}, {'id': 'live'}]})]
            pushed = h.run('models', 'refresh', '--provider', 'lab', env=env)
            assert pushed == {
                'refreshed': [{'provider': 'lab', 'models': ['demo', 'fetched', 'live']}]}
            status = h.run('server', 'status', env=env)
            assert status['running'] is True and status['pid'] == pid, status

            update = read_ready(reader)
            assert update['provider'] == 'lab' and update['model'] == 'demo', update
            assert {model['id'] for model in update['models']} == {
                'demo', 'fetched', 'live'}, update
            assert len(stub.posts) == 1

            stub.release.set()
            completed = h.run(
                'ask', '--session', session, '--request-id', turn_id, 'active', env=env)
            assert completed['turn']['status'] == 'completed', completed
            assert completed['turn']['output'] == 'answer:active', completed
            assert len(stub.posts) == 1
            assert stub.posts[0]['authorization'] == 'Bearer lab-secret-value', stub.posts
        finally:
            stub.hold = None
            stub.release.set()
            reader.close()
            sock.close()

        # Removing the active model rejects the reload after the cache is written.
        stub.script = [(200, {'data': [{'id': 'fetched'}]})]
        rejected = h.run('models', 'refresh', '--provider', 'lab', env=env, success=False)
        message = rejected['message']
        assert rejected['type'] == 'error' and 'updated on disk' in message, rejected
        assert 'demo' in message and 'previous model catalog' in message, rejected
        assert h.read('models-cache.json')['lab']['models'] == ['fetched']
        status = h.run('server', 'status', env=env)
        assert status['running'] is True and status['pid'] == pid, status
        assert status['model'] == 'demo', status

        # Changing the connection identity requires a restart, not a hot switch.
        h.write('models.json', {'providers': {'lab': dict(lab, base_url=stub.url + '/alt')}})
        stub.script = [(200, {'data': [{'id': 'demo'}]})]
        changed = h.run('models', 'refresh', '--provider', 'lab', env=env, success=False)
        message = changed['message']
        assert changed['type'] == 'error' and 'updated on disk' in message, changed
        assert 'server stop' in message, changed
        status = h.run('server', 'status', env=env)
        assert status['running'] is True and status['pid'] == pid, status
    finally:
        h.run('server', 'stop', env=env)


def check_live_config_delete(h, stub):
    lab = provider(stub.url, key='LAB_KEY', fetch=True, metadata={'demo': SOLVER})
    configure(h, {'provider': 'lab', 'model': 'demo', 'effort': 'high'}, {'lab': lab})
    env = {'LAB_KEY': 'lab-secret-value'}
    try:
        created = h.run('new', env=env)
        assert created['type'] == 'created' and created['session'], created
        status = h.run('server', 'status', env=env)
        assert status['running'] is True and status['pid'], status
        pid = status['pid']
        changes = [
            ('model-metadata', {
                'settings.json': {'provider': 'lab', 'model': 'demo', 'effort': 'high'},
                'models.json': {'providers': {
                    'lab': provider(stub.url, key='LAB_KEY', fetch=True)}},
            }),
            ('model', {
                'settings.json': {'provider': 'lab', 'effort': 'high'},
                'models.json': {'providers': {'lab': lab}},
            }),
            ('effort', {
                'settings.json': {'provider': 'lab', 'model': 'demo'},
                'models.json': {'providers': {'lab': lab}},
            }),
        ]
        for name, files in changes:
            h.write('settings.json', files['settings.json'])
            h.write('models.json', files['models.json'])
            stub.script = [(200, {'data': [{'id': 'demo'}]})]
            result = h.run('models', 'refresh', '--provider', 'lab', env=env, success=False)
            message = result['message']
            assert result['type'] == 'error' and 'updated on disk' in message, (name, result)
            assert 'server stop' in message, (name, result)
            state = h.run('server', 'status', env=env)
            assert state['running'] is True and state['pid'] == pid, (name, state)
            assert state['model'] == 'demo', (name, state)
    finally:
        h.run('server', 'stop', env=env)


def check_live_no_provider(h, stub):
    configure(h, {'provider': 'lab', 'model': 'demo'}, {
        'lab': provider(stub.url, key='LAB_KEY', fetch=True),
    })
    h.write('settings.json', {'padding': 0})
    env = {'LAB_KEY': 'lab-secret-value'}
    try:
        created = h.run('new', env=env)
        assert created['type'] == 'created', created
        status = h.run('server', 'status', env=env)
        assert status['running'] is True and status['pid'], status
        pid = status['pid']
        stub.script = [(200, {'data': [{'id': 'demo'}]})]
        result = h.run('models', 'refresh', '--provider', 'lab', env=env, success=False)
        message = result['message']
        assert result['type'] == 'error' and 'updated on disk' in message, result
        assert 'server stop' in message and 'no configured provider' in message, result
        state = h.run('server', 'status', env=env)
        assert state['running'] is True and state['pid'] == pid, state
    finally:
        h.run('server', 'stop', env=env)


if __name__ == '__main__':
    for name, check in [
        ('providers', check_providers),
        ('catalog', check_models_catalog),
        ('first-refresh', check_first_refresh),
        ('refresh', check_refresh_limits),
        ('reasoning-levels', check_reasoning_levels),
        ('doctor', check_doctor),
        ('live-refresh', check_live_refresh),
        ('live-config-delete', check_live_config_delete),
        ('live-no-provider', check_live_no_provider),
    ]:
        with tempfile.TemporaryDirectory(prefix=f'xh-model-{name}-') as tmp:
            stub = Stub()
            try:
                check(Harness(tmp), stub)
            finally:
                stub.close()
    print('PASS: provider listing, model catalog, explicit refresh, cache preservation, doctor and live service refresh checks')
