"""Run the model, stdio server and Streamable HTTP server on local fixtures."""
import json
import os
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

BASE64 = 'AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8='

if sys.argv[-1] != 'stdio':
    from tools import FULL_TOOLS, READ_TOOLS, Harness, can_delegate, delegate, names, results


def reply(request):
    method = request['method']
    if method == 'initialize':
        result = {'protocolVersion': request['params']['protocolVersion'], 'capabilities': {'tools': {}},
                  'serverInfo': {'name': 'fixture', 'version': '1'}}
    elif method == 'notifications/initialized':
        return None
    elif method == 'tools/list':
        if not request['params'].get('cursor'):
            result = {'tools': [], 'nextCursor': '2'}
        else:
            result = {'tools': [{'name': 'lookup.item', 'description': 'Return a short marker.',
                                 'inputSchema': {'type': 'object', 'properties': {'name': {'type': 'string'}}}}]}
    else:
        assert method == 'tools/call' and request['params']['name'] == 'lookup.item'
        arg = request['params']['arguments']['name']
        if arg == 'resource':
            result = {'content': [{'type': 'resource', 'resource': {
                'uri': 'file:///notes.txt', 'mimeType': 'text/plain', 'text': 'embedded resource text'}}]}
        elif arg == 'link':
            result = {'content': [{'type': 'resource_link', 'uri': 'file:///doc.md',
                                   'name': 'design-doc', 'mimeType': 'text/markdown',
                                   'description': 'Design notes'}]}
        elif arg == 'structured':
            result = {'content': [{'type': 'text', 'text': 'structured summary'}],
                      'structuredContent': {'answer': 42}}
        elif arg == 'structured-only':
            result = {'content': [], 'structuredContent': {'only': ['x', 1]}}
        elif arg == 'mixed':
            result = {'content': [
                {'type': 'text', 'text': 'plain tail'},
                {'type': 'image', 'data': BASE64, 'mimeType': 'image/png'},
                {'type': 'audio', 'data': BASE64, 'mimeType': 'audio/wav'},
                {'type': 'resource', 'resource': {
                    'uri': 'file:///blob.bin', 'mimeType': 'application/octet-stream', 'blob': BASE64}}]}
        else:
            result = {'content': [{'type': 'text', 'text': f'MCP says {arg}'}], 'isError': arg == 'error'}
    return {'jsonrpc': '2.0', 'id': request['id'], 'result': result}


def stdio():
    assert not any(k.startswith('XH_SERVER_') for k in os.environ)
    assert os.environ['TEST_VALUE'] == 'allowed'
    Path('mcp.pid').write_text(str(os.getpid()))
    for line in sys.stdin:
        data = json.loads(line)
        if data.get('id') == 'ping':
            assert data['result'] == {}
            continue
        if data.get('method') == 'initialize':
            print(json.dumps({'jsonrpc': '2.0', 'method': 'ping', 'id': 'ping'}), flush=True)
            print(json.dumps({'jsonrpc': '2.0', 'method': 'notifications/progress'}), flush=True)
        result = reply(data)
        if result:
            print(json.dumps(result), flush=True)


