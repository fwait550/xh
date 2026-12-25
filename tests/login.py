#!/usr/bin/env python3
"""End-to-end tests for CLI, TUI, and Web `/login` & `/logout` subscription flows."""
import base64
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from terminal import BINARY, Terminal
from web_gateway import code_cli, endpoint, pair_ok, post


def make_jwt(payload: dict) -> str:
    header = base64.urlsafe_b64encode(b'{"alg":"none","typ":"JWT"}').rstrip(b'=').decode()
    body = base64.urlsafe_b64encode(json.dumps(payload).encode()).rstrip(b'=').decode()
    return f'{header}.{body}.sig'


class MockOAuthGateway:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests = []
        self.codex_device_polls = 0
        self.kimi_device_polls = 0
        self.codex_expired_token = make_jwt({
            'https://api.openai.com/auth': {'chatgpt_account_id': 'acct_codex_99'},
            'email': 'codex-user@example.com',
            'jti': 'expired-1',
        })
        self.codex_fresh_token = make_jwt({
            'https://api.openai.com/auth': {'chatgpt_account_id': 'acct_codex_99'},
            'email': 'codex-user@example.com',
            'jti': 'fresh-1',
        })
        self.codex_refreshed_token = make_jwt({
            'https://api.openai.com/auth': {'chatgpt_account_id': 'acct_codex_99'},
            'email': 'codex-user@example.com',
            'jti': 'refreshed-2',
        })
        self.fail_first_codex_inference = False
        self.revocations = []
        self.httpd = ThreadingHTTPServer(('127.0.0.1', 0), MockHandler)
        self.httpd.gateway = self
        self.port = self.httpd.server_address[1]
        self.base_url = f'http://127.0.0.1:{self.port}'
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()


