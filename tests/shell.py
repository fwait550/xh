"""Exercise the real shell tool with temporary login files and a loopback model."""
import os
import pwd
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from empty import terminal
from tools import BINARY, Harness, can_delegate, delegate, results


def ask(h, sid, command, cwd=None, **options):
    h.script = [[('shell', {'command': command, **options})], 'done']
    reply = h.run('ask', '--session', sid, 'shell check', cwd=cwd)
    assert reply['turn']['output'] == 'done'
    return results(h.requests[-1])[-1]


def check_default(h):
    # Prefer the account shell over a conflicting SHELL. Keep the client's
    # effective HOME even when it differs from the account's home directory.
    login = Path(pwd.getpwuid(os.getuid()).pw_shell)
    if login.name not in ('bash', 'zsh') or not os.access(login, os.X_OK):
        return
    home = Path(h.env['HOME'])
    startup = '.zshenv' if login.name == 'zsh' else '.bash_profile'
    h.env['SHELL'] = '/bin/bash' if login.name == 'zsh' else '/bin/zsh'
    (home / startup).write_text('export LOGIN_MARK=from-home\n')
    (h.root / startup).write_text('touch wrong-startup\n')
    sid = h.run('new', '--mode', 'full')['session']
    out = ask(h, sid, 'printf "%s/%s" "$LOGIN_MARK" "${0##*/}"')
    assert f'from-home/{login.name}' in out, out
    assert not (h.root / 'wrong-startup').exists()
    if login.name == 'zsh':
        # A .zshenv can redirect the rest of startup without exporting ZDOTDIR.
        dots = home / 'redirected'
        dots.mkdir()
        (home / startup).write_text('ZDOTDIR="$HOME/redirected"\n')
        for value in ('first', 'changed'):
            (dots / '.zshrc').write_text(f'export REDIRECTED={value}\n')
            assert value in ask(h, sid, 'printf %s "$REDIRECTED"')
    print('PASS: account login shell and client HOME win over the project directory')


def check_environment(h):
    h.providers['lab']['api_key_env'] = 'XH_SHELL_API_KEY'
    h.config['shell_path'] = '/bin/bash'
    h.save()
    h.env.update(XH_SHELL_API_KEY='key-synthetic', XH_TOKEN='token-synthetic',
                 XH_PASSWORD='password-synthetic', XH_UNPRINTED='only-in-client-7c4c')
    sid = h.run('new', '--mode', 'full')['session']
    command = ('printf "%s|%s|%s|%s|%s|%s|%s" "$HOME" "$PWD" "$XH_SHELL_API_KEY" '
               '"$XH_TOKEN" "$XH_PASSWORD" "${XH_SERVER_ROUTE-unset}" "${XH_SERVER_CREDENTIAL-unset}"')
    h.env['XH_TOKEN'] = 'another-terminal'
    out = ask(h, sid, command, cwd=h.profile)
    assert f'{h.env["HOME"]}|{h.root.resolve()}|key-synthetic|token-synthetic|password-synthetic|unset|unset' in out
    props = next(t['function'] for t in h.requests[0]['tools']
                 if t['function']['name'] == 'shell')['parameters']['properties']
    assert props['profile']['default'] == 'user' and 'clean' in props['profile']['enum']
    assert 'reload' in props
    assert h.env['XH_UNPRINTED'] not in str(h.requests)
    assert h.env['XH_UNPRINTED'] not in str(h.run('history', sid))
    for db in h.profile.glob('sessions.sqlite3*'):
        assert h.env['XH_UNPRINTED'].encode() not in db.read_bytes()
    # Even a name used internally is passed through when set by the client.
    h.env['XH_SERVER_CREDENTIAL'] = 'client-defined'
    second = h.run('new', '--mode', 'full')['session']
    assert 'another-terminal|password-synthetic|unset|client-defined' in ask(h, second, command)
    assert 'token-synthetic|password-synthetic|unset|unset' in ask(h, sid, command)
    h.run('server', 'stop')
    for session, sender, expected in [(sid, 'c', 'c'), (sid, 'd', 'c'), (second, 'e', 'e'), (sid, 'e', 'c')]:
        h.env['XH_TOKEN'] = sender
        assert f'|{expected}|password-synthetic|' in ask(h, session, command)
    print('PASS: unfiltered client variables, private service state, session isolation and restart')


