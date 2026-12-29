"""Offline fixture validation and isolated live repair evaluation.

Default: validate eval/quixbugs.json with bubblewrap. --live runs xh inside
bubblewrap against a loopback openai-completion model from models.json.
"""
import argparse
import json
import math
import os
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parent
DATA = ROOT / 'quixbugs.json'
BINARY = ROOT.parent / 'target' / 'release' / 'xh'
PROVIDER, MODEL, EFFORT = 'magpie', 'group/deepseek-flash', 'low'
TEST_TIMEOUT, OUTPUT_LIMIT = 10, 1 << 20


class InfraError(Exception):
    pass


def bwrap_base(share_net):
    bwrap = shutil.which('bwrap')
    if not bwrap or not Path('/usr').is_dir():
        raise InfraError('bwrap')
    args = [bwrap, '--unshare-all'] + (['--share-net'] if share_net else [])
    args += ['--die-with-parent', '--new-session', '--ro-bind', '/usr', '/usr']
    for name in ('/bin', '/lib', '/lib64'):
        path = Path(name)
        if path.is_symlink():
            args += ['--symlink', os.readlink(path), name]
        elif path.exists():
            args += ['--ro-bind', name, name]
    return args + ['--proc', '/proc', '--dev', '/dev']


def limits():
    for key, value in ((resource.RLIMIT_CPU, 5), (resource.RLIMIT_AS, 512 << 20),
                       (resource.RLIMIT_FSIZE, OUTPUT_LIMIT),
                       (resource.RLIMIT_NOFILE, 64), (resource.RLIMIT_CORE, 0)):
        resource.setrlimit(key, (value, value))


