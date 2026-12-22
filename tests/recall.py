"""Recall targets a stable queued id. The draft belongs only to the invoking terminal."""
from concurrent.futures import ThreadPoolExecutor
import tempfile
import threading
from models import request
from tools import Harness
from terminal import Terminal


def check(h):
    started, release = threading.Event(), threading.Event()

    def respond(body):
        question = body['messages'][-1]['content']
        if question == 'hold':
            started.set()
            assert release.wait(25)
            return 'free'
        assert question == 'keep'
        return 'done-keep'
    h.script = respond
    sid = h.run('new')['session']
    root = h.run('ask', '--session', sid, '--detach', 'hold')['turn']
    assert started.wait(5)
    args = dict(op='withdraw', session=sid)
    a, b = (Terminal(h.env, 'attach', sid, size=(45, 100)) for _ in range(2))
    try:
        for v in (a,b):
            v.wait('Working')
        assert request(h, **args, id=root['id'], operation='late')['type'] == 'error'
        a.send('first-draft\x1b\r')
        b.wait('1 queued', 'first-draft')
        a.send('second-draft\x1b\r')
        b.wait('2 queued', 'second-draft')
        a.send('local-text\x1b[1;3A')
        a.wait('local-text', 'second-draft', '1 queued')
        b.wait('1 queued', absent=('local-text','second-draft'))
        assert a.screen.text().index('second-draft') < a.screen.text().index('local-text')
        a.send('\x15')
        keep = h.run('ask','--session',sid,'--detach','keep')['turn']
        a.wait('2 queued')
        a.send('/queue\r')
        a.wait('Enter recall', 'first-draft', 'keep')
        a.send('\x1b[A\r')
        a.wait('1 queued', 'first-draft', absent=('Enter recall',))
        b.wait('1 queued', 'keep', absent=('first-draft',))
        a.send('\x15')
        race = h.run('ask','--session',sid,'--request-id','race','--detach','take-once')['turn']
        a.wait('2 queued')
        a.send('/queue\r')
        a.wait('Enter recall', 'take-once')
        def withdraw(token):
            return request(h,**args,id=race['id'],operation=token)['type']
        with ThreadPoolExecutor(max_workers=2) as pool:
            replies=list(pool.map(withdraw, ['r1','r2']))
        assert sorted(replies)==['error','withdrawn'], replies
        winner = ['r1','r2'][replies.index('withdrawn')]
        assert withdraw(winner)=='withdrawn'
        a.wait('1 queued', absent=('take-once',))
        a.send('\r')
        b.wait('1 queued', 'keep', absent=('take-once', 'first-draft'))
        assert [t['id'] for t in h.run('history',sid)['turns']]==[root['id'],keep['id']]
        assert h.run('ask','--session',sid,'--request-id','race','--detach','take-once',success=False)['type']=='error'
        release.set()
        b.wait_status(None, 'done-keep')
        assert len(h.requests)==2 and 'take-once' not in str(h.requests)
        for v in a,b:
            v.detach()
    finally:
        release.set()
        a.close()
        b.close()
    h.run('server','stop')
    assert [t['output'] for t in h.run('history',sid)['turns']]==['free','done-keep']
    assert withdraw(winner)=='withdrawn'
    assert 'take-once' not in str(request(h,op='tree',session=sid))
    print('PASS: Alt+Enter, Alt+Up preserves draft, /queue, stale selection and atomic recall across terminals and restart')


def check_prompt_history(h):
    from images import composer, pump
    h.script = ['response one', 'response two']
    sid = h.run('new')['session']
    for prompt in ('first prompt', 'last prompt'):
        h.run('ask', '--session', sid, prompt)
    t = Terminal(h.env, 'attach', sid)
    try:
        t.wait('response two', '────')
        up, down = '\x1b[A', '\x1b[B'
        t.send('draft' + up + up)
        pump(t, lambda: composer(t) == 'last prompt', 'last prompt')
        t.send(up)
        pump(t, lambda: composer(t) == 'first prompt', 'first prompt')
        t.send(down + down)
        t.wait('Agents 1')
        t.send('\x1b')
        t.wait(absent=('Agents 1',))
        assert composer(t) == 'draft'
        t.send('\x15')
        t.detach()
        assert len(h.requests) == 2
    finally:
        t.close()
    print('PASS: prompt history, draft restoration and agents panel')


if __name__=='__main__':
    with tempfile.TemporaryDirectory(prefix='prompts-') as tmp, Harness(tmp) as h:
        check_prompt_history(h)
    with tempfile.TemporaryDirectory(prefix='queue-') as tmp, Harness(tmp) as h:
        check(h)
