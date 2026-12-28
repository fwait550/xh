"""Run against Chromium using the agent-browser CLI and the local model fixture."""
import os
import subprocess
import tempfile
import time
from tools import BINARY, Harness, PRIVATE


def browser(*cmd):
    args = dict(os.environ, AGENT_BROWSER_SESSION=f'xh-smoke-{os.getpid()}')
    proc = subprocess.run(['agent-browser', *cmd], env=args, text=True,
                          capture_output=True, timeout=25)
    assert proc.returncode == 0, proc.stderr
    return proc.stdout.strip()


def check(h):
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
        browser('wait', '.pair .language')
        if browser('eval', 'document.documentElement.lang === "en"') == 'true':
            browser('click', '.pair .language')
        wait_for('连接这台设备')
        browser('fill', 'input[placeholder="我的笔记本电脑"]', 'Desktop')
        browser('click', 'form button.primary')
        wait_for('暂无会话')
        browser('reload')
        wait_for('暂无会话')
        assert browser('eval', '''(() => {
            const style = getComputedStyle(document.querySelector('.sessions-empty'));
            return style.paddingTop === style.paddingBottom && parseInt(style.paddingLeft) >= 10
        })()''') == 'true'
        browser('click', '.rail .language')
        wait_for('No sessions yet')
        browser('click', 'button.new')
        mode = 'dialog .mode-field [role=combobox]'
        assert browser('eval', '''document.querySelectorAll('dialog input').length === 1 &&
            !document.querySelector('select,datalist')''') == 'true'
        assert browser('get', 'text', mode) == 'Full'
        browser('click', mode)
        browser('wait', 'dialog [role=option]')
        assert browser('eval', '''[...document.querySelectorAll('dialog [role=option]')]
            .map(el=>el.innerText.trim()).join() === 'Read,Edit,Full' ''') == 'true'
        browser('press', 'Home')
        browser('press', 'Enter')
        assert browser('get', 'text', mode) == 'Read'
        browser('click', 'dialog button[aria-label=Close]')
        browser('wait', '--fn', '!document.querySelector("#create-title")')
        browser('click', 'button.new')
        assert browser('get', 'text', mode) == 'Full'
        browser('fill', '#directory', 'unsaved directory')
        browser('focus', 'dialog button[aria-label=Close]')
        browser('press', 'Escape')
        browser('wait', '--fn', '!document.querySelector("#create-title")')
        browser('click', 'button.new')
        assert browser('get', 'value', '#directory') == ''
        child = h.root / '测试 A & B'
        child.mkdir()
        browser('fill', '#directory', str(h.root))
        browser('click', 'button[aria-label="Browse directories"]')
        wait_for(child.name)
        # Simulate a slow remote filesystem. Both the dialog and its contents
        # must stay in place while the next directory is loading.
        browser('eval', '''(() => {
            const original = window.fetch;
            window.fetch = (...args) => {
                window.fetch = original;
                return new Promise(resolve => window.complete = () => resolve(original(...args)));
            };
            window.bounds = () => JSON.stringify(document.querySelector('dialog').getBoundingClientRect());
            window.before = window.bounds();
        })()''')
        browser('click', '.folders button[title$="测试 A & B"]')
        browser('wait', '.folders[aria-busy=true]')
        assert browser('eval', '''window.bounds() === window.before &&
            !!document.querySelector('.folders button[title$="测试 A & B"]')''') == 'true'
        browser('eval', 'window.complete()')
        wait_for('No subdirectories')
        assert browser('eval', 'window.bounds() === window.before') == 'true'
        assert browser('eval', '''document.querySelector('dialog button.primary').disabled''') == 'true'
        browser('click', 'button[aria-label="Parent directory"]')
        wait_for(child.name)
        browser('click', '.browser .accept')
        assert browser('get', 'value', '#directory') == str(h.root.resolve())
        browser('click', 'dialog[open] .primary')
        browser('fill', 'textarea', 'Summarize the project')
        browser('click', '.rail .language')
        browser('wait', '.composer [aria-label="访问模式"]')
        wait_for('主代理')
        wait_for('会话树')
        browser('wait', 'input[aria-label="搜索已加载的历史消息"]')
        assert browser('get', 'value', 'textarea') == 'Summarize the project'
        assert browser('get', 'text', '.composer [aria-label="访问模式"]') == '完全访问'
        browser('click', '.rail .language')
        browser('click', '[aria-label=Send]')
        wait_for('Ready for review')
        wait_for('README.md')
        assert len(h.requests) == 2
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-desktop.png')
        session = h.run('sessions')['sessions'][0]['id']
        h.run('ask', '--session', session, 'What changed?')
        wait_for('Second response')
        browser('reload')
        wait_for('Second response')
        wait_for('README.md')
        browser('click', '[data-tab=tree]')
        wait_for(PRIVATE)
        browser('wait', '[role=treeitem][aria-current=true]')
        assert browser('eval', '''[...document.querySelectorAll('[role=treeitem]')].some(node => node.textContent.includes('README.md'))''') == 'true'
        browser('fill', '.tree-search-input', 'Second response')
        assert browser('eval', 'document.querySelectorAll("[role=treeitem]").length === 1') == 'true'
        browser('press', 'Escape')
        browser('press', 'ArrowDown')
        browser('press', 'Home')
        browser('press', 'ArrowLeft')
        assert browser('eval', '''document.querySelector('.tree-row.selected').ariaExpanded === 'false' ''') == 'true'
        browser('press', 'ArrowRight')
        browser('press', 'End')
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-tree.png')
        browser('click', '[data-tab=agents]')
        h.script = ['Worker first reply', 'Worker second reply']
        h.run('ask', '--session', session, '/agent reader Inspect notes')
        browser('fill', '.composer textarea', 'Unsent main draft')
        browser('click', '.agent-select[data-agent=reader]')
        browser('wait', '.agent-conversation textarea')
        wait_for('Worker first reply')
        assert browser('eval', '''document.querySelector('.agent-conversation').innerText.includes('Worker first reply') &&
            document.querySelector('.composer').offsetWidth === 0 && !document.querySelector('dialog[open]')''') == 'true'
        browser('fill', '.agent-conversation textarea', 'Follow up')
        browser('press', 'Enter')
        wait_for('Worker second reply')
        assert h.requests[-1]['messages'][-1]['content'] == 'Follow up'
        browser('fill', '.agent-conversation textarea', 'Worker draft')
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-worker.png')
        browser('click', '.back-main')
        assert browser('get', 'value', '.composer textarea') == 'Unsent main draft'
        browser('set', 'viewport', '390', '844')
        browser('wait', '500')
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-mobile.png')
        browser('click', '[aria-label="Session details"]')
        wait_for('Agents')
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-mobile-panel.png')
        assert browser('eval', 'document.documentElement.scrollWidth <= innerWidth') == 'true'
        browser('click', '.agent-select[data-agent=reader]')
        browser('wait', '.agent-conversation textarea')
        assert browser('get', 'value', '.agent-conversation textarea') == 'Worker draft'
        assert browser('eval', '!document.querySelector(".details")') == 'true'
        browser('click', '.back-main')
        browser('click', '[aria-label="Session details"]')
        browser('click', 'button[title="Close agent"]')
        browser('wait', '.agent-card.archived .progress-line .mono-num')
        assert 'Completed' in browser('get', 'text', '.agent-card.archived')
        assert browser('eval', '!document.querySelector(".archived .agent-actions")') == 'true'
        browser('click', '.archived .agent-select')
        wait_for('Archived agent is read-only')
        wait_for('Worker second reply')
        assert browser('eval', '!document.querySelector(".agent-conversation textarea")') == 'true'
        # On mobile the close notification briefly overlays the back button.
        browser('wait', '--fn', '!document.querySelector("[data-sonner-toast]")')
        browser('click', '.back-main')
        browser('click', '[aria-label="Sessions"]')
        browser('click', '.rail .language')
        browser('click', 'button.new')
        browser('click', 'button[aria-label="浏览目录"]')
        wait_for(child.name)
        assert browser('eval', '''['dialog', '.browser', '.path'].every(s=>{
          const el=document.querySelector(s);return el.scrollWidth <= el.clientWidth && el.getBoundingClientRect().right <= innerWidth;
        })''') == 'true'
        if 'XH_SCREENSHOT' in os.environ:
            browser('screenshot', '/tmp/xh-directory.png')
        browser('click', '.browser .accept')
        browser('click', 'dialog button[aria-label="关闭"]')
        browser('click', '.rail .language')
        assert len(h.requests) == 5
        device = h.run('web', 'devices')['data']['devices'][0]['id']
        # A URL-safe device ID can start with '-'. Keep all flags before '--'.
        subprocess.run([BINARY, 'web', 'revoke', '--json', '--', device], cwd=h.root,
                       env=h.env, check=True, capture_output=True, timeout=12)
        wait_for('Connect this device')
        print('Browser pairing, model, tools, CLI sync, mobile and revocation passed')
    finally:
        browser('close')