class MockHandler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *args):
        pass

    def _send_json(self, status: int, data: dict):
        raw = json.dumps(data).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.send_header('Connection', 'close')
        self.end_headers()
        self.close_connection = True
        self.wfile.write(raw)
        self.wfile.flush()

    def _send_sse(self, events: list[bytes]):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Connection', 'close')
        self.end_headers()
        self.close_connection = True
        for item in events:
            self.wfile.write(item)
            self.wfile.flush()

    def do_POST(self):
        gw: MockOAuthGateway = self.server.gateway
        length = int(self.headers.get('Content-Length') or 0)
        raw_body = self.rfile.read(length)
        ctype = self.headers.get('Content-Type', '')
        if 'application/json' in ctype:
            parsed = json.loads(raw_body or b'{}')
        elif 'application/x-www-form-urlencoded' in ctype:
            parsed = {k: v[0] for k, v in urllib.parse.parse_qs(raw_body.decode()).items()}
        else:
            parsed = raw_body.decode('utf-8', errors='replace')

        headers_lower = {k.lower(): v for k, v in self.headers.items()}
        with gw.lock:
            gw.requests.append({
                'path': self.path,
                'headers': headers_lower,
                'body': parsed,
            })

        # 1. OpenAI Codex Device Code + Token + Revoke + Responses Inference
        if self.path == '/openai-codex/device/usercode':
            self._send_json(200, {
                'device_auth_id': 'dev_codex_1',
                'user_code': 'CODEX-7788',
                'interval': 1,
            })
            return

        if self.path == '/openai-codex/device/token':
            with gw.lock:
                gw.codex_device_polls += 1
                n = gw.codex_device_polls
            if n < 2:
                self._send_json(403, {'error': 'authorization_pending'})
            else:
                self._send_json(200, {
                    'authorization_code': 'codex_dev_code',
                    'code_verifier': 'codex_dev_verifier',
                })
            return

        if self.path == '/openai-codex/token':
            grant = parsed.get('grant_type') if isinstance(parsed, dict) else None
            if grant == 'refresh_token':
                self._send_json(200, {
                    'access_token': gw.codex_refreshed_token,
                    'refresh_token': 'codex_refresh_2',
                    'expires_in': 3600,
                })
            else:
                token = gw.codex_expired_token if gw.fail_first_codex_inference else gw.codex_fresh_token
                self._send_json(200, {
                    'access_token': token,
                    'refresh_token': 'codex_refresh_1',
                    'expires_in': 3600,
                })
            return

        if self.path == '/openai-codex/revoke':
            with gw.lock:
                gw.revocations.append(('openai-codex', parsed))
            self._send_json(200, {'ok': True})
            return

        if self.path == '/openai-codex/v1/responses':
            auth = headers_lower.get('authorization', '')
            if auth == f'Bearer {gw.codex_expired_token}':
                self._send_json(401, {'error': {'message': 'token expired'}})
                return
            assert auth in (f'Bearer {gw.codex_fresh_token}', f'Bearer {gw.codex_refreshed_token}'), auth
            assert headers_lower.get('chatgpt-account-id') == 'acct_codex_99', headers_lower
            assert headers_lower.get('originator') == 'pi', headers_lower
            assert 'responses=experimental' in headers_lower.get('openai-beta', ''), headers_lower
            assert 'max_output_tokens' not in parsed, parsed
            events = [
                b'data: ' + json.dumps({
                    'type': 'response.output_text.delta',
                    'item_id': 'msg_1',
                    'output_index': 0,
                    'content_index': 0,
                    'delta': 'codex-subscription-ok',
                }).encode() + b'\n\n',
                b'data: ' + json.dumps({
                    'type': 'response.done',
                    'response': {
                        'id': 'resp_1',
                        'status': 'completed',
                        'output': [{
                            'type': 'message',
                            'id': 'msg_1',
                            'role': 'assistant',
                            'status': 'completed',
                            'content': [{'type': 'output_text', 'text': 'codex-subscription-ok'}],
                        }],
                        'usage': {'input_tokens': 12, 'output_tokens': 5, 'total_tokens': 17},
                    },
                }).encode() + b'\n\n',
            ]
            self._send_sse(events)
            return

        # 2. Anthropic OAuth Token + Messages Inference (with Claude Code tool mapping)
        if self.path == '/anthropic/token':
            assert isinstance(parsed, dict) and parsed.get('code'), parsed
            self._send_json(200, {
                'access_token': 'sk-ant-oat-access-1',
                'refresh_token': 'sk-ant-oat-refresh-1',
                'expires_in': 3600,
                'account': {'email_address': 'claude@example.com'},
            })
            return

        if self.path == '/anthropic/v1/messages':
            auth = headers_lower.get('authorization', '')
            api_key = headers_lower.get('x-api-key', '')
            if auth.startswith('Bearer '):
                assert not api_key, headers_lower
                beta = headers_lower.get('anthropic-beta', '')
                assert 'claude-code-20250219' in beta and 'oauth-2025-04-20' in beta, beta
                assert headers_lower.get('user-agent') == 'claude-cli/2.1.322', headers_lower
                assert headers_lower.get('x-app') == 'cli', headers_lower
                sys_blocks = parsed.get('system', [])
                assert isinstance(sys_blocks, list) and sys_blocks, sys_blocks
                assert sys_blocks[0]['text'] == "You are Claude Code, Anthropic's official CLI for Claude."
                tool_names = [t['name'] for t in parsed.get('tools', [])]
                if tool_names:
                    assert 'Read' in tool_names and 'read' not in tool_names, tool_names

            # Check if a tool_result was already provided in messages
            has_tool_result = any(
                isinstance(m.get('content'), list)
                and any(b.get('type') == 'tool_result' for b in m['content'])
                for m in parsed.get('messages', [])
            )
            if not has_tool_result and parsed.get('tools'):
                events = [
                    b'event: message_start\ndata: ' + json.dumps({
                        'type': 'message_start',
                        'message': {'id': 'msg_a1', 'type': 'message', 'role': 'assistant', 'usage': {'input_tokens': 20, 'output_tokens': 1}},
                    }).encode() + b'\n\n',
                    b'event: content_block_start\ndata: ' + json.dumps({
                        'type': 'content_block_start',
                        'index': 0,
                        'content_block': {'type': 'tool_use', 'id': 'toolu_1', 'name': 'Read', 'input': {}},
                    }).encode() + b'\n\n',
                    b'event: content_block_delta\ndata: ' + json.dumps({
                        'type': 'content_block_delta',
                        'index': 0,
                        'delta': {'type': 'input_json_delta', 'partial_json': '{"path":"hello.txt"}'},
                    }).encode() + b'\n\n',
                    b'event: content_block_stop\ndata: {"type":"content_block_stop","index":0}\n\n',
                    b'event: message_delta\ndata: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":8}}\n\n',
                    b'event: message_stop\ndata: {"type":"message_stop"}\n\n',
                ]
                self._send_sse(events)
                return

            reply_text = 'anthropic-tool-verified' if has_tool_result else 'anthropic-api-key-ok'
            events = [
                b'event: message_start\ndata: ' + json.dumps({
                    'type': 'message_start',
                    'message': {'id': 'msg_a2', 'type': 'message', 'role': 'assistant', 'usage': {'input_tokens': 25, 'output_tokens': 1}},
                }).encode() + b'\n\n',
                b'event: content_block_start\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n',
                b'event: content_block_delta\ndata: ' + json.dumps({
                    'type': 'content_block_delta',
                    'index': 0,
                    'delta': {'type': 'text_delta', 'text': reply_text},
                }).encode() + b'\n\n',
                b'event: content_block_stop\ndata: {"type":"content_block_stop","index":0}\n\n',
                b'event: message_delta\ndata: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":6}}\n\n',
                b'event: message_stop\ndata: {"type":"message_stop"}\n\n',
            ]
            self._send_sse(events)
            return

        # 3. Kimi Code Device Auth + Token + Chat Completions Inference
        if self.path == '/kimi-coding/device_authorization':
            self._send_json(200, {
                'device_code': 'kimi_dev_1',
                'user_code': 'KIMI-1234',
                'verification_uri': f'{gw.base_url}/kimi-coding/verify',
                'verification_uri_complete': f'{gw.base_url}/kimi-coding/verify?code=KIMI-1234',
                'interval': 1,
                'expires_in': 300,
            })
            return

        if self.path == '/kimi-coding/token':
            with gw.lock:
                gw.kimi_device_polls += 1
                n = gw.kimi_device_polls
            if n < 2:
                self._send_json(400, {'error': 'authorization_pending'})
            else:
                self._send_json(200, {
                    'access_token': 'kimi-oauth-token-1',
                    'refresh_token': 'kimi-refresh-1',
                    'expires_in': 3600,
                })
            return

        if self.path == '/kimi-coding/v1/chat/completions':
            events = [
                b'data: ' + json.dumps({
                    'id': 'chatcmpl-kimi',
                    'object': 'chat.completion.chunk',
                    'choices': [{'index': 0, 'delta': {'role': 'assistant', 'content': 'kimi-tui-ok'}, 'finish_reason': None}],
                }).encode() + b'\n\n',
                b'data: ' + json.dumps({
                    'id': 'chatcmpl-kimi',
                    'object': 'chat.completion.chunk',
                    'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}],
                }).encode() + b'\n\n',
                b'data: [DONE]\n\n',
            ]
            self._send_sse(events)
            return

        # 4. Local `lab` provider in models.json coexistence test & DeepSeek built-in API-key test
        if self.path == '/deepseek/v1/chat/completions':
            assert headers_lower.get('authorization') == 'Bearer sk-deepseek-e2e', headers_lower
            assert isinstance(parsed, dict) and parsed.get('model') == 'deepseek-v4-pro', parsed
            events = [
                b'data: ' + json.dumps({
                    'id': 'chatcmpl-ds',
                    'object': 'chat.completion.chunk',
                    'choices': [{'index': 0, 'delta': {'role': 'assistant', 'content': 'deepseek-builtin-ok'}, 'finish_reason': None}],
                }).encode() + b'\n\n',
                b'data: ' + json.dumps({
                    'id': 'chatcmpl-ds',
                    'object': 'chat.completion.chunk',
                    'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}],
                }).encode() + b'\n\n',
                b'data: [DONE]\n\n',
            ]
            self._send_sse(events)
            return

        if self.path == '/lab/v1/chat/completions':
            events = [
                b'data: ' + json.dumps({
                    'id': 'chatcmpl-lab',
                    'object': 'chat.completion.chunk',
                    'choices': [{'index': 0, 'delta': {'role': 'assistant', 'content': 'lab-provider-ok'}, 'finish_reason': None}],
                }).encode() + b'\n\n',
                b'data: ' + json.dumps({
                    'id': 'chatcmpl-lab',
                    'object': 'chat.completion.chunk',
                    'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}],
                }).encode() + b'\n\n',
                b'data: [DONE]\n\n',
            ]
            self._send_sse(events)
            return

        self._send_json(404, {'error': f'unhandled mock path: {self.path}'})


