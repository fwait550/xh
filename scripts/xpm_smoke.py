"""Exercise a local xpm development checkout with an isolated xh service.

Usage: python3 -B scripts/xpm_smoke.py /path/to/xh /path/to/xpm/.worktree/dev
Build the xpm release binary first. A loopback model scripts all tool calls.
"""
import hashlib
import json
import re
import shlex
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'tests'))
from tools import Harness, delegate, results


def main():
    repo = Path(sys.argv[2]).resolve(strict=True)
    exe = (repo / 'target/release/xpm').resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='xh-xpm-') as tmp, Harness(tmp) as h:
        h.env['XDG_CONFIG_HOME'] = str(Path(tmp) / 'config')
        data = Path(tmp) / 'data'
        h.env['XDG_DATA_HOME'] = str(data)
        h.env['PATH'] = '/usr/bin:/bin'
        h.config['shell_path'] = '/bin/sh'
        h.save()
        # The checkout is read-only for this phase. Never forward project data to a provider.
        h.script = [[delegate(task='Check the package manager CLI')], [
            ('stat', {'path': 'src/main.rs'}),
            ('glob', {'path': 'src', 'pattern': '**/*.rs', 'limit': 2}),
            ('grep', {'pattern': 'Command::', 'path': 'src/main.rs', 'mode': 'count'}),
            ('grep', {'pattern': 'Command::(Install|Status|Uninstall)', 'path': 'src/main.rs', 'regex': True}),
        ], 'CLI commands found', 'verified']
        reply = h.run('ask', '--mode', 'read', 'review xpm', cwd=repo)
        assert reply['turn']['output'] == 'verified'
        info, page, count, entries = results(h.requests[2])
        assert json.loads(info)['bytes'] == (repo / 'src/main.rs').stat().st_size
        assert 'next_offset' in page and '.rs' in page and 'error' not in count.lower(), (page, count)
        assert all('Command::' + name in entries for name in ('Install', 'Status', 'Uninstall')), entries

        root = h.root / 'apps'
        root.mkdir()
        sentinel = Path(tmp) / 'keep'
        sentinel.write_bytes(b'external')
        marker = Path(tmp) / 'invoked'
        payload = f'#!/bin/sh\necho xpm-smoke\nprintf ran > {shlex.quote(str(marker))}\n'
        digest = hashlib.sha256(payload.encode()).hexdigest()
        package = dict(schema_version=1, name='demo', version='1.0.0', platform='linux-x86_64',
                       url='https://127.0.0.1:1/demo', sha256=digest, format='raw', bin={'demo': 'payload'},
                       desktop={'name': 'Demo App', 'command': 'demo'})

        def shell(command):
            # A local launcher can select its own shared HOME before starting xh.
            # Set the package manager's HOME inside each clean shell as well.
            prefix = f'export HOME={shlex.quote(tmp)}\n'
            return ('shell', {'command': prefix + command, 'profile': 'clean'})

        xpm = shlex.quote(str(exe))
        h.script = [[shell(
            f'set -e\n{xpm} --help > help.txt\n'
            f'for cmd in install status uninstall shortcut; do {xpm} "$cmd" --help >/dev/null; done\n'
            f'for bad in gui tui; do if {xpm} "$bad" --help >/dev/null 2>&1; '
            f'then echo "unexpected xpm $bad subcommand" >&2; exit 1; fi; done\n'
            f'{xpm} init --root "$PWD/apps"')], [
            ('write', {'path': 'apps/cache/' + digest, 'content': payload}),
            ('write', {'path': 'local/demo.json', 'content': json.dumps(package)}),
            ('write', {'path': 'notes', 'content': '1.0.0\n'}),
        ], [('edit', {'files': [
            {'path': path, 'edits': [{'old_string': '1.0.0', 'new_string': '1.0.1'}]}
            for path in ('notes', 'local/demo.json')
        ]})], [('move', {'path': 'notes', 'destination': 'checked'}), ('delete', {'path': 'checked'})],
            [shell(f'set -e\n{xpm} bucket add local "$PWD/local"\n{xpm} install local/demo')],
            'installed']
        reply = h.run('ask', '--mode', 'full', 'install a desktop package')
        steps = reply['turn']['tools']
        assert len(steps) == 8 and all(s['status'] == 'done' for s in steps), (steps, results(h.requests[-1]))
        assert reply['turn']['output'] == 'installed'
        help_text = (h.root / 'help.txt').read_text()
        subcommands = set(re.findall(r'(?m)^[ \t]+([a-z][a-z0-9_-]*)\b', help_text))
        assert {'install', 'status', 'uninstall', 'shortcut'} <= subcommands, subcommands
        assert not {'gui', 'tui'} & subcommands, subcommands
        desktop = root / 'current/share/applications/xpm-demo.desktop'
        menu = data / 'applications' / desktop.name
        shortcut = Path(tmp) / 'Desktop' / desktop.name
        assert desktop.is_file() and menu.is_symlink() and menu.readlink() == desktop
        assert not shortcut.exists()
        lines = menu.read_text().splitlines()
        icon = Path(next(line.removeprefix('Icon=') for line in lines if line.startswith('Icon=')))
        assert icon.resolve(strict=True).is_relative_to(root / 'apps')
        assert icon.suffix == '.svg' and '<svg' in icon.read_text()
        shortcut.parent.mkdir(exist_ok=True)
        assert 'Name=Demo App' in lines and 'Terminal=false' in lines, lines
        exec_line = next(line for line in lines if line.startswith('Exec='))
        expected = f'{root.resolve()}/current/bin/demo'
        assert shlex.split(exec_line.removeprefix('Exec=')) == [expected], (exec_line, expected)
        assert not marker.exists(), 'install executed the application'
        assert not (h.root / 'checked').exists() and not (h.root / 'notes').exists()
        assert sentinel.read_bytes() == b'external'

        h.script = [[shell(f'set -e\n{xpm} shortcut add demo\n'
                           'test -f "$HOME/Desktop/xpm-demo.desktop"\n'
                           f'./apps/current/bin/demo\n{xpm} status --json > status.json')],
                    [shell(f'set -e\n{xpm} uninstall demo\n{xpm} gc\n{xpm} doctor')], 'done']
        reply = h.run('ask', '--mode', 'full', 'verify and uninstall')
        steps = reply['turn']['tools']
        report = results(h.requests[-1])
        assert len(steps) == 2 and all(s['status'] == 'done' for s in steps), (steps, report)
        assert reply['turn']['output'] == 'done'
        assert len(report) == 2 and 'xpm-smoke' in report[0] and 'path: ' in report[1], report
        assert marker.read_text() == 'ran'
        status = json.loads((h.root / 'status.json').read_text())
        pkg = next(p for p in status['packages'] if p['id'] == 'local/demo')
        assert pkg['active'] == '1.0.1' and pkg['desktop'] == package['desktop'], pkg
        for entry in (desktop, menu, shortcut, icon, root / 'current/bin/demo'):
            assert not entry.exists() and not entry.is_symlink(), entry
        assert sentinel.read_bytes() == b'external'
        print('PASS: xh worker inspected the xpm CLI and exercised an isolated desktop package')


if __name__ == '__main__':
    main()
