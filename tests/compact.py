"""End-to-end compaction regression against a local openai-completion fixture.

Run: python3 -B tests/compact.py .build/debug/xh
"""
import json
import os
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal import BINARY, Terminal

MODEL = 'demo/solver'
OTHER = 'demo/other'
SYSTEM_MARK = 'You compact an earlier part'


class Gateway:
    def __init__(self):
        self.lock = threading.Lock()
        self.condition = threading.Condition(self.lock)
        self.requests = []
        self.normal_requests = []
        self.compact_requests = []
        self.script = []
        self.usage = {'prompt_tokens': 1000, 'completion_tokens': 100}
        self.compact_gates = deque()
        self.compact_responses = deque()
        self.compact_fail = False
        self.default_compact = 'COMPACTED-SUMMARY'
        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        server.daemon_threads = True
        server.gateway = self
        self.server = server
        self.url = f'http://127.0.0.1:{server.server_port}/v1'
        threading.Thread(target=server.serve_forever, daemon=True).start()

    def close(self):
        for gate in list(self.compact_gates):
            gate.set()
        self.server.shutdown()
        self.server.server_close()

    def route(self, model=MODEL):
        return {'provider': 'lab', 'model': model, 'endpoint': self.url + '/chat/completions'}

    def arm_compaction(self, hold=False, responses=(), fail=False):
        gate = threading.Event() if hold else None
        with self.lock:
            self.compact_gates.append(gate)
            self.compact_responses.extend(responses)
            self.compact_fail = fail
        return gate

    def wait_compactions(self, count, timeout=6):
        deadline = time.monotonic() + timeout
        with self.condition:
            while len(self.compact_requests) < count:
                remaining = deadline - time.monotonic()
                assert remaining > 0, f'expected {count} compaction requests, got {len(self.compact_requests)}: {self.compact_requests!r}'
                self.condition.wait(remaining)

    def reset_compaction_config(self):
        with self.lock:
            self.compact_fail = False
            self.compact_responses.clear()
            if self.compact_gates:
                self.compact_gates.popleft()


