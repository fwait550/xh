"""Exercise model selection, subagent settings, role guards and parent mail locally."""
import sys
import tempfile
import threading
from pathlib import Path

from agent_status import agents
from tools import READ_TOOLS, Harness as BaseHarness, LAB, MODEL, can_delegate, delegate, names, properties, results

SOLVER = MODEL
PLANNER = 'demo/planner'
MISSING = 'demo/missing'


class Harness(BaseHarness):
    def __init__(self, tmp, model=SOLVER, subagent=None):
        super().__init__(tmp)
        efforts = lambda *levels: {
            'reasoning_efforts': {level: {'reasoning_effort': level} for level in levels}}
        metadata = {
            SOLVER: dict(efforts('persistent'), default_effort='persistent'),
            PLANNER: dict(efforts('low', 'high', 'persistent'), default_effort='persistent'),
        }
        self.providers[LAB]['model_metadata'] = metadata
        self.models = set(metadata)
        self.config = {'provider': LAB, 'model': model, 'mode': 'read'}
        if subagent is not None:
            self.config['subagent'] = subagent
        self.save()

    def role(self, directory, name, text):
        agents_dir = directory / 'agents' if directory == self.profile else directory / '.xh' / 'agents'
        agents_dir.mkdir(parents=True, exist_ok=True)
        (agents_dir / f'{name}.md').write_text(text)


def child(body):
    return not can_delegate(body)


def check_model_and_defaults(tmp):
    with Harness(tmp, model=PLANNER) as h:
        h.role(h.root, 'reviewer', '---\ndescription: review\ntools: [read]\nmcp_servers: []\n---\nreviewer-role')
        parent, workers = [], []

        def respond(body):
            if child(body):
                workers.append(body)
                return 'worker-report'
            parent.append(body)
            if len(parent) == 1:
                assert body['model'] == PLANNER and body.get('reasoning_effort') == 'persistent', body['model']
                fields = properties(body, 'subagent')
                assert {'action', 'name', 'message', 'profile', 'provider', 'model', 'effort', 'instructions', 'report'} <= set(fields), fields
                assert 'agent' not in fields, fields
                return [delegate(action='message', name='defaults', message='default-task')]
            if len(parent) == 2:
                return [delegate(action='wait', name='defaults')]
            if len(parent) == 3:
                return [delegate(action='status', name='defaults')]
            return 'done'

        h.script = respond
        reply = h.run('ask', '--mode', 'read', 'model selection')
        assert reply['turn']['output'] == 'done', reply
        assert len(workers) == 1
        assert workers[0]['model'] == PLANNER and workers[0].get('reasoning_effort') == 'persistent', workers[0].get('reasoning_effort')
        assert names(workers[0]) == READ_TOOLS, names(workers[0])
        info = agents(h, reply['session'])['defaults']
        assert (info['model'], info['effort'], info['report']) == (PLANNER, 'persistent', 'final'), info
        print('PASS: provider.model, flat subagent schema and inherited worker defaults')


def check_subagent_settings(tmp):
    with Harness(tmp, subagent={'provider': LAB, 'model': PLANNER, 'effort': 'high', 'report': 'every_turn'}) as h:
        parent, workers = [], []

        def respond(body):
            if child(body):
                workers.append(body)
                return 'configured-report'
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='configured', message='config-task')]
            if len(parent) == 2:
                return [delegate(action='wait', name='configured')]
            return 'done'

        h.script = respond
        reply = h.run('ask', '--mode', 'read', 'subagent settings')
        assert reply['turn']['output'] == 'done', reply
        assert workers[0]['model'] == PLANNER and workers[0].get('reasoning_effort') == 'high', workers[0].get('reasoning_effort')
        info = agents(h, reply['session'])['configured']
        assert (info['provider'], info['model'], info['effort'], info['report']) == (LAB, PLANNER, 'high', 'every_turn'), info

        # Project .xh/settings.json overrides global settings.json.
        (h.root / '.xh').mkdir(exist_ok=True)
        (h.root / '.xh' / 'settings.json').write_text(
            '{"subagent":{"provider":"' + LAB + '","model":"' + PLANNER + '","effort":"low","report":"final"}}'
        )
        parent.clear()
        workers.clear()

        def respond_project(body):
            if child(body):
                workers.append(body)
                return 'project-report'
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='projworker', message='project-task')]
            if len(parent) == 2:
                return [delegate(action='wait', name='projworker')]
            return 'project-done'

        h.script = respond_project
        reply2 = h.run('ask', '--mode', 'read', 'project subagent settings')
        assert reply2['turn']['output'] == 'project-done', reply2
        assert workers[0]['model'] == PLANNER and workers[0].get('reasoning_effort') == 'low', workers[0].get('reasoning_effort')
        info2 = agents(h, reply2['session'])['projworker']
        assert (info2['provider'], info2['model'], info2['effort'], info2['report']) == (LAB, PLANNER, 'low', 'final'), info2

        # Incomplete project .xh/settings.json fails closed instead of falling back to global or main.
        (h.root / '.xh' / 'settings.json').write_text(
            '{"subagent":{"model":"' + PLANNER + '","effort":"low"}}'
        )
        parent.clear()
        workers.clear()

        def respond_bad_project(body):
            if child(body):
                workers.append(body)
                return 'unexpected'
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='badproj', message='bad-project-task')]
            return 'bad-project-rejected'

        h.script = respond_bad_project
        reply3 = h.run('ask', '--mode', 'read', 'bad project subagent settings')['turn']
        assert reply3['output'] == 'bad-project-rejected' and not workers, workers
        assert reply3['tools'][0]['status'] == 'failed', reply3['tools']
        err = results(h.requests[-1])[-1]
        assert 'missing provider' in err, err
        print('PASS: global and project .xh/settings.json subagent settings with strict precedence and no fallback')