def load_tasks(selected):
    try:
        data = json.loads(DATA.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        raise InfraError('data')
    if not isinstance(data, dict) or not data:
        raise InfraError('data')
    tasks = []
    for name, item in data.items():
        if not isinstance(name, str) or not name or not isinstance(item, dict):
            raise InfraError('data')
        source, fix, cases = item.get('source'), item.get('fix'), item.get('cases')
        if (not isinstance(source, str) or not isinstance(fix, list) or len(fix) != 2
                or not all(isinstance(part, str) for part in fix)
                or not isinstance(cases, list) or not cases
                or not all(isinstance(case, list) and len(case) == 2
                           and isinstance(case[0], list) for case in cases)):
            raise InfraError('data')
        if not selected or name in selected:
            tasks.append((name, item))
    if selected and len(tasks) != len(set(selected)):
        raise InfraError('task')
    return tasks


def runner_source(name, cases):
    args = json.dumps([case[0] for case in cases], ensure_ascii=False)
    return ('import importlib.util, json\n'
            f'CASES = json.loads({args!r})\n'
            'spec = importlib.util.spec_from_file_location("solution", "solution.py")\n'
            'mod = importlib.util.module_from_spec(spec)\n'
            'spec.loader.exec_module(mod)\n'
            f'fn = getattr(mod, {name!r})\n'
            'print(json.dumps([fn(*args) for args in CASES], ensure_ascii=False))\n')


def same(a, b):
    if type(a) is not type(b):
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(same(a[key], b[key]) for key in a)
    return a == b


def accept_solution(source, name, task):
    cases = task['cases']
    with tempfile.TemporaryDirectory(prefix='xh-repair-accept-') as tmp:
        sandbox = Path(tmp)
        (sandbox / 'solution.py').write_bytes(
            source.encode('utf-8') if isinstance(source, str) else source)
        (sandbox / 'runner.py').write_text(runner_source(name, cases), encoding='utf-8')
        cmd = bwrap_base(False) + [
            '--ro-bind', str(sandbox), '/sandbox', '--chdir', '/sandbox',
            '--clearenv', '--setenv', 'PATH', '/usr/bin:/bin',
            '--setenv', 'LANG', 'C.UTF-8',
            '--', 'python3', '-IBS', '/sandbox/runner.py',
        ]
        with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
            try:
                result = subprocess.run(cmd, stdout=out, stderr=err, timeout=TEST_TIMEOUT,
                                        preexec_fn=limits)
            except FileNotFoundError:
                raise InfraError('bwrap')
            except subprocess.TimeoutExpired:
                return {'passed': False, 'kind': 'timeout'}
            out.seek(0)
            stdout = out.read(OUTPUT_LIMIT + 1)
            err.seek(0)
            stderr = err.read(OUTPUT_LIMIT + 1)
        if result.returncode != 0:
            if stderr.lstrip().startswith(b'bwrap:'):
                raise InfraError('sandbox')
            if result.returncode == 1 and b'Traceback (most recent call last)' in stderr:
                return {'passed': False, 'kind': 'exception'}
            return {'passed': False, 'kind': 'crash'}
        try:
            values = json.loads(stdout.decode('utf-8'))
        except (UnicodeDecodeError, ValueError):
            return {'passed': False, 'kind': 'crash'}
        if not isinstance(values, list) or len(values) != len(cases):
            return {'passed': False, 'kind': 'crash'}
        passed = all(same(value, case[1]) for value, case in zip(values, cases))
        return {'passed': passed, 'kind': 'ok' if passed else 'wrong'}


def record(name, task, status, passed, elapsed, stats=None, error=None, args=None):
    item = {'task': name, 'status': status, 'passed': passed, 'tests': len(task['cases']),
            'elapsed_ms': elapsed, 'stats': stats,
            'model': args.model if args else None, 'provider': args.provider if args else None,
            'effort': args.effort if args else None,
            'max_requests': args.max_requests if args else 0}
    if error:
        item['error'] = error
    return item


def validate(tasks, quiet=False):
    failed = False
    for name, task in tasks:
        started = time.monotonic()
        try:
            old, new = task['fix']
            if task['source'].count(old) != 1:
                raise InfraError('data')
            original = accept_solution(task['source'], name, task)
            reference = accept_solution(task['source'].replace(old, new, 1), name, task)
            detected = not original['passed'] and original['kind'] in ('wrong', 'exception')
            passed = detected and reference['passed']
            if passed:
                status, error = 'ok', None
            elif original['passed']:
                status, error = 'original_passes', 'tests_failed'
            elif not detected:
                status, error = 'original_' + original['kind'], original['kind']
            else:
                status, error = 'reference_fails', reference['kind']
        except InfraError as exc:
            passed, status, error = False, 'infra_error', str(exc)
        failed |= not passed
        if quiet and passed:
            continue
        elapsed = int((time.monotonic() - started) * 1000)
        print(json.dumps(record(name, task, status, passed, elapsed, error=error),
                         ensure_ascii=False), flush=True)
    return 1 if failed else 0


def model_config(provider, model, effort):
    home = Path(os.environ.get('XH_HOME') or (Path.home() / '.xh'))
    try:
        data = json.loads((home / 'models.json').read_text(encoding='utf-8'))
    except (OSError, ValueError):
        raise InfraError('config')
    providers = data.get('providers') if isinstance(data, dict) else None
    definition = providers.get(provider) if isinstance(providers, dict) else None
    if (not isinstance(definition, dict)
            or definition.get('protocol', 'openai-completion') != 'openai-completion'
            or definition.get('api_key_env') is not None):
        raise InfraError('config')
    base_url = definition.get('base_url')
    if not isinstance(base_url, str) or not base_url or any(c.isspace() or ord(c) < 32 for c in base_url):
        raise InfraError('config')
    try:
        url = urlsplit(base_url)
        port = url.port
    except ValueError:
        raise InfraError('config')
    if (url.scheme != 'http' or url.hostname not in ('127.0.0.1', 'localhost', '::1')
            or url.username is not None or url.password is not None or '@' in url.netloc
            or url.query or url.fragment or port == 0):
        raise InfraError('config')
    metadata = definition.get('model_metadata')
    if not isinstance(metadata, dict) or not isinstance(metadata.get(model), dict):
        raise InfraError('config')
    source = metadata[model]
    keys = ('context_window', 'max_output_tokens', 'supports_tool_use',
            'supports_vision', 'default_effort', 'reasoning_efforts')
    meta = {key: source[key] for key in keys if key in source}
    if effort and (not isinstance(meta.get('reasoning_efforts'), dict)
                   or effort not in meta['reasoning_efforts']):
        raise InfraError('config')
    temp = {'protocol': 'openai-completion', 'base_url': base_url,
            'fetch_models': False, 'only_configured_models': True,
            'model_metadata': {model: meta}}
    for key in ('stream_usage', 'send_tool_choice'):
        if key in definition:
            temp[key] = definition[key]
    return {'providers': {provider: temp}}


def only_solution(work):
    entries = list(work.iterdir())
    return (len(entries) == 1 and entries[0].name == 'solution.py'
            and entries[0].is_file() and not entries[0].is_symlink())


def live_task(name, task, args, models):
    with tempfile.TemporaryDirectory(prefix='xh-repair-live-') as tmp:
        root = Path(tmp)
        work, profile = root / 'work', root / 'profile'
        work.mkdir()
        profile.mkdir(mode=0o700)
        (work / 'solution.py').write_text(task['source'], encoding='utf-8')
        settings = {'provider': args.provider, 'model': args.model, 'mode': 'edit',
                    'retry': {'max_retries': 0}}
        if args.effort:
            settings['effort'] = args.effort
        (profile / 'settings.json').write_text(json.dumps(settings), encoding='utf-8')
        (profile / 'models.json').write_text(json.dumps(models), encoding='utf-8')
        prompt = (f'Fix the bug in function {name} in solution.py. Keep its public API '
                  'unchanged. Only modify solution.py. Do not delegate. Answer briefly.')
        cmd = bwrap_base(True) + [
            '--bind', str(profile), '/profile', '--bind', str(work), '/work',
            '--ro-bind', str(args.binary), '/xh', '--chdir', '/work',
            '--clearenv', '--setenv', 'HOME', '/profile',
            '--setenv', 'XH_HOME', '/profile', '--setenv', 'PATH', '/usr/bin:/bin',
            '--setenv', 'LANG', 'C.UTF-8', '--setenv', 'TERM', 'dumb',
            '--setenv', 'TMPDIR', '/profile', '--setenv', 'XH_WEB_DISABLE', '1',
            # Existing xh builds need a CA bundle for their startup OAuth client;
            # a loopback override selects the no-system-CA fallback without /etc.
            '--setenv', 'XH_TEST_OAUTH_BASE_URL', 'http://127.0.0.1:9',
            '--', '/xh', 'ask', '--mode', 'edit', '--json',
            '--max-requests', str(args.max_requests), prompt,
        ]
        started = time.monotonic()
        try:
            process = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                       text=True, start_new_session=True)
        except OSError:
            raise InfraError('bwrap')
        try:
            stdout, _ = process.communicate(timeout=args.timeout)
            elapsed = int((time.monotonic() - started) * 1000)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except OSError:
                pass
            process.communicate()
            elapsed = int((time.monotonic() - started) * 1000)
            return record(name, task, 'timeout', False, elapsed, error='timeout', args=args)
        boundary = only_solution(work)
        reply = None
        for row in reversed(stdout.splitlines()):
            try:
                candidate = json.loads(row)
            except ValueError:
                continue
            if isinstance(candidate, dict) and isinstance(candidate.get('turn'), dict):
                reply = candidate
                break
        turn = reply['turn'] if reply else None
        stats = turn.get('stats') if turn else None
        if not turn:
            return record(name, task, 'infra_error', False, elapsed, stats, 'cli', args)
        if turn.get('status') != 'completed':
            return record(name, task, 'incomplete', False, elapsed, stats,
                          str(turn.get('status')), args)
        if not boundary:
            return record(name, task, 'boundary_violation', False, elapsed, stats,
                          'boundary', args)
        try:
            accepted = accept_solution((work / 'solution.py').read_bytes(), name, task)
        except InfraError as exc:
            return record(name, task, 'infra_error', False, elapsed, stats, str(exc), args)
        if accepted['passed']:
            return record(name, task, 'passed', True, elapsed, stats, args=args)
        return record(name, task, 'test_failed', False, elapsed, stats,
                      accepted['kind'], args)


