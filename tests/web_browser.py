"""Run against Chromium using the agent-browser CLI and the local model fixture."""
import os
import subprocess
import tempfile
import time
from tools import Harness


def check(h):
    args = dict(os.environ, AGENT_BROWSER_SESSION=f'xh-smoke-{os.getpid()}')
    def browser(*cmd):
        proc = subprocess.run(['agent-browser', *cmd], env=args, text=True,
                              capture_output=True, timeout=25)
        assert proc.returncode == 0, proc.stderr
        return proc.stdout.strip()

    def wait_for(text):
        until = time.time()+8
        while time.time()<until:
            value = browser('get', 'text', 'body')
            if text in value:
                return
            time.sleep(.15)
        raise AssertionError((text, value, browser('errors')))

    data = h.run('web', 'pair')['data']
    h.script = [[('read', {'path': 'README.md'})], '**Ready for review**', 'Second response']
    (h.root / 'README.md').write_text('Hello web')
    try:
        browser('open', data['url'] + '/#/pair?code=' + data['code'])
        browser('fill', 'input[placeholder="My laptop"]', 'Desktop')
        browser('click', 'form button.primary')
        wait_for('New session')
        browser('click', 'button.new')
        browser('fill', 'input[placeholder="Session name"]', 'Review the project')
        browser('fill', 'input[list=projects]', str(h.root))
        browser('click', 'dialog[open] .primary')
        browser('fill', 'textarea', 'Summarize the project')
        browser('click', '[aria-label=Send]')
        wait_for('Ready for review')
        wait_for('README.md')
        assert len(h.requests) == 2
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-desktop.png')
        session = h.run('sessions')['sessions'][0]['id']
        h.run('ask', '--session', session, 'What changed?')
        wait_for('Second response')
        browser('set', 'viewport', '390', '844')
        browser('wait', '500')
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-mobile.png')
        browser('click', '[aria-label="Session details"]')
        wait_for('Agents')
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-mobile-panel.png')
        assert browser('eval', 'document.documentElement.scrollWidth <= innerWidth') == 'true'
        assert len(h.requests) == 3
        h.run('web', 'revoke', h.run('web', 'devices')['data']['devices'][0]['id'])
        wait_for('Connect this device')
        print('Browser pairing, model, tools, CLI sync, mobile and revocation passed')
    finally:
        browser('close')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as tmp, Harness(tmp) as harness:
        check(harness)
