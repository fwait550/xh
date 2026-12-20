"""DeepSeek subagents get a fresh conversation, a role, and read-only tools."""
import json
import tempfile
from tools import Harness, MODEL, names, results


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
    (agents / 'reviewer.md').write_text('---\ndescription: review\nmodel: ignored\ntools: full\n---\nreviewer-marker')
    (h.root / 'notes.txt').write_text('note-marker')
    assert h.run('skills') == {'demo': {'description': 'skill-marker'}}
    assert h.run('agents') == {'reviewer': {'description': 'review'}}
    h.script = [[('load_skill', {'name': 'demo'})],
                [('subagent', {'agent': 'reviewer', 'task': 'child-task'})],
                [('read_file', {'path': 'notes.txt'})], 'child-answer', 'final-answer']
    answer = h.run('ask', '--tools', 'full', 'main-task')['turn']
    assert answer['output'] == 'final-answer'
    assert [s['name'] for s in answer['tools']] == ['load_skill', 'subagent', 'agent1/read_file']
    assert all(s['status'] == 'done' for s in answer['tools'])
    main, after, child, follow, last = h.requests
    for r in h.requests:
        assert r['model'] == MODEL and r['reasoning_effort'] == 'persistent'
        assert 'project-marker' in r['messages'][0]['content'] and 'profile-marker' in r['messages'][0]['content']
    assert 'skill-marker' in str(main) and 'private-skill-body' not in str(main)
    assert 'private-skill-body' in results(after)[0]
    for r in (child, follow):
        assert 'reviewer-marker' in str(r) and 'child-task' in str(r)
        assert 'main-task' not in str(r) and 'private-skill-body' not in str(r)
        assert 'read_file' in names(r) and not names(r) & {'subagent', 'write_file', 'edit_file', 'shell'}
    assert 'note-marker' in results(follow)[0]
    assert results(last)[-1] == 'child-answer'
    assert 'reviewer-marker' not in str(last) and 'note-marker' not in str(last)
    h.script = ['used skill']
    direct = h.run('ask', '--tools', 'read', '/skill demo check')['turn']
    assert direct['output'] == 'used skill' and 'private-skill-body' in str(h.requests[-1])
    assert direct['tools'][0]['name'] == 'load_skill'
    h.script = ['direct reply']
    direct = h.run('ask', '--tools', 'read', '/agent reviewer inspect')['turn']
    assert direct['output'] == 'direct reply' and 'reviewer-marker' in str(h.requests[-1])
    assert h.requests[-1]['messages'][-1]['content'] == 'inspect'
    assert 'subagent' not in names(h.requests[-1])
    # An arbitrary name starts an agent, but explicitly unknown profiles are rejected.
    h.script = ['new agent']
    assert h.run('ask', '--tools', 'read', '/agent analyst task')['turn']['output'] == 'new agent'
    before = len(h.requests)
    h.script = [[('subagent', {'action': 'message', 'agent': 'analyst', 'profile': 'missing', 'message': 'task'})], 'rejected']
    missing = h.run('ask', '--tools', 'read', 'missing profile')['turn']
    assert len(h.requests) == before + 2 and missing['tools'][0]['status'] == 'failed'
    assert 'unknown agent' in results(h.requests[-1])[0]
    print('PASS: AGENTS.md, skill discovery, direct invocation, isolated DeepSeek subagent and nested file read')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-agents-') as tmp, Harness(tmp) as harness:
        check(harness)