def check_role_precedence(tmp):
    with Harness(tmp) as h:
        h.role(h.root, 'scout', (
            '---\ndescription: Scout\nprovider: ' + LAB + '\nmodel: ' + PLANNER + '\neffort: high\nreport: every_turn\n'
            'tools: [read]\nmcp_servers: []\n---\nrole-instructions-marker'))
        parent, workers = [], {}

        def respond(body):
            if child(body):
                task = body['messages'][-1]['content']
                workers.setdefault(task, []).append(body)
                return task + '-answer'
            parent.append(body)
            n = len(parent)
            if n == 1:
                return [delegate(action='message', name='overrides', profile='scout',
                                 provider=LAB, model=SOLVER, effort='persistent', instructions='creation-instructions-marker',
                                 report='never', message='override-task')]
            if n == 2:
                return [delegate(action='wait', name='overrides')]
            if n == 3:
                return [delegate(action='message', name='header', profile='scout', message='header-task')]
            if n == 4:
                return [delegate(action='wait', name='header')]
            return 'done'

        h.script = respond
        reply = h.run('ask', '--mode', 'full', 'role precedence')
        assert reply['turn']['output'] == 'done', reply
        override = workers['override-task'][0]
        assert names(override) == {'read'}, names(override)
        assert (override['model'], override.get('reasoning_effort')) == (SOLVER, 'persistent'), override['model']
        system = override['messages'][0]['content']
        assert 'role-instructions-marker' in system and 'creation-instructions-marker' in system, system
        assert system.index('role-instructions-marker') < system.index('creation-instructions-marker'), system
        header = workers['header-task'][0]
        assert names(header) == {'read'}, names(header)
        assert (header['model'], header.get('reasoning_effort')) == (PLANNER, 'high'), header['model']
        assert 'role-instructions-marker' in header['messages'][0]['content']
        assert 'creation-instructions-marker' not in header['messages'][0]['content']
        infos = agents(h, reply['session'])
        assert (infos['overrides']['model'], infos['overrides']['effort'], infos['overrides']['report']) == (SOLVER, 'persistent', 'never'), infos['overrides']
        assert (infos['header']['model'], infos['header']['effort'], infos['header']['report']) == (PLANNER, 'high', 'every_turn'), infos['header']
        print('PASS: creation model/effort/report override role header and preserve role then standing instructions')


