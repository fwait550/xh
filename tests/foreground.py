"""An in-flight command yields without restarting. Only explicit cancellation kills it."""
import os
import tempfile
import time
from tools import Harness
from terminal import Terminal


def check(h, cancel):
    command = 'echo $$ >> starts; read x < gate; echo report-$x'
    os.mkfifo(h.root / 'gate')
    sid = h.run('new', '--tools', 'full')['session']
    def respond(body):
        last = body['messages'][-1]['content']
        if last == 'run':
            return [('shell', {'command': command}), ('shell', {'command': 'touch stale'})]
        if last == '你好':
            assert 'background' in str(body['messages'])
            return 'HELLO'
        assert 'report-success' in last
        return 'all-done'
    h.script = respond
    view = Terminal(h.env, 'attach', sid, size=(40, 120))
    try:
        view.wait('────')
        view.send('run\r')
        view.wait_status('Running', 'shell echo', 'running')
        end = time.monotonic()+4
        marker = h.root / 'starts'
        while not marker.exists() or not marker.stat().st_size:
            assert time.monotonic() < end
        pid = int(marker.read_text())
        view.send('你好\r')
        view.wait_status('Running', 'HELLO', 'background', absent=('all-done',))
        os.kill(pid, 0)
        assert not (h.root / 'stale').exists()
        if cancel:
            view.send('\x1b')
            view.wait_status(None, 'Cancelled')
            end=time.monotonic()+4
            while True:
                try:
                    os.kill(pid,0)
                except ProcessLookupError:
                    break
                assert time.monotonic()<end
        else:
            fd=os.open(h.root/'gate', os.O_WRONLY|os.O_NONBLOCK)
            os.write(fd,b'success\n')
            os.close(fd)
            view.wait_status(None, 'all-done', 'report-success', absent=('background',))
        assert marker.read_text().splitlines()==[str(pid)]
        assert not (h.root/'stale').exists()
        view.detach()
    finally:
        view.close()
    turn=h.run('history',sid)['turns'][0]
    assert [s['status'] for s in turn['tools']]==['stopped' if cancel else 'done']
    print('PASS: original shell yielded once, later effects skipped,', 'group cancelled' if cancel else 'report delivered')


if __name__=='__main__':
    for cancel in [False, True]:
        with tempfile.TemporaryDirectory(prefix='xh-yield-') as base, Harness(base) as h:
            check(h,cancel)