def check_startup(h, shell):
    home = Path(h.env['HOME'])
    log = home / 'login.log'
    h.config['shell_path'] = f'/bin/{shell}'
    h.save()
    h.env.update(XH_TOKEN='client', SHELL_LOG=str(log))
    if shell == 'zsh':
        dots = home / 'dots'
        dots.mkdir()
        h.env['ZDOTDIR'] = str(dots)
        (home / '.zshenv').write_text('exit 9\n')
        (dots / '.zshenv').write_text('export XH_ENV=loaded\n')
        rc = dots / '.zshrc'
    else:
        (home / '.bash_profile').write_text('export XH_ENV=loaded\n. "$HOME/.bashrc"\n')
        rc = home / '.bashrc'

    def configure(value):
        rc.write_text('printf "startup banner\\n"\nprintf "started\\n" >> "$SHELL_LOG"\n'
                      f'export XH_MARK={value}\n'
                      'alias greet=\'printf "alias-"\'\n'
                      'greet_fn() { printf "%s-%s-%s" "$XH_ENV" "$XH_MARK" "$1"; }\n'
                      'cd /\n')

    configure('first')
    sid = h.run('new', '--mode', 'full')['session']
    probe = 'greet; greet_fn "it\'s ok"; printf "|%s|%s" "$PWD" "${LEAK-unset}"'
    for generation, count, options in [('first', 1, {}), ('first', 1, {}), ('updated', 2, {}),
                                        ('updated', 3, {'reload': True})]:
        if count == 2:
            configure('updated')
        out = ask(h, sid, probe, **options)
        assert f"alias-loaded-{generation}-it's ok|{h.root.resolve()}|unset" in out, out
        assert 'startup banner' not in out
        assert log.read_text().splitlines() == ['started'] * count
        assert 'exit code: 0' in ask(h, sid, 'export LEAK=y; cd /')
    clean = ask(h, sid, 'printf "%s|%s" "$XH_TOKEN" "${XH_MARK-unset}"', profile='clean')
    assert 'client|unset' in clean and log.read_text().count('started') == 3
    rc.write_text('sleep 10\n')
    assert 'timed out' in ask(h, sid, 'touch never', timeout_ms=150)
    rc.write_text('printf "banner-only\\n"; exit 0\n')
    assert 'incomplete shell startup' in ask(h, sid, 'touch never')
    rc.write_text('exit 7\n')
    assert 'shell startup failed' in ask(h, sid, 'touch never')
    assert 'exit code: 0' in ask(h, sid, 'true', profile='clean')
    assert not (h.root / 'never').exists()
    print(f'PASS: {shell} startup, functions, aliases, cache, clean, reload, timeout and failure')


def check_agents(h):
    home = Path(h.env['HOME'])
    h.config['shell_path'] = '/bin/bash'
    h.save()
    (home / '.bash_profile').write_text('export AGENT_RC=loaded\necho start >> "$HOME/log"\n')
    h.env['XH_TOKEN'] = 'agent-synthetic'
    probe = ('printf "%s|%s|%s|%s" "$XH_TOKEN" "$AGENT_RC" "$PWD" "${LEAK-unset}"; '
             'export LEAK=1; cd /')
    expected = f'agent-synthetic|loaded|{h.root.resolve()}|unset'
    parent, child = [], []

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            return [('shell', {'command': probe})] if len(child) == 1 else 'child-report'
        parent.append(body)
        if len(parent) in (1, 4):
            return [('shell', {'command': probe})]
        if len(parent) == 2:
            return [delegate(action='message', name='worker', message='inspect shell')]
        if len(parent) == 3:
            return [delegate(action='wait', name='worker')]
        return 'agent-done'

    h.script = respond
    reply = h.run('ask', '--mode', 'full', 'agent isolation')
    assert reply['turn']['output'] == 'agent-done'
    assert sum(expected in text for text in results(parent[-1])) == 2
    assert expected in results(child[-1])[-1]
    assert (home / 'log').read_text().splitlines() == ['start']
    print('PASS: main and child agents share a snapshot with isolated commands')