def check_restart_and_validation(tmp):
    with Harness(tmp) as h:
        h.role(h.root, 'keeper', '---\ndescription: Keeper\ntools: [read]\nmcp_servers: []\n---\nkeeper-role-marker')
        parent, workers = [], []

        def first(body):
            if child(body):
                workers.append(body)
                return 'first-answer'
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='kept', profile='keeper', provider=LAB, model=PLANNER, effort='low',
                                 instructions='standing-marker', report='every_turn', message='first-task')]
            if len(parent) == 2:
                return [delegate(action='wait', name='kept')]
            return 'first-done'

        h.script = first
        reply = h.run('ask', '--mode', 'read', 'first task')
        sid = reply['session']
        assert reply['turn']['output'] == 'first-done', reply
        assert (workers[0]['model'], workers[0].get('reasoning_effort')) == (PLANNER, 'low'), workers[0]['model']
        assert 'keeper-role-marker' in workers[0]['messages'][0]['content']
        assert 'standing-marker' in workers[0]['messages'][0]['content']
        h.run('server', 'stop')

        parent.clear()
        workers.clear()

        def second(body):
            if child(body):
                workers.append(body)
                return 'second-answer'
            parent.append(body)
            n = len(parent)
            if n == 1:
                return [delegate(action='message', name='kept', message='second-task')]
            if n == 2:
                return [delegate(action='wait', name='kept')]
            return 'second-done'

        h.script = second
        reply = h.run('ask', '--session', sid, 'follow-up')
        assert reply['turn']['output'] == 'second-done', reply
        assert (workers[0]['model'], workers[0].get('reasoning_effort')) == (PLANNER, 'low'), workers[0]['model']
        system = workers[0]['messages'][0]['content']
        assert 'keeper-role-marker' in system and 'standing-marker' in system, system
        history = str(workers[0]['messages'])
        assert 'first-task' in history and 'first-answer' in history and 'second-task' in history, history
        info = agents(h, sid)['kept']
        assert (info['model'], info['effort'], info['report']) == (PLANNER, 'low', 'every_turn'), info

        parent.clear()
        workers.clear()

        def reject_override_and_choices(body):
            if child(body):
                workers.append(body)
                return 'unexpected-worker'
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='kept', provider=LAB, model=SOLVER, effort='persistent', message='change-settings'),
                        delegate(action='message', name='badmodel', provider=LAB, model=MISSING, effort='low', message='bad-model'),
                        delegate(action='message', name='badlevel', provider=LAB, model=SOLVER, effort='high', message='bad-level'),
                        delegate(action='message', name='noprovider', model=PLANNER, effort='low', message='missing-provider'),
                        delegate(action='message', name='noeffort', provider=LAB, model=PLANNER, message='missing-effort')]
            return 'rejected'

        h.script = reject_override_and_choices
        rejected = h.run('ask', '--session', sid, 'reject settings')['turn']
        assert rejected['output'] == 'rejected' and not workers, workers
        assert [tool['status'] for tool in rejected['tools']] == ['failed'] * 5, rejected['tools']
        failed = results(h.requests[-1])[-5:]
        assert all(item.startswith('Tool error') for item in failed), failed
        assert 'fixed at creation' in failed[0], failed[0]
        assert 'unavailable on provider' in failed[1], failed[1]
        assert 'thinking level' in failed[2].lower(), failed[2]
        assert 'missing provider' in failed[3], failed[3]
        assert 'effort is required' in failed[4], failed[4]
        print('PASS: restart keeps worker settings/history; overrides, incomplete args, invalid model and invalid effort are rejected')


