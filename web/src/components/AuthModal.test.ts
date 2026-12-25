import { createSSRApp, h } from "vue";
import { renderToString } from "vue/server-renderer";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import AuthModal, {
  BROWSER_POLL_MS,
  DEVICE_CODE_POLL_MS,
  EXCHANGING_POLL_MS,
  createAuthController,
  findProviderMatch,
  isSafeHttpUrl,
  type AuthController,
} from "./AuthModal.vue";
import { parseSlashCommand } from "../Composer.vue";
import { locale } from "../i18n";
import type {
  AuthFlowView,
  AuthOp,
  AuthProviderInfo,
  AuthReply,
} from "../sync";

const sampleProviders: AuthProviderInfo[] = [
  {
    id: "anthropic",
    aliases: ["claude"],
    name: "Anthropic",
    description: "Claude Pro / Max subscription or API key",
    is_subscription: true,
    signed_in: true,
    credential_kind: "oauth",
    account: "alice@example.com",
    configured_in_models_json: true,
    methods: [
      {
        id: "oauth",
        label: "Browser OAuth",
        description: "Sign in with Claude account",
        kind: "browser_oauth",
        available: true,
      },
      {
        id: "api_key",
        label: "API Key",
        description: "Use an Anthropic API key",
        kind: "api_key",
        available: true,
      },
    ],
  },
  {
    id: "openai-codex",
    aliases: ["codex", "chatgpt"],
    name: "OpenAI Codex",
    description: "ChatGPT Plus / Pro subscription",
    signed_in: false,
    configured_in_models_json: false,
    methods: [
      {
        id: "oauth",
        label: "Browser OAuth",
        description: "Sign in via ChatGPT",
        kind: "browser_oauth",
        available: true,
      },
    ],
  },
  {
    id: "github-copilot",
    aliases: ["copilot"],
    name: "GitHub Copilot",
    description: "GitHub Copilot device code login",
    signed_in: false,
    configured_in_models_json: false,
    methods: [
      {
        id: "device_code",
        label: "Device Code",
        description: "Enter a short code on github.com",
        kind: "device_code",
        available: true,
      },
    ],
  },
];

function stubAuthFetch(
  handler: (action: AuthOp) => AuthReply | Promise<AuthReply>,
) {
  const requests: Array<{ op: string; action: AuthOp }> = [];
  const fetchMock = vi.fn(async (_url: string, init?: { body?: string }) => {
    const parsed = init?.body
      ? (JSON.parse(init.body) as { op: string; action: AuthOp })
      : null;
    if (!parsed || parsed.op !== "auth") {
      throw new Error(`Unexpected RPC request: ${JSON.stringify(parsed)}`);
    }
    requests.push(parsed);
    const data = await handler(parsed.action);
    return {
      ok: true,
      status: 200,
      text: async () => JSON.stringify({ type: "auth", data }),
    };
  });
  vi.stubGlobal("fetch", fetchMock);
  return { requests, fetchMock };
}

async function renderModal(controller: AuthController): Promise<string> {
  const app = createSSRApp({
    render: () => h(AuthModal, { open: true, controller }),
  });
  return renderToString(app);
}

const initialLocale = locale.value;

beforeEach(() => {
  locale.value = "en";
});

