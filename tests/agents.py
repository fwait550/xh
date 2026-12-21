"""DeepSeek subagents get a fresh conversation, a role, and the allowed tools."""
import json
import tempfile
from tools import Harness, MODEL, names, results, delegate, can_delegate


def agent_fields(body):
    read = next(t['function'] for t in body['tools'] if t['function']['name'] == 'read')
    return read['parameters']['properties']['agent']['properties']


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
    fields = agent_fields(parent[0])
    assert 'profile' not in fields and 'name' in fields and 'message' in fields, fields
    error, = results(parent[1])
    assert 'unknown agent profile' in error and 'omit profile' in error.lower(), error
    assert [s['status'] for s in turn['tools']] == ['failed', 'done'] and turn['output'].endswith('received')
    assert len(child) == 1 and names(child[0]) == {'read', 'edit', 'shell'} and not can_delegate(child[0])
    assert 'inspect' in str(child[0]['messages'])


def check(h):
    fx = h.profile.parent / 'fx'
    fx.mkdir(mode=0o700)
    (fx / 'settings.json').write_text(json.dumps({'providers': {'magpie': {
        'base_url': h.url, 'protocol': 'openai-chat-completions', 'auth': {'type': 'none'},
        'model_metadata': {MODEL: {'reasoning_efforts': {'persistent': {'reasoning_effort': 'persistent'}}}},
    }}}))
    h.config = {'provider': {'source': 'fx', 'fx_home': str(fx), 'model': MODEL}}
    h.save()
    (h.root / 'AGENTS.md').write_text('project-marker')
    (h.profile / 'AGENTS.md').write_text('profile-marker')
    skills = h.root / '.xh' / 'skills' / 'demo'
    skills.mkdir(parents=True)
    (skills / 'SKILL.md').write_text('---\nname: demo\ndescription: skill-marker\n---\nprivate-skill-body')
    agents = h.root / '.xh' / 'agents'
    agents.mkdir()
    (agents / 'reviewer.md').write_text('---\ndescription: review\nmodel: ignored\ntools: [read]\nmcp_servers: []\n---\nreviewer-marker')
    (h.root / 'notes.txt').write_text('note-marker')
    assert h.run('skills') == {'demo': {'description': 'skill-marker'}}
    assert h.run('agents') == {'reviewer': {'description': 'review'}}
    h.script = [[('read', {'skill': 'demo'})],
                [delegate(name='reviewer', task='child-task')],
                [('read', {'path': 'notes.txt'})], 'child-answer', 'final-answer']
    answer = h.run('ask', '--tools', 'full', 'main-task')['turn']
    assert answer['output'] == 'final-answer'
    assert [s['name'] for s in answer['tools']] == ['read', 'read']
    assert [s.get('agent') for s in answer['tools']] == [None, 'delegate']
    assert all(s['status'] == 'done' for s in answer['tools'])
    main, after, child, follow, last = h.requests
    fields = agent_fields(main)
    assert fields['profile']['enum'] == ['default', 'reviewer'], fields
    assert 'profile' not in agent_fields(child)
    assert 'reviewer: review' in main['messages'][0]['content']
    assert 'reviewer: review' not in child['messages'][0]['content']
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
    assert direct['tools'][0]['name'] == 'read'
    h.script = ['direct reply']
    direct = h.run('ask', '--tools', 'read', '/agent reviewer inspect')['turn']
    assert direct['output'] == 'direct reply' and 'reviewer-marker' in str(h.requests[-1])
    assert h.requests[-1]['messages'][-1]['content'] == 'inspect'
    assert not can_delegate(h.requests[-1])
    # An arbitrary name starts an agent, but explicitly unknown profiles are rejected.
    h.script = ['new agent']
    assert h.run('ask', '--tools', 'read', '/agent analyst task')['turn']['output'] == 'new agent'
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
    h.script = [[('read', {'path': 'notes.txt'}), ('shell', {'command': 'touch denied'})], 'no tools']
    h.run('ask', '--mode', 'full', '/agent none check')
    assert not names(h.requests[-2]) and all('not enabled' in r for r in results(h.requests[-1]))
    assert not (h.root / 'denied').exists()
    print('PASS: AGENTS.md, skill discovery, direct invocation, isolated DeepSeek subagent and nested file read')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-default-agent-') as tmp, Harness(tmp) as harness:
        check_creation(harness)
    with tempfile.TemporaryDirectory(prefix='xh-agents-') as tmp, Harness(tmp) as harness:
        check(harness)
