"""Subagents get a fresh conversation, a role, and the allowed tools."""
import tempfile
from tools import FULL_TOOLS, READ_TOOLS, Harness, MODEL, names, results, delegate, can_delegate, properties


def subagent_fields(body):
    return properties(body, 'subagent')


def check_creation(h):
    # No profiles installed. The task name is free-form and shouldn't be used as a profile.
    parent, child = [], []

    def respond(body):
        if not can_delegate(body):
            child.append(body)
            return 'worker-report'
        parent.append(body)
        if len(parent) == 1:
            return [delegate(action='message', name='p0_survey', profile='scout', message='inspect')]
        if len(parent) == 2:
            return [delegate(action='message', name='p0_survey', message='inspect')]
        if 'worker-report' in str(body['messages']):
            return 'received'
        return 'waiting'

    h.script = respond
    turn = h.run('ask', '--tools', 'full', 'create a worker')['turn']
    fields = subagent_fields(parent[0])
    assert {'action', 'name', 'message', 'task'} <= set(fields), fields
    assert 'profile' not in fields and 'mode' not in fields and 'agent' not in fields, fields
    read = properties(parent[0], 'read')
    assert 'agent' not in read and 'skill' not in read, read
    assert 'skill' not in names(parent[0])
    error, = results(parent[1])
    assert 'unknown agent profile' in error and 'omit profile' in error.lower(), error
    assert [s['status'] for s in turn['tools']] == ['failed', 'done'] and turn['output'].endswith('received')
    assert len(child) == 1 and names(child[0]) == FULL_TOOLS
    assert not can_delegate(child[0]) and 'skill' not in names(child[0])
    child_fields = subagent_fields(child[0])
    assert child_fields['action']['enum'] == ['message'], child_fields
    assert child_fields['name']['enum'] == ['parent'], child_fields
    assert set(child_fields['kind']['enum']) == {'progress', 'finding', 'blocked', 'question'}, child_fields
    assert 'profile' not in child_fields and 'task' not in child_fields, child_fields
    assert 'inspect' in str(child[0]['messages'])