def is_compaction(body):
    return any(m.get('role') == 'system' and SYSTEM_MARK in (m.get('content') or '')
               for m in body.get('messages', []))


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def sse(self, frames):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        try:
            for frame in frames:
                self.wfile.write(b'data: ' + json.dumps(frame, ensure_ascii=False).encode() + b'\n\n')
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass

    def do_POST(self):
        gateway = self.server.gateway
        length = int(self.headers.get('Content-Length') or 0)
        body = json.loads(self.rfile.read(length) or b'{}')
        compact = is_compaction(body)
        with gateway.condition:
            gateway.requests.append(body)
            if compact:
                gateway.compact_requests.append(body)
                gate = gateway.compact_gates.popleft() if gateway.compact_gates else None
                response = gateway.compact_responses.popleft() if gateway.compact_responses else gateway.default_compact
                fail = gateway.compact_fail
            else:
                gateway.normal_requests.append(body)
                spec = gateway.script.pop(0)
                gate = None
                fail = False
            gateway.condition.notify_all()
        if gate is not None:
            assert gate.wait(12), 'test did not release held compaction request'
        if fail:
            payload = json.dumps({'error': {'message': 'fake failure'}}).encode()
            self.send_response(500)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except OSError:
                pass
            return
        if compact:
            frames = [
                {'choices': [{'index': 0, 'delta': {'content': response[:len(response) // 2]}, 'finish_reason': None}]},
                {'choices': [{'index': 0, 'delta': {'content': response[len(response) // 2:]}, 'finish_reason': None}]},
                {'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}]},
            ]
        elif isinstance(spec, str):
            frames = [{'choices': [{'index': 0, 'delta': {'content': spec}, 'finish_reason': 'stop'}]}]
        elif isinstance(spec, list):
            frames = []
            for index, (name, args) in enumerate(spec):
                data = json.dumps(args, ensure_ascii=False)
                cut = len(data) // 2
                frames.append({'choices': [{'index': 0, 'delta': {'tool_calls': [{
                    'index': index, 'type': 'function', 'id': f'call-{len(gateway.requests)}-{index}',
                    'function': {'name': name, 'arguments': data[:cut]}}]}, 'finish_reason': None}]})
                frames.append({'choices': [{'index': 0, 'delta': {'tool_calls': [{
                    'index': index, 'function': {'arguments': data[cut:]}}]}, 'finish_reason': None}]})
            frames.append({'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'tool_calls'}]})
        else:
            raise AssertionError(f'unsupported scripted response: {spec!r}')
        with gateway.lock:
            usage = None if gateway.usage is None else dict(gateway.usage)
        if usage is not None:
            frames.append({'choices': [], 'usage': usage})
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        try:
            for frame in frames:
                self.wfile.write(b'data: ' + json.dumps(frame, ensure_ascii=False).encode() + b'\n\n')
                self.wfile.flush()
            self.wfile.write(b'data: [DONE]\n\n')
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass


class Harness:
    def __init__(self, tmp, window=10000, other_window=10000):
        self.tmp = Path(tmp)
        self.root = self.tmp / 'project'
        self.profile = self.tmp / 'profile'
        self.profile.mkdir(mode=0o700, parents=True)
        self.root.mkdir(parents=True, exist_ok=True)
        self.gateway = Gateway()
        self.env = dict(HOME=tmp, XH_HOME=str(self.profile), LANG='C.UTF-8',
                        TERM='xterm-256color', FX_SOUND='0')
        self.configure(window, other_window)

    def configure(self, window, other_window):
        choices = {level: {'reasoning_effort': level} for level in ('low', 'high', 'persistent')}
        main = {'default_effort': 'persistent', 'reasoning_efforts': choices}
        if window is not None:
            main['context_window'] = window
        other = {'reasoning_efforts': {'low': choices['low']}}
        if other_window is not None:
            other['context_window'] = other_window
        catalog = {MODEL: main, OTHER: other}
        provider = {'base_url': self.gateway.url, 'model_metadata': catalog}
        settings = {'provider': 'lab', 'model': MODEL, 'mode': 'read'}
        (self.profile / 'settings.json').write_text(json.dumps(settings))
        (self.profile / 'models.json').write_text(json.dumps({'providers': {'lab': provider}}))

    def manual_only(self):
        path=self.profile / 'settings.json'
        config=json.loads(path.read_text())
        config['auto_compact']=False
        path.write_text(json.dumps(config))

    def run(self, *args, success=True, timeout=15):
        result = subprocess.run([BINARY, *args, '--json'], cwd=self.root, env=self.env,
                                capture_output=True, timeout=timeout)
        assert (result.returncode == 0) == success, (args, result.returncode, result.stdout, result.stderr)
        return json.loads(result.stdout or result.stderr or b'{}')

    def rpc(self, **fields):
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(6)
            sock.connect(str(self.profile / 'xh.sock'))
            sock.sendall(json.dumps(fields).encode() + b'\n')
            with sock.makefile('rb') as reader:
                return json.loads(reader.readline())

    def submit(self, session, turn_id, prompt):
        reply = self.rpc(op='submit', route=self.gateway.route(), session=session,
                         id=turn_id, prompt=prompt)
        assert reply['type'] == 'turn', reply
        deadline = time.monotonic() + 8
        while True:
            current = self.rpc(op='get', session=session, id=turn_id)
            turn = current.get('turn')
            if turn and turn['status'] in ('completed', 'cancelled', 'interrupted'):
                return turn
            assert time.monotonic() < deadline, f'turn {turn_id} did not finish: {current}'
            time.sleep(0.005)

    def wait_idle(self, timeout=8):
        deadline = time.monotonic() + timeout
        while True:
            status = self.rpc(op='status')
            if status.get('busy') == 0:
                return status
            assert time.monotonic() < deadline, f'server stayed busy: {status}'
            time.sleep(0.01)

    def summary_count(self, session):
        db = sqlite3.connect(self.profile / 'sessions.sqlite3')
        try:
            return db.execute('SELECT count(*) FROM compactions WHERE session=?', (session,)).fetchone()[0]
        finally:
            db.close()

    def __enter__(self):
        return self

    def __exit__(self, *args):
        try:
            status = self.rpc(op='status')
            if status.get('running'):
                if status.get('busy'):
                    os.kill(status['pid'], signal.SIGTERM)
                else:
                    self.run('server', 'stop')
        except OSError:
            pass
        self.gateway.close()


def messages_text(body):
    return '\n'.join(m.get('content') or '' for m in body.get('messages', [])) if isinstance(body, dict) else ''


def summary_in(body, marker):
    return any(m.get('role') == 'assistant' and marker in (m.get('content') or '')
               for m in body.get('messages', []))


def content_bytes(body):
    return sum(len(m.get('content') or '') for m in body['messages'])


def all_text(body):
    parts = []
    for message in body['messages']:
        if message.get('role') == 'user':
            parts.append(message.get('content') or '')
    return '\n'.join(parts)


def compact_rpc(h, session):
    return h.rpc(op='compact', session=session)


def test_manual_progress_cancel_failure(h):
    h.gateway.usage = {'prompt_tokens': 100, 'completion_tokens': 100}
    gw = h.gateway
    sid = h.run('new')['session']
    for index, text in enumerate(['answer one', 'answer two', 'answer three', 'answer four', 'answer five'], 1):
        gw.script = [text]
        reply = h.run('ask', '--session', sid, f'question {index}', '--request-id', f'q{index}')
        assert reply['turn']['output'] == text
    baseline_history = h.run('history', sid)['turns']
    baseline_tree = h.rpc(op='tree', session=sid)
    assert len(gw.normal_requests) == 5 and not gw.compact_requests

    a = Terminal(h.env, 'attach', sid, size=(32, 120))
    b = Terminal(h.env, 'attach', sid, size=(32, 120))
    try:
        for view in (a, b):
            view.wait(MODEL, '────')
        gate = gw.arm_compaction(hold=True, responses=['compacted summary alpha'])
        a.send('/compact\r')
        gw.wait_compactions(1)
        for view in (a, b):
            view.wait('Compacting', 'Summarizing', '20%', 'Esc to cancel')
        # A terminal joining mid-compaction receives the current state in Ready.
        late = Terminal(h.env, 'attach', sid, size=(32, 120))
        late.wait('Compacting', 'Summarizing', '20%', 'Esc to cancel')
        # Manual compaction is not a user turn and sends no ordinary prompt.
        assert len(gw.normal_requests) == 5
        assert h.rpc(op='history', session=sid)['turns'] == baseline_history
        tree = h.rpc(op='tree', session=sid)
        assert tree['nodes'] == baseline_tree['nodes'] and tree['active'] == baseline_tree['active']
        gate.set()
        for view in (a, b, late):
            view.wait_status(None, 'Compaction complete', '100%')
        late.wait_status(None, absent=('Compaction complete',))
        late.detach()
        late.close()
        gw.wait_compactions(1)
        request = gw.compact_requests[0]
        assert request['model'] == MODEL and request['reasoning_effort'] == 'persistent'
        assert 'tools' not in request and 'tool_choice' not in request
        text = all_text(request)
        for marker in ('question 1', 'answer one', 'question 2', 'answer two', 'question 3', 'answer three'):
            assert marker in text
        for marker in ('question 4', 'answer four', 'question 5', 'answer five'):
            assert marker not in text
        assert content_bytes(request) <= 128 * 1024
        assert h.rpc(op='history', session=sid)['turns'] == baseline_history
        assert h.rpc(op='tree', session=sid)['nodes'] == baseline_tree['nodes']

        # The next ordinary request replays the summary plus the two recent turns.
        gw.script = ['answer six']
        h.run('ask', '--session', sid, 'question 6')
        normal = gw.normal_requests[-1]
        assert summary_in(normal, 'compacted summary alpha')
        text = messages_text(normal)
        assert 'question 4' in text and 'answer four' in text
        assert 'question 5' in text and 'answer five' in text
        assert 'question 6' in text
        assert 'question 1' not in text and 'answer one' not in text

        # Add enough completed turns for another compaction. Cancel while the
        # provider is holding the response, on the other terminal.
        for index, text in [(7, 'answer seven'), (8, 'answer eight')]:
            gw.script = [text]
            h.run('ask', '--session', sid, f'question {index}')
        for view in (a, b):
            view.wait('answer eight')
        gate = gw.arm_compaction(hold=True, responses=['SHOULD-NOT-SAVE-CANCELLED'])
        a.send('/compact\r')
        gw.wait_compactions(2)
        for view in (a, b):
            view.wait('Summarizing', '20%', 'Esc to cancel')
        b.send('local-draft\x03!')
        b.wait('Summarizing', '  !', absent=('local-draft',))
        b.send('\x15\x1b')
        for view in (a, b):
            view.wait_status(None, 'Compaction cancelled', '20%', absent=('Esc to cancel',))
        h.wait_idle()
        gate.set()
        # Release any late provider completion, then verify no late write won.
        gw.script = ['answer nine']
        h.run('ask', '--session', sid, 'question 9')
        normal = gw.normal_requests[-1]
        assert summary_in(normal, 'compacted summary alpha')
        assert 'SHOULD-NOT-SAVE-CANCELLED' not in messages_text(normal)
        assert len(h.rpc(op='history', session=sid)['turns']) == 9

        # Provider failure preserves the old summary and raw turns.
        gw.script = ['answer ten']
        h.run('ask', '--session', sid, 'question 10')
        for view in (a, b):
            view.wait('answer ten')
        gw.arm_compaction(fail=True)
        a.send('/compact\r')
        gw.wait_compactions(3)
        for view in (a, b):
            view.wait_status(None, 'Compaction failed', '500', absent=('Esc to cancel',))
        h.wait_idle()
        gw.reset_compaction_config()
        gw.script = ['answer eleven']
        h.run('ask', '--session', sid, 'question 11')
        assert summary_in(gw.normal_requests[-1], 'compacted summary alpha')
        assert len(h.rpc(op='history', session=sid)['turns']) == 11

        # A failed durable save also keeps the old summary.
        gw.script = ['answer twelve']
        h.run('ask', '--session', sid, 'question 12')
        for view in (a, b):
            view.wait('answer twelve')
        db = sqlite3.connect(h.profile / 'sessions.sqlite3')
        try:
            db.execute("CREATE TRIGGER fail_compaction BEFORE INSERT ON compactions "
                       "BEGIN SELECT RAISE(FAIL, 'injected summary failure'); END")
            db.commit()
        finally:
            db.close()
        gw.arm_compaction(responses=['SHOULD-NOT-SAVE-FAILED'])
        a.send('/compact\r')
        gw.wait_compactions(4)
        for view in (a, b):
            view.wait_status(None, 'Compaction failed', absent=('Esc to cancel',))
        h.wait_idle()
        db = sqlite3.connect(h.profile / 'sessions.sqlite3')
        try:
            db.execute('DROP TRIGGER fail_compaction')
            db.commit()
        finally:
            db.close()
        gw.reset_compaction_config()
        gw.script = ['answer thirteen']
        h.run('ask', '--session', sid, 'question 13')
        normal = gw.normal_requests[-1]
        assert summary_in(normal, 'compacted summary alpha')
        assert 'SHOULD-NOT-SAVE-FAILED' not in messages_text(normal)
        assert len(h.rpc(op='history', session=sid)['turns']) == 13
        a.detach()
        b.detach()
    finally:
        a.close()
        b.close()


def test_chunked_summary_progress_and_budget(h):
    h.manual_only()
    gw = h.gateway
    gw.usage = {'prompt_tokens': 100, 'completion_tokens': 100}
    sid = h.run('new')['session']
    for index in range(1, 6):
        gw.script = [f'BIG-{index}-' + 'x' * (30 * 1024)]
        h.run('ask', '--session', sid, f'big question {index}')
    baseline = h.rpc(op='history', session=sid)['turns']
    first_gate = gw.arm_compaction(hold=True, responses=['FIRST-ROLLING'])
    second_gate = gw.arm_compaction(hold=True, responses=['FINAL-ROLLING'])
    a = Terminal(h.env, 'attach', sid, size=(32, 120))
    b = Terminal(h.env, 'attach', sid, size=(32, 120))
    try:
        for view in (a, b):
            view.wait(MODEL, '────')
        a.send('/compact\r')
        gw.wait_compactions(1)
        for view in (a, b):
            view.wait('Summarizing', '20%', '2 parts', 'Esc to cancel')
        first_gate.set()
        gw.wait_compactions(2)
        for view in (a, b):
            view.wait('Summarizing', '50%', '1/2 parts', 'Esc to cancel')
        second_gate.set()
        for view in (a, b):
            view.wait_status(None, 'Compaction complete', '100%')
        assert len(gw.compact_requests) == 2
        first, second = gw.compact_requests
        for body in (first, second):
            assert 'tools' not in body and 'tool_choice' not in body
            assert content_bytes(body) <= 128 * 1024
            text = all_text(body)
            assert 'omitted' not in text
            assert 'truncated' not in text
        first_text = all_text(first)
        second_text = all_text(second)
        for marker in ('BIG-1-', 'BIG-2-', 'BIG-3-'):
            assert marker in first_text + second_text
        assert 'BIG-4-' not in first_text + second_text
        assert 'BIG-5-' not in first_text + second_text
        assert 'FIRST-ROLLING' in second_text
        assert 'transcript part 2 of 2' in second_text
        assert h.rpc(op='history', session=sid)['turns'] == baseline
        gw.script = ['answer after chunks']
        h.run('ask', '--session', sid, 'question six')
        normal = gw.normal_requests[-1]
        assert summary_in(normal, 'FINAL-ROLLING')
        normal_text = messages_text(normal)
        assert 'BIG-4-' in normal_text and 'BIG-5-' in normal_text
        a.detach()
        b.detach()
    finally:
        a.close()
        b.close()


def test_auto_threshold_model_and_no_loop(h):
    gw = h.gateway
    gw.usage = {'prompt_tokens': 850, 'completion_tokens': 50}
    sid = h.run('new')['session']
    selected = h.rpc(op='select', session=sid, route=gw.route(),
                     choice={'model': OTHER, 'effort': 'low'})
    assert selected['type'] == 'selected', selected
    for index in range(1, 4):
        gw.script = [f'auto answer {index}']
        h.run('ask', '--session', sid, f'auto question {index}')
        if index < 3:
            assert not gw.compact_requests
    gw.wait_compactions(1)
    h.wait_idle()
    assert h.summary_count(sid) == 1
    compact = gw.compact_requests[0]
    assert compact['model'] == OTHER and compact['reasoning_effort'] == 'low'
    assert 'tools' not in compact and 'tool_choice' not in compact
    assert 'auto question 1' in all_text(compact)
    assert 'auto question 2' not in all_text(compact)
    assert len(h.rpc(op='history', session=sid)['turns']) == 3

    # High reported usage stays constant, but automatic compaction waits for
    # several new turns and does not loop after one completion.
    gw.script = ['auto answer 4']
    h.run('ask', '--session', sid, 'auto question 4')
    normal4 = gw.normal_requests[-1]
    assert summary_in(normal4, 'COMPACTED-SUMMARY')
    assert 'auto question 2' in messages_text(normal4)
    gw.script = ['auto answer 5']
    h.run('ask', '--session', sid, 'auto question 5')
    assert len(gw.compact_requests) == 1, gw.compact_requests
    h.wait_idle()
    assert len(h.rpc(op='history', session=sid)['turns']) == 5
    assert h.summary_count(sid) == 1

    # Queued turns wait behind an automatic compaction and then use the new
    # summary. After three new turns the high usage triggers another summary.
    gw.arm_compaction(responses=['QUEUED-SUMMARY'])
    gw.script = ['auto answer 6', 'auto answer 7']
    first = h.run('ask', '--session', sid, '--detach', 'auto question 6')['turn']
    second = h.run('ask', '--session', sid, '--detach', 'auto question 7')['turn']
    deadline = time.monotonic() + 8
    while True:
        states = [h.rpc(op='get', session=sid, id=turn['id'])['turn']['status']
                  for turn in (first, second)]
        if all(status == 'completed' for status in states):
            break
        assert time.monotonic() < deadline, states
        time.sleep(0.01)
    gw.wait_compactions(2)
    h.wait_idle()
    assert h.summary_count(sid) == 2
    assert gw.compact_requests[1]['model'] == OTHER
    normal7 = gw.normal_requests[-1]
    assert summary_in(normal7, 'QUEUED-SUMMARY')
    assert 'auto question 6' in messages_text(normal7)
    assert len(gw.normal_requests) == 7


def navigate(h, session, target):
    tree = h.rpc(op='tree', session=session)
    reply = h.rpc(op='navigate', session=session, seq=tree['seq'], target=target)
    assert reply['type'] == 'navigated', reply
    return reply


def test_branch_tool_and_old_branch_matching(h):
    gw = h.gateway
    gw.usage = {'prompt_tokens': 100, 'completion_tokens': 100}
    (h.root / 'sample').write_text('tool marker')
    sid = h.run('new', '--tools', 'read')['session']
    gw.script = ['answer one']
    h.run('ask', '--session', sid, 'question one')
    gw.script = ['answer two']
    h.run('ask', '--session', sid, 'question two')
    gw.script = [[('read', {'path': 'sample'})], 'answer three']
    h.run('ask', '--session', sid, 'question three')
    gw.script = ['answer four']
    h.run('ask', '--session', sid, 'question four')
    gw.script = ['answer five']
    h.run('ask', '--session', sid, 'question five')
    turns = h.rpc(op='history', session=sid)['turns']
    ids = [turn['id'] for turn in turns]
    assert len(ids) == 5 and turns[2]['tools']

    assert compact_rpc(h, sid)['type'] == 'compaction'
    gw.wait_compactions(1)
    h.wait_idle()
    assert h.summary_count(sid) == 1
    assert h.rpc(op='tree', session=sid)['nodes'][0]['id'].endswith(':u')

    # Fork from before the summarized cutoff: the old summary must not apply.
    navigate(h, sid, ids[1] + ':a')
    gw.script = ['branch answer']
    h.run('ask', '--session', sid, 'branch question')
    branch = gw.normal_requests[-1]
    assert not summary_in(branch, 'COMPACTED-SUMMARY')
    assert 'branch question' in messages_text(branch)

    # Returning to the old branch makes its exact-prefix summary reusable.
    navigate(h, sid, ids[4] + ':a')
    gw.script = ['old branch answer']
    h.run('ask', '--session', sid, 'old branch question')
    old_branch = gw.normal_requests[-1]
    assert summary_in(old_branch, 'COMPACTED-SUMMARY')
    assert 'question four' in messages_text(old_branch)
    assert 'question five' in messages_text(old_branch)

    # Selecting a tool boundary inside a summarized turn changes the exact
    # prefix, so the whole-turn summary cannot be reused.
    navigate(h, sid, ids[2] + ':t0')
    gw.script = ['tool branch answer']
    h.run('ask', '--session', sid, 'tool branch question')
    tool_branch = gw.normal_requests[-1]
    assert not summary_in(tool_branch, 'COMPACTED-SUMMARY')
    assert 'question three' in messages_text(tool_branch)
    assert len(gw.compact_requests) == 1


def test_restart_and_history_window_reuse(h):
    h.manual_only()
    gw = h.gateway
    gw.usage = {'prompt_tokens': 100, 'completion_tokens': 100}
    sid = h.run('new')['session']
    gw.script = ['answer one']
    h.run('ask', '--session', sid, 'q1')
    gw.script = ['answer two']
    h.run('ask', '--session', sid, 'q2')
    gw.script = ['answer three']
    h.run('ask', '--session', sid, 'q3')
    gw.arm_compaction(responses=['COMPACTED-1'])
    assert compact_rpc(h, sid)['type'] == 'compaction'
    gw.wait_compactions(1)
    h.wait_idle()
    h.run('server', 'stop')
    h.run('server', 'start')

    # Restart: the persisted summary already covers the whole prefix.
    reply = compact_rpc(h, sid)
    assert reply['type'] == 'error' and 'already compacted' in reply['message'], reply
    assert len(gw.compact_requests) == 1

    # Push the summarized turn far outside the 64-turn UI page.
    for index in range(4, 69):
        gw.script = [f'answer {index}']
        turn = h.submit(sid, f'w{index}', f'q{index}')
        assert turn['status'] == 'completed'

    history = h.rpc(op='history', session=sid)['turns']
    assert len(history) == 64
    assert history[0]['prompt'] == 'q5', history[0]
    assert all(turn['prompt'] != 'q1' for turn in history)

    # Summary reuse still works although its cutoff turn is outside the page.
    gw.script = ['answer sixty nine']
    h.run('ask', '--session', sid, 'q69')
    normal = gw.normal_requests[-1]
    assert summary_in(normal, 'COMPACTED-1')
    assert 'question one' not in messages_text(normal)
    assert 'q2' in messages_text(normal)

    # Incremental compaction uses the old summary instead of rereading q1.
    gw.arm_compaction(responses=['COMPACTED-2'])
    assert compact_rpc(h, sid)['type'] == 'compaction'
    gw.wait_compactions(2)
    h.wait_idle()
    assert h.summary_count(sid) == 2
    second = gw.compact_requests[1]
    text = all_text(second)
    assert 'COMPACTED-1' in text
    assert '\nq2\n' in text and '\nq1\n' not in text
    assert '\nq67\n' in text and '\nq68\n' not in text and '\nq69\n' not in text
    assert content_bytes(second) <= 128 * 1024

    # Another restart loads the newer summary from disk.
    h.run('server', 'stop')
    gw.script = ['answer seventy']
    h.run('ask', '--session', sid, 'q70')
    assert summary_in(gw.normal_requests[-1], 'COMPACTED-2')


def test_crash_preserves_old_summary(h):
    gw = h.gateway
    gw.usage = {'prompt_tokens': 100, 'completion_tokens': 100}
    sid = h.run('new')['session']
    for index in range(1, 6):
        gw.script = [f'crash answer {index}']
        h.run('ask', '--session', sid, f'crash question {index}')
    gw.arm_compaction(responses=['CRASH-OLD'])
    assert compact_rpc(h, sid)['type'] == 'compaction'
    gw.wait_compactions(1)
    h.wait_idle()
    assert h.summary_count(sid) == 1
    for index in (6, 7):
        gw.script = [f'crash answer {index}']
        h.run('ask', '--session', sid, f'crash question {index}')
    before = h.rpc(op='history', session=sid)['turns']
    gate = gw.arm_compaction(hold=True, responses=['LATE-SHOULD-NOT-SAVE'])
    assert compact_rpc(h, sid)['type'] == 'compaction'
    gw.wait_compactions(2)
    pid = h.rpc(op='status')['pid']
    os.kill(pid, signal.SIGKILL)
    deadline = time.monotonic() + 5
    while Path(f'/proc/{pid}').exists():
        assert time.monotonic() < deadline
        time.sleep(0.01)
    gate.set()
    h.run('server', 'start')
    assert h.rpc(op='history', session=sid)['turns'] == before
    assert h.summary_count(sid) == 1
    gw.script = ['crash answer 8']
    h.run('ask', '--session', sid, 'crash question 8')
    normal = gw.normal_requests[-1]
    assert summary_in(normal, 'CRASH-OLD')
    assert 'LATE-SHOULD-NOT-SAVE' not in messages_text(normal)
    assert len(h.rpc(op='history', session=sid)['turns']) == 8


def test_large_summary_not_truncated(h):
    h.manual_only()
    gw = h.gateway
    gw.usage = {'prompt_tokens': 100, 'completion_tokens': 100}
    sid = h.run('new')['session']
    for i in range(3):
        gw.script = [f'summary source {i}']
        h.run('ask', '--session', sid, f'summary question {i}')
    big = 'S' * (40 * 1024) + 'SUMMARY-END'
    gw.arm_compaction(responses=[big])
    assert compact_rpc(h, sid)['type'] == 'compaction'
    gw.wait_compactions(1)
    h.wait_idle()
    assert h.summary_count(sid) == 1

    gw.script = ['after summary']
    h.run('ask', '--session', sid, 'next question')
    normal = gw.normal_requests[-1]
    carried = [m['content'] for m in normal['messages']
               if m.get('role') == 'assistant'
               and 'Compacted conversation summary' in (m.get('content') or '')]
    assert len(carried) == 1
    assert carried[0].endswith('SUMMARY-END')
    assert big in carried[0]

    # A later compaction chunk also receives the full rolling summary.
    gw.arm_compaction(responses=['SECOND-SUMMARY'])
    assert compact_rpc(h, sid)['type'] == 'compaction'
    gw.wait_compactions(2)
    h.wait_idle()
    second = gw.compact_requests[1]
    assert big in all_text(second)
    assert '[summary truncated]' not in all_text(second)
    assert content_bytes(second) <= 128 * 1024


def test_capped_turn_does_not_send_an_extra_summary(h):
    gw = h.gateway
    gw.usage = {'prompt_tokens': 900, 'completion_tokens': 100}
    sid = h.run('new')['session']
    for i in range(3):
        gw.script = [f'capped answer {i}']
        turn = h.run('ask', '--session', sid, '--max-requests', '1', f'question {i}')['turn']
        assert turn['stats']['requests'] == turn['stats']['max_requests'] == 1
    h.wait_idle()
    assert not gw.compact_requests and len(gw.normal_requests) == 3
    # The same context with a subsequent unlimited turn must compact normally.
    gw.script = ['one more answer']
    h.run('ask', '--session', sid, 'no cap')
    gw.wait_compactions(1)
    h.wait_idle()
    assert h.summary_count(sid) == 1


def test_auto_compact_false(h):
    h.manual_only()
    gw = h.gateway
    gw.usage = {'prompt_tokens': 900, 'completion_tokens': 100}
    sid = h.run('new')['session']
    for i in range(3):
        gw.script = [f'manual only {i}']
        h.run('ask', '--session', sid, f'question {i}')
    h.wait_idle()
    assert not gw.compact_requests
    assert h.summary_count(sid) == 0


def test_missing_window_does_not_guess(h):
    gw = h.gateway
    gw.usage = {'prompt_tokens': 900, 'completion_tokens': 100}
    sid = h.run('new')['session']
    for i in range(3):
        gw.script = [f'no window {i}']
        h.run('ask', '--session', sid, f'question {i}')
    h.wait_idle()
    assert not gw.compact_requests
    assert h.summary_count(sid) == 0


def test_missing_usage_uses_estimate(h):
    gw = h.gateway
    gw.usage = None
    sid = h.run('new')['session']
    for i in range(3):
        gw.script = [f'estimate-{i}-' + 'x' * 1500]
        h.run('ask', '--session', sid, f'estimate question {i}')
    gw.wait_compactions(1)
    h.wait_idle()
    assert h.summary_count(sid) == 1
    compact = gw.compact_requests[0]
    text = all_text(compact)
    assert 'estimate-0-' in text
    assert 'estimate-1-' not in text
    assert content_bytes(compact) <= 128 * 1024


def main():
    with tempfile.TemporaryDirectory(prefix='xh-summary-size-') as tmp, Harness(tmp) as h:
        test_large_summary_not_truncated(h)
    with tempfile.TemporaryDirectory(prefix='xh-auto-cap-') as tmp, Harness(tmp, window=1000) as h:
        test_capped_turn_does_not_send_an_extra_summary(h)
    with tempfile.TemporaryDirectory(prefix='xh-auto-off-') as tmp, Harness(tmp, window=1000) as h:
        test_auto_compact_false(h)
    with tempfile.TemporaryDirectory(prefix='xh-no-window-') as tmp, Harness(tmp, window=None) as h:
        test_missing_window_does_not_guess(h)
    with tempfile.TemporaryDirectory(prefix='xh-auto-estimate-') as tmp, Harness(tmp, window=1000) as h:
        test_missing_usage_uses_estimate(h)
    with tempfile.TemporaryDirectory(prefix='xh-compact-manual-') as tmp, Harness(tmp) as h:
        test_manual_progress_cancel_failure(h)
    with tempfile.TemporaryDirectory(prefix='xh-compact-chunks-') as tmp, Harness(tmp) as h:
        test_chunked_summary_progress_and_budget(h)
    with tempfile.TemporaryDirectory(prefix='xh-compact-auto-') as tmp, Harness(tmp, window=1000, other_window=1000) as h:
        test_auto_threshold_model_and_no_loop(h)
    with tempfile.TemporaryDirectory(prefix='xh-compact-branch-') as tmp, Harness(tmp) as h:
        test_branch_tool_and_old_branch_matching(h)
    with tempfile.TemporaryDirectory(prefix='xh-compact-window-') as tmp, Harness(tmp) as h:
        test_restart_and_history_window_reuse(h)
    with tempfile.TemporaryDirectory(prefix='xh-compact-crash-') as tmp, Harness(tmp) as h:
        test_crash_preserves_old_summary(h)
    print('PASS: compaction, cancellation, crash, branches, large summaries, auto window/usage/estimate')


if __name__ == '__main__':
    main()
