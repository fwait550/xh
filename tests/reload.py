"""Exercise /reload over the private terminal connection with a local gateway."""
import tempfile
from pathlib import Path

from empty import terminal
from registry import Harness, MODEL
from shell import ask
from tools import names


def check_first_model(h):
    (h.profile / 'settings.json').unlink()
    term = terminal(h)
    try:
        term.wait('No model configured')
        h.save()
        term.send('/reload\r')
        term.wait('Reloaded settings', 'Select a model with /model')
        term.send(f'/model lab {MODEL}\r')
        term.wait('lab · ' + MODEL)
        assert not h.requests and not h.run('sessions')['sessions']
        h.script = ['draft-answer']
        term.send('first-prompt\r')
        term.wait('draft-answer')
        term.detach()
    finally:
        term.close()
    print('PASS: configure an empty draft and select its first model without a restart')


def check_model_reload(h):
    h.config.update(mode='read', shell_path='/bin/bash')
    h.save()
    h.script = ['original-answer']
    sid = h.run('ask', 'original-prompt')['session']
    pid = h.run('server', 'status')['pid']
    viewer = terminal(h, 'attach', sid)
    h.env['LAB_KEY'] = 'updated-credential'
    editor = terminal(h, 'attach', sid)
    try:
        for term in (editor, viewer):
            term.wait('original-answer', 'lab · ' + MODEL)
        viewer.send('local-draft')
        viewer.wait('local-draft')
        (Path(h.env['HOME']) / '.bash_profile').write_text('touch "$HOME/ran-login"\n')
        (h.profile / 'models.json').write_text('{')
        editor.send('/reload\r')
        editor.wait('Reload failed', 'invalid model configuration', 'lab · ' + MODEL)
        h.providers = {'renamed': h.providers['lab']}
        h.config.update(provider='renamed', mode='full')
        h.save()
        editor.send('/reload\r')
        editor.wait('Reloaded settings', 'Select a model with /model')
        viewer.wait('Select a model with /model', 'local-draft')
        assert not (Path(h.env['HOME']) / 'ran-login').exists()
        assert h.run('server', 'status')['pid'] == pid
        assert len(h.requests) == 1 and h.meta[0]['auth'] == 'Bearer initial-credential'
        editor.send('/model\r')
        editor.wait('[renamed] ' + MODEL)
        editor.send('\r')
        for term in (viewer, editor):
            term.wait('renamed · ' + MODEL, 'original-answer')
        h.script = ['updated-answer']
        editor.send('continue\r')
        viewer.wait('updated-answer', 'local-draft')
        assert h.meta[-1]['auth'] == 'Bearer updated-credential'
        assert 'original-prompt' in str(h.requests[-1]) and 'shell' not in names(h.requests[-1])
        assert [t['prompt'] for t in h.run('history', sid)['turns']] == ['original-prompt', 'continue']
        editor.detach()
        viewer.detach()
    finally:
        editor.close()
        viewer.close()
    for db in h.profile.glob('sessions.sqlite3*'):
        assert b'updated-credential' not in db.read_bytes()
    print('PASS: live provider rename, shared picker, private credentials, mode and draft preservation')


def check_shell_reload(h):
    h.config['shell_path'] = '/bin/bash'
    h.env.update(LAB_KEY='first-key', CLIENT_MARK='creator')
    h.save()
    home = Path(h.env['HOME'])
    (home / '.bash_profile').write_text('. "$HOME/indirect"\n')
    indirect = home / 'indirect'
    indirect.write_text('export MARK=first\n')
    sid, other = [h.run('new', '--mode', 'full')['session'] for _ in range(2)]
    probe = 'printf "%s/%s/%s" "${0##*/}" "$CLIENT_MARK" "${MARK-unset}"'
    assert 'bash/creator/first' in ask(h, sid, probe)
    assert 'bash/creator/first' in ask(h, other, probe)
    h.env['CLIENT_MARK'] = 'attached'
    term = terminal(h, 'attach', sid)
    try:
        term.wait('lab · ' + MODEL)
        indirect.write_text('export MARK=second LAB_KEY=login-credential\n')
        assert 'bash/creator/first' in ask(h, sid, probe)
        term.send('/reload\r')
        term.wait('Reloaded settings')
        assert 'bash/attached/second' in ask(h, sid, probe)
        assert h.meta[-1]['auth'] == 'Bearer login-credential'
        assert 'bash/creator/first' in ask(h, other, probe)
        indirect.write_text('unset LAB_KEY\nexport MARK=third\n')
        term.send('/reload\r')
        term.wait('Reload failed', 'LAB_KEY')
        assert 'bash/attached/second' in ask(h, sid, probe)
        assert h.meta[-1]['auth'] == 'Bearer login-credential'
        indirect.write_text('exit 7\n')
        term.send('/reload\r')
        term.wait('Reload failed', 'shell startup failed')
        h.config['shell_path'] = '/bin/sh'
        h.save()
        term.send('/reload\r')
        term.wait('Reloaded settings')
        assert 'sh/attached/unset' in ask(h, sid, probe)
        assert h.meta[-1]['auth'] == 'Bearer first-key'
        assert 'bash/creator/first' in ask(h, other, probe)
        assert 'login-credential' not in str(h.requests)
        assert b'login-credential' not in term.seen
        term.detach()
    finally:
        term.close()
    print('PASS: shell rebind, indirect startup changes, credential rollback, shell_path and isolation')


if __name__ == '__main__':
    for check in (check_first_model, check_model_reload, check_shell_reload):
        with tempfile.TemporaryDirectory(prefix='xh-reload-') as tmp, Harness(tmp) as harness:
            harness.env['LAB_KEY'] = 'initial-credential'
            harness.providers['lab'].update(base_url=harness.url, api_key_env='LAB_KEY')
            check(harness)