def check(h):
    (h.root / 'AGENTS.md').write_text('project-marker')
    (h.profile / 'AGENTS.md').write_text('profile-marker')
    skills = h.root / '.xh' / 'skills' / 'demo'
    skills.mkdir(parents=True)
    (skills / 'SKILL.md').write_text('---\nname: demo\ndescription: skill-marker\n---\nprivate-skill-body')
    agents = h.root / '.xh' / 'agents'
    agents.mkdir()
    (agents / 'reviewer.md').write_text(
        '---\ndescription: review\nprovider: lab\nmodel: ' + MODEL + '\neffort: persistent\ntools: [read]\nmcp_servers: []\n---\nreviewer-marker')
    (h.root / 'notes.txt').write_text('note-marker')
    assert h.run('skills') == {'demo': {'description': 'skill-marker'}}
    assert h.run('agents') == {'reviewer': {'description': 'review'}}
    h.script = [[('skill', {'name': 'demo'})],
                [delegate(name='reviewer', task='child-task')],
                [('read', {'path': 'notes.txt'})], 'child-answer', 'final-answer']
    answer = h.run('ask', '--tools', 'full', 'main-task')['turn']
    assert answer['output'] == 'final-answer'
    stats = answer['stats']
    assert stats['requests'] == 5 and stats['worker_requests'] == 2, stats
    assert stats['tools'] == {'skill': 1, 'subagent': 1, 'read': 1}, stats
    assert [s['name'] for s in answer['tools']] == ['skill', 'subagent']
    assert [s.get('agent') for s in answer['tools']] == [None, 'delegate']
    assert all(s['status'] == 'done' for s in answer['tools'])
    main, after, child, follow, last = h.requests
    fields = subagent_fields(main)
    assert fields['profile']['enum'] == ['default', 'reviewer'], fields
    assert {'action', 'name', 'message', 'task'} <= set(fields), fields
    assert 'mode' not in fields and 'agent' not in fields, fields
    assert names(main) == FULL_TOOLS | {'skill'}, names(main)
    assert 'subagent' not in names(child) and 'skill' not in names(child), names(child)
    assert names(child) == {'read'}, names(child)
    read = properties(main, 'read')
    assert 'agent' not in read and 'skill' not in read, read
    skill = properties(main, 'skill')
    assert 'name' in skill and 'path' not in skill, skill
    assert 'reviewer: review' in main['messages'][0]['content']
    assert 'reviewer: review' not in child['messages'][0]['content']
    assert 'skill-marker' not in child['messages'][0]['content']
    for r in h.requests:
        assert r['model'] == MODEL and r['reasoning_effort'] == 'persistent'
        assert 'project-marker' in r['messages'][0]['content'] and 'profile-marker' in r['messages'][0]['content']
    assert 'skill-marker' in str(main) and 'private-skill-body' not in str(main)
    assert 'private-skill-body' in results(after)[0]
    for r in (child, follow):
        assert 'reviewer-marker' in str(r) and 'child-task' in str(r)
        assert 'main-task' not in str(r) and 'private-skill-body' not in str(r)
        assert names(r) == {'read'} and not can_delegate(r)
    assert 'note-marker' in results(follow)[0]
    assert results(last)[-1] == 'child-answer'
    assert 'reviewer-marker' not in str(last) and 'note-marker' not in str(last)
    h.script = ['used skill']
    direct = h.run('ask', '--tools', 'read', '/skill demo check')['turn']
    assert direct['output'] == 'used skill' and 'private-skill-body' in str(h.requests[-1])
    assert direct['tools'][0]['name'] == 'skill'
    h.script = ['direct reply']
    direct = h.run('ask', '--tools', 'read', '/agent reviewer inspect')['turn']
    assert direct['output'] == 'direct reply' and 'reviewer-marker' in str(h.requests[-1])
    assert h.requests[-1]['messages'][-1]['content'] == 'inspect'
    assert names(h.requests[-1]) == {'read'} and not can_delegate(h.requests[-1])
    # An arbitrary name starts an agent, but explicitly unknown profiles are rejected.
    h.script = ['new agent']
    assert h.run('ask', '--tools', 'read', '/agent analyst task')['turn']['output'] == 'new agent'
    analyst = h.requests[-1]
    assert names(analyst) == READ_TOOLS | {'skill'} and not can_delegate(analyst)
    analyst_fields = subagent_fields(analyst)
    assert analyst_fields['action']['enum'] == ['message'], analyst_fields
    assert analyst_fields['name']['enum'] == ['parent'], analyst_fields
    assert 'profile' not in analyst_fields
    before = len(h.requests)
    h.script = [[delegate(action='message', name='analyst', profile='missing', message='task')], 'rejected']
    missing = h.run('ask', '--tools', 'read', 'missing profile')['turn']
    assert len(h.requests) == before + 2 and missing['tools'][0]['status'] == 'failed'
    error, = results(h.requests[-1])
    assert 'unknown agent' in error and 'reviewer' in error and 'omit profile' in error.lower(), error
    # A custom profile assigns a role to a separate name. Follow-up messages keep that role.
    h.script = [[delegate(name='inspector', profile='reviewer', task='first')], 'first-report', 'done']
    sid = h.run('ask', '--tools', 'read', 'inspect')['session']
    assert 'reviewer-marker' in h.requests[-2]['messages'][0]['content']
    h.run('server', 'stop')
    h.script = ['next-report']
    h.run('ask', '--session', sid, '/agent inspector follow-up')
    assert names(h.requests[-1]) == {'read'}
    assert 'reviewer-marker' in h.requests[-1]['messages'][0]['content']
    assert 'first-report' in str(h.requests[-1]['messages'])
    (agents / 'broken.md').write_text('---\ntools: [read, bogus]\n---\ninvalid')
    (agents / 'none.md').write_text('---\ntools: []\nmcp_servers: []\n---\nno-tools')
    h.script = [[delegate(action='message', name='invalid', profile='broken', message='check'),
                 delegate(action='message', name='other', mode='full', message='escalate')], 'rejected']
    before = len(h.requests)
    h.run('ask', '--mode', 'read', 'reject invalid options')
    assert len(h.requests) == before + 2
    failed, bad_mode = results(h.requests[-1])
    assert 'Invalid agent profile' in failed and 'invalid subagent arguments' in bad_mode
    h.script = [[('read', {'path': 'notes.txt'}), ('write', {'path': 'denied', 'content': 'no'}),
                 ('edit', {'path': 'notes.txt', 'old_string': 'note-marker', 'new_string': 'no'}),
                 ('shell', {'command': 'touch denied'}),
                 ('subagent', {'action': 'message', 'name': 'parent',
                               'kind': 'finding', 'message': 'cannot-send'})], 'no tools']
    h.run('ask', '--mode', 'full', '/agent none check')
    allowed = names(h.requests[-2])
    assert not allowed, allowed
    denied = results(h.requests[-1])
    assert len(denied) == 5 and all('not enabled' in r for r in denied), denied
    assert not (h.root / 'denied').exists()
    assert (h.root / 'notes.txt').read_text() == 'note-marker'
    # Read-embedded skill and agent calls are rejected.
    h.script = [[('read', {'skill': 'demo'})], 'rejected-skill']
    rejected = h.run('ask', '--tools', 'read', 'legacy skill')['turn']
    assert rejected['output'] == 'rejected-skill'
    assert len(rejected['tools']) == 1 and rejected['tools'][0]['status'] == 'failed'
    assert 'private-skill-body' not in results(h.requests[-1])[0]
    legacy_agent = {'action': 'message', 'name': 'legacy-worker', 'message': 'legacy-task'}
    h.script = [[('read', {'agent': legacy_agent})], 'rejected-agent']
    rejected = h.run('ask', '--tools', 'read', 'legacy delegate')['turn']
    assert rejected['output'] == 'rejected-agent'
    assert len(rejected['tools']) == 1 and rejected['tools'][0]['status'] == 'failed'
    print('PASS: AGENTS.md, skill discovery, direct invocation, isolated subagent and nested file read')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-default-agent-') as tmp, Harness(tmp) as harness:
        check_creation(harness)
    with tempfile.TemporaryDirectory(prefix='xh-agents-') as tmp, Harness(tmp) as harness:
        check(harness)
