"""The footer represents the latest model request, not total billed tokens."""
import json
import tempfile
from models import configure
from tools import Handler, Harness, MODEL
from terminal import Terminal


def respond(self):
    app = self.server.app
    req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
    assert req['model'] == MODEL
    app.requests.append(req)
    n = len(app.requests)
    self.send_response(200)
    self.send_header('Content-Type', 'text/event-stream')
    self.end_headers()

    def event(frame):
        self.wfile.write(b'data: ' + json.dumps(frame).encode() + b'\n\n')
        self.wfile.flush()

    if n == 1:
        call = {'index': 0, 'id': 'tool', 'type': 'function', 'function': {'name': 'read', 'arguments': '{"path":"."}'}}
        event({'choices': [{'delta': {'tool_calls': [call]}, 'finish_reason': 'tool_calls'}]})
    else:
        event({'choices': [{'delta': {'content': f'answer-{n}'}, 'finish_reason': 'stop'}]})
    if n != 4:
        event({'choices': [], 'usage': {'prompt_tokens': n * 1000, 'completion_tokens': 500}})
    self.wfile.write(b'data: [DONE]\n\n')


def check(h):
    configure(h)
    path = h.profile.parent / 'fx' / 'settings.json'
    config = json.loads(path.read_text())
    catalog = config['providers']['magpie']['model_metadata']
    catalog[MODEL]['context_window'] = 10000
    catalog['group/example-2']['context_window'] = 20000
    path.write_text(json.dumps(config))
    sid = h.run('new', '--tools', 'read')['session']
    a, b = (Terminal(h.env, 'attach', sid) for _ in range(2))
    try:
        a.wait('0 / 10,000 (0%)')
        a.send('test\r')
        for v in a, b:
            v.wait('answer-2', '2,500 / 10,000 (25%)', absent=('Working',))
        assert all(r['stream_options']['include_usage'] for r in h.requests)
        a.send('/agent worker task\r')
        b.wait('answer-3', '2,500 / 10,000 (25%)', absent=('Working',))
        a.send('\x18\x1b[B\r')
        a.wait('@worker', '3,500 / 10,000 (35%)')
        b.send('\x10')
        b.wait('group/example-2', '20,000', absent=('25%',))
        b.send('\x10')
        b.wait('2,500 / 10,000 (25%)')
        a.detach()
        b.detach()
    finally:
        a.close()
        b.close()
    h.run('server', 'stop')
    a = Terminal(h.env, 'attach', sid)
    try:
        a.wait('2,500 / 10,000 (25%)')
        a.send('missing usage\r')
        a.wait('answer-4', '— / 10,000', absent=('Working', '25%'))
        a.detach()
    finally:
        a.close()
    assert len(h.requests) == 4
    print('PASS: streamed usage, multiple requests, agent isolation, model switching, missing usage and restart')


if __name__ == '__main__':
    Handler.do_POST = respond
    with tempfile.TemporaryDirectory(prefix='xh-context-') as tmp, Harness(tmp) as harness:
        check(harness)