def live(tasks, args):
    binary = Path(args.binary)
    if not binary.is_file():
        raise InfraError('binary')
    args.binary = binary.resolve()
    models = model_config(args.provider, args.model, args.effort)
    for index, (name, task) in enumerate(tasks):
        # Counterbalance which budget sees a task first at the gateway.
        for cap in (args.budgets if index % 2 == 0 else reversed(args.budgets)):
            run = argparse.Namespace(**vars(args), max_requests=cap)
            try:
                item = live_task(name, task, run, models)
            except InfraError as exc:
                item = record(name, task, 'infra_error', False, 0, error=str(exc), args=run)
            print(json.dumps(item, ensure_ascii=False), flush=True)
            if item['status'] == 'infra_error':
                return 1
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--live', action='store_true', help='call the configured model after validation (may incur charges)')
    parser.add_argument('--binary', default=str(BINARY))
    parser.add_argument('--provider', default=PROVIDER)
    parser.add_argument('--model', default=MODEL)
    parser.add_argument('--effort', default=EFFORT)
    parser.add_argument('--max-requests', dest='budgets', type=int, action='append',
                        help='default 6, repeat to compare budgets in alternating order')
    parser.add_argument('--timeout', type=float, default=60, help='seconds per live run (default 60)')
    parser.add_argument('--task', action='append', default=[])
    args = parser.parse_args()
    args.budgets = args.budgets or [6]
    if min(args.budgets) < 1 or not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error('--max-requests and --timeout must be positive and finite')
    try:
        tasks = load_tasks(set(args.task))
        result = validate(tasks, quiet=args.live)
        if result or not args.live:
            return result
        return live(tasks, args)
    except InfraError as exc:
        print(json.dumps({'status': 'infra_error', 'passed': False, 'error': str(exc)},
                         ensure_ascii=False), flush=True)
        return 1


if __name__ == '__main__':
    sys.exit(main())
