"""The provider can interleave text, thinking and calls within one turn."""
import json
import tempfile
from terminal import Terminal
from tools import Harness, Handler, MODEL


def ordered(text, *markers):
    pos = -1
    for marker in markers:
        pos = text.find(marker, pos + 1)
        assert pos >= 0, (marker, text)


def stream(self):
    app = self.server.app
    body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
    assert body['model'] == MODEL
    app.requests.append(body)
    n = len(app.requests)
    events = []

    def emit(delta, finish=None):
        frame = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
        events.append('data: ' + json.dumps(frame) + '\n\n')

    if n == 1:
        emit({'content': 'initial-message'})
        emit({'reasoning_content': 'thought-A'})
        emit({'content': 'before-call'})
        emit({'tool_calls': [{'index': 0, 'type': 'function', 'id': 'step', 'function': {
            'name': 'shell', 'arguments': json.dumps({'command': 'printf result-marker'})}}]}, 'tool_calls')
    else:
        emit({'reasoning_content': 'thought-B'})
        emit({'content': 'after-call'}, 'stop')
    self.send_response(200)
    self.send_header('Content-Type', 'text/event-stream')
    self.end_headers()
    self.wfile.write((''.join(events) + 'data: [DONE]\n\n').encode())


def check(h):
    sid = h.run('new', '--tools', 'full')['session']
    view = Terminal(h.env, 'attach', sid, size=(38, 120))
    try:
        view.wait('────')
        view.send('inspect\r')
        view.wait('after-call', absent=('Working',))
        view.send('\x14\x0f')
        view.wait('thought-B', 'result-marker', 'stdout:')
        text = view.screen.text()
        ordered(text, 'initial-message', 'thought-A', 'before-call', 'shell', 'result-marker', 'thought-B', 'after-call')
        assert '●' not in text and '╰─' not in text
        assert all(v not in text.splitlines()[-1] for v in ('Ctrl+T', 'Ctrl+O', '/ commands'))
        view.send('\x14\x0f')
        view.wait('after-call', 'shell printf result-marker', absent=('thought-A', 'thought-B', 'stdout:'))
        assert view.screen.text().count('result-marker') == 2
        ordered(view.screen.text(), 'before-call', 'shell', 'after-call')
        view.detach()
    finally:
        view.close()
    h.run('server', 'stop')
    view = Terminal(h.env, 'attach', sid)
    try:
        view.wait('after-call')
        ordered(view.screen.text(), 'before-call', 'shell', 'after-call')
        view.detach()
    finally:
        view.close()
    print('PASS: thinking/text/tool interleaving, folds, clean status and persisted order')


if __name__ == '__main__':
    Handler.do_POST = stream
    with tempfile.TemporaryDirectory(prefix='xh-order-') as tmp, Harness(tmp) as h:
        check(h)