def check_summary(h):
    from compact import compact_rpc
    sid = h.run('new')['session']
    data = h.run('web', 'pair')['data']
    for i in range(3):
        h.gateway.script = [f'answer {i}']
        h.submit(sid, f'turn{i}', f'prompt {i}')
    text = 'Summary <img src=x onerror=alert(1)>\n项目当前进展\n' + 'Next action\n' * 30 + 'END'
    h.gateway.arm_compaction(responses=[text])
    try:
        browser('open', data['url'] + '/#/pair?code=' + data['code'])
        browser('wait', 'form input')
        browser('fill', 'form input', 'Summary test')
        browser('click', 'form button.primary')
        browser('wait', '.rail .new')
        browser('open', data['url'] + '/#/' + sid)
        browser('wait', '.timeline li.turn')
        assert compact_rpc(h, sid)['type'] == 'compaction'
        h.wait_idle()
        for width, height in [(1280, 720), (390, 844)]:
            browser('set', 'viewport', str(width), str(height))
            browser('wait', '.compaction-head')
            assert browser('get', 'attr', '.compaction-head', 'aria-expanded') == 'false'
            browser('click', '.compaction-head')
            browser('wait', '.compaction-summary')
            assert browser('get', 'text', '.compaction-summary') == text
            assert browser('eval', '''!document.querySelector('.compaction-summary img') &&
               document.documentElement.scrollWidth <= innerWidth &&
               document.querySelector('.compaction-head').getBoundingClientRect().top >= 0''') == 'true'
            browser('click', '.compaction-head')
            browser('wait', '--fn', '!document.querySelector(".compaction-panel")')
            browser('reload')
        assert len(h.gateway.requests) == 4
        print('PASS: live Web summary, safe text, toggle, reload and mobile')
    finally:
        browser('close')


if __name__ == '__main__':
    from compact import Harness as CompactHarness
    with tempfile.TemporaryDirectory() as tmp, Harness(tmp) as harness:
        check(harness)
    with tempfile.TemporaryDirectory() as tmp, CompactHarness(tmp) as harness:
        check_summary(harness)