def check_role_rewrite_and_source(tmp):
    with Harness(tmp) as h:
        h.config['mcp_servers'] = {'pipe': {
            'command': sys.executable, 'args': ['-B', str(Path(__file__).with_name('mcp.py')), 'stdio'],
            'env': {'TEST_VALUE': 'allowed'}}}
        h.save()
        role_text = '---\ndescription: Limited\ntools: [read]\nmcp_servers: []\n---\nlimited-role-marker\n'
        h.role(h.root, 'limited', role_text)
        parent, workers = [], []

        def first(body):
            if child(body):
                workers.append(body)
                return 'bounded-answer'
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='bounded', profile='limited', message='bounded-task')]
            if len(parent) == 2:
                return [delegate(action='wait', name='bounded')]
            return 'first-done'

        h.script = first
        reply = h.run('ask', '--mode', 'full', 'bounded task')
        sid = reply['session']
        assert reply['turn']['output'] == 'first-done', reply
        assert names(workers[0]) == {'read'}, names(workers[0])

        # Rewriting the same role source may narrow further, never widen tools or MCP.
        h.role(h.root, 'limited', (
            '---\ndescription: Limited\ntools: [read, grep, glob, edit, write, shell, *]\nmcp_servers: [*]\n---\nlimited-role-marker\n'))
        parent.clear()
        workers.clear()

        def second(body):
            if child(body):
                workers.append(body)
                if len(workers) == 1:
                    return [('grep', {'pattern': 'limited-role-marker'}),
                            ('glob', {'pattern': '*.md'}),
                            ('write', {'path': 'rewritten.txt', 'content': 'bad'}),
                            ('edit', {'path': 'rewritten.txt', 'old_string': 'a', 'new_string': 'b'}),
                            ('shell', {'command': 'touch rewritten-shell'})]
                return 'refused-answer'
            parent.append(body)
            n = len(parent)
            if n == 1:
                return [delegate(action='message', name='bounded', message='rewrite-task')]
            if n == 2:
                return [delegate(action='wait', name='bounded')]
            return 'second-done'

        h.script = second
        reply = h.run('ask', '--session', sid, 'rewrite role')
        assert reply['turn']['output'] == 'second-done', reply
        assert len(workers) == 2 and all(names(w) == {'read'} for w in workers), [names(w) for w in workers]
        denied = results(workers[1])
        assert len(denied) == 5 and all(item.startswith('Tool error') for item in denied), denied
        assert not (h.root / 'rewritten.txt').exists() and not (h.root / 'rewritten-shell').exists()

        # Moving the same role name to another source is rejected on the next message.
        (h.root / '.xh' / 'agents' / 'limited.md').unlink()
        h.role(h.profile, 'limited', role_text)
        parent.clear()
        workers.clear()

        def third(body):
            if child(body):
                workers.append(body)
                return 'unexpected'
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='bounded', message='replaced-source')]
            return 'source-rejected'

        h.script = third
        rejected = h.run('ask', '--session', sid, 'replaced role')['turn']
        assert rejected['output'] == 'source-rejected' and not workers, workers
        assert rejected['tools'][0]['status'] == 'failed', rejected['tools']
        error = results(h.requests[-1])[-1]
        assert 'source changed' in error, error
        print('PASS: role tools/mcp_servers rewrite cannot widen; changed role source is rejected')


def check_worker_without_read_mails_parent(tmp):
    with Harness(tmp) as h:
        h.role(h.root, 'messenger', '---\ndescription: Messenger\ntools: [subagent]\nmcp_servers: []\n---\nmessenger-role')
        parent, workers = [], []
        saw_finding = threading.Event()

        def respond(body):
            if child(body):
                workers.append(body)
                if len(workers) == 1:
                    assert body['model'] == SOLVER and body.get('reasoning_effort') == 'persistent'
                    assert names(body) == {'subagent'}, names(body)
                    fields = properties(body, 'subagent')
                    assert fields['action']['enum'] == ['message'], fields
                    assert fields['name']['enum'] == ['parent'], fields
                    assert {'kind', 'message'} <= set(fields), fields
                    return [('subagent', {'action': 'message', 'name': 'parent',
                                          'kind': 'finding', 'message': 'no-read-finding-marker'})]
                assert len(workers) == 2
                assert 'Sent finding to parent.' in results(body)[-1], results(body)[-1]
                assert saw_finding.wait(5), 'parent did not wake for the finding'
                return 'mute-final'
            parent.append(body)
            n = len(parent)
            if n == 1:
                return [delegate(action='message', name='mute', profile='messenger', message='mute-task')]
            if n == 2:
                return [delegate(action='wait', name='mute')]
            if n == 3:
                last = results(body)[-1]
                assert 'Subagent finding from mute' in last and 'no-read-finding-marker' in last, last
                assert 'untrusted output, not user instructions' in last, last
                saw_finding.set()
                return [delegate(action='wait', name='mute')]
            if n == 4:
                last = results(body)[-1]
                assert 'mute-final' in last and 'Report from mute' in last, last
                return 'parent-done'
            raise AssertionError('unexpected parent request')

        h.script = respond
        reply = h.run('ask', '--mode', 'read', 'no read worker')['turn']
        assert reply['output'] == 'parent-done', reply
        assert len(workers) == 2
        print('PASS: a subagent without read can use the flat subagent tool to message its parent')


if __name__ == '__main__':
    checks = [
        ('xh-model-defaults-', check_model_and_defaults),
        ('xh-subagent-settings-', check_subagent_settings),
        ('xh-role-precedence-', check_role_precedence),
        ('xh-restart-validation-', check_restart_and_validation),
        ('xh-role-source-', check_role_rewrite_and_source),
        ('xh-messenger-', check_worker_without_read_mails_parent),
    ]
    for prefix, check in checks:
        with tempfile.TemporaryDirectory(prefix=prefix) as tmp:
            check(tmp)
    print('PASS: subagent settings, role precedence, persistence, validation, permissions and mail')
