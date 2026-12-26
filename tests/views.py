"""A terminal can follow a named worker without switching another viewer."""
import json
import re
import signal
import tempfile
import termios
import threading
import time
from terminal import Terminal
from models import configure
from tools import Harness, MODEL, OTHER, delegate, can_delegate


def check(h):
    configure(h)
    (h.root / 'notes.txt').write_text('unique-preview-marker')
    started, release = threading.Event(), threading.Event()

    def respond(body):
        last = body['messages'][-1]
        if can_delegate(body):
            if last['role'] == 'tool':
                return 'main-only'
            return [delegate(action='message', name='reader', message='private task'),
                    delegate(action='wait', name='reader')]
        if last['role'] == 'tool':
            assert 'unique-preview-marker' in last['content']
            started.set()
            assert release.wait(12)
            return 'worker-complete'
        if last['content'] == 'private task':
            return 'worker-history'
        if last['content'] == 'inspect':
            return [('read', {'path': 'notes.txt'})]
        assert last['content'] == 'worker-draft'
        return 'received follow-up'

    h.script = respond
    sid = h.run('new', '--tools', 'read')['session']
    h.run('ask', '--session', sid, 'start')
    a, b = (Terminal(h.env, 'attach', sid, size=(54, 120)) for _ in range(2))
    try:
        for v in a, b:
            v.wait('main-only', MODEL, 'agent reader · message', 'agent reader · wait',
                   absent=('worker-history', 'private task', '· done'))
        a.send('/agent reader inspect\r')
        assert started.wait(5)
        b.send('\x1b[Z')
        a.wait(' · low')
        b.wait(' · low')
        a.send('main-draft\x18')
        a.wait('Agents 2', 'main', '└─ reader', 'inspect', 'working ', MODEL.rsplit('/', 1)[-1] + ' persistent', 'Enter switch', absent=('default',))
        elapsed = re.search(r'working (\d+)s', a.screen.text())
        assert elapsed, a.screen.text()
        a.wait(absent=(elapsed.group(0),))
        assert re.search(r'working (\d+)s', a.screen.text())
        before = len(a.seen)
        a.send('\x1b[B')
        a.wait('worker-history', 'inspect', 'read notes.txt', absent=('main-only', 'main-draft'))
        update = a.seen[before:]
        label = re.findall(rb'\x1b\[([0-9;]+)mpersistent', update)[-1]
        rules = re.findall(rb'\x1b\[([0-9;]+)m' + '─'.encode(), update)
        assert len(rules) >= 2 and len(set(rules)) == 1 and label != rules[0], (rules, label)
        a.send('\x1b')
        a.wait('main-draft', 'main-only', absent=('worker-history',))
        a.send('\x18\x1b[B\rworker-draft')
        a.wait('worker-history', '  worker-draft', absent=('main-draft', 'main-only'))
        a.send('\x0f')
        a.wait('unique-preview-marker')
        a.send('\x10\x1b[Z')
        a.wait('Select main', 'worker-draft', 'persistent')
        b.send('local-draft\x0f')
        b.wait('main-only', 'local-draft', MODEL, ' · low', 'Input', 'Report from reader',
               absent=('unique-preview-marker', OTHER.rsplit('/', 1)[-1], 'notes.txt', 'read · done'))
        b.send('\x0f')
        b.wait('main-only', absent=('worker-history', 'Input', 'unique-preview-marker'))
        a.send('\x18\x1b[A\r')
        a.wait('  main-draft', 'main-only', absent=('worker-draft',))
        a.send('\x15\x1b[B')
        a.wait('Agents', 'main', 'reader')
        a.send('\x1b[B\r')
        a.wait('  worker-draft', 'worker-history')
        release.set()
        a.wait_status(None, 'worker-complete')
        a.send('\r')
        a.wait_status(None, 'received follow-up')
        a.detach()
        b.detach()
    finally:
        release.set()
        a.close()
        b.close()
    h.run('server', 'stop')
    a = Terminal(h.env, 'attach', sid, size=(42, 120))
    try:
        a.wait('main-only', 'received follow-up', absent=('notes.txt', '· done'))
        a.send('/agents\r\x1b[B')
        a.wait('worker-history', 'received follow-up', 'read notes.txt', absent=('main-only',))
        a.send('\r\x0f')
        a.wait('unique-preview-marker', absent=('main-only',))
        a.send('\x18\x1b[A\r')
        a.wait('main-only', absent=('worker-history', 'unique-preview-marker'))
        a.send('/close reader\r\x18')
        a.wait('reader', '[archived]', 'completed')
        a.send('\x1b[B\r')
        a.wait('worker-history', 'received follow-up', '[archived]')
        a.send('should not send\r')
        a.wait('Archived agent is read-only')
        a.send('\x15\x18\x1b[A\r')
        a.wait('main-only', absent=('worker-history',))
        a.detach()
    finally:
        a.close()
    print('PASS: agent preview, independent drafts and viewers, running tools, follow-up and restart')


