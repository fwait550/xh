import { reactive } from "vue";

/** Number of turns kept in the live session window (Rust `MAX_TURNS`). */
const MAX_TURNS = 64;
const MAX_COMPLETED_STEPS = 256;
const HEARTBEAT_MS = 20_000;
const RECONNECT_BASE_MS = 500;
const RECONNECT_MAX_MS = 10_000;

export type Status =
  | "queued"
  | "running"
  | "completed"
  | "cancelled"
  | "interrupted";
export type ToolStatus = "running" | "done" | "failed" | "stopped";
export type ToolMode = "off" | "read" | "edit" | "full";
export type ApprovalPolicy = "auto" | "parent" | "user";
export type ReportPolicy = "final" | "every_turn" | "never";
export type AgentPhase =
  | "calling_model"
  | "waiting_for_reply"
  | "waiting_for_approval"
  | "running_tool"
  | "completed"
  | "interrupted";
export type CompactionPhase =
  | "idle"
  | "preparing"
  | "summarizing"
  | "saving"
  | "completed"
  | "failed"
  | "cancelled";

export interface Anchor {
  offset: number;
  seq: number;
}

export interface Choice {
  provider?: string;
  model: string;
  effort?: string;
}

export interface Model {
  provider?: string;
  id: string;
  efforts: string[];
  context_window?: number;
}

export interface Workspace {
  root: string;
  mode: ToolMode;
  device: number;
  inode: number;
}

export type CompactionMarkerKind = "manual" | "auto" | "rolling" | "legacy";

export interface CompactionMarker {
  id: string;
  turn: string;
  kind: CompactionMarkerKind;
  covered_turns?: number;
  covered_steps?: number;
  before_tokens?: number;
  after_tokens?: number;
}

export interface CompactionSummaryReply {
  type: "compaction_summary";
  session: string;
  id: string;
  summary: string;
}

export interface CompactionState {
  started_at_ms?: number;
  phase: CompactionPhase;
  percent: number;
  automatic: boolean;
  message?: string;
  markers?: CompactionMarker[];
}

export type AgentStep = "delegate" | { worker: string };

export interface ToolStep {
  agent?: AgentStep;
  at: Anchor;
  index: number;
  name: string;
  status: ToolStatus;
}

export interface Guidance {
  id: string;
  prompt: string;
  at: Anchor;
}

export interface Stats {
  max_requests: number | null;
  requests: number;
  worker_requests: number;
  failed_requests: number;
  request_bytes: number;
  peak_request_bytes: number;
  model_ms: number;
  elapsed_ms: number;
  tokens: number | null;
  usage_reports: number;
  tool_calls: number;
  worker_tools: number;
  failed_tools: number;
  tool_ms: number;
  first_tool_ms: number | null;
  first_delegation_ms: number | null;
  first_edit_ms: number | null;
  tools: Record<string, number>;
  compacted_bytes: number;
  duplicate_results: number;
}

export interface Turn {
  guidance?: Guidance[];
  context_tokens?: number;
  choice?: Choice;
  max_requests?: number;
  stats?: Stats;
  id: string;
  agent?: string;
  prompt: string;
  output: string;
  status: Status;
  steering?: boolean;
  tools?: ToolStep[];
  error?: string;
}

export interface Snapshot {
  choice?: Choice;
  id: string;
  title: string;
  seq: number;
  turns: Turn[];
}

export interface Summary {
  directory?: string;
  id: string;
  title: string;
  seq: number;
  running: string | null;
  queued: number;
  connected: number;
}

export interface AgentToolProgress {
  name: string;
  status: ToolStatus;
}

export interface AgentProgress {
  phase: AgentPhase;
  note?: string;
  kind?: string;
  tools_started: number;
  tools_finished: number;
  tools_failed: number;
  current_tool: AgentToolProgress | null;
  last_tool: AgentToolProgress | null;
  output_bytes: number;
  model_requests: number;
  context_tokens: number | null;
  last_activity_ms: number | null;
  tool_started_at_ms?: number;
  tool_elapsed_ms?: number;
  last_output_ms?: number;
  waiting_reason?: string;
}

export interface AgentInfo {
  name: string;
  agent_id?: string;
  profile: string;
  provider?: string;
  context_window?: number;
  model?: string;
  effort?: string;
  report: ReportPolicy;
  work_id?: string;
  state?: string;
  approval?: AgentApproval;
  running: boolean;
  queued: number;
  task?: string;
  started_at_ms?: number;
  elapsed_ms?: number;
  archived_name?: string;
  progress?: AgentProgress;
}

export interface AgentApproval {
  id: string;
  tool: string;
  summary: string;
  user_only: boolean;
}

export interface EditLine {
  kind: "context" | "added" | "removed";
  old_line?: number;
  new_line?: number;
  text: string;
}

export interface EditHunk {
  old_start: number;
  new_start: number;
  lines: EditLine[];
}

