"""Use synthetic model metadata and a private loopback endpoint only."""
import tempfile
import threading
from tools import Harness, MODEL, OTHER, LAB
from xh_ipc import request as ipc_request


def request(h, **fields):
    return ipc_request(h.profile, **fields)


def configure(h):
    choices = {level: {'reasoning_effort': level} for level in ('low', 'high', 'persistent')}
    catalog = {
        MODEL: {'default_effort': 'persistent', 'reasoning_efforts': choices},
        OTHER: {'default_effort': 'low', 'reasoning_efforts': {
            'low': {'reasoning_effort': 'low'}, 'medium': {'reasoning_effort': 'medium'}}},
    }
    h.config = {'provider': LAB, 'model': MODEL, 'mode': 'read'}
    h.providers = {LAB: {'base_url': h.url, 'model_metadata': catalog}}
    h.models = set(catalog)
    h.save()


def check(h):
    configure(h)
    sid = h.run('new')['session']
    other = h.run('new')['session']
    route = {'provider': LAB, 'model': MODEL, 'endpoint': h.url + '/chat/completions'}

    def change(model, effort):
        return request(h, op='select', route=route, session=sid, choice=dict(model=model, effort=effort))

    assert change(MODEL, 'high')['type'] == 'selected'
    assert change('nonexistent', 'low')['type'] == 'error'
    assert change(OTHER, 'high')['type'] == 'error'
    assert not h.requests
    h.run('server', 'stop')
    h.script = ['first']
    h.run('ask', '--session', sid, 'first')
    assert h.requests[-1]['reasoning_effort'] == 'high'
    selected = change(OTHER, None)
    assert selected['type'] == 'selected' and selected['choice']['effort'] == 'low', selected
    assert not h.run('history', other)['turns']
    assert len(h.run('history', sid)['turns']) == 1
    h.run('server', 'stop')
    # The simple gateway accepts only the default model. Inspect the selection on restart.
    h.run('server', 'start')
    state = request(h, op='watch', session=sid, after=None)['session']
    assert state['choice'] == {'provider': 'lab', 'model': OTHER, 'effort': 'low'}
    ready = request(h, op='watch', session=sid, after=state['seq'])
    assert ready['type'] == 'ready' and ready['model'] == OTHER and ready['effort'] == 'low', ready
    assert change(MODEL, 'low')['type'] == 'selected'
    h.script = ['low', 'default']
    h.run('ask', '--session', sid, 'low')
    h.run('ask', '--session', other, 'default')
    assert [r['reasoning_effort'] for r in h.requests] == ['high', 'low', 'persistent']
    started, release = threading.Event(), threading.Event()

    def hold(body):
        if body['messages'][-1]['content'] == 'active':
            started.set()
            assert release.wait(5)
        return 'ok'

    h.script = hold
    h.run('ask', '--session', sid, '--detach', 'active')
    try:
        assert started.wait(5)
        assert change(MODEL, 'high')['type'] == 'selected'
        queued = h.run('ask', '--session', sid, '--detach', 'queued')['turn']
        assert change(MODEL, 'persistent')['type'] == 'selected'
    finally:
        release.set()
    h.run('ask', '--session', sid, '--request-id', queued['id'], 'queued')
    h.run('ask', '--session', sid, 'next')
    assert [r['reasoning_effort'] for r in h.requests[-3:]] == ['low', 'high', 'persistent']
    print('PASS: per-session model and effort validation, restart, replay, queue and isolation')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-models-') as tmp, Harness(tmp) as h:
        check(h)