def make_env(tmp: Path, gw: MockOAuthGateway) -> tuple[Path, Path, dict]:
    profile = tmp / 'profile'
    profile.mkdir(mode=0o700)
    project = tmp / 'project'
    project.mkdir()
    (project / 'hello.txt').write_text('hello from subscription test\n')
    env = dict(
        os.environ,
        HOME=str(tmp),
        XH_HOME=str(profile),
        XH_TEST_OAUTH_BASE_URL=gw.base_url,
        XH_NO_BROWSER='1',
        XH_WEB_DISABLE='1',
        LANG='C.UTF-8',
    )
    return profile, project, env


def run_cli(env: dict, cwd: Path, *args: str, stdin_data: str | None = None, check: bool = True):
    res = subprocess.run(
        [str(BINARY), *args],
        env=env,
        cwd=str(cwd),
        input=stdin_data,
        text=True,
        capture_output=True,
        timeout=20,
    )
    if check and res.returncode != 0:
        raise AssertionError(f'xh {args} failed ({res.returncode}):\nstdout: {res.stdout}\nstderr: {res.stderr}')
    return res


def test_codex_cold_start_and_401_refresh(gw: MockOAuthGateway):
    with tempfile.TemporaryDirectory() as raw:
        tmp = Path(raw)
        profile, project, env = make_env(tmp, gw)
        gw.fail_first_codex_inference = True
        gw.codex_device_polls = 0

        try:
            # Cold start without models.json or settings.json!
            res = run_cli(env, project, 'login', 'codex', '--method', 'device', '--no-browser', '--json')
            reply = json.loads(res.stdout)
            assert reply['type'] == 'auth' and reply['data']['kind'] == 'flow', reply
            flow = reply['data']['flow']
            assert flow['phase'] == 'completed' and flow['provider'] == 'openai-codex', flow
            assert flow['active_provider'] == 'openai-codex', flow

            auth_file = profile / 'auth.json'
            assert auth_file.exists()
            assert (auth_file.stat().st_mode & 0o777) == 0o600
            settings = json.loads((profile / 'settings.json').read_text())
            assert settings['provider'] == 'openai-codex', settings

            # Providers, models, and doctor all work without models.json
            providers = json.loads(run_cli(env, project, 'providers', '--json').stdout)['providers']
            assert [p['id'] for p in providers] == ['openai-codex'], providers
            models = json.loads(run_cli(env, project, 'models', '--json').stdout)['models']
            assert any(m['id'] == 'gpt-6.3-astra' for m in models), models
            doctor = json.loads(run_cli(env, project, 'doctor', 'models', '--json').stdout)
            assert doctor == {'ok': True}, doctor

            # First inference receives 401 on expired token -> auto-refreshes -> retries within --max-requests 1
            ask = run_cli(env, project, 'ask', '--max-requests', '1', 'hello codex')
            assert 'codex-subscription-ok' in ask.stdout, ask.stdout
            saved_auth = json.loads(auth_file.read_text())
            assert saved_auth['openai-codex']['access'] == gw.codex_refreshed_token

            # Logout revokes token and removes provider from settings.json
            out = json.loads(run_cli(env, project, 'logout', 'codex', '--json').stdout)
            assert out['data']['removed'] is True and out['data']['revoked'] is True, out
            if (profile / 'settings.json').exists():
                after_logout = json.loads((profile / 'settings.json').read_text())
                assert 'provider' not in after_logout, after_logout
        finally:
            gw.fail_first_codex_inference = False
            run_cli(env, project, 'server', 'stop', check=False)
    print('PASS: pure auth.json cold start, OpenAI Codex device code, 401 refresh-and-retry, and logout revocation')