export interface EditDiff {
  added: number;
  removed: number;
  truncated: boolean;
  hunks: EditHunk[];
}

export interface Raster {
  width: number;
  height: number;
  thumb_width: number;
  thumb_height: number;
  rgb: string;
}

export type Preview =
  | "background"
  | "directory"
  | { search: { files: number; lines: number; truncated: boolean } }
  | { image: { raster?: Raster; mime: string; bytes: number } }
  | { batch: { files: Preview[] } }
  | {
      write: {
        path: string;
        created: boolean;
        lines: number;
        bytes: number;
        diff?: EditDiff;
      };
    }
  | { skill: { description: string } };

export type DetailKind = "Thinking" | { Call: number } | { Result: number };

export interface Detail {
  at: Anchor;
  turn: string;
  kind: DetailKind;
  preview?: Preview;
  text: string;
  started_ms?: number;
  elapsed_ms?: number;
}

export type Change =
  | { kind: "tools_changed"; workspace: Workspace }
  | { kind: "selected"; choice: Choice }
  | {
      kind: "queued";
      id: string;
      agent?: string;
      prompt: string;
      max_requests?: number;
      steering?: boolean;
    }
  | { kind: "guided"; id: string; input: Guidance }
  | { kind: "withdrawn"; id: string; operation: string }
  | { kind: "started"; id: string }
  | { kind: "usage"; id: string; context_tokens: number | null }
  | { kind: "delta"; id: string; text: string }
  | { kind: "tool"; id: string; step: ToolStep }
  | {
      kind: "finished";
      id: string;
      status: Status;
      error?: string;
      stats?: Stats;
    };

export type SessionEvent = Change & { seq: number };

export interface ReadyReply {
  type: "ready";
  protocol: number | null;
  provider?: string;
  providers: string[];
  steering: boolean;
  views: boolean;
  models?: Model[];
  effort?: string;
  directory?: string;
  workspace?: Workspace;
  compaction?: CompactionState;
  running_started_at_ms?: number;
  model?: string;
  session: string;
  seq: number;
  connected: number;
}

export interface HistoryReply {
  type: "history";
  session: string;
  turns: Turn[];
}

export type AuthOp =
  | { kind: "status" }
  | { kind: "start"; provider: string; method?: string; domain?: string }
  | { kind: "poll"; flow_id: string }
  | { kind: "input"; flow_id: string; input: string }
  | { kind: "cancel"; flow_id: string }
  | { kind: "logout"; provider: string };

export interface AuthMethodInfo {
  id: string;
  label: string;
  description: string;
  kind:
    | "browser_oauth"
    | "copy_code_oauth"
    | "device_code"
    | "api_key"
    | string;
  available: boolean;
  unavailable_reason?: string;
}

export interface AuthProviderInfo {
  id: string;
  aliases?: string[];
  name: string;
  description: string;
  is_subscription?: boolean;
  signed_in: boolean;
  credential_kind?: "oauth" | "api_key" | string;
  account?: string;
  configured_in_models_json: boolean;
  methods: AuthMethodInfo[];
}

export type AuthFlowPhase =
  | "choose_method"
  | "prompt_text"
  | "prompt_secret"
  | "browser"
  | "device_code"
  | "exchanging"
  | "completed"
  | "failed";

export interface AuthFlowView {
  flow_id: string;
  provider: string;
  provider_name: string;
  method: string;
  phase: AuthFlowPhase;
  methods?: AuthMethodInfo[];
  auth_url?: string;
  user_code?: string;
  instructions?: string;
  prompt_label?: string;
  prompt_placeholder?: string;
  secret_input: boolean;
  error?: string;
  account?: string;
  active_provider?: string;
  available_providers?: string[];
}

export type AuthReply =
  | {
      kind: "status";
      active_provider?: string;
      available_providers: string[];
      providers: AuthProviderInfo[];
    }
  | { kind: "flow"; flow: AuthFlowView }
  | {
      kind: "logged_out";
      provider: string;
      removed: boolean;
      revoked: boolean;
      active_provider?: string;
      available_providers: string[];
    }
  | { kind: "cancelled"; flow_id: string };

export interface AuthRpcReply {
  type: "auth";
  data: AuthReply;
}

export interface UsageWindow {
  label: string;
  used_percent?: number;
  remaining_percent?: number;
  detail?: string;
  resets_at_ms?: number;
  limit_reached?: boolean;
}

export interface UsageBreakdown {
  label: string;
  value: string;
}

export interface ProviderUsage {
  provider: string;
  provider_name: string;
  account?: string;
  plan?: string;
  status: "ok" | "error" | "unsupported" | "not_signed_in" | string;
  error?: string;
  credits?: string;
  windows: UsageWindow[];
  breakdown: UsageBreakdown[];
  fetched_at_ms: number;
}

export interface UsageReport {
  providers: ProviderUsage[];
  fetched_at_ms: number;
}

