"""Run the model, stdio server and Streamable HTTP server on local fixtures."""
import json
import os
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
if sys.argv[-1] != 'stdio':
    from tools import Harness, names, results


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
        self.send_header('Content-Type', 'text/event-stream' if stream else 'application/json')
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
    assert not any(n.startswith('mcp__') for n in names(h.requests[-1]))
    pipe, web = 'mcp__pipe__lookup_item', 'mcp__web__lookup_item'
    assert h.run('mcp', 'tools') == [pipe, web]
    h.script = [[(pipe, {'name': 'local'}), (web, {'name': 'remote'}), (pipe, {'name': 'error'})], 'ok']
    turn = h.run('ask', '--tools', 'full', 'call')['turn']
    assert turn['output'] == 'ok' and [s['status'] for s in turn['tools']] == ['done', 'done', 'failed']
    received = results(h.requests[-1])
    assert received[:2] == ['MCP says local', 'MCP says remote'] and 'MCP says error' in received[2]
    print('PASS: stdio + HTTP discovery, ping, pagination, session headers, SSE, tools/call, error and permissions')


if __name__ == '__main__':
    if sys.argv[-1] == 'stdio':
        stdio()
    else:
        with tempfile.TemporaryDirectory(prefix='xh-mcp-') as tmp, Harness(tmp) as h, ThreadingHTTPServer(('127.0.0.1', 0), Http) as http:
            threading.Thread(target=http.serve_forever, daemon=True).start()
            try:
                check(h, http.server_port)
            finally:
                http.shutdown()