afterEach(() => {
  locale.value = initialLocale;
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("AuthModal provider list and badges", () => {
  it("loads providers via RPC and renders signed-in, account, and models.json badges without source labels", async () => {
    const { requests } = stubAuthFetch((action) => {
      if (action.kind === "status") {
        return {
          kind: "status",
          active_provider: "anthropic",
          available_providers: ["anthropic"],
          providers: sampleProviders,
        };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const updated = vi.fn();
    const ctrl = createAuthController({ onUpdated: updated });
    await ctrl.open();

    expect(requests).toEqual([{ op: "auth", action: { kind: "status" } }]);
    expect(updated).toHaveBeenCalledWith(["anthropic"], "anthropic");
    expect(ctrl.state.providers).toHaveLength(3);

    const html = await renderModal(ctrl);
    expect(html).toContain("Subscriptions &amp; Providers");
    expect(html).toContain("Sign in with an account");
    expect(html).toContain("Sign in with an API key");
    expect(html).toContain("Anthropic");
    expect(html).toContain("OpenAI Codex");
    expect(html).toContain("GitHub Copilot");
    expect(html).toContain("Connected");
    expect(html).toContain("alice@example.com");
    expect(html).toContain("models.json");
    expect(html).not.toContain(">pi<");
    expect(html).not.toContain(">fx<");
    expect(html).toContain("Reconnect");
    expect(html).toContain("Log out");
    expect(html).toContain("Sign in");

    // Switching to API key tab filters out OAuth-only providers and shows cross-auth status
    ctrl.setAuthTab("api_key");
    const apiHtml = await renderModal(ctrl);
    expect(apiHtml).toContain("Anthropic");
    expect(apiHtml).not.toContain("OpenAI Codex");
    expect(apiHtml).not.toContain("GitHub Copilot");
    expect(apiHtml).toContain("Subscription configured");
    expect(apiHtml).toContain("Set API key");
  });

  it("filters API key providers by searchQuery across id, name, description, and aliases", async () => {
    const apiProviders: AuthProviderInfo[] = [
      ...sampleProviders,
      {
        id: "cloudflare-ai-gateway",
        aliases: ["cf", "workers"],
        name: "Cloudflare AI Gateway",
        description: "Route API calls through Cloudflare Gateway",
        signed_in: false,
        configured_in_models_json: false,
        methods: [
          {
            id: "api_key",
            label: "API Key",
            description: "Store Cloudflare token",
            kind: "api_key",
            available: true,
          },
        ],
      },
      {
        id: "deepseek",
        aliases: ["ds"],
        name: "DeepSeek",
        description: "DeepSeek reasoning and chat API",
        signed_in: false,
        configured_in_models_json: false,
        methods: [
          {
            id: "api_key",
            label: "API Key",
            description: "Store DeepSeek key",
            kind: "api_key",
            available: true,
          },
        ],
      },
    ];

    stubAuthFetch((action) => {
      if (action.kind === "status") {
        return {
          kind: "status",
          available_providers: ["anthropic"],
          providers: apiProviders,
        };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const ctrl = createAuthController();
    await ctrl.open();
    ctrl.setAuthTab("api_key");

    const initialHtml = await renderModal(ctrl);
    expect(initialHtml).toContain("data-auth-search");
    expect(initialHtml).toContain('placeholder="Filter providers…"');
    expect(initialHtml).toContain("Anthropic");
    expect(initialHtml).toContain("Cloudflare AI Gateway");
    expect(initialHtml).toContain("DeepSeek");

    // Multi-term case-insensitive match across alias + description
    ctrl.setSearchQuery("CF gateway");
    const cfHtml = await renderModal(ctrl);
    expect(cfHtml).toContain("Cloudflare AI Gateway");
    expect(cfHtml).not.toContain("DeepSeek");
    expect(cfHtml).not.toContain("Anthropic");

    // Empty state when no provider matches
    ctrl.setSearchQuery("no-such-provider");
    const emptyHtml = await renderModal(ctrl);
    expect(emptyHtml).toContain("No matching providers.");

    // Switching tabs clears searchQuery
    ctrl.setAuthTab("account");
    expect(ctrl.state.searchQuery).toBe("");
  });

  it("matches providers by id, name, or alias and validates http(s) URLs", () => {
    expect(findProviderMatch(sampleProviders, "claude")?.id).toBe("anthropic");
    expect(findProviderMatch(sampleProviders, "CODEX")?.id).toBe(
      "openai-codex",
    );
    expect(findProviderMatch(sampleProviders, "GitHub Copilot")?.id).toBe(
      "github-copilot",
    );
    expect(findProviderMatch(sampleProviders, "unknown")).toBeUndefined();

    expect(isSafeHttpUrl("https://auth.example.com/authorize")).toBe(true);
    expect(isSafeHttpUrl("http://127.0.0.1:8080/callback")).toBe(true);
    expect(isSafeHttpUrl("javascript:alert(1)")).toBe(false);
    expect(isSafeHttpUrl(undefined)).toBe(false);
  });
});

describe("AuthModal browser OAuth flow", () => {
  it("auto-polls browser -> exchanging -> completed and stops polling on completion", async () => {
    vi.useFakeTimers();
    let pollCount = 0;

    const { requests } = stubAuthFetch((action) => {
      switch (action.kind) {
        case "status":
          return {
            kind: "status",
            active_provider: "openai-codex",
            available_providers: ["anthropic", "openai-codex"],
            providers: sampleProviders,
          };
        case "start":
          return {
            kind: "flow",
            flow: {
              flow_id: "flow-browser-1",
              provider: "openai-codex",
              provider_name: "OpenAI Codex",
              method: "oauth",
              phase: "browser",
              auth_url: "https://auth.openai.com/authorize?state=xyz",
              instructions: "Complete sign-in in your browser.",
              secret_input: false,
            },
          };
        case "poll":
          pollCount++;
          if (pollCount === 1) {
            return {
              kind: "flow",
              flow: {
                flow_id: "flow-browser-1",
                provider: "openai-codex",
                provider_name: "OpenAI Codex",
                method: "oauth",
                phase: "exchanging",
                secret_input: false,
              },
            };
          }
          return {
            kind: "flow",
            flow: {
              flow_id: "flow-browser-1",
              provider: "openai-codex",
              provider_name: "OpenAI Codex",
              method: "oauth",
              phase: "completed",
              secret_input: false,
              account: "dev@openai.test",
              active_provider: "openai-codex",
              available_providers: ["anthropic", "openai-codex"],
            },
          };
        default:
          throw new Error(`Unexpected action ${action.kind}`);
      }
    });

    const updated = vi.fn();
    const ctrl = createAuthController({ onUpdated: updated });
    await ctrl.startProvider("openai-codex", "oauth");

    expect(ctrl.state.flow?.phase).toBe("browser");
    const browserHtml = await renderModal(ctrl);
    expect(browserHtml).toContain("Open authorization page");
    expect(browserHtml).toContain("Copy link");
    expect(browserHtml).toContain("Complete sign-in in your browser.");
    expect(browserHtml).toContain("Waiting for browser callback…");
    expect(browserHtml).toContain(
      "Paste callback URL or authorization code (for remote/SSH browser):",
    );

    await vi.advanceTimersByTimeAsync(BROWSER_POLL_MS);
    expect(ctrl.state.flow?.phase).toBe("exchanging");
    const exchangingHtml = await renderModal(ctrl);
    expect(exchangingHtml).toContain("Completing sign-in…");

    await vi.advanceTimersByTimeAsync(EXCHANGING_POLL_MS);
    expect(ctrl.state.flow?.phase).toBe("completed");
    expect(updated).toHaveBeenCalledWith(
      ["anthropic", "openai-codex"],
      "openai-codex",
    );

    const completedHtml = await renderModal(ctrl);
    expect(completedHtml).toContain("OpenAI Codex connected");
    expect(completedHtml).toContain("dev@openai.test");
    expect(completedHtml).toContain("New session with this provider");
    expect(completedHtml).toContain("Done");

    const countAtCompletion = requests.length;
    await vi.advanceTimersByTimeAsync(10_000);
    expect(requests.length).toBe(countAtCompletion);
    expect(pollCount).toBe(2);
  });

  it("submits manual callback URL in browser phase and completes without further polling", async () => {
    vi.useFakeTimers();

    const { requests } = stubAuthFetch((action) => {
      if (action.kind === "start") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-browser-2",
            provider: "anthropic",
            provider_name: "Anthropic",
            method: "oauth",
            phase: "browser",
            auth_url: "https://claude.ai/oauth/authorize",
            prompt_label: "Paste authorization code",
            prompt_placeholder: "code#state",
            secret_input: false,
          },
        };
      }
      if (action.kind === "input") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-browser-2",
            provider: "anthropic",
            provider_name: "Anthropic",
            method: "oauth",
            phase: "completed",
            secret_input: false,
            available_providers: ["anthropic"],
          },
        };
      }
      if (action.kind === "status") {
        return {
          kind: "status",
          available_providers: ["anthropic"],
          providers: sampleProviders,
        };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const ctrl = createAuthController();
    await ctrl.startProvider("anthropic", "oauth");
    ctrl.state.inputValue = "  http://127.0.0.1:1455/cb?code=abc123  ";
    await ctrl.submitInput();

    expect(requests[1]).toEqual({
      op: "auth",
      action: {
        kind: "input",
        flow_id: "flow-browser-2",
        input: "http://127.0.0.1:1455/cb?code=abc123",
      },
    });
    expect(ctrl.state.flow?.phase).toBe("completed");
    expect(ctrl.state.inputValue).toBe("");

    const countAfterSubmit = requests.length;
    await vi.advanceTimersByTimeAsync(10_000);
    expect(requests.length).toBe(countAfterSubmit);
  });
});

describe("AuthModal device code flow", () => {
  it("displays monospace user_code and polls every 1.5s until completed", async () => {
    vi.useFakeTimers();
    let polls = 0;

    stubAuthFetch((action) => {
      if (action.kind === "start") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-device-1",
            provider: "github-copilot",
            provider_name: "GitHub Copilot",
            method: "device_code",
            phase: "device_code",
            auth_url: "https://github.com/login/device",
            user_code: "ABCD-1234",
            instructions: "Enter this code on GitHub.",
            secret_input: false,
          },
        };
      }
      if (action.kind === "poll") {
        polls++;
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-device-1",
            provider: "github-copilot",
            provider_name: "GitHub Copilot",
            method: "device_code",
            phase: "completed",
            account: "octocat",
            secret_input: false,
            available_providers: ["github-copilot"],
          },
        };
      }
      if (action.kind === "status") {
        return {
          kind: "status",
          available_providers: ["github-copilot"],
          providers: sampleProviders,
        };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const ctrl = createAuthController();
    await ctrl.startProvider("github-copilot", "device_code");

    const html = await renderModal(ctrl);
    expect(html).toContain("ABCD-1234");
    expect(html).toContain("Copy code");
    expect(html).toContain("Open verification page");
    expect(html).toContain("Waiting for verification…");

    await vi.advanceTimersByTimeAsync(DEVICE_CODE_POLL_MS - 100);
    expect(polls).toBe(0);

    await vi.advanceTimersByTimeAsync(100);
    expect(polls).toBe(1);
    expect(ctrl.state.flow?.phase).toBe("completed");
    expect(ctrl.state.flow?.account).toBe("octocat");
  });
});

describe("AuthModal choose_method and prompt_secret (API key)", () => {
  it("renders unavailable methods with reason and submits password input for prompt_secret", async () => {
    const { requests } = stubAuthFetch((action) => {
      if (action.kind === "start" && !action.method) {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-choose-1",
            provider: "anthropic",
            provider_name: "Anthropic",
            method: "",
            phase: "choose_method",
            secret_input: false,
            methods: [
              {
                id: "oauth",
                label: "Browser OAuth",
                description: "OAuth sign-in",
                kind: "browser_oauth",
                available: false,
                unavailable_reason: "Disabled by host policy",
              },
              {
                id: "api_key",
                label: "API Key",
                description: "Enter Anthropic API key",
                kind: "api_key",
                available: true,
              },
            ],
          },
        };
      }
      if (action.kind === "start" && action.method === "api_key") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-apikey-1",
            provider: "anthropic",
            provider_name: "Anthropic",
            method: "api_key",
            phase: "prompt_secret",
            prompt_label: "Anthropic API key",
            prompt_placeholder: "sk-ant-...",
            secret_input: true,
          },
        };
      }
      if (action.kind === "input") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-apikey-1",
            provider: "anthropic",
            provider_name: "Anthropic",
            method: "api_key",
            phase: "completed",
            secret_input: false,
            available_providers: ["anthropic"],
          },
        };
      }
      if (action.kind === "status") {
        return {
          kind: "status",
          available_providers: ["anthropic"],
          providers: sampleProviders,
        };
      }
      throw new Error(`Unexpected action ${JSON.stringify(action)}`);
    });

    const ctrl = createAuthController();
    await ctrl.startProvider("anthropic");

    const chooseHtml = await renderModal(ctrl);
    expect(chooseHtml).toContain("Disabled by host policy");
    expect(chooseHtml).toContain("Unavailable");
    expect(chooseHtml).toContain("API Key");

    await ctrl.chooseMethod("api_key");
    expect(ctrl.state.flow?.phase).toBe("prompt_secret");

    const secretHtml = await renderModal(ctrl);
    expect(secretHtml).toContain("Anthropic API key");
    expect(secretHtml).toContain('type="password"');
    expect(secretHtml).toContain('placeholder="sk-ant-..."');

    await ctrl.submitInput("sk-ant-secret-123");
    expect(requests).toContainEqual({
      op: "auth",
      action: {
        kind: "input",
        flow_id: "flow-apikey-1",
        input: "sk-ant-secret-123",
      },
    });
    expect(ctrl.state.flow?.phase).toBe("completed");
  });

  it("auto-starts initialProvider by alias and renders prompt_text with text input", async () => {
    const { requests } = stubAuthFetch((action) => {
      if (action.kind === "status") {
        return {
          kind: "status",
          available_providers: [],
          providers: sampleProviders,
        };
      }
      if (action.kind === "start") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-text-1",
            provider: action.provider,
            provider_name: "OpenAI Codex",
            method: action.method ?? "oauth",
            phase: "prompt_text",
            prompt_label: "Enterprise domain",
            prompt_placeholder: "example.ghe.com",
            secret_input: false,
          },
        };
      }
      if (action.kind === "cancel") {
        return { kind: "cancelled", flow_id: action.flow_id };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const ctrl = createAuthController();
    await ctrl.open("codex");
    expect(requests[1]).toEqual({
      op: "auth",
      action: { kind: "start", provider: "openai-codex", method: "oauth" },
    });

    const html = await renderModal(ctrl);
    expect(html).toContain("Enterprise domain");
    expect(html).toContain('type="text"');
    expect(html).toContain('placeholder="example.ghe.com"');

    ctrl.dispose();
    expect(ctrl.state.flow).toBeNull();
    expect(requests).toContainEqual({
      op: "auth",
      action: { kind: "cancel", flow_id: "flow-text-1" },
    });
  });

  it("resets input across sequential prompt_secret -> prompt_text -> prompt_text steps while preserving browser poll input", async () => {
    vi.useFakeTimers();
    let step = 0;

    const { requests } = stubAuthFetch((action) => {
      if (
        action.kind === "start" &&
        action.provider === "cloudflare-ai-gateway"
      ) {
        step = 1;
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-cf-1",
            provider: "cloudflare-ai-gateway",
            provider_name: "Cloudflare AI Gateway",
            method: "api_key",
            phase: "prompt_secret",
            prompt_label: "Cloudflare API token",
            prompt_placeholder: "cf-token",
            secret_input: true,
          },
        };
      }
      if (action.kind === "input" && action.flow_id === "flow-cf-1") {
        step++;
        if (step === 2) {
          return {
            kind: "flow",
            flow: {
              flow_id: "flow-cf-1",
              provider: "cloudflare-ai-gateway",
              provider_name: "Cloudflare AI Gateway",
              method: "api_key",
              phase: "prompt_text",
              prompt_label: "Cloudflare account ID",
              prompt_placeholder: "account-id",
              secret_input: false,
            },
          };
        }
        if (step === 3) {
          return {
            kind: "flow",
            flow: {
              flow_id: "flow-cf-1",
              provider: "cloudflare-ai-gateway",
              provider_name: "Cloudflare AI Gateway",
              method: "api_key",
              phase: "prompt_text",
              prompt_label: "Cloudflare AI Gateway ID",
              prompt_placeholder: "gateway-id",
              secret_input: false,
            },
          };
        }
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-cf-1",
            provider: "cloudflare-ai-gateway",
            provider_name: "Cloudflare AI Gateway",
            method: "api_key",
            phase: "completed",
            secret_input: false,
            available_providers: ["cloudflare-ai-gateway"],
          },
        };
      }
      if (action.kind === "start" && action.provider === "openai-codex") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-br-keep",
            provider: "openai-codex",
            provider_name: "OpenAI Codex",
            method: "oauth",
            phase: "browser",
            auth_url: "https://auth.openai.com/authorize",
            prompt_label: "Callback URL",
            secret_input: false,
          },
        };
      }
      if (action.kind === "poll" && action.flow_id === "flow-br-keep") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-br-keep",
            provider: "openai-codex",
            provider_name: "OpenAI Codex",
            method: "oauth",
            phase: "browser",
            auth_url: "https://auth.openai.com/authorize",
            prompt_label: "Callback URL",
            secret_input: false,
          },
        };
      }
      if (action.kind === "status") {
        return {
          kind: "status",
          available_providers: ["cloudflare-ai-gateway"],
          providers: sampleProviders,
        };
      }
      if (action.kind === "cancel") {
        return { kind: "cancelled", flow_id: action.flow_id };
      }
      throw new Error(`Unexpected action ${JSON.stringify(action)}`);
    });

    const ctrl = createAuthController();
    await ctrl.startProvider("cloudflare-ai-gateway", "api_key");
    expect(ctrl.state.flow?.phase).toBe("prompt_secret");
    expect(ctrl.state.flow?.prompt_label).toBe("Cloudflare API token");

    ctrl.state.inputValue = "cf-secret-token";
    await ctrl.submitInput();
    expect(ctrl.state.flow?.phase).toBe("prompt_text");
    expect(ctrl.state.flow?.prompt_label).toBe("Cloudflare account ID");
    expect(ctrl.state.inputValue).toBe("");

    // Step 2 -> Step 3 (prompt_text -> prompt_text with a new prompt_label)
    ctrl.state.inputValue = "acct-123";
    await ctrl.submitInput();
    expect(ctrl.state.flow?.phase).toBe("prompt_text");
    expect(ctrl.state.flow?.prompt_label).toBe("Cloudflare AI Gateway ID");
    expect(ctrl.state.inputValue).toBe("");
    const step3Html = await renderModal(ctrl);
    expect(step3Html).toContain("Cloudflare AI Gateway ID");
    expect(step3Html).toContain('placeholder="gateway-id"');

    // Step 3 -> completed
    ctrl.state.inputValue = "gw-456";
    await ctrl.submitInput();
    expect(ctrl.state.flow?.phase).toBe("completed");
    expect(requests.filter((r) => r.action.kind === "input")).toEqual([
      {
        op: "auth",
        action: {
          kind: "input",
          flow_id: "flow-cf-1",
          input: "cf-secret-token",
        },
      },
      {
        op: "auth",
        action: { kind: "input", flow_id: "flow-cf-1", input: "acct-123" },
      },
      {
        op: "auth",
        action: { kind: "input", flow_id: "flow-cf-1", input: "gw-456" },
      },
    ]);

    // Same-flow browser polling with unchanged prompt_label preserves typed callback
    await ctrl.startProvider("openai-codex", "oauth");
    ctrl.state.inputValue = "http://127.0.0.1:1455/cb?code=partial";
    await vi.advanceTimersByTimeAsync(BROWSER_POLL_MS);
    expect(ctrl.state.inputValue).toBe("http://127.0.0.1:1455/cb?code=partial");
    ctrl.dispose();
  });
});

