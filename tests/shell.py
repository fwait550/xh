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


def check_sandbox(h):
    home = Path(h.env['HOME'])
    h.config['shell_path'] = '/bin/bash'
    h.config['shell_sandbox'] = False
    h.save()
    startup_log = home / 'login.log'
    (home / '.bash_profile').write_text('echo host-startup >> "$HOME/login.log"\nexport HOST_STARTUP=loaded\n')
    (home / '.bashrc').write_text('export HOST_BASHRC=loaded\n')
    private = home / 'private'
    private.mkdir()
    outside = private / 'outside-sentinel'
    outside.write_text('HOST-OUTSIDE\n')
    env_file = home / 'bash-env-sentinel'
    env_file.write_text('echo host-bash-env >> "$HOME/login.log"\nexport BASH_ENV_MARK=loaded\n')
    h.env.update(
        XH_TOKEN='client-sandbox-secret',
        XH_SHELL_API_KEY='api-sandbox-secret',
        SANDBOX_SECRET='host-env-secret',
        BASH_ENV=str(env_file),
    )

    # Default off keeps the client HOME, startup files, environment and host
    # filesystem behavior intact.
    sid = h.run('new', '--mode', 'full')['session']
    off_probe = ('printf "%s|%s|%s|%s|%s" "$HOME" "${XH_TOKEN-unset}" "$PWD" '
                 f'"${{HOST_STARTUP-unset}}" "$(cat {outside} 2>/dev/null)"')
    out = ask(h, sid, off_probe)
    expected_off = f'{home}|client-sandbox-secret|{h.root.resolve()}|loaded|HOST-OUTSIDE'
    assert expected_off in out, out
    assert 'host-startup' in startup_log.read_text().splitlines()

    h.run('server', 'stop')
    startup_log.unlink(missing_ok=True)
    h.config['shell_sandbox'] = True
    h.save()
    (h.root / 'work.txt').write_text('original\n')
    for name in ('.git', '.xh'):
        protected = h.root / name
        protected.mkdir()
        (protected / 'keep').write_text(f'{name}-original\n')
    (h.root / '.fx').write_text('.fx-original\n')

    if not os.access('/usr/bin/bwrap', os.X_OK):
        sid = h.run('new', '--mode', 'full')['session']
        out = ask(h, sid, 'echo should-not-run')
        assert '/usr/bin/bwrap' in out, out
        assert not (h.root / 'should-not-run').exists()
        print('PASS: unavailable shell sandbox fails explicitly')
        return

    sid = h.run('new', '--mode', 'full')['session']
    probe = ('printf "%s|%s|%s|%s|%s|%s|%s|%s|%s" "$HOME" "$PWD" "$PATH" '
             '"${XH_TOKEN-unset}" "${XH_SHELL_API_KEY-unset}" "${SANDBOX_SECRET-unset}" '
             '"${HOST_STARTUP-unset}" "${BASH_ENV-unset}" "${BASH_ENV_MARK-unset}"')
    expected = f'/tmp/home|{h.root.resolve()}|/usr/bin:/bin|unset|unset|unset|unset|unset|unset'
    for options in ({}, {'reload': True}, {'profile': 'clean'}):
        out = ask(h, sid, probe, **options)
        assert expected in out, (options, out)
    assert not startup_log.exists()
    environment = ask(h, sid, 'env')
    for secret in ('client-sandbox-secret', 'api-sandbox-secret', 'host-env-secret', 'HOST-OUTSIDE'):
        assert secret not in environment, environment
    out = ask(h, sid, 'test ! -e /etc/profile && test -e /etc/passwd && echo etc-minimal')
    assert 'etc-minimal' in out, out

    # Host files outside the workspace bind, including the xh profile, stay
    # invisible and unchanged.
    profile_file = h.profile / 'settings.json'
    guard = (f'if cat {outside} >/dev/null 2>&1; then echo LEAKED; else echo HIDDEN; fi; '
             f'if printf x >> {outside} 2>/dev/null; then echo WROTE; else echo BLOCKED; fi; '
             f'if cat {profile_file} >/dev/null 2>&1; then echo PROFILE-LEAKED; else echo PROFILE-HIDDEN; fi; '
             f'if printf x >> {profile_file} 2>/dev/null; then echo PROFILE-WROTE; else echo PROFILE-BLOCKED; fi')
    out = ask(h, sid, guard)
    assert ('HIDDEN' in out and 'BLOCKED' in out and 'LEAKED' not in out and 'WROTE' not in out
            and 'PROFILE-HIDDEN' in out and 'PROFILE-BLOCKED' in out
            and 'PROFILE-LEAKED' not in out and 'PROFILE-WROTE' not in out), out
    assert outside.read_text() == 'HOST-OUTSIDE\n'
    assert '"provider"' in profile_file.read_text()

    # The workspace stays writable while existing .git/.xh/.fx stay read-only.
    out = ask(h, sid, 'pwd; printf "updated\\n" > work.txt; printf "new\\n" > created.txt; cat work.txt')
    assert str(h.root.resolve()) in out and 'updated' in out, out
    assert (h.root / 'work.txt').read_text() == 'updated\n'
    assert (h.root / 'created.txt').read_text() == 'new\n'
    out = ask(h, sid, 'for f in .git/keep .xh/keep .fx; do '
                      'if printf x >> "$f" 2>/dev/null; then echo WRITABLE; else echo READONLY; fi; done; '
                      'for d in .git .xh; do '
                      'if printf x > "$d/new" 2>/dev/null; then echo CREATED; else echo BLOCKED; fi; done')
    assert out.count('READONLY') == 3 and out.count('BLOCKED') == 2, out
    assert (h.root / '.git' / 'keep').read_text() == '.git-original\n'
    assert (h.root / '.xh' / 'keep').read_text() == '.xh-original\n'
    assert (h.root / '.fx').read_text() == '.fx-original\n'
    assert not (h.root / '.git' / 'new').exists() and not (h.root / '.xh' / 'new').exists()

    # Main and worker agents use the same sandbox without host startup files.
    probe_agent = 'printf "%s|%s|%s|%s" "$HOME" "${XH_TOKEN-unset}" "$PWD" "${HOST_STARTUP-unset}"'
    expected_agent = f'/tmp/home|unset|{h.root.resolve()}|unset'
    parent, child = [], []

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            return [('shell', {'command': probe_agent})] if len(child) == 1 else 'child-report'
        parent.append(body)
        if len(parent) in (1, 4):
            return [('shell', {'command': probe_agent})]
        if len(parent) == 2:
            return [delegate(action='message', name='worker', message='inspect sandbox shell')]
        if len(parent) == 3:
            return [delegate(action='wait', name='worker')]
        return 'agent-done'

    h.script = respond
    reply = h.run('ask', '--mode', 'full', 'sandbox agents')
    assert reply['turn']['output'] == 'agent-done'
    assert sum(expected_agent in text for text in results(parent[-1])) == 2
    assert expected_agent in results(child[-1])[-1]
    assert not startup_log.exists()

    # Isolated PID and network namespaces.
    host_pid1 = Path('/proc/1/comm').read_text().strip()
    host_interfaces = {
        line.split(':', 1)[0].strip()
        for line in Path('/proc/net/dev').read_text().splitlines()[2:]
        if ':' in line
    }
    out = ask(h, sid, 'printf "PID1:%s\\n" "$(cat /proc/1/comm)"; cat /proc/net/dev')
    assert f'PID1:{host_pid1}' not in out and 'PID1:bwrap' in out, out
    assert 'lo:' in out
    for interface in host_interfaces - {'lo'}:
        assert f'{interface}:' not in out, (interface, out)

    # bwrap stays inside the owned process group for timeout cleanup.
    out = ask(h, sid, 'sleep 30 & printf done', timeout_ms=2000)
    assert 'done' in out
    timed = ask(h, sid, 'sleep 30', timeout_ms=50)
    assert 'timed out' in timed

    # Configured shells must come from read-only system paths.
    h.run('server', 'stop')
    unsafe_shell = h.root / 'bash'
    unsafe_log = home / 'unsafe-shell.log'
    unsafe_shell.write_text(f'#!/bin/sh\necho unsafe >> {unsafe_log}\nexec /bin/bash "$@"\n')
    unsafe_shell.chmod(0o755)
    h.config['shell_path'] = str(unsafe_shell)
    h.save()
    bad = h.run('new', '--mode', 'full')['session']
    out = ask(h, bad, 'echo should-not-run')
    assert 'read-only system paths' in out or 'unsafe shell path' in out, out
    assert not unsafe_log.exists() and not (h.root / 'should-not-run').exists()

    # The client HOME itself cannot become the writable workspace.
    h.run('server', 'stop')
    h.config['shell_path'] = '/bin/bash'
    h.save()
    bad = h.run('new', '--mode', 'full', cwd=home)['session']
    out = ask(h, bad, 'echo should-not-run', cwd=home)
    assert 'refuses to expose the client HOME directory' in out, out
    assert not (home / 'should-not-run').exists()

    # A workspace containing the xh profile is refused too.
    with tempfile.TemporaryDirectory(prefix='xh-client-home-') as client_home:
        h.env['HOME'] = client_home
        bad = h.run('new', '--mode', 'full', cwd=home)['session']
        out = ask(h, bad, 'echo should-not-run', cwd=home)
        assert 'overlapping the xh profile directory' in out, out
        assert not (home / 'should-not-run').exists()
    h.env['HOME'] = str(home)

    # Symlinked protected paths are refused rather than resolved on the host.
    target = home / 'outside-target'
    target.mkdir()
    symlink_root = home / 'symlink-project'
    symlink_root.mkdir()
    (symlink_root / '.git').symlink_to(target)
    bad = h.run('new', '--mode', 'full', cwd=symlink_root)['session']
    out = ask(h, bad, 'echo should-not-run', cwd=symlink_root)
    assert 'refuses symlinked workspace .git' in out, out
    assert not (symlink_root / 'should-not-run').exists()
    print('PASS: bwrap sandbox isolation, protected workspace paths and explicit failures')


if __name__ == '__main__':
    for check in (check_default, check_environment, check_agents, check_foreground,
                  check_bash_env, check_workspace_cache, check_sandbox):
        with tempfile.TemporaryDirectory(prefix='xh-shell-') as tmp, Harness(tmp) as harness:
            check(harness)
    for name in ('bash', 'zsh'):
        if not os.access(f'/bin/{name}', os.X_OK):
            print(f'SKIP: /bin/{name} unavailable')
            continue
        with tempfile.TemporaryDirectory(prefix='xh-shell-') as tmp, Harness(tmp) as harness:
            check_startup(harness, name)
