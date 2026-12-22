"""A local client pairs two isolated execution hosts and copies a text branch."""
import json
import subprocess
import tempfile
import time
from tools import BINARY, Harness


def pair(client, host, name):
    data = host.run('web', 'pair')['data']
    p = subprocess.run([BINARY, 'remote', '--url', data['url'], 'pair', '--name', name, '--json'],
                       cwd=client.root, env=client.env, input=data['code'].encode(),
                       capture_output=True, timeout=10)
    assert p.returncode == 0, p.stderr
    assert data['code'] not in p.stdout.decode()
    json.loads(p.stdout)


def check(source, target):
    pair(source, source, 'desktop')
    pair(source, target, 'laptop')
    assert set(source.run('remote', 'overview')) == {'desktop', 'laptop'}
    session = source.run('new', '--title', 'Source')['session']
    source.script = ['Answer from the desktop']
    source.run('remote', '--host', 'desktop', 'send', session, 'First message')
    for _ in range(100):
        rows = source.run('remote', '--host', 'desktop', 'list')['sessions']
        if rows and not rows[0]['running'] and not rows[0]['queued']:
            break
        time.sleep(.05)
    result = source.run('remote', '--host', 'desktop', 'transfer', session,
                        '--to', 'laptop', '--directory', str(target.root))
    copied = result['session']
    assert copied != session and not target.requests
    target.script = ['Answer from the laptop']
    target.run('ask', '--session', copied, 'Continue')
    messages = json.dumps(target.requests[0]['messages'])
    assert 'First message' in messages and 'Answer from the desktop' in messages
    assert len(source.requests) == len(target.requests) == 1
    source.run('remote', 'forget', 'laptop')
    assert set(source.run('remote', 'overview')) == {'desktop'}
    print('Remote pairing, send, overview, cross-host import and continuation passed')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
        with Harness(a) as source, Harness(b) as target:
            check(source, target)