def test_anthropic_browser_callback_copy_code_and_tools(gw: MockOAuthGateway):
    with tempfile.TemporaryDirectory() as raw:
        tmp = Path(raw)
        profile, project, env = make_env(tmp, gw)
        try:
            # 1. Browser PKCE with loopback HTTP callback
            proc = subprocess.Popen(
                [str(BINARY), 'login', 'claude', '--method', 'browser', '--no-browser'],
                env=env,
                cwd=str(project),
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            auth_url = None
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                line = proc.stderr.readline()
                if not line:
                    break
                m = re.search(r'(http://127\.0\.0\.1:\d+/anthropic/authorize\?\S+)', line)
                if m:
                    auth_url = m.group(1)
                    break
            assert auth_url, 'did not see Anthropic authorize URL on stderr'
            qs = urllib.parse.parse_qs(urllib.parse.urlparse(auth_url).query)
            redirect_uri = qs['redirect_uri'][0]
            state = qs['state'][0]
            cb_url = f'{redirect_uri}?code=anth_cb_code_1&state={urllib.parse.quote(state)}'
            with urllib.request.urlopen(cb_url, timeout=5) as resp:
                assert resp.status == 200
            out, err = proc.communicate(timeout=10)
            assert proc.returncode == 0, (out, err)
            assert 'Signed in to Anthropic' in out, out

            # 2. Headless copy_code (`code#state`) manual paste
            proc2 = subprocess.Popen(
                [str(BINARY), 'login', 'anthropic', '--method', 'copy_code', '--no-browser'],
                env=env,
                cwd=str(project),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            copy_url = None
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                line = proc2.stderr.readline()
                if not line:
                    break
                m = re.search(r'(http://127\.0\.0\.1:\d+/anthropic/authorize\?\S+)', line)
                if m:
                    copy_url = m.group(1)
                    break
            assert copy_url, 'did not see Anthropic copy_code URL on stderr'
            state2 = urllib.parse.parse_qs(urllib.parse.urlparse(copy_url).query)['state'][0]
            out2, err2 = proc2.communicate(input=f'anth_manual_code#{state2}\n', timeout=10)
            assert proc2.returncode == 0, (out2, err2)
            assert 'Signed in to Anthropic' in out2, out2

            # 3. Claude Code OAuth headers, system prompt block, and canonical `Read` -> `read` tool round-trip
            ask = run_cli(env, project, 'ask', '--mode', 'read', 'read hello.txt')
            assert 'anthropic-tool-verified' in ask.stdout, ask.stdout
        finally:
            run_cli(env, project, 'server', 'stop', check=False)
    print('PASS: Anthropic browser loopback callback, copy_code paste, and Claude Code tool round-trip')


def test_tui_unbound_upgrade_and_models_json_coexistence(gw: MockOAuthGateway):
    # Part A: Unbound TUI session upgrades live upon first `/login`
    with tempfile.TemporaryDirectory() as raw:
        tmp = Path(raw)
        _, project, env = make_env(tmp, gw)
        gw.kimi_device_polls = 0
        old_cwd = os.getcwd()
        os.chdir(project)
        term = Terminal(env)
        try:
            term.wait('No model configured', '────')
            term.send('/login\r')
            term.wait('Select authentication method', 'Sign in with an account', 'Sign in with an API key')
            term.send('\r')
            term.wait('Select provider · Account', 'anthropic', 'google', absent=('[pi]', '[fx]'))
            # Esc returns to root `Select authentication method`, second Esc closes modal
            term.send('\x1b')
            term.wait('Select authentication method')
            term.send('\x1b')
            term.wait(absent=('Select authentication method',))
            term.send('/login kimi\r')
            term.wait('Select authentication method for Kimi Code', 'Sign in with an account', 'Sign in with an API key')
            term.send('\r')
            # Wait for device flow to complete and auto-upgrade unbound draft session!
            term.wait('kimi-for-coding', absent=('No model configured',), timeout=10)
            term.send('hello from tui\r')
            term.wait_status(None, 'kimi-tui-ok', timeout=10)
            term.detach()
        finally:
            os.chdir(old_cwd)
            term.close()
            run_cli(env, project, 'server', 'stop', check=False)

    # Part B: Coexistence with models.json — active session preserved, `/provider` hot-reloaded
    with tempfile.TemporaryDirectory() as raw:
        tmp = Path(raw)
        profile, project, env = make_env(tmp, gw)
        (profile / 'models.json').write_text(json.dumps({
            'providers': {
                'lab': {
                    'protocol': 'openai-completion',
                    'base_url': f'{gw.base_url}/lab/v1',
                    'default_model': 'lab-fixture',
                    'model_metadata': {'lab-fixture': {'reasoning_efforts': {}}},
                },
            },
        }))
        (profile / 'settings.json').write_text(json.dumps({
            'provider': 'lab',
            'mode': 'read',
        }))
        old_cwd = os.getcwd()
        os.chdir(project)
        term = Terminal(env)
        try:
            term.wait('lab-fixture', '────')
            term.send('/login anthropic\r')
            term.wait('Select authentication method for Anthropic', 'Sign in with an account', 'Sign in with an API key')
            # Select 2nd option: Sign in with an API key -> jumps directly to masked API key input!
            term.send('\x1b[B\r')
            term.wait('API key')
            secret = 'sk-ant-tui-secret-999'
            term.send(secret)
            term.wait('••••', absent=(secret,))
            term.send('\r')
            # Active session remains on `lab-fixture`
            term.wait('Signed in to Anthropic', 'lab-fixture')
            # `/model` immediately shows `[anthropic] ...` and `[lab] lab-fixture` sorted without restarting server
            term.send('/model\r')
            term.wait('[anthropic]', '[lab] lab-fixture')
            term.send('anthropic claude-sonnet-5-5\r')
            term.wait('anthropic · claude-sonnet-5-5')
            # `/logout anthropic` signs out cleanly
            term.send('/logout anthropic\r')
            term.wait('Signed out of anthropic')
            term.detach()
        finally:
            os.chdir(old_cwd)
            term.close()
            run_cli(env, project, 'server', 'stop', check=False)
    print('PASS: TUI unbound live upgrade, masked secret input, models.json coexistence, and /model hot-reload')


def test_tui_usage_completion_only_signed_in_quota_providers(gw: MockOAuthGateway):
    with tempfile.TemporaryDirectory() as raw:
        tmp = Path(raw)
        profile, project, env = make_env(tmp, gw)
        (profile / 'models.json').write_text(json.dumps({
            'providers': {
                'lab': {
                    'protocol': 'openai-completion',
                    'base_url': f'{gw.base_url}/lab/v1',
                    'default_model': 'lab-fixture',
                    'model_metadata': {'lab-fixture': {'reasoning_efforts': {}}},
                },
            },
        }))
        (profile / 'settings.json').write_text(json.dumps({
            'provider': 'lab',
            'mode': 'read',
        }))
        # Sign in via CLI before opening TUI:
        # - openrouter API key supports remote /usage
        # - anthropic API key does NOT support remote /usage (requires OAuth)
        # - openai-codex / google / xai are not signed in
        res_or = run_cli(env, project, 'login', 'openrouter', '--api-key', '--json', stdin_data='sk-or-usage-e2e\n')
        assert json.loads(res_or.stdout)['data']['flow']['phase'] == 'completed', res_or.stdout
        res_ant = run_cli(env, project, 'login', 'anthropic', '--api-key', '--json', stdin_data='sk-ant-usage-e2e\n')
        assert json.loads(res_ant.stdout)['data']['flow']['phase'] == 'completed', res_ant.stdout

        old_cwd = os.getcwd()
        os.chdir(project)
        term = Terminal(env)
        try:
            term.wait('lab-fixture', '────')
            # Without ever running /login or /logout in TUI, /usage completion must already
            # reflect loaded auth status and show ONLY openrouter (not anthropic API key or unlogged-in providers).
            term.send('/usage ')
            term.wait(
                'openrouter',
                'OpenRouter · connected',
                absent=('openai-codex', 'google', 'anthropic', 'github-copilot', 'vercel-gateway', 'xai'),
            )
            # Clear editor and check /logout completion shows both signed-in providers (openrouter + anthropic).
            term.send('\x15/logout ')
            term.wait(
                'anthropic',
                'openrouter',
                absent=('openai-codex', 'google', 'xai'),
            )
            # Sign out openrouter directly and verify /usage completion drops it immediately.
            term.send('\x15/logout openrouter\r')
            term.wait('Signed out of openrouter')
            term.send('/usage ')
            term.wait('/usage', absent=('OpenRouter', 'anthropic', 'openai-codex', 'google'))
            term.send('\x15')
            term.detach()
        finally:
            os.chdir(old_cwd)
            term.close()
            run_cli(env, project, 'server', 'stop', check=False)
    print('PASS: TUI /usage completion preloads auth status and filters by signed-in quota-capable credentials')


def test_web_rpc_auth_and_view_only_rejection(gw: MockOAuthGateway):
    with tempfile.TemporaryDirectory() as raw:
        tmp = Path(raw)
        profile, project, env = make_env(tmp, gw)
        env.pop('XH_WEB_DISABLE', None)

        class WebStub:
            def __init__(self):
                self.env = env
            def run(self, *args):
                res = run_cli(self.env, project, *args, '--json')
                return json.loads(res.stdout)

        stub = WebStub()
        try:
            ctrl_code, url = code_cli(stub)
            host, port = endpoint(url)
            origin = f'http://{host}'
            ctrl_tok = pair_ok(port, origin, ctrl_code, 'Admin Browser')

            view_code, _ = code_cli(stub, '--view')
            view_tok = pair_ok(port, origin, view_code, 'Viewer Browser')

            # View-only device MUST be rejected on all `auth` RPCs
            st, _, raw_err = post(port, origin, view_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'status'},
            })
            assert st == 400 and 'view-only devices cannot use operation: auth' in raw_err.decode(), (st, raw_err)

            # Control device can query status, sign in with API key, create session on new provider, and sign out
            st, _, raw_status = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'status'},
            })
            assert st == 200, (st, raw_status)
            status_data = json.loads(raw_status)['data']
            assert status_data['kind'] == 'status' and len(status_data['providers']) == 40, status_data
            ids = [p['id'] for p in status_data['providers']]
            assert ids == sorted(ids, key=str.lower), ids
            account_ids = [
                p['id'] for p in status_data['providers']
                if any(m['kind'] != 'api_key' for m in p['methods'])
            ]
            api_key_ids = [
                p['id'] for p in status_data['providers']
                if any(m['kind'] == 'api_key' for m in p['methods'])
            ]
            assert len(account_ids) == 10 and len(api_key_ids) == 39, (len(account_ids), len(api_key_ids))
            for expected_api_id in ('ant-ling', 'azure', 'cloudflare-ai-gateway', 'deepseek', 'github-copilot', 'google-vertex', 'minimax', 'mistral', 'opencode', 'qwen-token-plan', 'xiaomi', 'zai'):
                assert expected_api_id in api_key_ids, (expected_api_id, api_key_ids)
            assert all('auth_source' not in p for p in status_data['providers']), status_data
            google_entry = next(p for p in status_data['providers'] if p['id'] == 'google')
            assert google_entry['methods'][0]['id'] == 'browser' and google_entry['methods'][0]['available'] is True, google_entry

            # Multi-step API-key setup over RPC (Cloudflare Workers AI: secret -> account ID)
            st, _, raw_cf_start = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'start', 'provider': 'cloudflare-workers-ai', 'method': 'api_key'},
            })
            assert st == 200, (st, raw_cf_start)
            cf_flow = json.loads(raw_cf_start)['data']['flow']
            assert cf_flow['phase'] == 'prompt_secret', cf_flow
            st, _, raw_cf_key = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'input', 'flow_id': cf_flow['flow_id'], 'input': 'cf-secret-tok'},
            })
            assert st == 200, (st, raw_cf_key)
            cf_step2 = json.loads(raw_cf_key)['data']['flow']
            assert cf_step2['phase'] == 'prompt_text' and cf_step2['prompt_label'] == 'Cloudflare account ID', cf_step2
            st, _, raw_cf_done = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'input', 'flow_id': cf_flow['flow_id'], 'input': 'acct_cf_99'},
            })
            assert st == 200 and json.loads(raw_cf_done)['data']['flow']['phase'] == 'completed', (st, raw_cf_done)
            st, _, _ = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'logout', 'provider': 'cloudflare-workers-ai'},
            })
            assert st == 200

            # Pure built-in API-key provider (`deepseek`) cold-start login + inference!
            res_ds = run_cli(env, project, 'login', 'deepseek', '--api-key', '--json', stdin_data='sk-deepseek-e2e\n')
            assert json.loads(res_ds.stdout)['data']['flow']['phase'] == 'completed', res_ds.stdout
            ask_ds = run_cli(env, project, 'ask', '--max-requests', '1', 'hello deepseek')
            assert 'deepseek-builtin-ok' in ask_ds.stdout, ask_ds.stdout
            run_cli(env, project, 'logout', 'deepseek', '--json')

            st, _, raw_start = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'start', 'provider': 'kimi-coding', 'method': 'api_key'},
            })
            assert st == 200, (st, raw_start)
            flow = json.loads(raw_start)['data']['flow']
            assert flow['phase'] == 'prompt_secret', flow

            st, _, raw_in = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'input', 'flow_id': flow['flow_id'], 'input': 'sk-kimi-web-key'},
            })
            assert st == 200, (st, raw_in)
            done_flow = json.loads(raw_in)['data']['flow']
            assert done_flow['phase'] == 'completed' and done_flow['active_provider'] == 'kimi-coding', done_flow

            st, _, raw_create = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'create',
                'directory': str(project),
                'mode': 'read',
                'provider': 'kimi-coding',
            })
            assert st == 200 and json.loads(raw_create)['type'] == 'created', (st, raw_create)

            st, _, raw_out = post(port, origin, ctrl_tok, '/api/v1/rpc', {
                'op': 'auth',
                'action': {'kind': 'logout', 'provider': 'kimi-coding'},
            })
            assert st == 200 and json.loads(raw_out)['data']['removed'] is True, (st, raw_out)
        finally:
            run_cli(env, project, 'server', 'stop', check=False)
    print('PASS: Web /api/v1/rpc auth flow, provider-bound session creation, and view-only device rejection')


def main():
    gw = MockOAuthGateway()
    try:
        test_codex_cold_start_and_401_refresh(gw)
        test_anthropic_browser_callback_copy_code_and_tools(gw)
        test_tui_unbound_upgrade_and_models_json_coexistence(gw)
        test_tui_usage_completion_only_signed_in_quota_providers(gw)
        test_web_rpc_auth_and_view_only_rejection(gw)
    finally:
        gw.close()


if __name__ == '__main__':
    main()