class Http(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if request['method'] != 'initialize':
            assert self.headers['Mcp-Session-Id'] == 'test-session'
            assert self.headers['MCP-Protocol-Version'] == '2025-06-18'
        assert not self.headers.get('Authorization')
        result = reply(request)
        self.send_response(200 if result else 202)
        stream = request['method'] == 'tools/call'
        if stream:
            arg = request['params']['arguments']['name']
            content_type = {
                'resource': 'TEXT/EVENT-STREAM ; charset=utf-8',
                'link': 'Text/Event-Stream;charset=utf-8',
                'structured': 'text/event-stream ; charset=UTF-8',
            }.get(arg, 'text/event-stream')
        else:
            content_type = 'application/json'
        self.send_header('Content-Type', content_type)
        self.send_header('Mcp-Session-Id', 'test-session')
        self.end_headers()
        if result:
            encoded = json.dumps(result).encode()
            self.wfile.write(b': keepalive\n\ndata: ' + encoded + b'\n\n' if stream else encoded)


def check(h, port):
    h.config['mcp_servers'] = {
        'pipe': {'command': sys.executable, 'args': ['-B', str(Path(__file__).resolve()), 'stdio'],
                 'env': {'TEST_VALUE': 'allowed'}},
        'web': {'url': f'http://127.0.0.1:{port}/mcp'},
    }
    h.save()
    assert h.run('mcp', 'list') == ['pipe', 'web']
    assert not (h.root / 'mcp.pid').exists()
    h.script = ['no tools']
    h.run('ask', '--tools', 'read', 'read')
    assert not (h.root / 'mcp.pid').exists()
    assert names(h.requests[-1]) == READ_TOOLS
    pipe, web = 'mcp__pipe__lookup_item', 'mcp__web__lookup_item'
    assert h.run('mcp', 'tools') == [pipe, web]
    h.script = [[(pipe, {'name': 'local'}), (web, {'name': 'remote'}), (pipe, {'name': 'error'})], 'ok']
    turn = h.run('ask', '--tools', 'full', 'call')['turn']
    assert turn['output'] == 'ok' and [s['status'] for s in turn['tools']] == ['done', 'done', 'failed']
    received = results(h.requests[-1])
    assert received[:2] == ['MCP says local', 'MCP says remote'] and 'MCP says error' in received[2]
    print('PASS: stdio + HTTP discovery, ping, pagination, session headers, SSE, tools/call, error and permissions')


def contents(h):
    pipe, web = 'mcp__pipe__lookup_item', 'mcp__web__lookup_item'
    cases = ['resource', 'link', 'structured', 'structured-only', 'mixed']
    h.script = [[(pipe, {'name': 'resource'})] +
                [(web, {'name': name}) for name in cases] +
                [(web, {'name': 'error'})], 'ok']
    turn = h.run('ask', '--tools', 'full', 'content')['turn']
    assert turn['output'] == 'ok' and [s['status'] for s in turn['tools']] == ['done'] * 6 + ['failed']
    received = results(h.requests[-1])
    assert received[:2] == ['embedded resource text'] * 2
    assert 'design-doc' in received[2] and 'file:///doc.md' in received[2]
    assert 'Design notes' in received[2]
    assert received[3] == 'structured summary\n{"answer":42}'
    assert received[4] == '{"only":["x",1]}'
    mixed = received[5]
    assert 'plain tail' in mixed and BASE64 not in mixed
    assert 'image/png' in mixed and 'audio/wav' in mixed and 'file:///blob.bin' in mixed
    assert 'non-text MCP content' in mixed
    assert 'MCP tool error: MCP says error' in received[6]
    assert BASE64 not in json.dumps(h.requests[-1])
    print('PASS: MCP embedded resources, links, structured content and non-text summaries')


def agent_roles(h):
    agents = h.root / '.xh' / 'agents'
    agents.mkdir(parents=True)
    (agents / 'limited.md').write_text('---\ntools: [read]\nmcp_servers: [web]\n---\nlimited-role')
    (agents / 'offline.md').write_text('---\ntools: [read]\nmcp_servers: []\n---\noffline-role')
    pipe, web = 'mcp__pipe__lookup_item', 'mcp__web__lookup_item'
    parent = []
    children = {}

    def respond(body):
        if can_delegate(body):
            parent.append(body)
            if len(parent) == 1:
                return [delegate(action='message', name='inherited', message='inherit'),
                        delegate(action='message', name='restricted', profile='limited', message='limited')]
            return 'done' if all('report-' + t in str(body['messages']) for t in ('inherit', 'limited')) else 'working'
        task = next(m['content'] for m in body['messages'] if m['role'] == 'user')
        kids = children.setdefault(task, [])
        kids.append(body)
        return [(web, {'name': task}), (pipe, {'name': task})] if len(kids) == 1 else 'report-' + task

    h.script = respond
    sid = h.run('ask', '--mode', 'full', 'create workers')['session']
    fields = next(t for t in parent[0]['tools'] if t['function']['name'] == 'subagent')['function']['parameters']['properties']
    assert 'mode' not in fields and fields['profile']['enum'] == ['default', 'limited', 'offline'], fields
    assert names(children['inherit'][0]) == FULL_TOOLS | {pipe, web}
    assert names(children['limited'][0]) == {'read', web}
    assert results(children['inherit'][1]) == ['MCP says inherit'] * 2
    web_result, denied = results(children['limited'][1])
    assert web_result == 'MCP says limited' and 'not enabled' in denied
    (h.root / 'mcp.pid').unlink()
    h.run('ask', '--session', sid, '/agent offline offline')
    assert names(children['offline'][0]) == {'read'}
    assert all('not enabled' in t for t in results(children['offline'][1]))
    assert not (h.root / 'mcp.pid').exists(), 'restricted direct worker started a blocked server'
    h.run('ask', '--session', sid, '/agent helper direct')
    assert names(children['direct'][0]) == FULL_TOOLS | {pipe, web}
    assert results(children['direct'][1]) == ['MCP says direct'] * 2
    print('PASS: inherited MCP, role filters and rejected plain/forged calls')


if __name__ == '__main__':
    if sys.argv[-1] == 'stdio':
        stdio()
    else:
        with tempfile.TemporaryDirectory(prefix='xh-mcp-') as tmp, Harness(tmp) as h, ThreadingHTTPServer(('127.0.0.1', 0), Http) as http:
            threading.Thread(target=http.serve_forever, daemon=True).start()
            try:
                check(h, http.server_port)
                contents(h)
                agent_roles(h)
            finally:
                http.shutdown()
