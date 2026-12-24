"""Shared /resume picker: project scope, live rows, switching and guarded deletion."""
import contextlib
import os
import select
import signal
import tempfile
import threading
import time

from terminal import Terminal
from tools import Harness


def wait_for(view, predicate, timeout=6):
    deadline = time.monotonic() + timeout
    while not predicate(view.screen.text()):
        assert select.select([view.fd], [], [], max(0, deadline - time.monotonic()))[0], view.screen.text()
        chunk = os.read(view.fd, 65536)
        view.screen.feed(chunk)
        view.seen += chunk
    return view.screen.text()


def line(text, title):
    return next((l for l in text.splitlines() if title in l), '')


def terminal(env, *args, cwd):
    with contextlib.chdir(cwd):
        return Terminal(env, *args)


def pick(view, title):
    for _ in range(8):
        if '›' in line(view.screen.text(), title):
            return
        before = view.screen.text()
        view.send('\x1b[B')
        wait_for(view, lambda s: s != before)
    raise AssertionError((title, view.screen.text()))


def ids(h):
    return {s['id'] for s in h.run('sessions')['sessions']}


def deny_delete(view, h, sid, title, reason):
    pick(view, title)
    view.send('\x7f')
    shown = wait_for(view, lambda s: reason in s and 'Esc cancel' in s)
    assert 'Delete session?' not in shown, shown
    view.send('\x1b')
    dismissed = wait_for(view, lambda s: reason not in s and 'Esc cancel' not in s)
    assert 'Resume session' in dismissed, dismissed
    assert sid in ids(h)


def check(h):
    other = h.root.parent / 'other'
    other.mkdir()
    started, release = threading.Event(), threading.Event()

    def respond(body):
        if body['messages'][-1]['content'].startswith('seed-'):
            return body['messages'][-1]['content'][5:] + '-reply'
        started.set()
        assert release.wait(8)
        return 'beta-reply'

    h.script = respond

    def new(title, cwd=h.root):
        return h.run('new', '--tools', 'read', '--title', title, cwd=cwd)['session']

    alpha, beta = new('Alpha idle'), new('Beta running')
    delta, omega = new('Delta delete'), new('Omega other', other)
    h.run('ask', '--session', delta, 'seed-delta')
    h.run('ask', '--session', omega, 'seed-omega')
    h.run('ask', '--session', alpha, 'seed-alpha')
    h.run('ask', '--session', beta, '--detach', 'hold-task')
    assert started.wait(5)
    upstream = len(h.requests)
    a = terminal(h.env, 'attach', alpha, cwd=h.root)
    b = terminal(h.env, 'attach', beta, cwd=h.root)
    p = terminal(h.env, 'resume', cwd=h.root)
    try:
        a.wait('alpha-reply')
        b.wait('hold-task', 'Working')
        p.wait('Resume session', 'Current folder')
        wait_for(p, lambda s: '1 connected' in line(s, 'Alpha idle') and 'Idle' in line(s, 'Alpha idle')
                          and '1 connected' in line(s, 'Beta running') and 'Running' in line(s, 'Beta running')
                          and '0 connected' in line(s, 'Delta delete') and 'Omega other' not in s)
        p.send('\t')
        wait_for(p, lambda s: 'All projects' in s and '0 connected' in line(s, 'Omega other')
                          and 'Idle' in line(s, 'Omega other'))
        p.send('\t')
        p.wait('Current folder', absent=('Omega other',))
        b.detach()
        b.close()
        wait_for(p, lambda s: '0 connected' in line(s, 'Beta running') and 'Running' in line(s, 'Beta running'))
        b = terminal(h.env, 'attach', beta, cwd=h.root)
        b.wait('hold-task')
        wait_for(p, lambda s: '1 connected' in line(s, 'Beta running'))
        deny_delete(p, h, beta, 'Beta running', 'Session has running or queued work')
        release.set()
        wait_for(p, lambda s: '1 connected' in line(s, 'Beta running') and 'Idle' in line(s, 'Beta running'))
        deny_delete(p, h, beta, 'Beta running', 'Session has connected clients')
        p.send('DeltaZ')
        wait_for(p, lambda s: 'DeltaZ' in s and 'Delta delete' not in s and 'Esc clear' in s)
        p.send('\x7f')
        wait_for(p, lambda s: 'DeltaZ' not in s and 'Delta delete' in s and 'Esc clear' in s)
        p.send('\x1b')
        wait_for(p, lambda s: 'Resume session' in s and 'Alpha idle' in s and 'Beta running' in s and 'Esc close' in s)
        p.send('DeltaZ')
        wait_for(p, lambda s: 'DeltaZ' in s and 'Delta delete' not in s)
        p.send('\x15')
        wait_for(p, lambda s: 'Alpha idle' in s and 'Beta running' in s)
        pick(p, 'Delta delete')
        p.send('\x7f')
        p.wait('Delete session?')
        p.send('\x1b')
        wait_for(p, lambda s: 'Delete session?' not in s and 'Delta delete' in s)
        assert delta in ids(h)
        pick(p, 'Delta delete')
        p.send('\x7f')
        p.wait('Delete session?')
        before = len(h.requests)
        p.send('\r')
        wait_for(p, lambda s: 'Delta delete' not in s)
        assert delta not in ids(h) and len(h.requests) == before
        assert h.run('history', delta, success=False)['type'] == 'error'
        p.send('\x1b')
        p.wait(absent=('Resume session',))
        assert p.process.wait(timeout=3) == 0
        p.check_restored()
        a.send('/resume\r')
        a.wait('Resume session', 'Current folder', absent=('Omega other',))
        pick(a, 'Beta running')
        a.send('\r')
        wait_for(a, lambda s: 'beta-reply' in s and 'alpha-reply' not in s)
        b.send('/status\r')
        b.wait('2 connected')
        assert len(h.requests) == upstream
        a.send('/res\t')
        a.wait('/resume')
        a.send('\r')
        a.wait('Current folder', '[current] Beta running')
        a.send('\tOmega\r')
        a.wait('omega-reply', absent=('Resume session', 'beta-reply'))
        a.send('/status\r')
        a.wait('Omega other', '1 connected')
        b.wait('1 connected')
        a.send('/resume\r')
        a.wait('Current folder', '[current] Omega other', absent=('Alpha idle',))
        a.send('\x7f')
        a.wait('Cannot delete the current session', 'Esc cancel', absent=('Delete session?',))
        a.send('\x1b')
        a.wait('Resume session', '[current] Omega other', absent=('Cannot delete the current session', 'Esc cancel'))
        assert omega in ids(h)
        a.process.send_signal(signal.SIGTERM)
        a.wait('Detached.', omega)
        assert a.process.wait(timeout=3) == 0
        a.check_restored()
        b.detach()
    finally:
        release.set()
        for view in (p, a, b):
            view.close()
    print('PASS: shared resume picker, folder scope, live status, guards, deletion and /resume switch')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-resume-') as tmp, Harness(tmp) as harness:
        check(harness)