def check_escape(h):
    configure(h)
    agents = h.root / '.xh' / 'agents'
    agents.mkdir(parents=True)
    (agents / 'reader.md').write_text(
        '---\ndescription: Reader role\ntools: [read]\nmcp_servers: []\n---\nreader-role')
    started, release = threading.Event(), threading.Event()

    def respond(body):
        last = body['messages'][-1]
        if can_delegate(body):
            assert last['role'] == 'user' and last['content'] == 'main-follow-up', last
            return 'main-reply'
        assert last['role'] == 'user' and last['content'] == 'inspect', last
        started.set()
        assert release.wait(12)
        return 'child-done'

    h.script = respond
    sid = h.run('new', '--title', 'Main status title', '--tools', 'read')['session']
    view = Terminal(h.env, 'attach', sid, size=(44, 120))
    try:
        view.wait('────', MODEL)
        view.send('/agent reader inspect\r')
        assert started.wait(5), 'subagent did not start'
        view.send('\x18')
        view.wait('Agents 2', 'reader', 'Enter switch')
        view.send('\x1b[B\r')
        view.wait('@reader', 'inspect', 'Working')
        view.send('/status\r')
        view.wait('1 connected', 'session read · reader', 'Main status title', sid, 'Working')
        row = next(line for line in view.screen.text().splitlines() if '1 connected' in line)
        assert re.findall(r'\b[0-9a-f]{32}\b', row) == [sid], row
        view.screen.resize(12, 50)
        termios.tcsetwinsize(view.slave, (12, 50))
        view.process.send_signal(signal.SIGWINCH)
        view.wait('1 connected', sid)
        narrow = next(line for line in view.screen.text().splitlines() if '1 connected' in line)
        assert sid in narrow, narrow
        view.screen.resize(44, 120)
        termios.tcsetwinsize(view.slave, (44, 120))
        view.process.send_signal(signal.SIGWINCH)
        view.wait('1 connected', 'session read · reader', sid)
        view.send('\x1b')
        view.wait(absent=('connected',))
        view.send('/mode full\r')
        view.wait('Agent access follows its profile and session mode', 'Working')
        assert len(h.requests) == 1
        view.send('child-draft')
        view.wait('  child-draft')
        view.send('\x18')
        view.wait('Agents 2', 'reader', 'Enter switch')
        view.send('\x1b')
        view.wait('@reader', '  child-draft', 'Working', absent=('Agents 2', '! Interrupted'))
        view.send('\x1b')
        view.wait_status(None, '@reader', '  child-draft', '! Interrupted')
        release.set()
        view.send('\x18\x1b[A\r')
        view.wait('/agent reader inspect', absent=('@reader', '  child-draft'))
        view.send('main-follow-up\r')
        view.wait_status(None, 'main-reply')
        assert h.run('history', sid)['turns'][-1]['output'] == 'main-reply'
        view.detach()
    finally:
        release.set()
        view.close()
    print('PASS: focused agent Esc cancels only worker, keeps draft, main continues, list closes first')