export interface UsageRpcReply {
  type: "usage";
  report: UsageReport;
}

export type Reply =
  | { type: "sessions"; sessions: Summary[] }
  | { type: "snapshot"; session: Snapshot }
  | { type: "event"; session: string; event: SessionEvent }
  | { type: "preview"; snapshot: Snapshot; rows: Detail[] }
  | {
      type: "agents";
      parent_waiting?: boolean;
      agents: AgentInfo[];
    }
  | { type: "details"; session: string; reset: boolean; rows: Detail[] }
  | ({ type: "ready" } & Omit<ReadyReply, "type">)
  | { type: "presence"; session: string; connected: number }
  | { type: "compaction"; session: string; state: CompactionState }
  | CompactionSummaryReply
  | { type: "closing" }
  | { type: "error"; message: string }
  | { type: "history"; session: string; turns: Turn[] }
  | AuthRpcReply
  | UsageRpcReply
  | { type: string; [key: string]: unknown };

export type RpcRequest = {
  op: string;
  [key: string]: unknown;
};

export interface SyncState {
  sessions: Summary[];
  /** True once the Browse websocket has delivered at least one sessions list. */
  listed: boolean;
  snapshot: Snapshot | null;
  agents: AgentInfo[];
  details: Detail[];
  /** Bumped when live details are replaced (snapshot, reconnect, reset). */
  detailEpoch: number;
  ready: ReadyReply | null;
  workspace: Workspace | null;
  compaction: CompactionState | null;
  /** Number of clients attached to the current session (Ready/Presence). */
  connected: number;
  /** True while at least one websocket is open. */
  online: boolean;
  current: string | null;
  observing: string | null;
  /** Wall-clock start of the main turn: Ready, then local started events. */
  mainStartedAtMs: number | null;
  parentWaiting: boolean;
  loadingOlder: boolean;
  hasOlder: boolean;
  error: string | null;
}

export interface SyncActions {
  /** Switch the live view to a session. Empty string leaves it, keeping Browse. */
  watch(session: string): void;
  /** Observe one agent's live preview for a session. */
  observe(session: string, agent: string): void;
  /** Start the Browse session list socket and resume any selected view. */
  start(): void;
  /** Close all sockets and stop timers/reconnection. */
  stop(): void;
  /** Load one older page of turns into the current watch snapshot. */
  older(): Promise<void>;
}

export type Sync = SyncState & SyncActions;

interface LocationLike {
  origin?: string;
}

function locationOrigin(): string {
  const scope = globalThis as typeof globalThis & {
    location?: LocationLike;
    window?: { location?: LocationLike };
  };
  return (
    scope.location?.origin ??
    scope.window?.location?.origin ??
    "http://localhost"
  );
}

function apiUrl(path: string, params?: Record<string, string>): URL {
  const url = new URL(path, locationOrigin());
  if (params) {
    for (const [key, value] of Object.entries(params)) {
      if (value !== "") url.searchParams.set(key, value);
    }
  }
  return url;
}

