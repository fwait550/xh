"""Timing probes over the protocol: thinking segments, tools, background shell, cancel, reconnect."""
import json
import socket
import sqlite3
import tempfile
import threading
import time

from tools import Handler, Harness, MODEL, can_delegate, delegate


def install(respond):
    def stream(self):
        app = self.server.app
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert self.path == '/v1/chat/completions' and body['model'] == MODEL and body['stream']
        app.requests.append(body)
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()

        def emit(delta, reason=None):
            frame = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
            self.wfile.write(b'data: ' + json.dumps(frame, ensure_ascii=False).encode() + b'\n\n')
            self.wfile.flush()

        try:
            respond(body, emit)
            self.wfile.write(b'data: [DONE]\n\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass
    Handler.do_POST = stream


def tool_call(emit, name, options):
    emit({'tool_calls': [{'index': 0, 'type': 'function', 'id': f'timing-{time.monotonic_ns()}',
                          'function': {'name': name, 'arguments': json.dumps(options, ensure_ascii=False)}}]},
         'tool_calls')


def kind(row):
    value = row['kind']
    if isinstance(value, dict):
        return next(iter(value))
    return value


def index(row):
    value = row['kind']
    return next(iter(value.values())) if isinstance(value, dict) else None


class Viewer:
    def __init__(self, h, sid):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(6)
        self.sock.connect(str(h.profile / 'xh.sock'))
        self.sock.sendall(json.dumps({'op': 'watch', 'session': sid, 'after': None,
                                      'interactive': True}).encode() + b'\n')
        self.file = self.sock.makefile('rb')
        self.cond = threading.Condition()
        self.rows, self.finished = [], set()
        self.ready = False
        self.closed = False
        threading.Thread(target=self.read, daemon=True).start()

    def apply(self, row):
        if kind(row) != 'Thinking':
            for i, old in enumerate(self.rows):
                if old['turn'] == row['turn'] and old['kind'] == row['kind'] and old.get('at') == row.get('at'):
                    self.rows[i] = row
                    return
            self.rows.append(row)
            return
        if self.rows:
            last = self.rows[-1]
            if (last['turn'] == row['turn'] and last['kind'] == 'Thinking'
                    and last.get('at') == row.get('at')
                    and len(last['text']) + len(row['text']) <= 64 * 1024):
                if last.get('started_ms') is None and row.get('started_ms') is not None:
                    last['started_ms'] = row['started_ms']
                if row.get('elapsed_ms') is not None:
                    last['elapsed_ms'] = row['elapsed_ms']
                last['text'] += row['text']
                return
        self.rows.append(row)

    def read(self):
        try:
            while not self.closed:
                line = self.file.readline()
                if not line:
                    break
                msg = json.loads(line)
                with self.cond:
                    if msg['type'] == 'details':
                        if msg['reset']:
                            self.rows = [dict(row) for row in msg['rows']]
                        else:
                            for row in msg['rows']:
                                self.apply(row)
                    elif msg['type'] == 'event' and msg['event'].get('kind') == 'finished':
                        self.finished.add(msg['event']['id'])
                    elif msg['type'] == 'ready':
                        self.ready = True
                    self.cond.notify_all()
        except (OSError, ValueError):
            pass

    def wait(self, pred, what, timeout=8):
        end = time.monotonic() + timeout
        with self.cond:
            while not pred(self):
                left = end - time.monotonic()
                if left <= 0:
                    raise AssertionError(f'{what}: {self.rows}')
                self.cond.wait(left)

    def close(self):
        self.closed = True
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.sock.close()


def watch_rows(h, sid):
    view = Viewer(h, sid)
    try:
        view.wait(lambda v: v.ready, 'ready details')
        return [dict(row) for row in view.rows]
    finally:
        view.close()


def observe_rows(h, sid, name):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(5)
        sock.connect(str(h.profile / 'xh.sock'))
        sock.sendall(json.dumps({'op': 'observe', 'session': sid, 'name': name}).encode() + b'\n')
        with sock.makefile('rb') as reader:
            reply = json.loads(reader.readline())
    assert reply['type'] == 'preview', reply
    return reply['rows']


def wait_file(path, timeout=6):
    end = time.monotonic() + timeout
    while not path.exists() or not path.stat().st_size:
        assert time.monotonic() < end, f'missing {path}'
        time.sleep(0.01)


def main_stream(h):
    def respond(body, emit):
        text = str(body['messages'])
        if 'timing-tool-output' in text:
            emit({'content': 'stream-final'}, 'stop')
            return
        emit({'reasoning_content': 'thought-one-'})
        time.sleep(0.12)
        emit({'reasoning_content': 'thought-two'})
        tool_call(emit, 'shell', {'command': 'sleep 0.12; printf timing-tool-output'})

    install(respond)
    sid = h.run('new', '--tools', 'full')['session']
    view = Viewer(h, sid)
    try:
        turn = h.run('ask', '--session', sid, 'stream-task')['turn']
        view.wait(lambda v: turn['id'] in v.finished, 'main turn finish')
        view.wait(lambda v: any(kind(r) == 'Result' and r.get('elapsed_ms') is not None for r in v.rows),
                  'main tool timing')
        rows = view.rows
        thinking = [r for r in rows if r['turn'] == turn['id'] and kind(r) == 'Thinking']
        calls = [r for r in rows if r['turn'] == turn['id'] and kind(r) == 'Call' and index(r) == 0]
        results = [r for r in rows if r['turn'] == turn['id'] and kind(r) == 'Result' and index(r) == 0]
        assert len(thinking) == 1 and thinking[0]['text'] == 'thought-one-thought-two', thinking
        assert thinking[0]['started_ms'] is not None and thinking[0]['elapsed_ms'] >= 60, thinking
        assert len(calls) == 1 and calls[0]['started_ms'] is not None and 'elapsed_ms' not in calls[0]
        assert len(results) == 1
        assert results[0]['started_ms'] == calls[0]['started_ms']
        assert results[0]['elapsed_ms'] >= 70, results
        # Aggregate turn time is durable. Detail clocks and thinking text remain private.
        def check_private_timing(record):
            stats = record.pop('stats', None)
            if stats is not None:
                assert stats == turn['stats'] and stats['elapsed_ms'] >= 70
                assert 'started_ms' not in json.dumps(stats)
            payload = json.dumps(record)
            assert 'started_ms' not in payload and 'elapsed_ms' not in payload
            assert 'thought-one' not in payload

        history = h.run('history', sid)['turns']
        assert history[-1]['stats'] == turn['stats']
        for entry in history:
            check_private_timing(entry)
        requests = json.dumps(h.requests)
        assert 'started_ms' not in requests and 'elapsed_ms' not in requests
        with sqlite3.connect(h.profile / 'sessions.sqlite3') as db:
            for (payload,) in db.execute('SELECT payload FROM events WHERE session=?', (sid,)):
                event = json.loads(payload)
                check_private_timing(event.get('change', event))
            for (tools,) in db.execute('SELECT tools FROM turns WHERE session=?', (sid,)):
                assert 'started_ms' not in tools and 'elapsed_ms' not in tools
        for db in h.profile.glob('sessions.sqlite3*'):
            data = db.read_bytes()
            assert b'started_ms' not in data and b'thought-one' not in data
    finally:
        view.close()
    print('PASS: main thinking chunks aggregate and tool result shares its call start')


def background_reconnect(h):
    def respond(body, emit):
        text = str(body['messages'])
        if 'Background shell 0 completed' in text:
            emit({'content': 'bg-all-done'}, 'stop')
        elif 'timing-update' in text:
            emit({'content': 'bg-hello'}, 'stop')
        else:
            tool_call(emit, 'shell', {'command': 'echo ready > bg.started; sleep 1.8; echo bg-final'})

    install(respond)
    sid = h.run('new', '--tools', 'full')['session']
    route = {'provider': 'lab', 'model': MODEL, 'endpoint': h.url + '/chat/completions'}
    first = Viewer(h, sid)
    second = None
    try:
        turn = h.run('ask', '--session', sid, '--detach', 'bg-start')['turn']
        wait_file(h.root / 'bg.started')
        first.wait(lambda v: any(kind(r) == 'Call' and r.get('started_ms') is not None for r in v.rows),
                   'background call start')
        call_start = next(r['started_ms'] for r in first.rows if kind(r) == 'Call')
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(5)
            sock.connect(str(h.profile / 'xh.sock'))
            sock.sendall(json.dumps({'op': 'steer', 'session': sid, 'id': 'bg-update-1',
                                     'prompt': 'timing-update', 'route': route}).encode() + b'\n')
            with sock.makefile('rb') as reader:
                ack = json.loads(reader.readline())
        assert ack == {'type': 'accepted', 'id': 'bg-update-1'}, ack
        first.wait(lambda v: any(kind(r) == 'Result' and r.get('preview') == 'background'
                                 and r.get('elapsed_ms') is not None for r in v.rows),
                   'background notice timing')
        background = next(r for r in first.rows if kind(r) == 'Result' and r.get('preview') == 'background')
        assert background['started_ms'] == call_start and background['elapsed_ms'] >= 600, background
        first.close()

        second = Viewer(h, sid)
        second.wait(lambda v: v.ready, 'reconnected details')
        reconnected = [dict(r) for r in second.rows]
        call = next(r for r in reconnected if kind(r) == 'Call')
        notice = next(r for r in reconnected if kind(r) == 'Result' and r.get('preview') == 'background')
        assert call['started_ms'] == call_start and 'elapsed_ms' not in call
        assert notice['started_ms'] == call_start and notice['elapsed_ms'] >= 600
        second.wait(lambda v: any(kind(r) == 'Result' and r.get('preview') != 'background'
                                  and r.get('elapsed_ms') is not None for r in v.rows),
                    'background final timing')
        final = next(r for r in second.rows
                     if kind(r) == 'Result' and r.get('preview') != 'background')
        assert final['started_ms'] == call_start
        assert final['elapsed_ms'] >= notice['elapsed_ms'] and final['elapsed_ms'] >= 1200, (notice, final)
        second.wait(lambda v: turn['id'] in v.finished, 'background turn finish')
    finally:
        first.close()
        if second:
            second.close()
    print('PASS: background shell keeps call start through yield, reconnect and final result')


def cancel_and_reconnect(h):
    def respond(body, emit):
        tool_call(emit, 'shell', {'command': 'echo ready > cancel.started; sleep 5'})

    install(respond)
    sid = h.run('new', '--tools', 'full')['session']
    view = Viewer(h, sid)
    retry = None
    try:
        turn = h.run('ask', '--session', sid, '--detach', 'cancel-start')['turn']
        wait_file(h.root / 'cancel.started')
        view.wait(lambda v: any(kind(r) == 'Call' and r.get('started_ms') is not None for r in v.rows),
                  'cancel call start')
        call_start = next(r['started_ms'] for r in view.rows if kind(r) == 'Call')
        cancelled = h.run('cancel', sid)
        assert cancelled['turn']['status'] == 'cancelled'
        view.wait(lambda v: any(kind(r) == 'Call' and r.get('elapsed_ms') is not None for r in v.rows),
                  'cancelled call elapsed')
        call = next(r for r in view.rows if kind(r) == 'Call')
        assert call['started_ms'] == call_start and call['elapsed_ms'] >= 0, call
        assert not any(kind(r) == 'Result' for r in view.rows)

        view.close()
        rows = watch_rows(h, sid)
        reconnected = next(r for r in rows if kind(r) == 'Call')
        assert reconnected['started_ms'] == call_start
        assert reconnected['elapsed_ms'] == call['elapsed_ms'], (call, reconnected)
    finally:
        view.close()
    print('PASS: cancelled tool timing is broadcast and survives reconnect')


def child_timing(h):
    note = h.root / 'note.txt'
    note.write_text('child-note-marker')

    def respond(body, emit):
        if can_delegate(body):
            if 'child-final' in str(body['messages']):
                emit({'content': 'parent-final'}, 'stop')
            else:
                tool_call(emit, 'subagent', {'name': 'reader', 'task': 'child-task'})
            return
        if any(m['role'] == 'tool' for m in body['messages'][-1:]):
            emit({'content': 'child-final'}, 'stop')
            return
        emit({'reasoning_content': 'child-thought-one-'})
        time.sleep(0.12)
        emit({'reasoning_content': 'child-thought-two'})
        tool_call(emit, 'read', {'path': 'note.txt'})

    install(respond)
    sid = h.run('new', '--tools', 'read')['session']
    view = Viewer(h, sid)
    try:
        turn = h.run('ask', '--session', sid, 'child-run')['turn']
        view.wait(lambda v: turn['id'] in v.finished, 'child parent finish')
        rows = observe_rows(h, sid, 'reader')
        thinking = [r for r in rows if kind(r) == 'Thinking']
        calls = [r for r in rows if kind(r) == 'Call' and index(r) == 0]
        results = [r for r in rows if kind(r) == 'Result' and index(r) == 0]
        assert len(thinking) == 1 and thinking[0]['text'] == 'child-thought-one-child-thought-two', thinking
        assert thinking[0]['started_ms'] is not None and thinking[0]['elapsed_ms'] >= 60, thinking
        assert len(calls) == 1 and calls[0]['started_ms'] is not None and 'elapsed_ms' not in calls[0]
        assert len(results) == 1 and results[0]['started_ms'] == calls[0]['started_ms']
        assert results[0]['elapsed_ms'] is not None, results

        # A waiting child tool ended by stop is finalized on the worker feed.
        parent_step = [0]

        def stop_respond(body, emit):
            if can_delegate(body):
                parent_step[0] += 1
                step = parent_step[0]
                if step == 1:
                    tool_call(emit, 'subagent', {'action': 'message', 'name': 'stopper',
                                                 'message': 'stop-task'})
                elif step == 2:
                    tool_call(emit, 'subagent', {'action': 'wait', 'name': 'stopper'})
                elif step == 3:
                    assert 'question-stop-marker' in str(body['messages']), body['messages']
                    tool_call(emit, 'subagent', {'action': 'stop', 'name': 'stopper'})
                else:
                    assert 'stop completed for stopper' in str(body['messages']), body['messages']
                    emit({'content': 'stop-parent-done'}, 'stop')
                return
            tool_call(emit, 'subagent', {'action': 'message', 'name': 'parent',
                                         'kind': 'question', 'message': 'question-stop-marker'})
        install(stop_respond)
        turn2 = h.run('ask', '--session', sid, 'child-stop')['turn']
        assert turn2['output'] == 'stop-parent-done', turn2
        stopped_rows = observe_rows(h, sid, 'stopper')
        stopped_call = next(r for r in stopped_rows if kind(r) == 'Call' and index(r) == 0)
        assert stopped_call['started_ms'] is not None and stopped_call['elapsed_ms'] is not None, stopped_rows
        assert not any(kind(r) == 'Result' and index(r) == 0 for r in stopped_rows)
    finally:
        view.close()
    print('PASS: child thinking/tool timing and stopped tool finalization')


if __name__ == '__main__':
    for probe in (main_stream, background_reconnect, cancel_and_reconnect, child_timing):
        with tempfile.TemporaryDirectory(prefix='xh-timing-') as tmp, Harness(tmp) as harness:
            probe(harness)