def check_workspace_cache(h):
    home = Path(h.env['HOME'])
    h.config['shell_path'] = '/bin/bash'
    h.save()
    (home / '.bash_profile').write_text('export WHERE=$PWD\necho start >> "$HOME/log"\n')
    other = home / 'other'
    other.mkdir()
    # Same environment and workspace may share a snapshot, even with two IDs.
    roots = [h.root, other, h.root]
    sessions = [h.run('new', '--mode', 'full', cwd=root)['session'] for root in roots]
    def respond(body):
        if body['messages'][-1]['role'] == 'user':
            return [('shell', {'command': 'printf %s "$WHERE"'})]
        return results(body)[-1]

    h.script = respond
    with ThreadPoolExecutor(max_workers=3) as pool:
        calls = [pool.submit(h.run, 'ask', '--session', sid, 'check workspace') for sid in sessions]
        for call, root in zip(calls, roots):
            assert str(root.resolve()) in call.result()['turn']['output']
    assert str(h.root.resolve()) in ask(h, sessions[0], 'printf %s "$WHERE"')
    assert (home / 'log').read_text().splitlines() == ['start', 'start']
    print('PASS: matching workspaces reuse snapshots and different roots stay isolated')


def check_foreground(h):
    # Enabling full mode from a second client binds its own exported values,
    # independently of the foreground server's environment.
    h.config['shell_path'] = '/bin/bash'
    h.save()
    server = subprocess.Popen([BINARY, 'server', 'start', '--foreground'], cwd=h.root,
                              env=dict(h.env, XH_ROLE='server'), stdin=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 5
        while not h.run('server', 'status')['running']:
            assert server.poll() is None and time.monotonic() < deadline
            time.sleep(0.01)
        sid = h.run('new', '--mode', 'read')['session']
        h.env['XH_ROLE'] = 'enabler'
        view = terminal(h, 'attach', sid)
        try:
            view.wait('────')
            view.send('/mode full\r')
            view.wait('Mode · full')
            h.env['XH_ROLE'] = 'later-client'
            assert 'enabler' in ask(h, sid, 'printf %s "$XH_ROLE"')
            view.detach()
        finally:
            view.close()
        h.run('server', 'stop')
        server.wait(timeout=5)
    finally:
        if server.poll() is None:
            server.terminate()
            server.wait(timeout=5)
    print('PASS: foreground server and /mode full use the enabling client environment')


def check_bash_env(h):
    h.config['shell_path'] = '/bin/bash'
    h.save()
    startup = Path(h.env['HOME']) / 'bash-env'
    startup.write_text('export BASH_MARK=original\n')
    h.env['BASH_ENV'] = str(startup)
    sid = h.run('new', '--mode', 'full')['session']
    probe = 'printf "%s|%s" "$BASH_ENV" "${BASH_MARK-unset}"'
    assert f'{startup}|original' in ask(h, sid, probe)
    startup.write_text('export BASH_MARK=changed\n')
    assert f'{startup}|changed' in ask(h, sid, probe)
    assert f'{startup}|unset' in ask(h, sid, probe, profile='clean')
    print('PASS: BASH_ENV reload and clean retain the client variable')


def check_account_access(h):
    home = Path(h.env['HOME'])
    h.config['shell_path'] = '/bin/bash'
    startup_log = home / 'login.log'
    (home / '.bash_profile').write_text(
        'echo host-startup >> "$HOME/login.log"\nexport HOST_STARTUP=loaded\n'
    )
    private = home / 'private'
    private.mkdir()
    outside = private / 'outside-sentinel'
    outside.write_text('HOST-OUTSIDE\n')
    profile_file = h.profile / 'settings.json'
    h.env.update(
        XH_TOKEN='client-sandbox-secret',
        XH_SHELL_API_KEY='api-sandbox-secret',
        SANDBOX_SECRET='host-env-secret',
    )
    probe = ('printf "%s|%s|%s|%s|%s|%s" "$HOME" "${XH_TOKEN-unset}" '
             '"${XH_SHELL_API_KEY-unset}" "${SANDBOX_SECRET-unset}" "$PWD" '
             f'"${{HOST_STARTUP-unset}}"; printf "|"; cat {outside}')
    expected = (f'{home}|client-sandbox-secret|api-sandbox-secret|host-env-secret'
                f'|{h.root.resolve()}|loaded|HOST-OUTSIDE')
    expected_clean = (f'{home}|client-sandbox-secret|api-sandbox-secret|host-env-secret'
                      f'|{h.root.resolve()}|unset|HOST-OUTSIDE')

    for sandbox in (False, True):
        if h.run('server', 'status')['running']:
            h.run('server', 'stop')
        startup_log.unlink(missing_ok=True)
        # Legacy shell_sandbox values are accepted and ignored.
        h.config['shell_sandbox'] = sandbox
        h.save()
        sid = h.run('new', '--mode', 'full')['session']

        out = ask(h, sid, probe)
        assert expected in out, (sandbox, out)
        assert 'host-startup' in startup_log.read_text().splitlines()

        # Files outside the temporary project, including the xh profile
        # directory, are readable and writable by the account running xh.
        existing = private / f'existing-{int(sandbox)}'
        created = private / f'created-{int(sandbox)}'
        profile_created = h.profile / f'created-{int(sandbox)}'
        existing.write_text('before\n')
        out = ask(
            h, sid,
            f'printf "after\\n" > {existing}; printf "created\\n" > {created}; '
            f'printf "profile\\n" > {profile_created}; '
            f'cat {outside}; cat {existing}; cat {created}; cat {profile_created}; '
            f'cat {profile_file}',
        )
        for value in ('HOST-OUTSIDE', 'after', 'created', 'profile', '"provider"'):
            assert value in out, (sandbox, value, out)
        assert existing.read_text() == 'after\n'
        assert created.read_text() == 'created\n'
        assert profile_created.read_text() == 'profile\n'
        assert '"provider"' in profile_file.read_text()

        before = startup_log.read_text()
        clean_created = private / f'clean-{int(sandbox)}'
        clean = ask(
            h, sid,
            f'printf "clean" > {clean_created}; printf "%s|%s|%s|%s|%s|%s" "$HOME" '
            '"${XH_TOKEN-unset}" "${XH_SHELL_API_KEY-unset}" "${SANDBOX_SECRET-unset}" '
            f'"$PWD" "${{HOST_STARTUP-unset}}"; printf "|"; cat {outside}',
            profile='clean',
        )
        assert expected_clean in clean, (sandbox, clean)
        assert clean_created.read_text() == 'clean'
        assert startup_log.read_text() == before

        reloaded = ask(h, sid, probe, reload=True)
        assert expected in reloaded, (sandbox, reloaded)

        out = ask(h, sid, 'sleep 30 & printf done', timeout_ms=2000)
        assert 'done' in out, (sandbox, out)
        timed = ask(h, sid, 'sleep 30', timeout_ms=50)
        assert 'timed out' in timed, (sandbox, timed)

        # Parent and child agents both use the account shell without isolation.
        parent_file = private / f'parent-{int(sandbox)}'
        child_file = private / f'child-{int(sandbox)}'
        parent, child = [], []

        def agent_probe(tag, written):
            return ('printf "%s|%s|%s|%s|%s|%s" "$HOME" "${XH_TOKEN-unset}" "$PWD" '
                    f'"${{HOST_STARTUP-unset}}" "$(cat {outside})" '
                    f'"$(printf {tag} > {written}; cat {written})"')

        def respond(body):
            if not can_delegate(body):
                child.append(body)
                if len(child) == 1:
                    return [('shell', {'command': agent_probe('child', child_file)})]
                return 'child-report'
            parent.append(body)
            if len(parent) in (1, 4):
                return [('shell', {'command': agent_probe('parent', parent_file)})]
            if len(parent) == 2:
                return [delegate(action='message', name='worker', message='check outside access')]
            if len(parent) == 3:
                return [delegate(action='wait', name='worker')]
            return 'agent-done'

        h.script = respond
        reply = h.run('ask', '--mode', 'full', 'account access agents')
        assert reply['turn']['output'] == 'agent-done'
        expected_parent = (f'{home}|client-sandbox-secret|{h.root.resolve()}'
                           f'|loaded|HOST-OUTSIDE|parent')
        expected_child = (f'{home}|client-sandbox-secret|{h.root.resolve()}'
                          f'|loaded|HOST-OUTSIDE|child')
        assert sum(expected_parent in text for text in results(parent[-1])) == 2
        assert expected_child in results(child[-1])[-1]
        assert parent_file.read_text() == 'parent'
        assert child_file.read_text() == 'child'

    print('PASS: ordinary account and subagents access outside files with shell_sandbox ignored')


if __name__ == '__main__':
    for check in (check_default, check_environment, check_agents, check_foreground,
                  check_bash_env, check_workspace_cache, check_account_access):
        with tempfile.TemporaryDirectory(prefix='xh-shell-') as tmp, Harness(tmp) as harness:
            check(harness)
    for name in ('bash', 'zsh'):
        if not os.access(f'/bin/{name}', os.X_OK):
            print(f'SKIP: /bin/{name} unavailable')
            continue
        with tempfile.TemporaryDirectory(prefix='xh-shell-') as tmp, Harness(tmp) as harness:
            check_startup(harness, name)
