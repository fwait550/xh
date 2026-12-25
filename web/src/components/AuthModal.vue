<script lang="ts">
import { reactive } from "vue";
import {
  rpc,
  type AuthFlowPhase,
  type AuthFlowView,
  type AuthOp,
  type AuthProviderInfo,
  type AuthReply,
  type AuthRpcReply,
} from "../sync";

export const BROWSER_POLL_MS = 1200;
export const DEVICE_CODE_POLL_MS = 1500;
export const EXCHANGING_POLL_MS = 1200;

export function isPollablePhase(phase: AuthFlowPhase): boolean {
  return (
    phase === "browser" || phase === "device_code" || phase === "exchanging"
  );
}

export function isActiveFlowPhase(phase: AuthFlowPhase): boolean {
  return phase !== "completed" && phase !== "failed";
}

export function pollIntervalForPhase(phase: AuthFlowPhase): number {
  return phase === "device_code"
    ? DEVICE_CODE_POLL_MS
    : phase === "exchanging"
      ? EXCHANGING_POLL_MS
      : BROWSER_POLL_MS;
}

export function isSafeHttpUrl(url: string | undefined): boolean {
  return Boolean(url && /^https?:\/\//i.test(url.trim()));
}

export function findProviderMatch(
  providers: readonly AuthProviderInfo[],
  query: string,
): AuthProviderInfo | undefined {
  const needle = query.trim().toLowerCase();
  if (!needle) return undefined;
  return providers.find(
    (p) =>
      p.id.toLowerCase() === needle ||
      p.name.toLowerCase() === needle ||
      (p.aliases ?? []).some((alias) => alias.toLowerCase() === needle),
  );
}

export type AuthTab = "account" | "api_key";

export function parseAuthTabArg(query: string): AuthTab | undefined {
  const needle = query.trim().toLowerCase();
  if (needle === "account" || needle === "oauth" || needle === "subscription") {
    return "account";
  }
  if (
    needle === "api" ||
    needle === "api_key" ||
    needle === "api-key" ||
    needle === "apikey"
  ) {
    return "api_key";
  }
  return undefined;
}

export function providerSupportsTab(
  provider: AuthProviderInfo,
  tab: AuthTab,
): boolean {
  return tab === "api_key"
    ? provider.methods.some((m) => m.kind === "api_key")
    : provider.methods.some((m) => m.kind !== "api_key");
}

export function matchesProviderQuery(
  provider: AuthProviderInfo,
  query: string,
): boolean {
  const needle = query.trim().toLowerCase();
  if (!needle) return true;
  const terms = needle.split(/\s+/);
  const haystack = [
    provider.id,
    provider.name,
    provider.description,
    ...(provider.aliases ?? []),
  ]
    .join(" ")
    .toLowerCase();
  return terms.every((term) => haystack.includes(term));
}

export interface AuthControllerState {
  loading: boolean;
  busyProvider: string | null;
  submitting: boolean;
  cancelling: boolean;
  error: string;
  authTab: AuthTab;
  searchQuery: string;
  activeProvider: string | undefined;
  availableProviders: string[];
  providers: AuthProviderInfo[];
  flow: AuthFlowView | null;
  inputValue: string;
}

export interface AuthControllerOptions {
  call?: (action: AuthOp) => Promise<AuthReply>;
  onUpdated?: (providers: string[], activeProvider?: string) => void;
  onNotice?: (kind: "success" | "info" | "error", message: string) => void;
}

export interface AuthController {
  state: AuthControllerState;
  setAuthTab(tab: AuthTab): void;
  setSearchQuery(query: string): void;
  loadStatus(opts?: { silent?: boolean }): Promise<void>;
  open(initialProvider?: string): Promise<void>;
  startProvider(provider: string, method?: string): Promise<void>;
  chooseMethod(methodId: string): Promise<void>;
  submitInput(value?: string): Promise<void>;
  logoutProvider(provider: AuthProviderInfo): Promise<void>;
  cancelFlow(opts?: { returnToList?: boolean }): Promise<void>;
  backToList(): Promise<void>;
  retryFlow(): Promise<void>;
  stopPoll(): void;
  dispose(): void;
}

async function defaultAuthCall(action: AuthOp): Promise<AuthReply> {
  const reply = await rpc<AuthRpcReply>({ op: "auth", action });
  if (!reply || reply.type !== "auth" || !reply.data) {
    throw new Error("Invalid auth response");
  }
  return reply.data;
}

function errMsg(reason: unknown): string {
  if (reason instanceof Error) return reason.message;
  return typeof reason === "string" ? reason : "Request failed";
}

export function createAuthController(
  options: AuthControllerOptions = {},
): AuthController {
  const call = options.call ?? defaultAuthCall;
  const state = reactive<AuthControllerState>({
    loading: false,
    busyProvider: null,
    submitting: false,
    cancelling: false,
    error: "",
    authTab: "account",
    searchQuery: "",
    activeProvider: undefined,
    availableProviders: [],
    providers: [],
    flow: null,
    inputValue: "",
  });

  function setAuthTab(tab: AuthTab): void {
    state.authTab = tab;
    state.searchQuery = "";
    state.error = "";
  }

  function setSearchQuery(query: string): void {
    state.searchQuery = query;
  }

  let pollTimer: ReturnType<typeof setTimeout> | null = null;
  let flowSeq = 0;

  function stopPoll(): void {
    if (pollTimer !== null) {
      clearTimeout(pollTimer);
      pollTimer = null;
    }
  }

  function applyStatus(reply: Extract<AuthReply, { kind: "status" }>): void {
    state.activeProvider = reply.active_provider;
    state.availableProviders = Array.isArray(reply.available_providers)
      ? reply.available_providers
      : [];
    state.providers = Array.isArray(reply.providers) ? reply.providers : [];
    options.onUpdated?.(state.availableProviders, state.activeProvider);
  }

  function applyFlow(flow: AuthFlowView, seq: number): void {
    if (seq !== flowSeq) return;
    const prevPhase = state.flow?.phase;
    const prevFlowId = state.flow?.flow_id;
    const prevPromptLabel = state.flow?.prompt_label;
    state.flow = flow;
    state.error = "";
    if (
      prevFlowId !== flow.flow_id ||
      prevPhase !== flow.phase ||
      prevPromptLabel !== flow.prompt_label
    ) {
      state.inputValue = "";
    }
    if (flow.available_providers) {
      state.availableProviders = flow.available_providers;
      if (flow.active_provider !== undefined) {
        state.activeProvider = flow.active_provider;
      }
      options.onUpdated?.(state.availableProviders, state.activeProvider);
    }
    stopPoll();
    if (isPollablePhase(flow.phase) && flow.flow_id) {
      schedulePoll(flow.flow_id, flow.phase, seq);
    } else if (flow.phase === "completed") {
      void loadStatus({ silent: true });
    }
  }

  function schedulePoll(
    flowId: string,
    phase: AuthFlowPhase,
    seq: number,
  ): void {
    stopPoll();
    const delay = pollIntervalForPhase(phase);
    pollTimer = setTimeout(() => {
      pollTimer = null;
      void pollOnce(flowId, seq);
    }, delay);
  }

  async function pollOnce(flowId: string, seq: number): Promise<void> {
    if (seq !== flowSeq) return;
    try {
      const reply = await call({ kind: "poll", flow_id: flowId });
      if (seq !== flowSeq) return;
      if (reply.kind === "flow") {
        applyFlow(reply.flow, seq);
      } else if (reply.kind === "cancelled") {
        stopPoll();
        state.flow = null;
      }
    } catch (e) {
      if (seq !== flowSeq) return;
      stopPoll();
      if (state.flow && state.flow.flow_id === flowId) {
        state.flow = {
          ...state.flow,
          phase: "failed",
          error: errMsg(e),
        };
      } else {
        state.error = errMsg(e);
      }
    }
  }

  async function loadStatus(opts: { silent?: boolean } = {}): Promise<void> {
    if (!opts.silent) {
      state.loading = true;
      state.error = "";
    }
    try {
      const reply = await call({ kind: "status" });
      if (reply.kind === "status") {
        applyStatus(reply);
      }
    } catch (e) {
      if (!opts.silent) {
        state.error = errMsg(e);
      }
    } finally {
      if (!opts.silent) {
        state.loading = false;
      }
    }
  }

  async function startProvider(
    provider: string,
    method?: string,
  ): Promise<void> {
    stopPoll();
    const seq = ++flowSeq;
    state.busyProvider = provider;
    state.error = "";
    try {
      const reply = await call({
        kind: "start",
        provider,
        ...(method ? { method } : {}),
      });
      if (seq !== flowSeq) return;
      if (reply.kind === "flow") {
        applyFlow(reply.flow, seq);
      } else if (reply.kind === "status") {
        applyStatus(reply);
      }
    } catch (e) {
      if (seq !== flowSeq) return;
      state.error = errMsg(e);
      options.onNotice?.("error", errMsg(e));
    } finally {
      if (state.busyProvider === provider) {
        state.busyProvider = null;
      }
    }
  }

  async function open(initialProvider?: string): Promise<void> {
    stopPoll();
    flowSeq++;
    state.flow = null;
    state.searchQuery = "";
    state.inputValue = "";
    state.error = "";
    await loadStatus();
    if (initialProvider && initialProvider.trim()) {
      const tabArg = parseAuthTabArg(initialProvider);
      if (tabArg) {
        state.authTab = tabArg;
        return;
      }
      const matched = findProviderMatch(state.providers, initialProvider);
      const targetId = matched?.id ?? initialProvider.trim();
      const available = matched
        ? matched.methods.filter((m) => m.available)
        : [];
      const singleMethod =
        matched && matched.methods.length === 1 && available.length === 1
          ? available[0].id
          : undefined;
      await startProvider(targetId, singleMethod);
    }
  }

  async function chooseMethod(methodId: string): Promise<void> {
    if (!state.flow) return;
    await startProvider(state.flow.provider, methodId);
  }

  async function submitInput(value?: string): Promise<void> {
    const flow = state.flow;
    const raw = (value ?? state.inputValue).trim();
    if (!flow || !flow.flow_id || !raw || state.submitting) return;
    stopPoll();
    const seq = ++flowSeq;
    state.submitting = true;
    state.error = "";
    try {
      const reply = await call({
        kind: "input",
        flow_id: flow.flow_id,
        input: raw,
      });
      if (seq !== flowSeq) return;
      state.inputValue = "";
      if (reply.kind === "flow") {
        applyFlow(reply.flow, seq);
      }
    } catch (e) {
      if (seq !== flowSeq) return;
      state.error = errMsg(e);
      if (
        state.flow &&
        state.flow.flow_id === flow.flow_id &&
        isPollablePhase(state.flow.phase)
      ) {
        schedulePoll(state.flow.flow_id, state.flow.phase, seq);
      }
    } finally {
      state.submitting = false;
    }
  }

  async function logoutProvider(provider: AuthProviderInfo): Promise<void> {
    if (state.busyProvider) return;
    state.busyProvider = provider.id;
    state.error = "";
    try {
      const reply = await call({ kind: "logout", provider: provider.id });
      if (reply.kind === "logged_out") {
        state.activeProvider = reply.active_provider;
        state.availableProviders = reply.available_providers;
        options.onUpdated?.(state.availableProviders, state.activeProvider);
        options.onNotice?.(
          reply.removed ? "success" : "info",
          reply.removed
            ? `LOGGED_OUT:${provider.name}`
            : `NO_CREDENTIALS:${provider.name}`,
        );
      }
      await loadStatus({ silent: true });
    } catch (e) {
      const msg = errMsg(e);
      state.error = msg;
      options.onNotice?.("error", msg);
    } finally {
      if (state.busyProvider === provider.id) {
        state.busyProvider = null;
      }
    }
  }

  async function cancelFlow(
    opts: { returnToList?: boolean } = {},
  ): Promise<void> {
    const flow = state.flow;
    stopPoll();
    flowSeq++;
    state.inputValue = "";
    state.error = "";
    if (flow && flow.flow_id && isActiveFlowPhase(flow.phase)) {
      state.cancelling = true;
      try {
        await call({ kind: "cancel", flow_id: flow.flow_id });
      } catch {
        // Flow may already have finished or expired on the host.
      } finally {
        state.cancelling = false;
      }
    }
    state.flow = null;
    if (opts.returnToList) {
      await loadStatus({ silent: true });
    }
  }

  async function backToList(): Promise<void> {
    await cancelFlow({ returnToList: true });
  }

  async function retryFlow(): Promise<void> {
    if (!state.flow) return;
    const provider = state.flow.provider;
    const method = state.flow.method || undefined;
    await startProvider(provider, method);
  }

  function dispose(): void {
    const flow = state.flow;
    stopPoll();
    flowSeq++;
    state.flow = null;
    if (flow && flow.flow_id && isActiveFlowPhase(flow.phase)) {
      void call({ kind: "cancel", flow_id: flow.flow_id }).catch(() => {});
    }
  }

  return {
    state,
    setAuthTab,
    setSearchQuery,
    loadStatus,
    open,
    startProvider,
    chooseMethod,
    submitInput,
    logoutProvider,
    cancelFlow,
    backToList,
    retryFlow,
    stopPoll,
    dispose,
  };
}
</script>

<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import {
  ArrowLeft,
  Check,
  CheckCircle2,
  Copy,
  ExternalLink,
  KeyRound,
  Loader2,
  LogIn,
  LogOut,
  Plus,
  RefreshCw,
  Search,
  ShieldAlert,
  X,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import { label, t } from "../i18n";

const props = defineProps<{
  open: boolean;
  initialProvider?: string;
  controller?: AuthController;
}>();

const emit = defineEmits<{
  close: [];
  updated: [providers: string[]];
  "new-session": [provider: string];
}>();

const dialog = ref<HTMLDialogElement>();
const copiedKey = ref<"url" | "code" | null>(null);
let copyTimer: ReturnType<typeof setTimeout> | null = null;

const ownsController = !props.controller;
const ctrl =
  props.controller ??
  createAuthController({
    onUpdated: (providers) => emit("updated", providers),
    onNotice: (kind, message) => {
      if (message.startsWith("LOGGED_OUT:")) {
        toast.success(
          t("Logged out of {name}", {
            name: message.slice("LOGGED_OUT:".length),
          }),
        );
      } else if (message.startsWith("NO_CREDENTIALS:")) {
        toast.info(
          t("No saved credentials for {name}", {
            name: message.slice("NO_CREDENTIALS:".length),
          }),
        );
      } else if (kind === "error") {
        toast.error(label(message));
      } else if (kind === "success") {
        toast.success(label(message));
      } else {
        toast.info(label(message));
      }
    },
  });

const state = ctrl.state;
const flow = computed(() => state.flow);

function syncDialog(isOpen: boolean) {
  const el = dialog.value;
  if (!el) return;
  if (isOpen) {
    if (!el.open && typeof el.showModal === "function") {
      el.showModal();
    }
  } else if (el.open && typeof el.close === "function") {
    el.close();
  }
}

watch(
  () => props.open,
  (isOpen) => {
    syncDialog(isOpen);
    if (isOpen && ownsController) {
      void ctrl.open(props.initialProvider);
    }
  },
  { flush: "post" },
);

watch(dialog, (el) => {
  if (el && props.open) syncDialog(true);
});

onBeforeUnmount(() => {
  if (copyTimer !== null) clearTimeout(copyTimer);
  if (ownsController) {
    ctrl.dispose();
  }
});

async function requestClose() {
  await ctrl.cancelFlow();
  emit("close");
}

function onBackdropClick(event: MouseEvent) {
  if (event.target === dialog.value) {
    void requestClose();
  }
}

const visibleProviders = computed(() =>
  state.providers
    .filter(
      (p) =>
        providerSupportsTab(p, state.authTab) &&
        matchesProviderQuery(p, state.searchQuery),
    )
    .slice()
    .sort((a, b) =>
      a.name.localeCompare(b.name, undefined, { sensitivity: "base" }),
    ),
);

function isSameAuthTabConfigured(provider: AuthProviderInfo): boolean {
  if (!provider.signed_in) return false;
  return state.authTab === "api_key"
    ? provider.credential_kind === "api_key"
    : provider.credential_kind !== "api_key";
}

function crossAuthBadgeLabel(provider: AuthProviderInfo): string | null {
  if (!provider.signed_in || isSameAuthTabConfigured(provider)) return null;
  if (provider.credential_kind === "api_key") {
    return t("API key configured");
  }
  return provider.is_subscription
    ? t("Subscription configured")
    : t("Account configured");
}

function rowPrimaryLabel(provider: AuthProviderInfo): string {
  const configured = isSameAuthTabConfigured(provider);
  if (state.authTab === "api_key") {
    return configured ? t("Update key") : t("Set API key");
  }
  return configured ? t("Reconnect") : t("Sign in");
}

function startRow(provider: AuthProviderInfo) {
  if (state.authTab === "api_key") {
    void ctrl.startProvider(provider.id, "api_key");
    return;
  }
  const accountMethods = provider.methods.filter((m) => m.kind !== "api_key");
  const available = accountMethods.filter((m) => m.available);
  const method =
    accountMethods.length === 1 && available.length === 1
      ? available[0].id
      : "account";
  void ctrl.startProvider(provider.id, method);
}

function openExternalUrl(url: string | undefined) {
  if (!isSafeHttpUrl(url)) return;
  window.open(url, "_blank", "noopener,noreferrer");
}

async function copyText(kind: "url" | "code", value: string | undefined) {
  if (!value) return;
  try {
    await navigator.clipboard.writeText(value);
    copiedKey.value = kind;
    if (copyTimer !== null) clearTimeout(copyTimer);
    copyTimer = setTimeout(() => {
      copiedKey.value = null;
      copyTimer = null;
    }, 2000);
    toast.success(kind === "url" ? t("Link copied") : t("Code copied"));
  } catch {
    toast.error(t("Copy failed. Please copy manually."));
  }
}

async function createSessionWithFlowProvider() {
  const provider = flow.value?.provider;
  if (!provider) return;
  await ctrl.cancelFlow();
  emit("close");
  emit("new-session", provider);
}
</script>

<template>
  <dialog
    ref="dialog"
    class="auth-dialog"
    aria-labelledby="auth-modal-title"
    @cancel.prevent="requestClose"
    @click="onBackdropClick"
    @keydown.esc.stop
  >
    <div v-if="open" class="auth-shell">
      <div class="auth-head">
        <button
          v-if="flow"
          type="button"
          class="auth-back"
          :disabled="state.cancelling"
          :aria-label="t('Back')"
          :title="t('Back')"
          @click="ctrl.backToList()"
        >
          <ArrowLeft :size="16" />
        </button>
        <span v-else class="dialog-badge"><KeyRound :size="15" /></span>
        <div class="auth-title-group">
          <b id="auth-modal-title">{{
            flow
              ? flow.provider_name || flow.provider
              : t("Subscriptions & Providers")
          }}</b>
          <small v-if="!flow">{{
            t("Manage model provider subscriptions and API keys on this host.")
          }}</small>
        </div>
        <button
          v-if="!flow"
          type="button"
          class="auth-icon-btn"
          :disabled="state.loading"
          :aria-label="t('Refresh')"
          :title="t('Refresh')"
          @click="ctrl.loadStatus()"
        >
          <RefreshCw :size="15" :class="{ spin: state.loading }" />
        </button>
        <button
          type="button"
          class="auth-icon-btn"
          :disabled="state.cancelling"
          :aria-label="t('Close')"
          :title="t('Close')"
          @click="requestClose"
        >
          <X :size="16" />
        </button>
      </div>

      <div
        v-if="state.error && (!flow || flow.phase !== 'failed')"
        class="auth-alert"
        role="alert"
      >
        <ShieldAlert :size="15" />
        <span>{{ label(state.error) }}</span>
      </div>

      <!-- Provider list view -->
      <div v-if="!flow" class="auth-body">
        <div
          v-if="state.loading && !state.providers.length"
          class="auth-center-state"
        >
          <Loader2 :size="20" class="spin" />
          <span>{{ t("Loading providers…") }}</span>
        </div>

        <div v-else-if="!state.providers.length" class="auth-center-state">
          <span>{{ t("No providers available.") }}</span>
          <button
            type="button"
            class="auth-secondary"
            @click="ctrl.loadStatus()"
          >
            <RefreshCw :size="14" />{{ t("Retry") }}
          </button>
        </div>

        <div v-else class="provider-pane">
          <div class="auth-tabs" role="tablist">
            <button
              type="button"
              role="tab"
              class="auth-tab"
              :class="{ active: state.authTab === 'account' }"
              :aria-selected="state.authTab === 'account'"
              @click="ctrl.setAuthTab('account')"
            >
              {{ t("Sign in with an account") }}
            </button>
            <button
              type="button"
              role="tab"
              class="auth-tab"
              :class="{ active: state.authTab === 'api_key' }"
              :aria-selected="state.authTab === 'api_key'"
              @click="ctrl.setAuthTab('api_key')"
            >
              {{ t("Sign in with an API key") }}
            </button>
          </div>

          <div class="auth-search">
            <Search class="auth-search-icon" :size="14" aria-hidden="true" />
            <input
              v-model="state.searchQuery"
              type="search"
              class="auth-search-input"
              data-auth-search
              :placeholder="t('Filter providers…')"
              :aria-label="t('Filter providers…')"
              autocomplete="off"
              spellcheck="false"
            />
          </div>

          <div
            v-if="!visibleProviders.length && state.searchQuery.trim()"
            class="auth-center-state auth-empty-search"
          >
            <span>{{ t("No matching providers.") }}</span>
          </div>

          <ul v-else class="provider-list">
            <li
              v-for="provider in visibleProviders"
              :key="provider.id"
              class="provider-card"
              :data-provider="provider.id"
            >
              <div class="provider-info">
                <div class="provider-top">
                  <strong class="provider-name">{{ provider.name }}</strong>
                  <span
                    v-if="isSameAuthTabConfigured(provider)"
                    class="badge connected-badge"
                  >
                    <i class="status-dot" />{{ t("Connected") }}
                  </span>
                  <span
                    v-else-if="crossAuthBadgeLabel(provider)"
                    class="badge other-auth-badge"
                  >
                    {{ crossAuthBadgeLabel(provider) }}
                  </span>
                  <span
                    v-if="provider.configured_in_models_json"
                    class="badge config-badge"
                  >
                    models.json
                  </span>
                  <span
                    v-if="state.activeProvider === provider.id"
                    class="badge active-badge"
                  >
                    {{ t("Active") }}
                  </span>
                </div>
                <p class="provider-desc">{{ provider.description }}</p>
                <div
                  v-if="isSameAuthTabConfigured(provider) && provider.account"
                  class="provider-account"
                >
                  <code>{{ provider.account }}</code>
                </div>
              </div>
              <div class="provider-actions">
                <button
                  type="button"
                  :class="
                    isSameAuthTabConfigured(provider)
                      ? 'auth-secondary'
                      : 'primary'
                  "
                  :disabled="state.busyProvider !== null"
                  @click="startRow(provider)"
                >
                  <Loader2
                    v-if="state.busyProvider === provider.id"
                    :size="14"
                    class="spin"
                  />
                  <LogIn v-else :size="14" />
                  {{ rowPrimaryLabel(provider) }}
                </button>
                <button
                  v-if="provider.signed_in"
                  type="button"
                  class="auth-danger"
                  :disabled="state.busyProvider !== null"
                  @click="ctrl.logoutProvider(provider)"
                >
                  <LogOut :size="14" />{{ t("Log out") }}
                </button>
              </div>
            </li>
          </ul>
        </div>
      </div>

      <!-- Active flow views -->
      <div v-else class="auth-body">
        <!-- Choose method -->
        <div v-if="flow.phase === 'choose_method'" class="flow-section">
          <p class="flow-instructions">
            {{ flow.instructions || t("Choose a sign-in method") }}
          </p>
          <div class="method-list">
            <button
              v-for="method in flow.methods || []"
              :key="method.id"
              type="button"
              class="method-card"
              :disabled="!method.available || state.busyProvider !== null"
              @click="ctrl.chooseMethod(method.id)"
            >
              <div class="method-head">
                <strong>{{ method.label }}</strong>
                <span v-if="!method.available" class="badge unavailable-badge">
                  {{ t("Unavailable") }}
                </span>
              </div>
              <span class="method-desc">{{ method.description }}</span>
              <span
                v-if="!method.available && method.unavailable_reason"
                class="method-reason"
              >
                {{ method.unavailable_reason }}
              </span>
            </button>
          </div>
          <div class="flow-footer">
            <button
              type="button"
              class="auth-secondary"
              @click="ctrl.backToList()"
            >
              {{ t("Cancel") }}
            </button>
          </div>
        </div>

        <!-- Prompt text / secret -->
        <form
          v-else-if="
            flow.phase === 'prompt_text' || flow.phase === 'prompt_secret'
          "
          class="flow-section"
          @submit.prevent="ctrl.submitInput()"
        >
          <p v-if="flow.instructions" class="flow-instructions">
            {{ flow.instructions }}
          </p>
          <label class="flow-field">
            <span>{{ flow.prompt_label || t("Input") }}</span>
            <input
              v-model="state.inputValue"
              :type="
                flow.secret_input || flow.phase === 'prompt_secret'
                  ? 'password'
                  : 'text'
              "
              :placeholder="flow.prompt_placeholder || ''"
              autocomplete="off"
              autofocus
              :disabled="state.submitting"
            />
          </label>
          <div class="flow-footer">
            <button
              type="button"
              class="auth-secondary"
              :disabled="state.submitting || state.cancelling"
              @click="ctrl.backToList()"
            >
              {{ t("Cancel") }}
            </button>
            <button
              type="submit"
              class="primary"
              :disabled="state.submitting || !state.inputValue.trim()"
            >
              <Loader2 v-if="state.submitting" :size="14" class="spin" />
              {{ state.submitting ? t("Submitting…") : t("Submit") }}
            </button>
          </div>
        </form>

        <!-- Browser OAuth -->
        <div v-else-if="flow.phase === 'browser'" class="flow-section">
          <p v-if="flow.instructions" class="flow-instructions">
            {{ flow.instructions }}
          </p>
          <div v-if="flow.auth_url" class="browser-actions">
            <button
              type="button"
              class="primary"
              :disabled="!isSafeHttpUrl(flow.auth_url)"
              @click="openExternalUrl(flow.auth_url)"
            >
              <ExternalLink :size="15" />{{ t("Open authorization page") }}
            </button>
            <button
              type="button"
              class="auth-secondary"
              @click="copyText('url', flow.auth_url)"
            >
              <Check v-if="copiedKey === 'url'" :size="14" />
              <Copy v-else :size="14" />
              {{ t("Copy link") }}
            </button>
          </div>
          <div class="poll-status">
            <Loader2 :size="14" class="spin" />
            <span>{{ t("Waiting for browser callback…") }}</span>
          </div>
          <form class="callback-form" @submit.prevent="ctrl.submitInput()">
            <label class="flow-field">
              <span>{{
                flow.prompt_label ||
                t(
                  "Paste callback URL or authorization code (for remote/SSH browser):",
                )
              }}</span>
              <input
                v-model="state.inputValue"
                :type="flow.secret_input ? 'password' : 'text'"
                :placeholder="
                  flow.prompt_placeholder || t('Paste callback URL or code…')
                "
                autocomplete="off"
                :disabled="state.submitting"
              />
            </label>
            <div class="flow-footer">
              <button
                type="button"
                class="auth-secondary"
                :disabled="state.cancelling"
                @click="ctrl.backToList()"
              >
                {{ state.cancelling ? t("Cancelling…") : t("Cancel") }}
              </button>
              <button
                type="submit"
                class="primary"
                :disabled="state.submitting || !state.inputValue.trim()"
              >
                <Loader2 v-if="state.submitting" :size="14" class="spin" />
                {{ state.submitting ? t("Submitting…") : t("Submit") }}
              </button>
            </div>
          </form>
        </div>

        <!-- Device code -->
        <div v-else-if="flow.phase === 'device_code'" class="flow-section">
          <p v-if="flow.instructions" class="flow-instructions">
            {{ flow.instructions }}
          </p>
          <div v-if="flow.user_code" class="device-code-box">
            <span class="device-code-label">{{ t("Verification code") }}</span>
            <div class="device-code-row">
              <code class="device-code-value">{{ flow.user_code }}</code>
              <button
                type="button"
                class="auth-secondary"
                @click="copyText('code', flow.user_code)"
              >
                <Check v-if="copiedKey === 'code'" :size="14" />
                <Copy v-else :size="14" />
                {{ t("Copy code") }}
              </button>
            </div>
          </div>
          <div v-if="flow.auth_url" class="browser-actions">
            <button
              type="button"
              class="primary"
              :disabled="!isSafeHttpUrl(flow.auth_url)"
              @click="openExternalUrl(flow.auth_url)"
            >
              <ExternalLink :size="15" />{{ t("Open verification page") }}
            </button>
          </div>
          <div class="poll-status">
            <Loader2 :size="14" class="spin" />
            <span>{{ t("Waiting for verification…") }}</span>
          </div>
          <div class="flow-footer">
            <button
              type="button"
              class="auth-secondary"
              :disabled="state.cancelling"
              @click="ctrl.backToList()"
            >
              {{ state.cancelling ? t("Cancelling…") : t("Cancel") }}
            </button>
          </div>
        </div>

        <!-- Exchanging -->
        <div v-else-if="flow.phase === 'exchanging'" class="auth-center-state">
          <Loader2 :size="22" class="spin" />
          <strong>{{ t("Completing sign-in…") }}</strong>
          <p v-if="flow.instructions" class="flow-instructions">
            {{ flow.instructions }}
          </p>
          <button
            type="button"
            class="auth-secondary"
            :disabled="state.cancelling"
            @click="ctrl.backToList()"
          >
            {{ t("Cancel") }}
          </button>
        </div>

        <!-- Completed -->
        <div v-else-if="flow.phase === 'completed'" class="auth-center-state">
          <span class="success-icon"><CheckCircle2 :size="28" /></span>
          <strong>{{
            t("{name} connected", {
              name: flow.provider_name || flow.provider,
            })
          }}</strong>
          <code v-if="flow.account" class="completed-account">{{
            flow.account
          }}</code>
          <div class="completed-actions">
            <button
              type="button"
              class="primary"
              @click="createSessionWithFlowProvider"
            >
              <Plus :size="15" />{{ t("New session with this provider") }}
            </button>
            <button type="button" class="auth-secondary" @click="requestClose">
              {{ t("Done") }}
            </button>
          </div>
        </div>

        <!-- Failed -->
        <div v-else-if="flow.phase === 'failed'" class="flow-section">
          <div class="auth-alert" role="alert">
            <ShieldAlert :size="16" />
            <span>{{ label(flow.error || t("Sign-in failed")) }}</span>
          </div>
          <div class="flow-footer">
            <button
              type="button"
              class="auth-secondary"
              @click="ctrl.backToList()"
            >
              {{ t("Back") }}
            </button>
            <button
              type="button"
              class="primary"
              :disabled="state.busyProvider !== null"
              @click="ctrl.retryFlow()"
            >
              <RefreshCw :size="14" />{{ t("Try again") }}
            </button>
          </div>
        </div>
      </div>
    </div>
  </dialog>
</template>

<style scoped>
.auth-dialog {
  border: 1px solid var(--line);
  background: var(--surface);
  color: var(--fg);
  width: min(540px, calc(100vw - 24px));
  max-width: calc(100vw - 24px);
  max-height: min(86dvh, 680px);
  border-radius: 16px;
  padding: 0;
  box-shadow: var(--shadow-lg);
  overflow: hidden;
}

.auth-shell {
  display: flex;
  flex-direction: column;
  max-height: min(86dvh, 680px);
}

.auth-head {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 16px 18px 14px;
  border-bottom: 1px solid var(--line);
  flex: none;
}

.auth-head .dialog-badge {
  width: 30px;
  height: 30px;
  border-radius: 8px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  background: var(--soft);
  color: var(--accent);
  flex: none;
}

.auth-title-group {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 1px;
}

.auth-title-group b {
  font-size: 15px;
  font-weight: 650;
  letter-spacing: -0.015em;
  color: var(--fg);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.auth-title-group small {
  font-size: 12px;
  color: var(--muted);
  line-height: 1.35;
}

.auth-back,
.auth-icon-btn {
  width: 30px;
  height: 30px;
  padding: 0;
  flex: none;
}

.auth-body {
  padding: 16px 18px 18px;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 14px;
}

.auth-alert {
  margin: 12px 18px 0;
  padding: 10px 12px;
  border-radius: 10px;
  background: var(--danger-soft);
  color: var(--danger);
  font-size: 12.5px;
  line-height: 1.45;
  display: flex;
  align-items: flex-start;
  gap: 8px;
  overflow-wrap: anywhere;
}

.flow-section .auth-alert {
  margin: 0;
}

.auth-alert svg {
  flex: none;
  margin-top: 1px;
}

.auth-center-state {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  text-align: center;
  gap: 10px;
  padding: 28px 16px;
  color: var(--muted);
  font-size: 13px;
}

.auth-center-state strong {
  font-size: 15px;
  color: var(--fg);
  font-weight: 620;
}

.provider-list {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.provider-card {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 14px;
  border-radius: 12px;
  border: 1px solid var(--line);
  background: var(--bg-subtle);
}

.provider-info {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.provider-top {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 6px;
}

.provider-name {
  font-size: 13.5px;
  font-weight: 620;
  color: var(--fg);
}

.provider-desc {
  margin: 0;
  font-size: 12px;
  color: var(--muted);
  line-height: 1.45;
}

.provider-account code,
.completed-account {
  display: inline-block;
  font-size: 11.5px;
  color: var(--fg-secondary);
  background: var(--surface);
  border: 1px solid var(--line);
  border-radius: 6px;
  padding: 1px 6px;
  max-width: 100%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.badge {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 1px 7px;
  height: 20px;
  border-radius: 999px;
  font-size: 11px;
  font-weight: 560;
  line-height: 1;
}

.provider-pane {
  display: grid;
  gap: 10px;
}

.auth-tabs {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 4px;
  padding: 3px;
  border-radius: 10px;
  background: var(--bg-subtle);
  border: 1px solid var(--line);
}

.auth-tab {
  height: 32px;
  border-radius: 7px;
  font-size: 12.5px;
  font-weight: 580;
  color: var(--muted);
  background: transparent;
  justify-content: center;
  transition:
    background-color 0.14s ease,
    color 0.14s ease,
    box-shadow 0.14s ease;
}

.auth-tab:hover {
  color: var(--fg);
}

.auth-tab.active {
  background: var(--surface);
  color: var(--fg);
  box-shadow: var(--shadow-xs);
}

.auth-search {
  position: relative;
  display: flex;
  align-items: center;
}

.auth-search-icon {
  position: absolute;
  left: 11px;
  color: var(--muted);
  pointer-events: none;
}

.auth-search-input {
  width: 100%;
  height: 34px;
  padding: 0 11px 0 32px;
  border: 1px solid var(--line);
  border-radius: 9px;
  background: var(--bg-subtle);
  color: var(--fg);
  font-size: 13px;
  transition:
    border-color 0.14s ease,
    box-shadow 0.14s ease,
    background-color 0.14s ease;
}

.auth-search-input::placeholder {
  color: var(--muted);
}

.auth-search-input:focus {
  border-color: var(--accent);
  background: var(--surface);
  box-shadow: 0 0 0 3px var(--soft);
  outline: none;
}

.auth-empty-search {
  padding: 20px 16px;
}

.other-auth-badge {
  background: var(--surface);
  border: 1px solid var(--line);
  color: var(--muted);
}

.connected-badge {
  background: color-mix(in srgb, var(--live) 14%, transparent);
  color: var(--live);
}

.connected-badge .status-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--live);
}

.config-badge {
  background: var(--soft);
  color: var(--accent);
  font-family: var(--font-mono);
}

.active-badge {
  background: var(--warn-soft);
  color: var(--warn);
}

.unavailable-badge {
  background: var(--surface-hover);
  color: var(--muted);
}

.provider-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  flex: none;
}

.provider-actions button,
.flow-footer button,
.browser-actions button,
.completed-actions button {
  height: 34px;
  padding: 0 12px;
  border-radius: 8px;
  font-size: 12.5px;
  font-weight: 580;
  white-space: nowrap;
}

.auth-secondary {
  border: 1px solid var(--line);
  background: var(--surface);
  color: var(--fg-secondary);
}

.auth-secondary:enabled:hover {
  background: var(--surface-hover);
  border-color: var(--line-strong);
  color: var(--fg);
}

.auth-danger {
  border: 1px solid color-mix(in srgb, var(--danger) 28%, transparent);
  background: var(--danger-soft);
  color: var(--danger);
}

.auth-danger:enabled:hover {
  background: color-mix(in srgb, var(--danger) 20%, transparent);
  color: var(--danger);
}

.flow-section {
  display: flex;
  flex-direction: column;
  gap: 14px;
}

.flow-instructions {
  margin: 0;
  font-size: 13px;
  line-height: 1.55;
  color: var(--fg-secondary);
  white-space: pre-wrap;
}

.method-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.method-card {
  width: 100%;
  flex-direction: column;
  align-items: flex-start;
  text-align: left;
  gap: 3px;
  padding: 11px 13px;
  border-radius: 10px;
  border: 1px solid var(--line);
  background: var(--bg-subtle);
  color: var(--fg);
}

.method-card:enabled:hover {
  border-color: var(--accent);
  background: var(--soft);
}

.method-head {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
}

.method-head strong {
  font-size: 13px;
  font-weight: 620;
}

.method-desc {
  font-size: 12px;
  color: var(--muted);
  line-height: 1.45;
}

.method-reason {
  font-size: 11.5px;
  color: var(--warn);
}

.browser-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}

.poll-status {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  font-size: 12px;
  color: var(--muted);
}

.callback-form {
  display: flex;
  flex-direction: column;
  gap: 12px;
  padding-top: 10px;
  border-top: 1px solid var(--line);
}

.flow-field {
  display: flex;
  flex-direction: column;
  gap: 6px;
  font-size: 12.5px;
  font-weight: 560;
  color: var(--fg-secondary);
}

.flow-field input {
  border: 1px solid var(--line);
  border-radius: 9px;
  height: 38px;
  padding: 0 11px;
  background: var(--bg-subtle);
  width: 100%;
  font-family: var(--font-mono);
  font-size: 13px;
  color: var(--fg);
  transition:
    border-color 0.14s ease,
    box-shadow 0.14s ease,
    background-color 0.14s ease;
}

.flow-field input:focus {
  border-color: var(--accent);
  background: var(--surface);
  box-shadow: 0 0 0 3px var(--soft);
}

.device-code-box {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 12px 14px;
  border-radius: 12px;
  border: 1px solid var(--line);
  background: var(--bg-subtle);
}

.device-code-label {
  font-size: 11.5px;
  font-weight: 600;
  color: var(--muted);
  text-transform: uppercase;
  letter-spacing: 0.04em;
}

.device-code-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  flex-wrap: wrap;
}

.device-code-value {
  font-family: var(--font-mono);
  font-size: 22px;
  font-weight: 700;
  letter-spacing: 0.12em;
  color: var(--fg);
  user-select: all;
}

.flow-footer {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 8px;
  padding-top: 4px;
}

.success-icon {
  color: var(--live);
  display: inline-flex;
}

.completed-actions {
  display: flex;
  flex-wrap: wrap;
  justify-content: center;
  gap: 8px;
  margin-top: 6px;
}

.spin {
  animation: auth-spin 1s linear infinite;
}

@keyframes auth-spin {
  from {
    transform: rotate(0deg);
  }
  to {
    transform: rotate(360deg);
  }
}

@media (max-width: 560px) {
  .provider-card {
    flex-direction: column;
    align-items: stretch;
  }

  .provider-actions {
    justify-content: flex-end;
  }

  .flow-field input,
  .auth-search-input {
    font-size: 16px;
  }
}
</style>
