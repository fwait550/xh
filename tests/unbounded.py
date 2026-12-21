"""Regression: model history is unbounded; UI history still pages at 64 turns."""
import json
import tempfile

from tools import Harness, MODEL

COMPACT = 'You compact an earlier part'
SMALL_TURNS = 66
BIG_TURNS = 31
BIG_PROMPT = 8000
CHILD_ROUNDS = 6


def is_compaction(body):
    return any(m.get('role') == 'system' and COMPACT in str(m.get('content', ''))
               for m in body['messages'])


def last_text(body):
    content = body['messages'][-1].get('content')
    if isinstance(content, str):
        return content
    return ''.join(p.get('text', '') for p in content
                   if isinstance(p, dict) and p.get('type') == 'text')


def small_reply(i):
    return f'R{i:02d}-' + 'a' * 2182 + f'-E{i:02d}'


def big_prompt(i):
    head = f'big-{i:02d}'
    return head + 'p' * (BIG_PROMPT - len(head))


def big_reply(i):
    return f'G{i:02d}-' + 'b' * 64984 + f'-Z{i:02d}'


def child_reply(i):
    return f'S{i:02d}-' + 'c' * 29982 + f'-Y{i:02d}'


def messages_parts(body):
    users = [m['content'] for m in body['messages'] if m['role'] == 'user']
    answers = [m['content'] for m in body['messages'] if m['role'] == 'assistant']
    return users, answers


def check(h):
    h.config = {'provider': 'lab', 'model': MODEL, 'mode': 'read'}
    h.providers['lab']['model_metadata'][MODEL]['context_window'] = 1_000_000_000
    h.save()
    compactions = []

    def respond(body):
        if is_compaction(body):
            compactions.append(1)
            return 'COMPACTED-SUMMARY'
        text = last_text(body)
        if text.startswith('q-'):
            return small_reply(int(text[2:]))
        if text.startswith('big-'):
            return big_reply(int(text[4:].split('p', 1)[0]))
        if text.startswith('subtask-'):
            return child_reply(int(text[8:]))
        assert text == 'after-restart', text[:80]
        return 'restart-answer'

    h.script = respond

    # More than 64 turns and more than 128 KiB still go to the model in full.
    sid = h.run('new')['session']
    request = None
    for i in range(SMALL_TURNS):
        turn = h.run('ask', '--session', sid, f'q-{i}')['turn']
        assert turn['status'] == 'completed' and turn['output'] == small_reply(i)
        request = h.requests[-1]
        h.requests.clear()
    assert len(json.dumps(request, ensure_ascii=False).encode()) > 128 * 1024
    users, answers = messages_parts(request)
    assert len(users) == SMALL_TURNS and len(answers) == SMALL_TURNS - 1
    assert users[0] == 'q-0' and users[-1] == f'q-{SMALL_TURNS - 1}'
    assert answers[0] == small_reply(0) and answers[-1] == small_reply(SMALL_TURNS - 2)
    assert not compactions

    # The UI history API keeps paginating in pages of at most 64 turns.
    pages, before = [], None
    while True:
        args = ('history', sid) + (('--before', before) if before else ())
        page = h.run(*args)['turns']
        if not page:
            break
        assert len(page) <= 64
        pages.append(page)
        before = page[0]['id']
    assert len(pages) >= 2
    ordered = [turn['prompt'] for page in reversed(pages) for turn in page]
    assert ordered == [f'q-{i}' for i in range(SMALL_TURNS)]

    # A restart's first request still carries the full earlier history.
    h.run('server', 'stop')
    turn = h.run('ask', '--session', sid, 'after-restart')['turn']
    assert turn['output'] == 'restart-answer'
    request = h.requests[-1]
    h.requests.clear()
    users, answers = messages_parts(request)
    assert len(users) == SMALL_TURNS + 1 and len(answers) == SMALL_TURNS
    assert users[0] == 'q-0' and answers[0] == small_reply(0)
    assert users[-1] == 'after-restart'
    assert len(json.dumps(request, ensure_ascii=False).encode()) > 128 * 1024
    assert not compactions

    # Over 2 MiB of full history, with a huge model window: no compaction.
    big_sid = h.run('new')['session']
    for i in range(BIG_TURNS):
        turn = h.run('ask', '--session', big_sid, big_prompt(i))['turn']
        assert turn['status'] == 'completed' and turn['output'] == big_reply(i)
        request = h.requests[-1]
        h.requests.clear()
        if i == 3:
            users, answers = messages_parts(request)
            assert len(json.dumps(request, ensure_ascii=False).encode()) > 128 * 1024
            assert users[0] == big_prompt(0) and answers[0] == big_reply(0)
    payload = json.dumps(request, ensure_ascii=False).encode()
    assert len(payload) > 2 * 1024 * 1024
    users, answers = messages_parts(request)
    assert len(users) == BIG_TURNS and len(answers) == BIG_TURNS - 1
    assert all(users[i] == big_prompt(i) for i in range(BIG_TURNS))
    assert all(answers[i] == big_reply(i) for i in range(BIG_TURNS - 1))
    assert not compactions

    # Named subagent keeps raw earlier Q/A beyond 128 KiB over multiple rounds.
    agent_sid = h.run('new', '--tools', 'read')['session']
    for i in range(CHILD_ROUNDS):
        turn = h.run('ask', '--session', agent_sid, f'/agent worker subtask-{i}')['turn']
        assert turn['status'] == 'completed' and turn['output'] == child_reply(i)
        request = h.requests[-1]
        h.requests.clear()
    assert len(json.dumps(request, ensure_ascii=False).encode()) > 128 * 1024
    users, answers = messages_parts(request)
    assert users == [f'subtask-{i}' for i in range(CHILD_ROUNDS)]
    assert answers == [child_reply(i) for i in range(CHILD_ROUNDS - 1)]
    assert not compactions
    print('PASS: unbounded model history, restart, pagination, no compaction, subagent history')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='xh-unbounded-') as tmp, Harness(tmp) as harness:
        check(harness)