def check_direct_targeting_without_main_blocking(h):
    configure(h)
    gate = h.root / 'main-gate'
    shell_started = h.root / 'shell-started'
    worker_started = threading.Event()
    worker_release = threading.Event()
    followup_started = threading.Event()
    helper_started = threading.Event()
    queued_started = threading.Event()
    parent_requests = []

    def respond(body):
        if can_delegate(body):
            parent_requests.append(body)
            text = json.dumps(body['messages'], ensure_ascii=False)
            if len(parent_requests) == 1:
                return [
                    delegate(action='message', name='reader', message='initial-worker-task'),
                    ('shell', {'command': f'touch "{shell_started}"; while [ ! -f "{gate}" ]; do sleep 0.05; done; echo MAIN_SHELL_DONE'}),
                ]
            assert 'MAIN_SHELL_DONE' in text, text
            assert 'updated-worker-answer' in text, text
            assert 'followup-worker-answer' in text, text
            assert 'helper-worker-answer' in text, text
            assert 'queued-after-main' not in text, text
            return 'MAIN_FINAL_ANSWER'
        last = body['messages'][-1]['content']
        if last == 'initial-worker-task':
            worker_started.set()
            assert worker_release.wait(12)
            return 'stale-worker-answer'
        if last == 'new-worker-direction':
            return 'updated-worker-answer'
        if last == 'follow-up-while-main-blocked':
            followup_started.set()
            return 'followup-worker-answer'
        if last == 'wake-now':
            helper_started.set()
            return 'helper-worker-answer'
        if last == 'queued-after-main':
            queued_started.set()
            return 'queued-worker-answer'
        raise AssertionError(f'unexpected worker prompt: {last!r}')

    h.script = respond
    sid = h.run('new', '--tools', 'full')['session']
    view = Terminal(h.env, 'attach', sid, size=(44, 120))
    try:
        view.wait('────', MODEL)
        view.send('start-blocked-main\r')
        assert worker_started.wait(5), 'worker did not start'
        deadline = time.monotonic() + 5
        while not shell_started.exists():
            assert time.monotonic() < deadline, 'main shell did not start'
            time.sleep(0.02)

        # 1. Steer running subagent via Ctrl+X focused view while main is blocked in shell.
        view.send('\x18')
        view.wait('Agents 2', 'reader', 'Enter switch')
        view.send('\x1b[B\r')
        view.wait('@reader', 'initial-worker-task', 'Working')
        view.send('new-worker-direction\r')
        view.wait(
            '@reader',
            'new-worker-direction',
            'updated-worker-answer',
            absent=('Queued', 'stale-worker-answer'),
        )
        assert not gate.exists()

        # 2. Wake now-idle subagent from focused view while main is still blocked in shell.
        view.send('follow-up-while-main-blocked\r')
        assert followup_started.wait(5), 'idle worker did not wake while main blocked'
        view.wait(
            '@reader',
            'follow-up-while-main-blocked',
            'followup-worker-answer',
            absent=('Queued',),
        )
        assert not gate.exists()

        # 3. Wake new subagent via /agent in main composer while main is still blocked,
        #    and verify Alt+Enter still explicitly queues for the next main turn.
        view.send('\x18\x1b[A\r')
        view.wait('Running', absent=('@reader', 'MAIN_FINAL_ANSWER'))
        view.send('/agent helper wake-now\r')
        assert helper_started.wait(5), '/agent helper did not start while main blocked'
        assert not gate.exists()

        view.send('/agent helper queued-after-main\x1b\r')
        view.wait_status('Running', '1 queued', absent=('MAIN_FINAL_ANSWER',))
        assert not queued_started.is_set()

        # Unblock main's shell and verify reports + queued turn complete cleanly.
        gate.write_text('go')
        assert queued_started.wait(5), 'Alt+Enter queued /agent did not run after main turn'
        view.wait_status(
            None,
            'MAIN_FINAL_ANSWER',
            'queued-worker-answer',
            absent=('1 queued', 'stale-worker-answer'),
        )
        turns = h.run('history', sid)['turns']
        assert len(turns) == 2, turns
        assert turns[0]['output'].endswith('MAIN_FINAL_ANSWER'), turns[0]
        assert turns[1]['prompt'] == '/agent helper queued-after-main', turns[1]
        assert turns[1]['output'] == 'queued-worker-answer', turns[1]
        view.detach()
    finally:
        worker_release.set()
        gate.write_text('go')
        view.close()
    h.run('server', 'stop')
    reopened = Terminal(h.env, 'attach', sid, size=(44, 120))
    try:
        reopened.wait('MAIN_FINAL_ANSWER', 'queued-worker-answer')
        reopened.send('/agents\r\x1b[B\x1b[B\r')
        reopened.wait(
            '@reader',
            'initial-worker-task',
            'new-worker-direction',
            'updated-worker-answer',
            'follow-up-while-main-blocked',
            'followup-worker-answer',
        )
        reopened.detach()
    finally:
        reopened.close()
    print('PASS: direct subagent steering and waking bypass main-turn blocking while Alt+Enter still queues')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-view-') as tmp, Harness(tmp) as harness:
        check(harness)
    with tempfile.TemporaryDirectory(prefix='xh-escape-') as tmp, Harness(tmp) as harness:
        check_escape(harness)
    with tempfile.TemporaryDirectory(prefix='xh-direct-subagent-') as tmp, Harness(tmp) as harness:
        check_direct_targeting_without_main_blocking(harness)