function wsUrl(params?: Record<string, string>): string {
  const url = apiUrl("/api/v1/ws", params);
  url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
  return url.toString();
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function messageOf(value: unknown): string | undefined {
  return isRecord(value) && typeof value.message === "string"
    ? value.message
    : undefined;
}

function errorMessage(reason: unknown): string {
  if (reason instanceof Error) return reason.message;
  return typeof reason === "string" ? reason : "request failed";
}

function dispatchWindowEvent(name: string): void {
  if (
    typeof window === "undefined" ||
    typeof window.dispatchEvent !== "function"
  )
    return;
  const event =
    typeof Event === "function" ? new Event(name) : ({ type: name } as Event);
  window.dispatchEvent(event);
}

const authStops = new Set<() => void>();

function broadcastAuthLoss(): void {
  for (const stop of [...authStops]) stop();
  dispatchWindowEvent("xh-logout");
}

/**
 * Call one xh protocol operation through the REST bridge.
 * Resolves with the Rust `Reply` JSON; rejects with the server's `message`.
 */
export async function rpc<T = Reply>(request: unknown): Promise<T> {
  const response = await fetch(apiUrl("/api/v1/rpc").toString(), {
    method: "POST",
    credentials: "same-origin",
    headers: {
      "Content-Type": "application/json",
      "X-XH": "1",
    },
    body: JSON.stringify(request),
  });
  const text = await response.text();
  let body: unknown;
  if (text.length > 0) {
    try {
      body = JSON.parse(text) as unknown;
    } catch {
      if (response.ok) throw new Error("Invalid JSON response");
    }
  }
  if (response.status === 401) {
    broadcastAuthLoss();
    throw new Error(messageOf(body) ?? "Unauthorized");
  }
  if (!response.ok) {
    throw new Error(messageOf(body) ?? `HTTP ${response.status}`);
  }
  if (isRecord(body) && typeof body.message === "string" && !("type" in body)) {
    throw new Error(body.message);
  }
  return body as T;
}

interface SocketSlot {
  ws: WebSocket | null;
  open: boolean;
  generation: number;
  attempt: number;
  awaitingPong: boolean;
  timer: ReturnType<typeof setTimeout> | null;
  noReconnect: boolean;
}

function emptySlot(): SocketSlot {
  return {
    ws: null,
    open: false,
    generation: 0,
    attempt: 0,
    awaitingPong: false,
    timer: null,
    noReconnect: false,
  };
}

type ViewTarget =
  | { kind: "watch"; session: string }
  | { kind: "observe"; session: string; agent: string };

/**
 * Reactive websocket/RPC bridge for the xh web UI.
 * Returned object is Vue `reactive`; template reads need no `.value`.
 */
export function useSync(): Sync {
  const state: SyncState = reactive<SyncState>({
    sessions: [],
    listed: false,
    snapshot: null,
    agents: [],
    details: [],
    detailEpoch: 0,
    ready: null,
    workspace: null,
    compaction: null,
    connected: 0,
    online: false,
    current: null,
    observing: null,
    mainStartedAtMs: null,
    parentWaiting: false,
    loadingOlder: false,
    hasOlder: false,
    error: null,
  });
  const sync = state as Sync;

  const browseSlot = emptySlot();
  const viewSlot = emptySlot();
  let browseWanted = false;
  let viewTarget: ViewTarget | null = null;
  let viewResync = false;
  let authStopped = false;
  let heartbeatTimer: ReturnType<typeof setInterval> | null = null;

  function refreshOnline(): void {
    sync.online = browseSlot.open || viewSlot.open;
  }

  function stopHeartbeat(): void {
    if (heartbeatTimer !== null) {
      clearInterval(heartbeatTimer);
      heartbeatTimer = null;
    }
  }

  function stopHeartbeatIfIdle(): void {
    if (!browseSlot.open && !viewSlot.open) stopHeartbeat();
  }

  function ensureHeartbeat(): void {
    if (heartbeatTimer === null) {
      heartbeatTimer = setInterval(heartbeatTick, HEARTBEAT_MS);
    }
  }

  function detach(ws: WebSocket): void {
    ws.onopen = null;
    ws.onmessage = null;
    ws.onerror = null;
    ws.onclose = null;
  }

  function closeSlot(slot: SocketSlot): void {
    slot.generation++;
    if (slot.timer !== null) {
      clearTimeout(slot.timer);
      slot.timer = null;
    }
    const ws = slot.ws;
    slot.ws = null;
    slot.open = false;
    slot.awaitingPong = false;
    if (ws) {
      detach(ws);
      try {
        ws.close(1000, "client closed");
      } catch {
        // already closed
      }
    }
  }

  function clearSession(): void {
    state.current = null;
    state.observing = null;
    state.mainStartedAtMs = null;
    state.snapshot = null;
    state.agents = [];
    state.details = [];
    state.detailEpoch++;
    state.ready = null;
    state.workspace = null;
    state.compaction = null;
    state.connected = 0;
    state.parentWaiting = false;
    state.loadingOlder = false;
    state.hasOlder = false;
    state.error = null;
  }

  function resetSession(session: string, agent: string | null): void {
    clearSession();
    state.current = session;
    state.observing = agent;
  }

  function onAuthLost(): void {
    if (authStopped) return;
    authStopped = true;
    closeSlot(browseSlot);
    closeSlot(viewSlot);
    stopHeartbeat();
    sync.online = false;
    sync.connected = 0;
  }

  function resumeAuth(): void {
    authStopped = false;
    authStops.add(onAuthLost);
  }

  function canReconnectSlot(slot: SocketSlot): boolean {
    if (authStopped || slot.noReconnect) return false;
    return slot === browseSlot ? browseWanted : viewTarget !== null;
  }

  function scheduleReconnect(slot: SocketSlot): void {
    if (slot.timer !== null || !canReconnectSlot(slot)) return;
    const delay = Math.min(
      RECONNECT_BASE_MS * 2 ** Math.min(slot.attempt, 10),
      RECONNECT_MAX_MS,
    );
    slot.attempt++;
    slot.timer = setTimeout(() => {
      slot.timer = null;
      if (!canReconnectSlot(slot)) return;
      if (slot === browseSlot) {
        if (browseWanted) connectBrowse();
      } else if (viewTarget) {
        connectView();
      }
    }, delay);
  }

  async function probeAuth(): Promise<void> {
    if (authStopped) return;
    try {
      const response = await fetch(apiUrl("/api/v1/me").toString(), {
        method: "GET",
        credentials: "same-origin",
        headers: { "X-XH": "1" },
      });
      if (response.status === 401) broadcastAuthLoss();
    } catch {
      // Network failures are handled by websocket reconnect backoff.
    }
  }

  function handleDisconnect(slot: SocketSlot, code: number): void {
    slot.ws = null;
    slot.open = false;
    slot.awaitingPong = false;
    if (slot === viewSlot) sync.connected = 0;
    refreshOnline();
    stopHeartbeatIfIdle();
    if (slot.noReconnect) return;
    if (code === 4401) {
      broadcastAuthLoss();
      return;
    }
    if (authStopped) return;
    void probeAuth();
    scheduleReconnect(slot);
  }

  function abortSlot(slot: SocketSlot, code: number, reason: string): void {
    const ws = slot.ws;
    if (!ws) return;
    detach(ws);
    try {
      ws.close(code, reason);
    } catch {
      // already closed
    }
    handleDisconnect(slot, code);
  }

  function heartbeatTick(): void {
    for (const slot of [browseSlot, viewSlot]) {
      if (!slot.open || !slot.ws) continue;
      if (slot.awaitingPong) {
        abortSlot(slot, 4000, "heartbeat timeout");
        continue;
      }
      slot.awaitingPong = true;
      try {
        slot.ws.send("ping");
      } catch {
        abortSlot(slot, 4000, "heartbeat send failed");
      }
    }
  }

  function handleMessage(
    kind: "browse" | "view",
    slot: SocketSlot,
    data: unknown,
  ): void {
    if (typeof data !== "string") return;
    slot.awaitingPong = false;
    if (data === "pong") return;
    let frame: unknown;
    try {
      frame = JSON.parse(data) as unknown;
    } catch {
      return;
    }
    if (!isRecord(frame) || typeof frame.type !== "string") return;
    if (kind === "browse") handleBrowseFrame(frame as Reply);
    else handleViewFrame(frame as Reply, slot);
  }

  function handleBrowseFrame(frame: Reply): void {
    switch (frame.type) {
      case "sessions": {
        const sessions = (frame as { sessions?: Summary[] }).sessions;
        sync.sessions = Array.isArray(sessions) ? sessions : [];
        sync.listed = true;
        break;
      }
      case "closing":
        stopForServerClosing(browseSlot);
        break;
      case "error": {
        const message = (frame as { message?: string }).message;
        if (typeof message === "string") sync.error = message;
        break;
      }
      default:
        break;
    }
  }

  function stopForServerClosing(slot: SocketSlot): void {
    slot.noReconnect = true;
    const ws = slot.ws;
    slot.ws = null;
    slot.open = false;
    slot.awaitingPong = false;
    if (slot === viewSlot) sync.connected = 0;
    if (ws) {
      detach(ws);
      try {
        ws.close(1000, "server closed");
      } catch {
        // already closed
      }
    }
    refreshOnline();
    stopHeartbeatIfIdle();
  }

  function handleViewFrame(frame: Reply, slot: SocketSlot): void {
    switch (frame.type) {
      case "snapshot": {
        const snapshot = (frame as { session?: Snapshot }).session;
        if (!snapshot || snapshot.id !== sync.current) return;
        viewResync = false;
        sync.snapshot = snapshot;
        sync.details = [];
        sync.detailEpoch++;
        sync.hasOlder = snapshot.turns.length > 0;
        break;
      }
      case "event": {
        const reply = frame as unknown as {
          session: string;
          event: SessionEvent;
        };
        if (reply.session !== sync.current) return;
        if (!sync.snapshot || sync.snapshot.id !== reply.session) {
          resyncView();
          return;
        }
        const snapshot = sync.snapshot;
        const event = reply.event;
        if (event.seq <= snapshot.seq) return;
        if (event.seq !== snapshot.seq + 1 || !applyEvent(snapshot, event)) {
          resyncView();
          return;
        }
        if (!sync.observing) {
          if (event.kind === "started") sync.mainStartedAtMs = Date.now();
          else if (
            event.kind === "finished" &&
            !snapshot.turns.some((turn) => turn.status === "running")
          ) {
            sync.mainStartedAtMs = null;
          }
        }
        if (event.kind === "tools_changed") {
          sync.workspace = event.workspace;
          if (sync.ready && sync.ready.session === reply.session) {
            sync.ready = { ...sync.ready, workspace: event.workspace };
          }
        }
        break;
      }
      case "preview": {
        const reply = frame as unknown as {
          snapshot?: Snapshot;
          rows?: Detail[];
        };
        // Child previews carry the child feed ID, not the parent session ID.
        // The socket generation check discards frames from a previous selection.
        const snapshot = reply.snapshot;
        if (!snapshot || !sync.observing) return;
        const prev = sync.snapshot;
        const fresh = !prev || prev.id !== snapshot.id;
        if (!fresh && prev && snapshot.turns.length > 0) {
          const firstNew = snapshot.turns[0].id;
          const pos = prev.turns.findIndex((turn) => turn.id === firstNew);
          if (pos > 0) {
            snapshot.turns = [...prev.turns.slice(0, pos), ...snapshot.turns];
          }
        }
        sync.snapshot = snapshot;
        sync.details = Array.isArray(reply.rows) ? reply.rows : [];
        if (fresh) {
          sync.hasOlder = snapshot.turns.length > 0;
        }
        break;
      }
      case "agents": {
        const reply = frame as unknown as {
          parent_waiting?: boolean;
          agents?: AgentInfo[];
        };
        sync.agents = Array.isArray(reply.agents) ? reply.agents : [];
        sync.parentWaiting = reply.parent_waiting === true;
        break;
      }
      case "details": {
        const reply = frame as unknown as {
          session?: string;
          reset?: boolean;
          rows?: Detail[];
        };
        if (reply.session !== sync.current) return;
        const rows = Array.isArray(reply.rows) ? reply.rows : [];
        if (reply.reset === true) {
          sync.details = rows;
          sync.detailEpoch++;
        } else sync.details = [...sync.details, ...rows];
        break;
      }
      case "ready": {
        const reply = frame as unknown as ReadyReply;
        if (reply.session !== sync.current) return;
        sync.ready = reply;
        if (!sync.observing) {
          sync.mainStartedAtMs =
            typeof reply.running_started_at_ms === "number"
              ? reply.running_started_at_ms
              : null;
        }
        sync.connected = reply.connected;
        sync.workspace = reply.workspace ?? null;
        sync.compaction = reply.compaction ?? null;
        if (
          sync.snapshot &&
          sync.snapshot.id === reply.session &&
          reply.seq > sync.snapshot.seq
        ) {
          resyncView();
        }
        break;
      }
      case "presence": {
        const reply = frame as unknown as {
          session?: string;
          connected?: number;
        };
        if (reply.session !== sync.current) return;
        if (typeof reply.connected === "number")
          sync.connected = reply.connected;
        break;
      }
      case "compaction": {
        const reply = frame as unknown as {
          session?: string;
          state?: CompactionState;
        };
        if (reply.session !== sync.current || !reply.state) return;
        sync.compaction = reply.state;
        if (sync.ready && sync.ready.session === reply.session) {
          sync.ready = { ...sync.ready, compaction: reply.state };
        }
        break;
      }
      case "closing":
        stopForServerClosing(slot);
        break;
      case "error": {
        const message = (frame as { message?: string }).message;
        if (typeof message === "string") sync.error = message;
        break;
      }
      default:
        break;
    }
  }

  function resyncView(): void {
    if (!viewTarget || viewTarget.kind !== "watch") return;
    viewResync = true;
    viewSlot.attempt = 0;
    if (viewSlot.timer !== null) {
      clearTimeout(viewSlot.timer);
      viewSlot.timer = null;
    }
    closeSlot(viewSlot);
    sync.online = browseSlot.open;
    sync.connected = 0;
    stopHeartbeatIfIdle();
    connectView();
  }

  function connectBrowse(): void {
    if (!browseWanted || authStopped) return;
    if (browseSlot.timer !== null) {
      clearTimeout(browseSlot.timer);
      browseSlot.timer = null;
    }
    closeSlot(browseSlot);
    browseSlot.noReconnect = false;
    const generation = ++browseSlot.generation;
    let ws: WebSocket;
    try {
      ws = new WebSocket(wsUrl());
    } catch {
      scheduleReconnect(browseSlot);
      return;
    }
    browseSlot.ws = ws;
    ws.onopen = () => {
      if (browseSlot.generation !== generation || browseSlot.ws !== ws) return;
      browseSlot.open = true;
      browseSlot.attempt = 0;
      browseSlot.awaitingPong = false;
      refreshOnline();
      ensureHeartbeat();
    };
    ws.onmessage = (event: MessageEvent) => {
      if (browseSlot.generation !== generation || browseSlot.ws !== ws) return;
      handleMessage("browse", browseSlot, event.data);
    };
    ws.onerror = () => {
      // The browser follows an error with close; reconnect is handled there.
    };
    ws.onclose = (event: CloseEvent) => {
      if (browseSlot.generation !== generation || browseSlot.ws !== ws) return;
      handleDisconnect(
        browseSlot,
        typeof event?.code === "number" ? event.code : 1006,
      );
    };
  }

  function connectView(): void {
    const target = viewTarget;
    if (!target || authStopped) return;
    if (viewSlot.timer !== null) {
      clearTimeout(viewSlot.timer);
      viewSlot.timer = null;
    }
    closeSlot(viewSlot);
    viewSlot.noReconnect = false;
    const generation = ++viewSlot.generation;
    const params: Record<string, string> = { session: target.session };
    if (target.kind === "observe") {
      params.agent = target.agent;
    } else if (
      !viewResync &&
      sync.snapshot &&
      sync.snapshot.id === target.session
    ) {
      params.after = String(sync.snapshot.seq);
    }
    let ws: WebSocket;
    try {
      ws = new WebSocket(wsUrl(params));
    } catch {
      scheduleReconnect(viewSlot);
      return;
    }
    viewSlot.ws = ws;
    ws.onopen = () => {
      if (viewSlot.generation !== generation || viewSlot.ws !== ws) return;
      viewSlot.open = true;
      viewSlot.attempt = 0;
      viewSlot.awaitingPong = false;
      refreshOnline();
      ensureHeartbeat();
    };
    ws.onmessage = (event: MessageEvent) => {
      if (viewSlot.generation !== generation || viewSlot.ws !== ws) return;
      handleMessage("view", viewSlot, event.data);
    };
    ws.onerror = () => {
      // The browser follows an error with close; reconnect is handled there.
    };
    ws.onclose = (event: CloseEvent) => {
      if (viewSlot.generation !== generation || viewSlot.ws !== ws) return;
      handleDisconnect(
        viewSlot,
        typeof event?.code === "number" ? event.code : 1006,
      );
    };
  }

  function watch(session: string): void {
    if (!session) {
      leaveView();
      return;
    }
    if (
      viewTarget?.kind === "watch" &&
      viewTarget.session === session &&
      state.current === session
    ) {
      resumeAuth();
      if (!viewSlot.ws && viewSlot.timer === null) connectView();
      return;
    }
    resumeAuth();
    viewTarget = { kind: "watch", session };
    viewResync = false;
    resetSession(session, null);
    viewSlot.attempt = 0;
    if (viewSlot.timer !== null) {
      clearTimeout(viewSlot.timer);
      viewSlot.timer = null;
    }
    connectView();
  }

  function observe(session: string, agent: string): void {
    if (!session || !agent) return;
    resumeAuth();
    viewTarget = { kind: "observe", session, agent };
    viewResync = false;
    resetSession(session, agent);
    viewSlot.attempt = 0;
    if (viewSlot.timer !== null) {
      clearTimeout(viewSlot.timer);
      viewSlot.timer = null;
    }
    connectView();
  }

  function leaveView(): void {
    viewTarget = null;
    viewResync = false;
    if (viewSlot.timer !== null) {
      clearTimeout(viewSlot.timer);
      viewSlot.timer = null;
    }
    closeSlot(viewSlot);
    clearSession();
    refreshOnline();
    stopHeartbeatIfIdle();
  }

  function start(): void {
    resumeAuth();
    browseWanted = true;
    if (!browseSlot.ws && browseSlot.timer === null) connectBrowse();
    if (viewTarget && !viewSlot.ws && viewSlot.timer === null) {
      connectView();
    }
  }

  function stop(): void {
    browseWanted = false;
    closeSlot(browseSlot);
    closeSlot(viewSlot);
    stopHeartbeat();
    authStops.delete(onAuthLost);
    state.online = false;
    state.connected = 0;
  }

  async function older(): Promise<void> {
    const session = state.current;
    const observing = state.observing;
    const snapshot = state.snapshot;
    if (
      !session ||
      state.loadingOlder ||
      !snapshot ||
      (observing === null ? snapshot.id !== session : !snapshot.id) ||
      snapshot.turns.length === 0 ||
      !state.hasOlder
    ) {
      return;
    }
    state.loadingOlder = true;
    state.error = null;
    const snapshotId = snapshot.id;
    const before = snapshot.turns[0].id;
    try {
      const request =
        observing !== null
          ? { op: "history", session, agent: observing, before }
          : { op: "history", session, before };
      const reply = await rpc<HistoryReply>(request);
      if (state.current !== session || state.observing !== observing) return;
      if (!isRecord(reply) || reply.type !== "history") {
        throw new Error("unexpected history reply");
      }
      if (reply.session !== session) return;
      const turns = Array.isArray(reply.turns) ? reply.turns : [];
      const current = state.snapshot;
      if (!current || current.id !== snapshotId) return;
      const known = new Set(current.turns.map((turn) => turn.id));
      const olderTurns = turns.filter((turn) => !known.has(turn.id));
      if (olderTurns.length === 0) {
        state.hasOlder = false;
        return;
      }
      current.turns = [...olderTurns, ...current.turns];
      state.hasOlder = true;
    } catch (reason) {
      if (state.current === session && state.observing === observing) {
        state.error = errorMessage(reason);
      }
    } finally {
      state.loadingOlder = false;
    }
  }

  sync.watch = watch;
  sync.observe = observe;
  sync.start = start;
  sync.stop = stop;
  sync.older = older;

  authStops.add(onAuthLost);

  return sync;
}

function closeRunningTools(turn: Turn): void {
  if (!turn.tools) return;
  for (const step of turn.tools) {
    if (step.status === "running") step.status = "stopped";
  }
}

function findTurn(snapshot: Snapshot, id: string): Turn | undefined {
  return snapshot.turns.find((turn) => turn.id === id);
}

function sameAgent(
  left: AgentStep | undefined,
  right: AgentStep | undefined,
): boolean {
  return JSON.stringify(left ?? null) === JSON.stringify(right ?? null);
}

function applyToolStep(turn: Turn, step: ToolStep): boolean {
  const tools = (turn.tools ??= []);
  if (step.status === "running") {
    const expected = tools.length === 0 ? 0 : tools[tools.length - 1].index + 1;
    if (step.index !== expected) return false;
    if (tools.length >= MAX_COMPLETED_STEPS) {
      const done = tools.findIndex((item) => item.status !== "running");
      if (done >= 0) tools.splice(done, 1);
    }
    tools.push(step);
    return true;
  }
  const prior = tools.find((item) => item.index === step.index);
  if (
    !prior ||
    prior.name !== step.name ||
    !sameAgent(prior.agent, step.agent) ||
    prior.status !== "running"
  ) {
    return false;
  }
  prior.status = step.status;
  return true;
}

/** Apply one live event to the snapshot, matching Rust `Snapshot::apply`. */
export function applyEvent(snapshot: Snapshot, event: SessionEvent): boolean {
  switch (event.kind) {
    case "tools_changed":
      break;
    case "selected":
      snapshot.choice = event.choice;
      break;
    case "queued": {
      if (snapshot.turns.some((turn) => turn.id === event.id)) return false;
      if (snapshot.turns.length === MAX_TURNS) {
        const first = snapshot.turns[0];
        if (
          !first ||
          (first.status !== "completed" &&
            first.status !== "cancelled" &&
            first.status !== "interrupted")
        ) {
          return false;
        }
        snapshot.turns.shift();
      }
      snapshot.turns.push({
        ...(snapshot.choice ? { choice: snapshot.choice } : {}),
        ...(event.agent !== undefined ? { agent: event.agent } : {}),
        ...(event.max_requests !== undefined
          ? { max_requests: event.max_requests }
          : {}),
        ...(event.steering ? { steering: true } : {}),
        id: event.id,
        prompt: event.prompt,
        output: "",
        status: "queued",
        tools: [],
      });
      break;
    }
    case "guided": {
      const running = snapshot.turns.find((turn) => turn.status === "running");
      const input = event.input;
      if (!running || running.id !== event.id) return false;
      if (byteLength(running.output) !== input.at.offset) return false;
      const index = snapshot.turns.findIndex(
        (turn) =>
          turn.id === input.id &&
          turn.status === "queued" &&
          turn.prompt === input.prompt,
      );
      if (index < 0) return false;
      snapshot.turns.splice(index, 1);
      const target = findTurn(snapshot, event.id);
      if (!target) return false;
      (target.guidance ??= []).push(input);
      break;
    }
    case "withdrawn": {
      const index = snapshot.turns.findIndex(
        (turn) => turn.id === event.id && turn.status === "queued",
      );
      if (index < 0) return false;
      snapshot.turns.splice(index, 1);
      break;
    }
    case "started": {
      if (snapshot.turns.some((turn) => turn.status === "running"))
        return false;
      const first = snapshot.turns.find((turn) => turn.status === "queued");
      if (!first || first.id !== event.id) return false;
      first.status = "running";
      delete first.steering;
      break;
    }
    case "usage": {
      const turn = findTurn(snapshot, event.id);
      if (!turn || turn.status !== "running") return false;
      turn.context_tokens = event.context_tokens ?? undefined;
      break;
    }
    case "delta": {
      const turn = findTurn(snapshot, event.id);
      if (!turn || turn.status !== "running") return false;
      turn.output += event.text;
      break;
    }
    case "tool": {
      const turn = findTurn(snapshot, event.id);
      if (!turn || turn.status !== "running") return false;
      if (!applyToolStep(turn, event.step)) return false;
      break;
    }
    case "finished": {
      const turn = findTurn(snapshot, event.id);
      if (!turn) return false;
      const finished =
        event.status === "completed" ||
        event.status === "cancelled" ||
        event.status === "interrupted";
      if (!finished) return false;
      if (
        turn.status !== "running" &&
        !(turn.status === "queued" && event.status === "cancelled")
      ) {
        return false;
      }
      const wasRunning = turn.status === "running";
      turn.status = event.status;
      delete turn.steering;
      closeRunningTools(turn);
      if (event.error !== undefined) turn.error = event.error;
      else delete turn.error;
      if (event.stats !== undefined) turn.stats = event.stats;
      else delete turn.stats;
      if (wasRunning) {
        for (const pending of snapshot.turns) {
          if (pending.status === "queued") delete pending.steering;
        }
      }
      break;
    }
    default:
      return false;
  }
  snapshot.seq = event.seq;
  return true;
}

function byteLength(text: string): number {
  if (typeof TextEncoder === "function")
    return new TextEncoder().encode(text).length;
  return text.length;
}
