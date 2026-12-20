"""Use synthetic model metadata and a private loopback endpoint only."""
import json
import socket
import tempfile
from tools import Harness, MODEL


def request(h, **fields):
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(5)
        s.connect(str(h.profile / 'xh.sock'))
        s.sendall(json.dumps(fields).encode() + b'\n')
        with s.makefile('rb') as r:
            return json.loads(r.readline())


def configure(h):
    fx = h.profile.parent / 'fx'
    fx.mkdir(mode=0o700)
    choices = {level: {'reasoning_effort': level} for level in ('low', 'high', 'persistent')}
    catalog = {MODEL: {'reasoning_efforts': choices}, 'group/example-2': {'reasoning_efforts': {'low': choices['low']}}}
    provider = {'base_url': h.url, 'protocol': 'openai-chat-completions', 'auth': {'type': 'none'},
                'model_metadata': catalog}
    (fx / 'settings.json').write_text(json.dumps({'providers': {'magpie': provider}}))
    h.config = {'provider': {'source': 'fx', 'fx_home': str(fx)}}
    h.save()


def check(h):
    configure(h)
    sid = h.run('new')['session']
    other = h.run('new')['session']
    route = {'model': MODEL, 'endpoint': h.url + '/chat/completions'}

    def change(model, effort):
        return request(h, op='select', route=route, session=sid, choice=dict(model=model, effort=effort))

    assert change(MODEL, 'high')['type'] == 'selected'
    assert change('nonexistent', 'low')['type'] == 'error'
    assert change('group/example-2', 'high')['type'] == 'error'
    assert not h.requests
    h.run('server', 'stop')
    h.script = ['first']
    h.run('ask', '--session', sid, 'first')
    assert h.requests[-1]['reasoning_effort'] == 'high'
    assert change('group/example-2', 'low')['type'] == 'selected'
    assert not h.run('history', other)['turns']
    assert len(h.run('history', sid)['turns']) == 1
    h.run('server', 'stop')
    # The simple gateway accepts only the default model. Inspect the selection on restart.
    h.run('server', 'start')
    state = request(h, op='watch', session=sid, after=None)['session']
    assert state['choice'] == {'model': 'group/example-2', 'effort': 'low'}
    assert change(MODEL, 'low')['type'] == 'selected'
    h.script = ['low', 'default']
    h.run('ask', '--session', sid, 'low')
    h.run('ask', '--session', other, 'default')
    assert [r['reasoning_effort'] for r in h.requests] == ['high', 'low', 'persistent']
    print('PASS: per-session model and effort validation, restart, isolation')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-models-') as tmp, Harness(tmp) as h:
        check(h)
