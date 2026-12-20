"""Exercise fx configuration reuse with a local stub. No real provider is used."""
import json
import os
import subprocess
import tempfile
from pathlib import Path

from provider import Gateway
from terminal import BINARY


def check(home):
    root = Path(home)
    fx = root / 'fx-profile'
    fx.mkdir(mode=0o700)
    gateway = Gateway()
    env = dict(HOME=home, XH_HOME=home, FX_HOME=str(fx), LANG='C.UTF-8')
    provider = {
        'base_url': f'http://127.0.0.1:{gateway.port}/v1',
        'protocol': 'openai-chat-completions', 'auth': {'type': 'none'},
        'model_metadata': {'group/deepseek-flash': {
            'reasoning_efforts': {'persistent': {'reasoning_effort': 'persistent'}}}},
    }
    source = fx / 'settings.json'
    settings = {'models': {'magpie': 'do-not-use'}, 'providers': {'magpie': provider}}
    source.write_text(json.dumps(settings))
    original = source.read_bytes()
    (root / 'settings.json').write_text(json.dumps({'provider': {'source': 'fx'}}))

    def run(*args, ok=True):
        r = subprocess.run([BINARY, *args, '--json'], env=env, capture_output=True, timeout=8)
        assert (r.returncode == 0) == ok, (r.returncode, r.stderr)
        return json.loads(r.stdout if ok else r.stderr)

    try:
        gateway.configure(chunks=['local fixture'])
        assert run('ask', 'test')['turn']['output'] == 'local fixture'
        request, = gateway.requests
        assert request['body']['model'] == 'group/deepseek-flash'
        assert request['body']['reasoning_effort'] == 'persistent'
        assert request['auth'] is None and request['path'] == '/v1/chat/completions'
        assert source.read_bytes() == original
        run('server', 'stop')
        provider['model_metadata'].clear()
        source.write_text(json.dumps(settings))
        assert 'deepseek-flash' in run('ask', 'test', ok=False)['message']
        assert len(gateway.requests) == 1
        print('PASS: fx Magpie, fixed DeepSeek model, effort and no fallback')
    finally:
        run('server', 'stop')
        gateway.close()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-fx-') as home:
        check(home)