describe("AuthModal logout, cancellation, and failure retry", () => {
  it("logs out a provider, updates available providers, and refreshes status", async () => {
    const { requests } = stubAuthFetch((action) => {
      if (action.kind === "logout") {
        return {
          kind: "logged_out",
          provider: action.provider,
          removed: true,
          revoked: false,
          active_provider: undefined,
          available_providers: [],
        };
      }
      if (action.kind === "status") {
        return {
          kind: "status",
          active_provider: undefined,
          available_providers: [],
          providers: sampleProviders.map((p) => ({ ...p, signed_in: false })),
        };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const onUpdated = vi.fn();
    const onNotice = vi.fn();
    const ctrl = createAuthController({ onUpdated, onNotice });
    await ctrl.logoutProvider(sampleProviders[0]);

    expect(requests).toEqual([
      { op: "auth", action: { kind: "logout", provider: "anthropic" } },
      { op: "auth", action: { kind: "status" } },
    ]);
    expect(onUpdated).toHaveBeenCalledWith([], undefined);
    expect(onNotice).toHaveBeenCalledWith("success", "LOGGED_OUT:Anthropic");
    expect(ctrl.state.providers[0].signed_in).toBe(false);
  });

  it("cancels an in-progress flow on close and stops polling timers", async () => {
    vi.useFakeTimers();

    const { requests } = stubAuthFetch((action) => {
      if (action.kind === "start") {
        return {
          kind: "flow",
          flow: {
            flow_id: "flow-cancel-1",
            provider: "openai-codex",
            provider_name: "OpenAI Codex",
            method: "oauth",
            phase: "browser",
            auth_url: "https://auth.openai.com/authorize",
            secret_input: false,
          },
        };
      }
      if (action.kind === "cancel") {
        return { kind: "cancelled", flow_id: action.flow_id };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const ctrl = createAuthController();
    await ctrl.startProvider("openai-codex", "oauth");
    expect(ctrl.state.flow?.flow_id).toBe("flow-cancel-1");

    await ctrl.cancelFlow();
    expect(ctrl.state.flow).toBeNull();
    expect(requests).toEqual([
      {
        op: "auth",
        action: { kind: "start", provider: "openai-codex", method: "oauth" },
      },
      { op: "auth", action: { kind: "cancel", flow_id: "flow-cancel-1" } },
    ]);

    await vi.advanceTimersByTimeAsync(10_000);
    expect(requests).toHaveLength(2);
  });

  it("renders failed banner and retries with the same provider and method", async () => {
    let attempts = 0;
    const { requests } = stubAuthFetch((action) => {
      if (action.kind === "start") {
        attempts++;
        const flow: AuthFlowView =
          attempts === 1
            ? {
                flow_id: "flow-fail-1",
                provider: "openai-codex",
                provider_name: "OpenAI Codex",
                method: "oauth",
                phase: "failed",
                error: "OAuth state mismatch",
                secret_input: false,
              }
            : {
                flow_id: "flow-fail-2",
                provider: "openai-codex",
                provider_name: "OpenAI Codex",
                method: "oauth",
                phase: "completed",
                secret_input: false,
              };
        return { kind: "flow", flow };
      }
      if (action.kind === "status") {
        return {
          kind: "status",
          available_providers: ["openai-codex"],
          providers: sampleProviders,
        };
      }
      throw new Error(`Unexpected action ${action.kind}`);
    });

    const ctrl = createAuthController();
    await ctrl.startProvider("openai-codex", "oauth");
    expect(ctrl.state.flow?.phase).toBe("failed");

    const failedHtml = await renderModal(ctrl);
    expect(failedHtml).toContain("OAuth state mismatch");
    expect(failedHtml).toContain("Try again");
    expect(failedHtml).toContain("Back");

    await ctrl.retryFlow();
    expect(ctrl.state.flow?.phase).toBe("completed");
    expect(requests.filter((r) => r.action.kind === "start")).toEqual([
      {
        op: "auth",
        action: { kind: "start", provider: "openai-codex", method: "oauth" },
      },
      {
        op: "auth",
        action: { kind: "start", provider: "openai-codex", method: "oauth" },
      },
    ]);
  });
});

describe("Composer slash command parsing", () => {
  it("parses /login, /logout, and /usage with optional provider arguments and rejects /provider", () => {
    expect(parseSlashCommand("/login")).toEqual({ kind: "login" });
    expect(parseSlashCommand("  /login openai-codex  ")).toEqual({
      kind: "login",
      provider: "openai-codex",
    });
    expect(parseSlashCommand("/LOGOUT")).toEqual({ kind: "logout" });
    expect(parseSlashCommand("/logout anthropic")).toEqual({
      kind: "logout",
      provider: "anthropic",
    });
    expect(parseSlashCommand("/usage")).toEqual({ kind: "usage" });
    expect(parseSlashCommand("/usage google")).toEqual({
      kind: "usage",
      provider: "google",
    });
    expect(parseSlashCommand("/provider")).toBeNull();
    expect(parseSlashCommand("/provider github-copilot")).toBeNull();
    expect(parseSlashCommand("hello /login")).toBeNull();
    expect(parseSlashCommand("/login a b")).toBeNull();
    expect(parseSlashCommand("/unknown")).toBeNull();
  });
});
