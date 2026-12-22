<script setup lang="ts">
import {
  computed,
  nextTick,
  onBeforeUnmount,
  onMounted,
  reactive,
  ref,
  watch,
} from "vue";
import {
  Activity,
  AlertTriangle,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  Cpu,
  Eye,
  FileCode2,
  FileDiff,
  GitBranch,
  LoaderCircle,
  Minimize2,
  RefreshCw,
  Sparkles,
  Square,
  User,
  Wrench,
  X,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import { rpc } from "./sync";

const props = defineProps<{
  sync: any;
  view: boolean;
}>();

const emit = defineEmits<{
  (e: "draft", value: string): void;
}>();

type TabId = "agents" | "tree" | "stats" | "changes";

const tabs: { id: TabId; label: string; icon: any }[] = [
  { id: "agents", label: "Agents", icon: Bot },
  { id: "tree", label: "Tree", icon: GitBranch },
  { id: "stats", label: "Stats", icon: Activity },
  { id: "changes", label: "Changes", icon: FileDiff },
];

const activeTab = ref<TabId>("agents");
const nowMs = ref(Date.now());
let clockTimer: number | null = null;

const sessionId = computed<string>(
  () => props.sync?.snapshot?.id ?? props.sync?.ready?.session ?? "",
);
const turns = computed<any[]>(() =>
  Array.isArray(props.sync?.snapshot?.turns) ? props.sync.snapshot.turns : [],
);
const details = computed<any[]>(() =>
  Array.isArray(props.sync?.details) ? props.sync.details : [],
);

function errorMessage(error: unknown, fallback: string): string {
  if (error && typeof error === "object" && "message" in error) {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string" && message.trim()) return message;
  }
  if (typeof error === "string" && error.trim()) return error;
  return fallback;
}

function checkReply(reply: any, fallback: string): any {
  if (reply && reply.type === "error") {
    throw new Error(reply.message || fallback);
  }
  return reply;
}

// ---------- formatting ----------

const numberFormat = new Intl.NumberFormat("en-US");

function fmtNum(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  return numberFormat.format(value);
}

function fmtTokens(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  if (value >= 1_000_000)
    return `${(value / 1_000_000).toFixed(value >= 10_000_000 ? 0 : 1)}M`;
  if (value >= 1_000)
    return `${(value / 1_000).toFixed(value >= 100_000 ? 0 : 1)}k`;
  return String(value);
}

function fmtBytes(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  if (value >= 1_073_741_824) return `${(value / 1_073_741_824).toFixed(1)} GB`;
  if (value >= 1_048_576) return `${(value / 1_048_576).toFixed(1)} MB`;
  if (value >= 1024) return `${(value / 1024).toFixed(1)} KB`;
  return `${Math.round(value)} B`;
}

function fmtDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return "—";
  const value = Math.max(0, ms);
  if (value < 1000) return `${Math.round(value)}ms`;
  if (value < 60_000)
    return `${(value / 1000).toFixed(value < 10_000 ? 1 : 0)}s`;
  if (value < 3_600_000) {
    const minutes = Math.floor(value / 60_000);
    const seconds = Math.floor((value % 60_000) / 1000);
    return `${minutes}m ${seconds}s`;
  }
  const hours = Math.floor(value / 3_600_000);
  const minutes = Math.floor((value % 3_600_000) / 60_000);
  return `${hours}h ${minutes}m`;
}

function fmtAgo(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return "";
  const delta = Math.max(0, nowMs.value - ms);
  if (delta < 1500) return "just now";
  return `${fmtDuration(delta)} ago`;
}

function titleCase(value: string): string {
  return value.replace(/[_-]+/g, " ").replace(/\b\w/g, (c) => c.toUpperCase());
}

// ---------- agents ----------

const localAgents = ref<any[] | null>(null);
const localParentWaiting = ref(false);
const agentBusy = reactive<Record<string, boolean>>({});

watch(
  () => props.sync?.agents,
  (value) => {
    localAgents.value = Array.isArray(value) ? value : [];
  },
  { immediate: true, deep: true },
);

const agents = computed<any[]>(
  () =>
    localAgents.value ??
    (Array.isArray(props.sync?.agents) ? props.sync.agents : []),
);

const loadingAgents = computed(() => !!agentBusy["status"]);

function isAgentBusy(name: string, action: string): boolean {
  return !!agentBusy[`${name}:${action}`];
}

async function sendAgentAction(
  action: any,
  busyId: string,
  success?: string,
  failure = "Agent request failed",
) {
  const sid = sessionId.value;
  if (!sid || agentBusy[busyId]) return;
  if (props.view && action !== "status") return;
  agentBusy[busyId] = true;
  try {
    const reply = checkReply(
      await rpc({ op: "agents", session: sid, action } as any),
      failure,
    ) as any;
    if (Array.isArray(reply?.agents)) localAgents.value = reply.agents;
    localParentWaiting.value = !!reply?.parent_waiting;
    if (success) toast.success(success);
  } catch (error) {
    toast.error(errorMessage(error, failure));
  } finally {
    delete agentBusy[busyId];
  }
}

function refreshAgents() {
  return sendAgentAction(
    "status",
    "status",
    undefined,
    "Could not refresh agents",
  );
}

function approveAgent(agent: any) {
  const approval = agent.approval;
  if (!approval) return;
  return sendAgentAction(
    { approve: { name: agent.name, id: approval.id } },
    `${agent.name}:approve`,
    `Approved ${approval.tool}`,
  );
}

function denyAgent(agent: any) {
  const approval = agent.approval;
  if (!approval) return;
  return sendAgentAction(
    { deny: { name: agent.name, id: approval.id } },
    `${agent.name}:deny`,
    `Denied ${approval.tool}`,
  );
}

function stopAgent(agent: any) {
  return sendAgentAction(
    { stop: agent.name },
    `${agent.name}:stop`,
    `Stop requested for ${agent.name}`,
  );
}

function closeAgent(agent: any) {
  return sendAgentAction(
    { close: agent.name },
    `${agent.name}:close`,
    `Closed ${agent.name}`,
  );
}

const phaseLabels: Record<string, string> = {
  calling_model: "Calling model",
  waiting_for_reply: "Waiting for reply",
  waiting_for_approval: "Awaiting approval",
  running_tool: "Running tool",
  completed: "Completed",
  interrupted: "Interrupted",
};

function phaseLabel(phase?: string | null): string {
  if (!phase) return "";
  return phaseLabels[phase] ?? titleCase(phase);
}

function agentWaiting(agent: any): boolean {
  return !!agent?.approval || agent?.progress?.phase === "waiting_for_approval";
}

function agentState(agent: any): string {
  if (agentWaiting(agent)) return "Approval";
  if (agent.running)
    return agent.progress ? phaseLabel(agent.progress.phase) : "Running";
  if ((agent.queued ?? 0) > 0) return `Queued ${agent.queued}`;
  return titleCase(agent.state || "Idle");
}

function agentTone(agent: any): string {
  if (agentWaiting(agent)) return "warn";
  if (agent.running) return "live";
  return "muted";
}

function agentElapsed(agent: any): string {
  if (!agent?.started_at_ms) return "";
  const end = agent.running
    ? nowMs.value
    : (agent.progress?.last_activity_ms ?? nowMs.value);
  return fmtDuration(Math.max(0, end - agent.started_at_ms));
}

function agentProgressText(agent: any): string {
  const progress = agent?.progress;
  if (!progress) return "";
  if (progress.note) return String(progress.note);
  if (progress.waiting_reason)
    return titleCase(String(progress.waiting_reason));
  const tool = progress.current_tool ?? progress.last_tool;
  if (tool?.name) {
    return progress.current_tool ? `Running ${tool.name}` : `Last ${tool.name}`;
  }
  return "";
}

function agentToolSummary(agent: any): string {
  const progress = agent?.progress;
  if (!progress) return "";
  const started = progress.tools_started ?? 0;
  const finished = progress.tools_finished ?? 0;
  const failed = progress.tools_failed ?? 0;
  if (!started && !finished && !failed) return "";
  let text = `${finished}/${started} tools`;
  if (failed) text += ` · ${failed} failed`;
  return text;
}

function agentContextSummary(agent: any): string {
  const progress = agent?.progress;
  if (!progress || progress.context_tokens == null) return "";
  if (agent.context_window) {
    return `${fmtTokens(progress.context_tokens)} / ${fmtTokens(agent.context_window)}`;
  }
  return `${fmtTokens(progress.context_tokens)} ctx`;
}

function showAgentProgress(agent: any): boolean {
  const progress = agent?.progress;
  if (!progress) return false;
  return (
    agent.running ||
    agentWaiting(agent) ||
    progress.phase === "completed" ||
    progress.phase === "interrupted" ||
    !!progress.note ||
    progress.tools_started > 0 ||
    progress.context_tokens != null
  );
}

// ---------- observe modal ----------

const observeBodyRef = ref<HTMLElement | null>(null);
const observe = reactive({
  open: false,
  name: "",
  status: "closed" as "closed" | "connecting" | "open" | "error",
  snapshot: null as any,
  rows: [] as any[],
  error: "",
});

let observeSocket: WebSocket | null = null;
let observePingTimer: number | null = null;
let observeGeneration = 0;

const observeLastTurn = computed<any | null>(() => {
  const list = observe.snapshot?.turns;
  return Array.isArray(list) && list.length ? list[list.length - 1] : null;
});

function observeStateLabel(): string {
  if (observe.status === "open") return "Live";
  if (observe.status === "connecting") return "Connecting";
  if (observe.status === "error") return "Unavailable";
  return "Disconnected";
}

function stopObservePing() {
  if (observePingTimer != null) {
    window.clearInterval(observePingTimer);
    observePingTimer = null;
  }
}

function disposeObserveSocket() {
  observeGeneration += 1;
  stopObservePing();
  if (observeSocket) {
    const socket = observeSocket;
    observeSocket = null;
    socket.onopen = null;
    socket.onmessage = null;
    socket.onerror = null;
    socket.onclose = null;
    try {
      socket.close();
    } catch {
      // already closed
    }
  }
}

function openObserve(name: string) {
  observe.open = true;
  observe.name = name;
  observe.snapshot = null;
  observe.rows = [];
  observe.error = "";
  connectObserve(name);
  nextTick(() => scrollObserve(true));
}

function connectObserve(name: string) {
  disposeObserveSocket();
  observe.status = "connecting";
  observe.error = "";

  const sid = sessionId.value;
  if (!sid) {
    observe.status = "error";
    observe.error = "No active session.";
    return;
  }
  if (typeof window === "undefined" || typeof WebSocket === "undefined") {
    observe.status = "error";
    observe.error = "WebSocket is not available.";
    return;
  }

  const scheme = window.location.protocol === "https:" ? "wss:" : "ws:";
  const url = `${scheme}//${window.location.host}/api/v1/ws?session=${encodeURIComponent(sid)}&agent=${encodeURIComponent(name)}`;
  const generation = ++observeGeneration;

  let socket: WebSocket;
  try {
    socket = new WebSocket(url);
  } catch (error) {
    observe.status = "error";
    observe.error = errorMessage(error, "Could not open agent preview.");
    return;
  }
  observeSocket = socket;

  socket.onopen = () => {
    if (generation !== observeGeneration) return;
    observe.status = "open";
    observe.error = "";
    stopObservePing();
    observePingTimer = window.setInterval(() => {
      if (socket.readyState === WebSocket.OPEN) {
        try {
          socket.send("ping");
        } catch {
          // connection closing
        }
      }
    }, 15_000);
  };

  socket.onmessage = (event) => {
    if (generation !== observeGeneration) return;
    handleObserveMessage(typeof event.data === "string" ? event.data : "");
  };

  socket.onerror = () => {
    if (generation !== observeGeneration) return;
    if (!observe.error) observe.error = "Agent view connection failed.";
  };

  socket.onclose = () => {
    if (generation !== observeGeneration) return;
    stopObservePing();
    observeSocket = null;
    if (!observe.open) return;
    observe.status = "error";
    if (!observe.error) observe.error = "Agent view disconnected.";
  };
}

function handleObserveMessage(data: string) {
  const text = data.trim();
  if (!text || text === "pong") return;
  if (text === "ping") {
    try {
      observeSocket?.send("pong");
    } catch {
      // ignore
    }
    return;
  }

  let message: any;
  try {
    message = JSON.parse(text);
  } catch {
    return;
  }
  if (!message || typeof message !== "object") return;

  if (message.type === "preview") {
    observe.snapshot = message.snapshot ?? null;
    observe.rows = Array.isArray(message.rows) ? message.rows : [];
    observe.error = "";
    observe.status = "open";
    void scrollObserve(false);
    return;
  }
  if (message.type === "details") {
    const rows = Array.isArray(message.rows) ? message.rows : [];
    observe.rows = message.reset ? rows : [...observe.rows, ...rows];
    void scrollObserve(false);
    return;
  }
  if (message.type === "error") {
    observe.status = "error";
    observe.error = message.message || "Agent view unavailable.";
    return;
  }
  if (message.type === "agents" && Array.isArray(message.agents)) {
    localAgents.value = message.agents;
  }
}

async function scrollObserve(force: boolean) {
  await nextTick();
  const element = observeBodyRef.value;
  if (!element) return;
  const nearBottom =
    element.scrollHeight - element.scrollTop - element.clientHeight < 120;
  if (force || nearBottom) element.scrollTop = element.scrollHeight;
}

function closeObserve() {
  observe.open = false;
  observe.status = "closed";
  observe.error = "";
  disposeObserveSocket();
}

function detailKind(row: any): {
  type: "thinking" | "call" | "result";
  index?: number;
} {
  const kind = row?.kind;
  if (typeof kind === "string") {
    const lower = kind.toLowerCase();
    if (lower === "thinking" || lower === "call" || lower === "result") {
      return { type: lower };
    }
  }
  if (kind && typeof kind === "object") {
    const key = Object.keys(kind)[0] ?? "";
    const lower = key.toLowerCase();
    const index = Number(kind[key]);
    if (lower === "thinking" || lower === "call" || lower === "result") {
      return {
        type: lower,
        index: Number.isFinite(index) ? index : undefined,
      };
    }
  }
  return { type: "result" };
}

function detailKindLabel(row: any): string {
  const kind = detailKind(row);
  if (kind.type === "thinking") return "Thinking";
  if (kind.type === "call")
    return kind.index != null ? `Call #${kind.index}` : "Call";
  return kind.index != null ? `Result #${kind.index}` : "Result";
}

function detailIcon(row: any) {
  const kind = detailKind(row);
  if (kind.type === "thinking") return Sparkles;
  if (kind.type === "call") return Wrench;
  return ChevronRight;
}

function previewSummary(preview: any): string {
  if (!preview) return "";
  if (typeof preview === "string") {
    if (preview === "directory") return "Directory listing";
    if (preview === "background") return "Background task";
    return titleCase(preview);
  }
  if (preview.write) {
    const write = preview.write;
    const parts = [`Write ${write.path}`];
    if (write.diff)
      parts.push(`+${write.diff.added ?? 0} −${write.diff.removed ?? 0}`);
    else if (write.created) parts.push("new file");
    return parts.join(" · ");
  }
  if (preview.batch && Array.isArray(preview.batch.files)) {
    const paths = preview.batch.files
      .filter((file: any) => file?.write?.path)
      .map((file: any) => file.write.path as string);
    if (paths.length) {
      const head = paths.slice(0, 3).join(", ");
      return `${paths.length} files: ${head}${paths.length > 3 ? "…" : ""}`;
    }
    return `${preview.batch.files.length} files`;
  }
  if (preview.search) {
    const search = preview.search;
    return `${search.files ?? 0} files · ${search.lines ?? 0} lines${search.truncated ? " · truncated" : ""}`;
  }
  if (preview.image) {
    const image = preview.image;
    return `Image ${image.mime ?? ""} · ${fmtBytes(image.bytes ?? 0)}`;
  }
  if (preview.skill?.description) {
    return `Skill · ${preview.skill.description}`;
  }
  return "";
}

// ---------- tree ----------

const treeNodes = ref<any[]>([]);
const treeActive = ref<string | null>(null);
const treeSeq = ref<number>(0);
const treeLoading = ref(false);
let treeReloadPending = false;
const treeError = ref("");
const jumpTarget = ref<any | null>(null);
const jumping = ref(false);

const treeNodeMap = computed(() => {
  const map = new Map<string, any>();
  for (const node of treeNodes.value) map.set(node.id, node);
  return map;
});

function treeDepth(node: any): number {
  let depth = 0;
  let parent = node?.parent;
  const seen = new Set<string>([node?.id]);
  while (parent && !seen.has(parent)) {
    seen.add(parent);
    depth += 1;
    parent = treeNodeMap.value.get(parent)?.parent;
    if (depth > 512) break;
  }
  return depth;
}

function nodeIcon(node: any) {
  const kind = String(node?.kind ?? "").toLowerCase();
  if (kind === "user") return User;
  if (kind === "assistant") return Sparkles;
  if (kind === "worker") return Bot;
  if (kind === "tool") return Wrench;
  return GitBranch;
}

function nodeKindLabel(node: any): string {
  const kind = String(node?.kind ?? "").toLowerCase();
  if (kind === "user") return "User";
  if (kind === "assistant") return "Assistant";
  if (kind === "worker") return "Worker";
  if (kind === "tool") return "Tool";
  return titleCase(kind || "Node");
}

function nodeLabel(node: any): string {
  const label = String(node?.label ?? "")
    .replace(/\s+/g, " ")
    .trim();
  return label || nodeKindLabel(node);
}

async function loadTree(silent = false) {
  const sid = sessionId.value;
  if (!sid) {
    treeNodes.value = [];
    treeActive.value = null;
    treeError.value = "";
    return;
  }
  if (treeLoading.value) {
    treeReloadPending = true;
    return;
  }
  treeLoading.value = true;
  treeError.value = "";
  try {
    const reply = checkReply(
      await rpc({ op: "tree", session: sid } as any),
      "Could not load branch tree",
    ) as any;
    if (sessionId.value !== sid) return;
    if (reply?.type === "tree") {
      treeSeq.value = Number(reply.seq ?? props.sync?.snapshot?.seq ?? 0);
      treeNodes.value = Array.isArray(reply.nodes) ? reply.nodes : [];
      treeActive.value = reply.active ?? null;
    } else {
      treeError.value = "Unexpected tree response.";
    }
  } catch (error) {
    const message = errorMessage(error, "Could not load branch tree");
    treeError.value = message;
    if (!silent) toast.error(message);
  } finally {
    treeLoading.value = false;
    if (treeReloadPending) {
      treeReloadPending = false;
      void loadTree(true);
    }
  }
}

function askJump(node: any) {
  if (props.view || !node || node.id === treeActive.value) return;
  jumpTarget.value = node;
}

function closeConfirm() {
  if (!jumping.value) jumpTarget.value = null;
}

async function confirmJump() {
  const node = jumpTarget.value;
  const sid = sessionId.value;
  if (props.view || !node || !sid || jumping.value) return;
  jumping.value = true;
  try {
    const reply = checkReply(
      await rpc({
        op: "navigate",
        session: sid,
        seq: treeSeq.value || props.sync?.snapshot?.seq || 0,
        target: node.id,
      } as any),
      "Could not switch branch",
    ) as any;
    if (reply?.type === "navigated") {
      emit("draft", typeof reply.draft === "string" ? reply.draft : "");
      jumpTarget.value = null;
      toast.success("Switched branch");
      await loadTree(true);
    } else if (reply?.type !== "error") {
      toast.success("Switched branch");
      jumpTarget.value = null;
      await loadTree(true);
    }
  } catch (error) {
    toast.error(errorMessage(error, "Could not switch branch"));
  } finally {
    jumping.value = false;
  }
}

// ---------- stats ----------

function aggregateStats() {
  const list = turns.value;
  let requests = 0;
  let requestsWorker = 0;
  let failedRequests = 0;
  let toolCalls = 0;
  let workerTools = 0;
  let failedTools = 0;
  let elapsedMs = 0;
  let modelMs = 0;
  let toolMs = 0;
  let tokens = 0;
  let hasTokens = false;
  let compactedBytes = 0;
  let duplicateResults = 0;
  let peakRequestBytes = 0;
  let contextTokens: number | null = null;

  for (const turn of list) {
    if (turn?.context_tokens != null) {
      contextTokens = Number(turn.context_tokens);
    }
    const stats = turn?.stats;
    if (!stats) continue;
    requests += Number(stats.requests ?? 0);
    requestsWorker += Number(stats.worker_requests ?? 0);
    failedRequests += Number(stats.failed_requests ?? 0);
    toolCalls += Number(stats.tool_calls ?? 0);
    workerTools += Number(stats.worker_tools ?? 0);
    failedTools += Number(stats.failed_tools ?? 0);
    elapsedMs += Number(stats.elapsed_ms ?? 0);
    modelMs += Number(stats.model_ms ?? 0);
    toolMs += Number(stats.tool_ms ?? 0);
    compactedBytes += Number(stats.compacted_bytes ?? 0);
    duplicateResults += Number(stats.duplicate_results ?? 0);
    if (stats.tokens != null) {
      tokens += Number(stats.tokens);
      hasTokens = true;
    }
    if (Number(stats.peak_request_bytes ?? 0) > peakRequestBytes) {
      peakRequestBytes = Number(stats.peak_request_bytes ?? 0);
    }
  }

  return {
    requests,
    requestsMain: Math.max(0, requests - requestsWorker),
    requestsWorker,
    failedRequests,
    tools: toolCalls,
    workerTools,
    toolsFailed: failedTools,
    elapsedMs,
    modelMs,
    toolMs,
    tokens: hasTokens ? tokens : null,
    compactedBytes,
    duplicateResults,
    peakRequestBytes,
    contextTokens,
  };
}

const statsSummary = computed(aggregateStats);

const activeModel = computed(() => {
  const choice = props.sync?.snapshot?.choice;
  return choice ?? null;
});

const modelLabel = computed(() => {
  const choice = activeModel.value;
  const ready = props.sync?.ready;
  const model = choice?.model ?? choice?.id ?? ready?.model ?? "";
  const effort = choice?.effort ?? ready?.effort ?? "";
  if (!model) return "";
  return effort ? `${model} · ${effort}` : String(model);
});

const contextWindow = computed<number | null>(() => {
  const ready = props.sync?.ready;
  const choice = activeModel.value;
  const models = Array.isArray(ready?.models) ? ready.models : [];
  if (choice?.context_window != null) return Number(choice.context_window);
  const match = models.find(
    (item: any) =>
      item?.id === choice?.model ||
      item?.id === choice?.id ||
      item?.id === ready?.model,
  );
  if (match?.context_window != null) return Number(match.context_window);
  return null;
});

const contextPercent = computed(() => {
  const used = statsSummary.value.contextTokens;
  const window = contextWindow.value;
  if (used == null || !window || window <= 0) return 0;
  return Math.min(100, Math.max(0, Math.round((used / window) * 100)));
});

// ---------- compaction ----------

const localCompaction = ref<any | null>(null);
const compactBusy = ref(false);

watch(
  () => props.sync?.ready?.compaction,
  (value) => {
    if (value) localCompaction.value = value;
    else if (!compactBusy.value) localCompaction.value = null;
  },
  { immediate: true, deep: true },
);

const compaction = computed<any>(() => {
  const state = localCompaction.value ?? props.sync?.ready?.compaction;
  if (state && typeof state === "object") return state;
  return { phase: "idle", percent: 0, automatic: false };
});

const compactionPhase = computed<string>(() =>
  String(compaction.value?.phase ?? "idle"),
);
const compactionIdle = computed(() => compactionPhase.value === "idle");
const compactionActive = computed(() =>
  ["preparing", "summarizing", "saving"].includes(compactionPhase.value),
);
const compactionPercent = computed(() => {
  const value = Number(compaction.value?.percent ?? 0);
  return Number.isFinite(value) ? Math.min(100, Math.max(0, value)) : 0;
});

const compactionLabel = computed(() => {
  const map: Record<string, string> = {
    idle: "Idle",
    preparing: "Preparing",
    summarizing: "Summarizing",
    saving: "Saving",
    completed: "Complete",
    failed: "Failed",
    cancelled: "Cancelled",
  };
  return map[compactionPhase.value] ?? titleCase(compactionPhase.value);
});

const compactionTone = computed(() => {
  const phase = compactionPhase.value;
  if (["preparing", "summarizing", "saving"].includes(phase)) return "live";
  if (phase === "failed") return "danger";
  if (phase === "completed") return "live";
  return "muted";
});

async function onCompact() {
  const sid = sessionId.value;
  if (props.view || !sid || compactBusy.value) return;
  const cancelling = compactionActive.value;
  compactBusy.value = true;
  try {
    const reply = checkReply(
      await rpc({
        op: cancelling ? "cancel_compaction" : "compact",
        session: sid,
      } as any),
      cancelling ? "Could not cancel compaction" : "Could not start compaction",
    ) as any;
    if (reply?.state) localCompaction.value = reply.state;
    toast.success(cancelling ? "Cancellation requested" : "Compaction started");
  } catch (error) {
    toast.error(
      errorMessage(
        error,
        cancelling
          ? "Could not cancel compaction"
          : "Could not start compaction",
      ),
    );
  } finally {
    compactBusy.value = false;
  }
}

// ---------- changes ----------

type WriteChange = {
  path: string;
  created: boolean;
  lines: number;
  bytes: number;
  diff: any | null;
  text: string;
  count: number;
};

function collectWrites(rows: any[]): Omit<WriteChange, "count">[] {
  const writes: Omit<WriteChange, "count">[] = [];
  const visit = (preview: any, text: string) => {
    if (!preview) return;
    if (Array.isArray(preview)) {
      for (const item of preview) visit(item, text);
      return;
    }
    if (typeof preview === "string") return;
    if (preview.write && typeof preview.write === "object") {
      const write = preview.write;
      writes.push({
        path: String(write.path ?? ""),
        created: !!write.created,
        lines: Number(write.lines ?? 0),
        bytes: Number(write.bytes ?? 0),
        diff: write.diff ?? null,
        text,
      });
      return;
    }
    if (preview.batch && Array.isArray(preview.batch.files)) {
      for (const file of preview.batch.files) visit(file, text);
    }
  };
  for (const row of rows) {
    visit(row?.preview, typeof row?.text === "string" ? row.text : "");
  }
  return writes;
}

const changedFiles = computed<WriteChange[]>(() => {
  const map = new Map<string, WriteChange>();
  for (const write of collectWrites(details.value)) {
    if (!write.path) continue;
    const previous = map.get(write.path);
    if (previous) map.delete(write.path);
    map.set(write.path, {
      ...write,
      count: (previous?.count ?? 0) + 1,
    });
  }
  return Array.from(map.values()).reverse();
});

const expandedPaths = reactive(new Set<string>());

function toggleChange(path: string) {
  if (expandedPaths.has(path)) expandedPaths.delete(path);
  else expandedPaths.add(path);
}

function fileBase(path: string): string {
  const index = path.lastIndexOf("/");
  return index >= 0 ? path.slice(index + 1) : path;
}

function fileDir(path: string): string {
  const index = path.lastIndexOf("/");
  return index > 0 ? path.slice(0, index) : "";
}

function diffSign(kind: string): string {
  if (kind === "added") return "+";
  if (kind === "removed") return "−";
  return " ";
}

// ---------- lifecycle ----------

watch([activeTab, sessionId], ([tab, sid], [previousTab, previousSid]) => {
  if (sid !== previousSid) {
    treeNodes.value = [];
    treeActive.value = null;
    treeSeq.value = 0;
    treeError.value = "";
    jumpTarget.value = null;
    expandedPaths.clear();
    closeObserve();
  }
  if (
    tab === "tree" &&
    sid &&
    (sid !== previousSid || previousTab !== "tree")
  ) {
    void loadTree();
  }
});

watch(
  () => props.sync?.snapshot?.seq,
  (seq, previous) => {
    if (seq == null || seq === previous) return;
    if (activeTab.value === "tree" && sessionId.value) {
      void loadTree(true);
    }
  },
);

function onGlobalKeydown(event: KeyboardEvent) {
  if (event.key !== "Escape") return;
  if (jumpTarget.value) {
    if (!jumping.value) jumpTarget.value = null;
    return;
  }
  if (observe.open) closeObserve();
}

onMounted(() => {
  window.addEventListener("keydown", onGlobalKeydown);
  clockTimer = window.setInterval(() => {
    nowMs.value = Date.now();
  }, 1000);
});

onBeforeUnmount(() => {
  window.removeEventListener("keydown", onGlobalKeydown);
  if (clockTimer != null) {
    window.clearInterval(clockTimer);
    clockTimer = null;
  }
  disposeObserveSocket();
});
</script>

<template>
  <aside class="inspector" aria-label="Session inspector">
    <nav class="tab-bar" role="tablist" aria-label="Inspector sections">
      <button
        v-for="tab in tabs"
        :key="tab.id"
        type="button"
        class="tab"
        :class="{ active: activeTab === tab.id }"
        role="tab"
        :aria-selected="activeTab === tab.id"
        :aria-controls="`inspector-${tab.id}`"
        @click="activeTab = tab.id"
      >
        <component :is="tab.icon" :size="13" :stroke-width="1.8" />
        <span>{{ tab.label }}</span>
      </button>
    </nav>

    <div v-if="view" class="readonly-strip">
      <Eye :size="11" />
      <span>Read-only device</span>
    </div>

    <div class="panel-body">
      <!-- Agents -->
      <section
        v-if="activeTab === 'agents'"
        id="inspector-agents"
        class="panel-section"
        role="tabpanel"
        aria-label="Agents"
      >
        <div class="section-head">
          <div class="section-title">
            <span>Agents</span>
            <span v-if="agents.length" class="count">{{ agents.length }}</span>
            <span v-if="localParentWaiting" class="parent-wait"
              >Parent waiting</span
            >
          </div>
          <button
            type="button"
            class="icon-btn"
            title="Refresh agents"
            aria-label="Refresh agents"
            :disabled="loadingAgents || !sessionId"
            @click="refreshAgents"
          >
            <RefreshCw :size="13" :class="{ spin: loadingAgents }" />
          </button>
        </div>

        <div v-if="!agents.length" class="empty">
          <Bot :size="24" :stroke-width="1.5" />
          <span>No agents are open in this session.</span>
        </div>

        <div v-else class="stack">
          <article
            v-for="agent in agents"
            :key="agent.name"
            class="agent-card"
            :class="{ running: agent.running }"
          >
            <header class="agent-head">
              <div class="agent-id">
                <span
                  class="status-dot"
                  :class="agentTone(agent)"
                  aria-hidden="true"
                />
                <span class="agent-name" :title="agent.name">{{
                  agent.name
                }}</span>
                <span v-if="agent.profile" class="agent-profile">{{
                  agent.profile
                }}</span>
              </div>
              <span class="badge" :class="agentTone(agent)">{{
                agentState(agent)
              }}</span>
            </header>

            <div
              v-if="
                agent.provider ||
                agent.model ||
                agent.effort ||
                agentContextSummary(agent)
              "
              class="agent-meta"
            >
              <span v-if="agent.provider">{{ agent.provider }}</span>
              <span v-if="agent.model">{{ agent.model }}</span>
              <span v-if="agent.effort">{{ agent.effort }} effort</span>
              <span v-if="agentContextSummary(agent)" class="mono-num">
                {{ agentContextSummary(agent) }}
              </span>
            </div>

            <p v-if="agent.task" class="agent-task" :title="agent.task">
              {{ agent.task }}
            </p>

            <div v-if="showAgentProgress(agent)" class="agent-progress">
              <div class="progress-line">
                <span class="progress-phase">{{
                  phaseLabel(agent.progress?.phase)
                }}</span>
                <span v-if="agentToolSummary(agent)" class="progress-extra">
                  · {{ agentToolSummary(agent) }}
                </span>
                <span class="flex-spacer" />
                <span v-if="agentElapsed(agent)" class="mono-num">
                  {{ agentElapsed(agent) }}
                </span>
              </div>
              <div
                v-if="agentProgressText(agent)"
                class="progress-note"
                :title="agentProgressText(agent)"
              >
                {{ agentProgressText(agent) }}
              </div>
              <div v-if="agent.running" class="activity-bar" aria-hidden="true">
                <span />
              </div>
            </div>

            <div v-if="agent.approval" class="approval">
              <div class="approval-head">
                <AlertTriangle :size="13" />
                <span class="approval-tool">{{ agent.approval.tool }}</span>
                <span v-if="agent.approval.user_only" class="badge warn"
                  >User only</span
                >
              </div>
              <p v-if="agent.approval.summary" class="approval-summary">
                {{ agent.approval.summary }}
              </p>
              <div class="approval-actions">
                <button
                  type="button"
                  class="btn primary"
                  :disabled="
                    view ||
                    isAgentBusy(agent.name, 'approve') ||
                    isAgentBusy(agent.name, 'deny')
                  "
                  @click="approveAgent(agent)"
                >
                  <LoaderCircle
                    v-if="isAgentBusy(agent.name, 'approve')"
                    class="spin"
                    :size="12"
                  />
                  <Check v-else :size="12" />
                  Approve
                </button>
                <button
                  type="button"
                  class="btn"
                  :disabled="
                    view ||
                    isAgentBusy(agent.name, 'approve') ||
                    isAgentBusy(agent.name, 'deny')
                  "
                  @click="denyAgent(agent)"
                >
                  <LoaderCircle
                    v-if="isAgentBusy(agent.name, 'deny')"
                    class="spin"
                    :size="12"
                  />
                  <X v-else :size="12" />
                  Deny
                </button>
              </div>
            </div>

            <div class="agent-actions">
              <button
                type="button"
                class="action-btn"
                title="Observe live preview"
                :disabled="!sessionId"
                @click="openObserve(agent.name)"
              >
                <Eye :size="12" />
                Observe
              </button>
              <span class="flex-spacer" />
              <button
                type="button"
                class="action-btn"
                title="Stop agent"
                :disabled="
                  view || !agent.running || isAgentBusy(agent.name, 'stop')
                "
                @click="stopAgent(agent)"
              >
                <LoaderCircle
                  v-if="isAgentBusy(agent.name, 'stop')"
                  class="spin"
                  :size="12"
                />
                <Square v-else :size="11" />
                Stop
              </button>
              <button
                type="button"
                class="action-btn danger"
                title="Close agent"
                :disabled="view || isAgentBusy(agent.name, 'close')"
                @click="closeAgent(agent)"
              >
                <LoaderCircle
                  v-if="isAgentBusy(agent.name, 'close')"
                  class="spin"
                  :size="12"
                />
                <X v-else :size="12" />
                Close
              </button>
            </div>
          </article>
        </div>
      </section>

      <!-- Tree -->
      <section
        v-else-if="activeTab === 'tree'"
        id="inspector-tree"
        class="panel-section"
        role="tabpanel"
        aria-label="Conversation tree"
      >
        <div class="section-head">
          <div class="section-title">
            <span>Branches</span>
            <span v-if="treeNodes.length" class="count">{{
              treeNodes.length
            }}</span>
            <span v-if="treeSeq" class="head-meta">seq {{ treeSeq }}</span>
          </div>
          <button
            type="button"
            class="icon-btn"
            title="Refresh tree"
            aria-label="Refresh tree"
            :disabled="treeLoading || !sessionId"
            @click="loadTree()"
          >
            <RefreshCw :size="13" :class="{ spin: treeLoading }" />
          </button>
        </div>

        <div v-if="treeError && !treeNodes.length" class="empty">
          <AlertTriangle :size="22" :stroke-width="1.5" />
          <span>{{ treeError }}</span>
          <button type="button" class="btn" @click="loadTree()">Retry</button>
        </div>
        <div v-else-if="treeLoading && !treeNodes.length" class="empty">
          <LoaderCircle class="spin" :size="20" />
          <span>Loading branches…</span>
        </div>
        <div v-else-if="!treeNodes.length" class="empty">
          <GitBranch :size="24" :stroke-width="1.5" />
          <span v-if="!sessionId">Open a session to inspect its branches.</span>
          <span v-else>No branch points yet.</span>
        </div>
        <div v-else class="tree-list">
          <button
            v-for="node in treeNodes"
            :key="node.id"
            type="button"
            class="tree-item"
            :class="{
              active: node.id === treeActive,
              readonly: view && node.id !== treeActive,
            }"
            :style="{ paddingLeft: `${8 + treeDepth(node) * 14}px` }"
            :title="nodeLabel(node)"
            :aria-current="node.id === treeActive ? 'true' : undefined"
            @click="askJump(node)"
          >
            <component
              :is="nodeIcon(node)"
              class="tree-icon"
              :size="12"
              :stroke-width="1.75"
            />
            <span class="tree-label">{{ nodeLabel(node) }}</span>
            <span v-if="node.id === treeActive" class="tree-current"
              >Current</span
            >
          </button>
        </div>
      </section>

      <!-- Stats -->
      <section
        v-else-if="activeTab === 'stats'"
        id="inspector-stats"
        class="panel-section"
        role="tabpanel"
        aria-label="Session statistics"
      >
        <div class="section-head">
          <div class="section-title"><span>Stats</span></div>
        </div>

        <div class="metric-grid">
          <div class="metric">
            <span class="metric-value">{{
              fmtNum(statsSummary.requests)
            }}</span>
            <span class="metric-label">Requests</span>
          </div>
          <div class="metric">
            <span class="metric-value">
              {{
                statsSummary.tokens != null
                  ? fmtTokens(statsSummary.tokens)
                  : "—"
              }}
            </span>
            <span class="metric-label">Tokens</span>
          </div>
          <div class="metric">
            <span class="metric-value">{{ fmtNum(statsSummary.tools) }}</span>
            <span class="metric-label">Tools</span>
          </div>
          <div class="metric">
            <span class="metric-value">{{
              fmtDuration(statsSummary.elapsedMs)
            }}</span>
            <span class="metric-label">Elapsed</span>
          </div>
        </div>

        <div class="card">
          <div class="card-head">
            <div class="card-title"><Cpu :size="12" /> Context</div>
            <span v-if="modelLabel" class="card-meta" :title="modelLabel">{{
              modelLabel
            }}</span>
          </div>
          <template v-if="contextWindow && statsSummary.contextTokens != null">
            <div class="bar" aria-hidden="true">
              <span :style="{ width: `${contextPercent}%` }" />
            </div>
            <div class="context-meta">
              <span class="mono-num">
                {{ fmtNum(statsSummary.contextTokens) }} /
                {{ fmtNum(contextWindow) }}
              </span>
              <span class="mono-num">{{ contextPercent }}%</span>
            </div>
          </template>
          <div v-else class="context-meta">
            <span>
              {{
                statsSummary.contextTokens != null
                  ? `${fmtNum(statsSummary.contextTokens)} tokens used`
                  : "No context usage recorded yet"
              }}
            </span>
          </div>
        </div>

        <div class="card">
          <dl class="stat-list">
            <div class="stat-row">
              <dt>Turns</dt>
              <dd>{{ fmtNum(turns.length) }}</dd>
            </div>
            <div class="stat-row">
              <dt>Model requests</dt>
              <dd>
                {{ fmtNum(statsSummary.requestsMain) }}
                <span v-if="statsSummary.requestsWorker" class="muted-inline">
                  / {{ fmtNum(statsSummary.requestsWorker) }} worker
                </span>
              </dd>
            </div>
            <div class="stat-row">
              <dt>Failed requests</dt>
              <dd :class="{ 'value-danger': statsSummary.failedRequests > 0 }">
                {{ fmtNum(statsSummary.failedRequests) }}
              </dd>
            </div>
            <div v-if="statsSummary.workerTools" class="stat-row">
              <dt>Worker tools</dt>
              <dd>{{ fmtNum(statsSummary.workerTools) }}</dd>
            </div>
            <div class="stat-row">
              <dt>Failed tools</dt>
              <dd :class="{ 'value-danger': statsSummary.toolsFailed > 0 }">
                {{ fmtNum(statsSummary.toolsFailed) }}
              </dd>
            </div>
            <div class="stat-row">
              <dt>Model time</dt>
              <dd>{{ fmtDuration(statsSummary.modelMs) }}</dd>
            </div>
            <div class="stat-row">
              <dt>Tool time</dt>
              <dd>{{ fmtDuration(statsSummary.toolMs) }}</dd>
            </div>
            <div class="stat-row">
              <dt>Peak request</dt>
              <dd>{{ fmtBytes(statsSummary.peakRequestBytes) }}</dd>
            </div>
            <div class="stat-row">
              <dt>Compacted</dt>
              <dd>{{ fmtBytes(statsSummary.compactedBytes) }}</dd>
            </div>
            <div v-if="statsSummary.duplicateResults" class="stat-row">
              <dt>Duplicate results</dt>
              <dd>{{ fmtNum(statsSummary.duplicateResults) }}</dd>
            </div>
          </dl>
        </div>

        <div class="card">
          <div class="card-head">
            <div class="card-title"><Minimize2 :size="12" /> Compaction</div>
            <button
              type="button"
              class="btn"
              :class="{ danger: compactionActive }"
              :disabled="view || compactBusy || !sessionId"
              @click="onCompact"
            >
              <LoaderCircle v-if="compactBusy" class="spin" :size="12" />
              <X v-else-if="compactionActive" :size="12" />
              <Minimize2 v-else :size="12" />
              {{ compactionActive ? "Cancel" : "Compact" }}
            </button>
          </div>

          <template v-if="!compactionIdle">
            <div class="compaction-state">
              <span class="badge" :class="compactionTone">{{
                compactionLabel
              }}</span>
              <span v-if="compaction.automatic" class="badge muted"
                >Automatic</span
              >
              <span class="flex-spacer" />
              <span v-if="compaction.started_at_ms" class="muted-inline">
                {{ fmtAgo(compaction.started_at_ms) }}
              </span>
            </div>
            <div
              v-if="compactionActive || compactionPhase === 'completed'"
              class="bar compaction-bar"
              aria-hidden="true"
            >
              <span
                :style="{
                  width: `${compactionActive ? Math.max(compactionPercent, 6) : compactionPercent}%`,
                }"
              />
            </div>
            <div
              v-if="compactionActive || compactionPercent > 0"
              class="context-meta"
            >
              <span class="mono-num">{{ compactionPercent }}%</span>
            </div>
            <p v-if="compaction.message" class="compaction-message">
              {{ compaction.message }}
            </p>
          </template>
          <p v-else class="hint">
            Summarize older turns to free context space.
          </p>
        </div>
      </section>

      <!-- Changes -->
      <section
        v-else
        id="inspector-changes"
        class="panel-section"
        role="tabpanel"
        aria-label="File changes"
      >
        <div class="section-head">
          <div class="section-title">
            <span>Changes</span>
            <span v-if="changedFiles.length" class="count">{{
              changedFiles.length
            }}</span>
          </div>
        </div>

        <div v-if="!changedFiles.length" class="empty">
          <FileDiff :size="24" :stroke-width="1.5" />
          <span>No file changes in this session yet.</span>
        </div>

        <div v-else class="stack">
          <article
            v-for="file in changedFiles"
            :key="file.path"
            class="change-card"
          >
            <button
              type="button"
              class="change-head"
              :aria-expanded="expandedPaths.has(file.path)"
              :title="file.path"
              @click="toggleChange(file.path)"
            >
              <component
                :is="expandedPaths.has(file.path) ? ChevronDown : ChevronRight"
                class="chev"
                :size="13"
              />
              <FileCode2 class="file-icon" :size="13" />
              <span class="change-path">
                <span class="file-name">{{ fileBase(file.path) }}</span>
                <span v-if="fileDir(file.path)" class="file-dir">
                  {{ fileDir(file.path) }}
                </span>
              </span>
              <span v-if="file.diff?.added" class="change-stat add">
                +{{ file.diff.added }}
              </span>
              <span v-if="file.diff?.removed" class="change-stat del">
                −{{ file.diff.removed }}
              </span>
              <span v-if="file.count > 1" class="badge muted"
                >×{{ file.count }}</span
              >
            </button>

            <div v-if="expandedPaths.has(file.path)" class="change-body">
              <div
                v-if="file.created || file.lines || file.bytes"
                class="change-meta"
              >
                <span v-if="file.created" class="badge live">Created</span>
                <span v-if="file.lines" class="muted-inline"
                  >{{ file.lines }} lines</span
                >
                <span v-if="file.bytes" class="muted-inline">{{
                  fmtBytes(file.bytes)
                }}</span>
              </div>

              <template v-if="file.diff && file.diff.hunks?.length">
                <div v-if="file.diff.truncated" class="diff-note">
                  Preview truncated
                </div>
                <div class="diff-hunks">
                  <template
                    v-for="(hunk, hunkIndex) in file.diff.hunks"
                    :key="hunkIndex"
                  >
                    <div class="diff-hunk-head">
                      @@ -{{ hunk.old_start }} +{{ hunk.new_start }} @@
                    </div>
                    <div
                      v-for="(line, lineIndex) in hunk.lines"
                      :key="lineIndex"
                      class="diff-line"
                      :class="line.kind"
                    >
                      <span class="ln">{{ line.old_line ?? "" }}</span>
                      <span class="ln">{{ line.new_line ?? "" }}</span>
                      <span class="sign">{{ diffSign(line.kind) }}</span>
                      <code class="code">{{ line.text || " " }}</code>
                    </div>
                  </template>
                </div>
              </template>
              <template v-else-if="file.diff">
                <div class="diff-note">
                  {{
                    file.diff.truncated
                      ? "Diff preview truncated"
                      : "No diff hunks"
                  }}
                </div>
                <p v-if="file.text" class="diff-fallback">{{ file.text }}</p>
              </template>
              <p v-else class="diff-fallback">
                {{ file.text || "Diff preview unavailable." }}
              </p>
            </div>
          </article>
        </div>
      </section>
    </div>

    <!-- Observe preview modal -->
    <Teleport to="body">
      <div v-if="observe.open" class="overlay" @mousedown.self="closeObserve">
        <section
          class="modal observe-modal"
          role="dialog"
          aria-modal="true"
          :aria-label="`Observe ${observe.name}`"
        >
          <header class="modal-head">
            <div class="modal-title">
              <span
                class="status-dot"
                :class="observe.status === 'open' ? 'live' : 'muted'"
              />
              <span class="modal-name">{{ observe.name }}</span>
              <span class="modal-sub">Observe</span>
              <span
                class="badge"
                :class="observe.status === 'open' ? 'live' : 'muted'"
              >
                {{ observeStateLabel() }}
              </span>
              <span v-if="observe.snapshot?.seq" class="head-meta">
                seq {{ observe.snapshot.seq }}
              </span>
            </div>
            <button
              type="button"
              class="icon-btn"
              title="Close preview"
              aria-label="Close preview"
              @click="closeObserve"
            >
              <X :size="15" />
            </button>
          </header>

          <div ref="observeBodyRef" class="observe-body">
            <div v-if="observe.error" class="banner error">
              <AlertTriangle :size="14" />
              <span>{{ observe.error }}</span>
              <button
                v-if="observe.status !== 'connecting'"
                type="button"
                class="link-btn"
                @click="connectObserve(observe.name)"
              >
                Retry
              </button>
            </div>

            <div v-if="observe.status === 'connecting'" class="empty small">
              <LoaderCircle class="spin" :size="16" />
              <span>Connecting to agent view…</span>
            </div>

            <template v-else>
              <div
                v-if="observeLastTurn || observe.snapshot?.id"
                class="observe-turn"
              >
                <div v-if="observe.snapshot?.id" class="observe-turn-meta">
                  <span class="muted-inline"
                    >Session {{ observe.snapshot.id }}</span
                  >
                  <span v-if="observeLastTurn?.status" class="badge muted">
                    {{ titleCase(String(observeLastTurn.status)) }}
                  </span>
                </div>
                <p v-if="observeLastTurn?.prompt" class="turn-prompt">
                  {{ observeLastTurn.prompt }}
                </p>
              </div>

              <div
                v-if="!observe.rows.length && observe.status === 'open'"
                class="empty small"
              >
                <span>No activity yet.</span>
              </div>

              <div
                v-for="(row, index) in observe.rows"
                :key="index"
                class="detail-row"
                :class="detailKind(row).type"
              >
                <div class="detail-head">
                  <span class="detail-kind">
                    <component :is="detailIcon(row)" :size="12" />
                    {{ detailKindLabel(row) }}
                  </span>
                  <span v-if="row.elapsed_ms" class="mono-num">
                    {{ fmtDuration(row.elapsed_ms) }}
                  </span>
                </div>
                <pre class="detail-text">{{ row.text }}</pre>
                <div v-if="previewSummary(row.preview)" class="detail-preview">
                  {{ previewSummary(row.preview) }}
                </div>
              </div>
            </template>
          </div>
        </section>
      </div>
    </Teleport>

    <!-- Branch switch confirmation -->
    <Teleport to="body">
      <div v-if="jumpTarget" class="overlay" @mousedown.self="closeConfirm">
        <section
          class="modal confirm-dialog"
          role="dialog"
          aria-modal="true"
          aria-label="Switch branch"
        >
          <header class="confirm-head">
            <GitBranch :size="15" />
            <h2>Switch branch?</h2>
          </header>
          <p class="confirm-text">
            Jump to this point in the conversation tree. The active branch
            changes and any saved draft for that branch is restored.
          </p>
          <div class="confirm-target">
            <span class="badge muted">{{ nodeKindLabel(jumpTarget) }}</span>
            <span class="confirm-label">{{ nodeLabel(jumpTarget) }}</span>
          </div>
          <div class="confirm-actions">
            <button
              type="button"
              class="btn"
              :disabled="jumping"
              @click="closeConfirm"
            >
              Cancel
            </button>
            <button
              type="button"
              class="btn primary"
              :disabled="jumping"
              @click="confirmJump"
            >
              <LoaderCircle v-if="jumping" class="spin" :size="12" />
              <GitBranch v-else :size="12" />
              Switch branch
            </button>
          </div>
        </section>
      </div>
    </Teleport>
  </aside>
</template>

<style scoped>
.inspector {
  width: 100%;
  container-type: inline-size;
  height: 100%;
  min-height: 0;
  box-sizing: border-box;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  background: var(--bg);
  color: var(--fg);
  border-left: 1px solid var(--line);
  font-size: 12px;
  line-height: 1.45;
  -webkit-font-smoothing: antialiased;
}

.inspector *,
.inspector *::before,
.inspector *::after {
  box-sizing: border-box;
}

button {
  font: inherit;
  color: inherit;
  background: transparent;
  border: 0;
  padding: 0;
  cursor: pointer;
}

button:disabled {
  opacity: 0.42;
  cursor: default;
}

.tab-bar {
  flex: 0 0 auto;
  display: flex;
  align-items: stretch;
  gap: 2px;
  padding: 0 6px;
  border-bottom: 1px solid var(--line);
  background: var(--bg);
}

.tab {
  position: relative;
  display: inline-flex;
  align-items: center;
  gap: 5px;
  padding: 10px 7px 9px;
  color: var(--muted);
  font-size: 11.5px;
  font-weight: 550;
  letter-spacing: 0.01em;
  white-space: nowrap;
  transition: color 0.15s ease;
}

@container (max-width: 306px) {
  .tab svg {
    display: none;
  }
  .tab-bar {
    justify-content: space-evenly;
    overflow-x: auto;
  }
  .tab {
    padding-inline: 4px;
  }
}
.tab:hover {
  color: var(--fg);
}

.tab.active {
  color: var(--fg);
}

.tab.active::after {
  content: "";
  position: absolute;
  left: 7px;
  right: 7px;
  bottom: -1px;
  height: 2px;
  border-radius: 1px 1px 0 0;
  background: var(--accent);
}

.readonly-strip {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
  padding: 4px 8px;
  border-bottom: 1px solid var(--line);
  background: var(--soft);
  color: var(--muted);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0.03em;
  text-transform: uppercase;
}

.panel-body {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  overflow-x: hidden;
  padding: 10px 10px 20px;
  scrollbar-width: thin;
  scrollbar-color: var(--line) transparent;
}

.panel-body::-webkit-scrollbar,
.observe-body::-webkit-scrollbar,
.approval-summary::-webkit-scrollbar,
.diff-hunks::-webkit-scrollbar {
  width: 6px;
  height: 6px;
}

.panel-body::-webkit-scrollbar-thumb,
.observe-body::-webkit-scrollbar-thumb,
.approval-summary::-webkit-scrollbar-thumb,
.diff-hunks::-webkit-scrollbar-thumb {
  background: var(--line);
  border-radius: 3px;
}

.panel-section {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.section-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  min-height: 24px;
}

.section-title {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 650;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.count {
  display: inline-flex;
  align-items: center;
  padding: 1px 6px;
  border-radius: 999px;
  background: var(--soft);
  color: var(--muted);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0;
  line-height: 1.35;
}

.head-meta {
  color: var(--muted);
  font-size: 10px;
  font-weight: 500;
  letter-spacing: 0;
  text-transform: none;
  font-variant-numeric: tabular-nums;
}

.parent-wait {
  color: var(--accent);
  font-size: 9.5px;
  font-weight: 600;
  letter-spacing: 0.02em;
  text-transform: none;
}

.icon-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  flex: 0 0 auto;
  border-radius: 5px;
  color: var(--muted);
  transition:
    background 0.15s ease,
    color 0.15s ease;
}

.icon-btn:hover:not(:disabled) {
  background: var(--soft);
  color: var(--fg);
}

.btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 4px;
  padding: 4px 8px;
  border: 1px solid var(--line);
  border-radius: 5px;
  background: transparent;
  color: var(--fg);
  font-size: 11px;
  font-weight: 550;
  line-height: 1.2;
  white-space: nowrap;
  transition:
    background 0.15s ease,
    border-color 0.15s ease,
    color 0.15s ease;
}

.btn:hover:not(:disabled) {
  background: var(--soft);
}

.btn.primary {
  color: var(--accent);
  border-color: color-mix(in srgb, var(--accent) 45%, var(--line));
}

.btn.primary:hover:not(:disabled) {
  background: color-mix(in srgb, var(--accent) 12%, transparent);
}

.btn.danger {
  color: var(--danger);
  border-color: color-mix(in srgb, var(--danger) 40%, var(--line));
}

.btn.danger:hover:not(:disabled) {
  background: color-mix(in srgb, var(--danger) 10%, transparent);
}

.badge {
  display: inline-flex;
  align-items: center;
  flex: 0 0 auto;
  padding: 1px 6px;
  border-radius: 999px;
  background: var(--soft);
  color: var(--muted);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0.01em;
  line-height: 1.35;
  white-space: nowrap;
}

.badge.live {
  color: var(--accent);
  background: color-mix(in srgb, var(--accent) 12%, transparent);
}

.badge.warn {
  color: var(--fg);
  background: var(--soft);
  box-shadow: inset 0 0 0 1px var(--line);
}

.badge.danger {
  color: var(--danger);
  background: color-mix(in srgb, var(--danger) 11%, transparent);
}

.badge.muted {
  color: var(--muted);
  background: var(--soft);
}

.status-dot {
  width: 6px;
  height: 6px;
  flex: 0 0 auto;
  border-radius: 50%;
  background: var(--muted);
  opacity: 0.7;
}

.status-dot.live {
  background: var(--accent);
  opacity: 1;
  box-shadow: 0 0 0 3px color-mix(in srgb, var(--accent) 15%, transparent);
  animation: pulse 2.2s ease-in-out infinite;
}

.status-dot.warn {
  background: var(--fg);
  opacity: 1;
}

.status-dot.muted {
  background: var(--muted);
  opacity: 0.55;
}

.stack {
  display: flex;
  flex-direction: column;
  gap: 7px;
}

.empty {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 8px;
  padding: 30px 16px;
  color: var(--muted);
  text-align: center;
  font-size: 11.5px;
}

.empty svg {
  opacity: 0.55;
}

.empty.small {
  padding: 18px 12px;
  font-size: 11px;
}

.hint {
  margin: 0;
  color: var(--muted);
  font-size: 11px;
}

.muted-inline {
  color: var(--muted);
}

.mono-num {
  font-variant-numeric: tabular-nums;
}

.flex-spacer {
  flex: 1 1 auto;
}

.spin {
  animation: spin 0.9s linear infinite;
}

/* Agents */

.agent-card {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 9px 10px;
  border: 1px solid var(--line);
  border-radius: 7px;
  background: var(--panel);
}

.agent-card.running {
  border-color: color-mix(in srgb, var(--accent) 30%, var(--line));
}

.agent-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  min-width: 0;
}

.agent-id {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}

.agent-name {
  color: var(--fg);
  font-size: 12.5px;
  font-weight: 600;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.agent-profile {
  flex: 0 0 auto;
  padding: 0 5px;
  border-radius: 4px;
  background: var(--soft);
  color: var(--muted);
  font-size: 10px;
  line-height: 1.5;
}

.agent-meta {
  display: flex;
  flex-wrap: wrap;
  gap: 2px 8px;
  color: var(--muted);
  font-size: 10.5px;
}

.agent-task {
  margin: 0;
  color: var(--fg);
  font-size: 11.5px;
  line-height: 1.42;
  overflow-wrap: anywhere;
  display: -webkit-box;
  -webkit-line-clamp: 3;
  -webkit-box-orient: vertical;
  overflow: hidden;
}

.agent-progress {
  display: flex;
  flex-direction: column;
  gap: 3px;
}

.progress-line {
  display: flex;
  align-items: center;
  gap: 4px;
  min-width: 0;
  color: var(--muted);
  font-size: 10.5px;
}

.progress-phase {
  color: var(--fg);
  font-weight: 550;
  white-space: nowrap;
}

.progress-extra {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.progress-note {
  color: var(--muted);
  font-size: 10.5px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.activity-bar {
  height: 2px;
  margin-top: 2px;
  border-radius: 1px;
  background: var(--soft);
  overflow: hidden;
}

.activity-bar span {
  display: block;
  width: 34%;
  height: 100%;
  border-radius: 1px;
  background: var(--accent);
  animation: slide 1.6s ease-in-out infinite;
}

.approval {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 7px 8px;
  border: 1px solid var(--line);
  border-left: 2px solid var(--accent);
  border-radius: 5px;
  background: var(--bg);
}

.approval-head {
  display: flex;
  align-items: center;
  gap: 5px;
  min-width: 0;
  color: var(--fg);
  font-size: 11px;
  font-weight: 600;
}

.approval-head > svg {
  flex: 0 0 auto;
  color: var(--accent);
}

.approval-tool {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.approval-summary {
  margin: 0;
  max-height: 110px;
  overflow: auto;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.45;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.approval-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  padding-top: 2px;
}

.agent-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  margin-top: 1px;
}

.action-btn {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 3px 6px;
  border-radius: 4px;
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 550;
  white-space: nowrap;
  transition:
    background 0.15s ease,
    color 0.15s ease;
}

.action-btn:hover:not(:disabled) {
  background: var(--soft);
  color: var(--fg);
}

.action-btn.danger:hover:not(:disabled) {
  color: var(--danger);
}

/* Tree */

.tree-list {
  display: flex;
  flex-direction: column;
  gap: 1px;
}

.tree-item {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  padding: 5px 8px;
  border-radius: 5px;
  color: var(--fg);
  text-align: left;
  font-size: 11.5px;
  line-height: 1.4;
  transition:
    background 0.14s ease,
    color 0.14s ease;
}

.tree-item:hover {
  background: var(--soft);
}

.tree-item.readonly {
  cursor: default;
}

.tree-item.readonly:hover {
  background: transparent;
}

.tree-item.active {
  background: color-mix(in srgb, var(--accent) 9%, transparent);
  box-shadow: inset 2px 0 0 var(--accent);
}

.tree-icon {
  flex: 0 0 auto;
  color: var(--muted);
}

.tree-item.active .tree-icon {
  color: var(--accent);
}

.tree-label {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.tree-item.active .tree-label {
  font-weight: 600;
}

.tree-current {
  flex: 0 0 auto;
  color: var(--accent);
  font-size: 9.5px;
  font-weight: 650;
  letter-spacing: 0.03em;
  text-transform: uppercase;
}

/* Stats */

.metric-grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 7px;
}

.metric {
  display: flex;
  flex-direction: column;
  gap: 1px;
  min-width: 0;
  padding: 8px 9px;
  border: 1px solid var(--line);
  border-radius: 7px;
  background: var(--panel);
}

.metric-value {
  color: var(--fg);
  font-size: 15px;
  font-weight: 650;
  letter-spacing: -0.02em;
  line-height: 1.25;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.metric-label {
  color: var(--muted);
  font-size: 9.5px;
  font-weight: 600;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.card {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 9px 10px;
  border: 1px solid var(--line);
  border-radius: 7px;
  background: var(--panel);
}

.card-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  min-width: 0;
}

.card-title {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  flex: 0 0 auto;
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 650;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.card-meta {
  min-width: 0;
  color: var(--muted);
  font-size: 10.5px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.bar {
  height: 4px;
  border-radius: 2px;
  background: var(--soft);
  overflow: hidden;
}

.bar > span {
  display: block;
  height: 100%;
  border-radius: 2px;
  background: var(--accent);
  transition: width 0.25s ease;
}

.context-meta {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  color: var(--muted);
  font-size: 10.5px;
}

.stat-list {
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
}

.stat-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 4px 0;
  border-bottom: 1px solid var(--line);
  font-size: 11px;
}

.stat-row:first-child {
  padding-top: 0;
}

.stat-row:last-child {
  padding-bottom: 0;
  border-bottom: 0;
}

.stat-row dt {
  color: var(--muted);
}

.stat-row dd {
  margin: 0;
  color: var(--fg);
  font-weight: 550;
  font-variant-numeric: tabular-nums;
  text-align: right;
}

.value-danger {
  color: var(--danger) !important;
}

.compaction-state {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}

.compaction-bar {
  margin-top: 1px;
}

.compaction-message {
  margin: 0;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.42;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

/* Changes */

.change-card {
  border: 1px solid var(--line);
  border-radius: 7px;
  background: var(--panel);
  overflow: hidden;
}

.change-head {
  display: flex;
  align-items: center;
  gap: 5px;
  width: 100%;
  padding: 7px 8px;
  text-align: left;
  color: var(--fg);
  transition: background 0.15s ease;
}

.change-head:hover {
  background: var(--soft);
}

.chev {
  flex: 0 0 auto;
  color: var(--muted);
}

.file-icon {
  flex: 0 0 auto;
  color: var(--muted);
}

.change-path {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 11.5px;
}

.file-name {
  font-weight: 600;
}

.file-dir {
  margin-left: 5px;
  color: var(--muted);
  font-size: 10px;
}

.change-stat {
  flex: 0 0 auto;
  font-size: 10px;
  font-weight: 650;
  font-variant-numeric: tabular-nums;
}

.change-stat.add {
  color: var(--accent);
}

.change-stat.del {
  color: var(--danger);
}

.change-body {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 0 8px 8px;
}

.change-meta {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 5px 8px;
  font-size: 10.5px;
}

.diff-note {
  color: var(--muted);
  font-size: 10.5px;
  font-style: italic;
}

.diff-hunks {
  border: 1px solid var(--line);
  border-radius: 5px;
  background: var(--bg);
  overflow-x: auto;
  font-size: 10.5px;
}

.diff-hunk-head {
  padding: 3px 8px;
  background: var(--soft);
  color: var(--muted);
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.diff-hunk-head:not(:first-child) {
  border-top: 1px solid var(--line);
}

.diff-line {
  display: flex;
  align-items: flex-start;
  line-height: 1.55;
  min-width: max-content;
}

.diff-line.added {
  background: color-mix(in srgb, var(--accent) 10%, transparent);
}

.diff-line.removed {
  background: color-mix(in srgb, var(--danger) 10%, transparent);
}

.diff-line .ln {
  flex: 0 0 28px;
  padding-right: 4px;
  color: var(--muted);
  opacity: 0.7;
  text-align: right;
  user-select: none;
  font-variant-numeric: tabular-nums;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
}

.diff-line .sign {
  flex: 0 0 14px;
  color: var(--muted);
  text-align: center;
  user-select: none;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
}

.diff-line.added .sign {
  color: var(--accent);
}

.diff-line.removed .sign {
  color: var(--danger);
}

.diff-line .code {
  flex: 1 1 auto;
  padding-right: 8px;
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  white-space: pre;
  color: var(--fg);
}

.diff-fallback {
  margin: 0;
  color: var(--muted);
  font-size: 11px;
  line-height: 1.45;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

/* Overlays and modals */

.overlay {
  position: fixed;
  inset: 0;
  z-index: 100;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 16px;
  background: rgba(0, 0, 0, 0.44);
  backdrop-filter: blur(2px);
}

.modal {
  display: flex;
  flex-direction: column;
  min-width: 0;
  background: var(--panel);
  color: var(--fg);
  border: 1px solid var(--line);
  border-radius: 10px;
  box-shadow: 0 16px 44px rgba(0, 0, 0, 0.28);
  overflow: hidden;
  font-family: inherit;
  font-size: 12px;
  line-height: 1.45;
  -webkit-font-smoothing: antialiased;
}

.modal button {
  font: inherit;
  background: transparent;
  border: 0;
  padding: 0;
  cursor: pointer;
}

.modal button:disabled {
  opacity: 0.42;
  cursor: default;
}

.observe-modal {
  width: min(760px, 100%);
  max-height: min(82vh, 720px);
}

.modal-head {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 10px 12px;
  border-bottom: 1px solid var(--line);
  background: var(--bg);
}

.modal-title {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  flex-wrap: wrap;
}

.modal-name {
  color: var(--fg);
  font-size: 12.5px;
  font-weight: 650;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 220px;
}

.modal-sub {
  color: var(--muted);
  font-size: 11px;
}

.modal .icon-btn {
  color: var(--muted);
}

.modal .icon-btn:hover:not(:disabled) {
  background: var(--soft);
  color: var(--fg);
}

.observe-body {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  scrollbar-width: thin;
  scrollbar-color: var(--line) transparent;
}

.banner.error {
  display: flex;
  align-items: center;
  gap: 7px;
  padding: 7px 9px;
  border: 1px solid color-mix(in srgb, var(--danger) 35%, var(--line));
  border-radius: 6px;
  background: color-mix(in srgb, var(--danger) 8%, transparent);
  color: var(--danger);
  font-size: 11px;
}

.banner.error > span {
  flex: 1 1 auto;
  min-width: 0;
  overflow-wrap: anywhere;
}

.link-btn {
  flex: 0 0 auto;
  color: var(--accent);
  font-size: 11px;
  font-weight: 600;
  text-decoration: underline;
  text-underline-offset: 2px;
}

.observe-turn {
  display: flex;
  flex-direction: column;
  gap: 5px;
  padding: 8px 10px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: var(--bg);
}

.observe-turn-meta {
  display: flex;
  align-items: center;
  gap: 7px;
  font-size: 10.5px;
}

.turn-prompt {
  margin: 0;
  max-height: 96px;
  overflow: auto;
  color: var(--fg);
  font-size: 11.5px;
  line-height: 1.45;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.detail-row {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding-bottom: 10px;
  border-bottom: 1px solid var(--line);
}

.detail-row:last-child {
  padding-bottom: 0;
  border-bottom: 0;
}

.detail-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  color: var(--muted);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0.04em;
  text-transform: uppercase;
}

.detail-kind {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}

.detail-row.call .detail-kind {
  color: var(--accent);
}

.detail-text {
  margin: 0;
  color: var(--fg);
  font-family: inherit;
  font-size: 11.5px;
  line-height: 1.5;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.detail-row.thinking .detail-text {
  color: var(--muted);
  font-style: italic;
}

.detail-row.call .detail-text {
  font-weight: 550;
}

.detail-preview {
  display: inline-flex;
  align-self: flex-start;
  padding: 2px 6px;
  border-radius: 4px;
  background: var(--soft);
  color: var(--muted);
  font-size: 10.5px;
  overflow-wrap: anywhere;
}

.confirm-dialog {
  width: min(370px, 100%);
  padding: 14px;
  gap: 10px;
}

.confirm-head {
  display: flex;
  align-items: center;
  gap: 7px;
  color: var(--fg);
}

.confirm-head > svg {
  color: var(--accent);
}

.confirm-head h2 {
  margin: 0;
  font-size: 13px;
  font-weight: 650;
  letter-spacing: -0.01em;
}

.confirm-text {
  margin: 0;
  color: var(--muted);
  font-size: 11.5px;
  line-height: 1.5;
}

.confirm-target {
  display: flex;
  align-items: flex-start;
  gap: 6px;
  padding: 8px 9px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: var(--bg);
}

.confirm-label {
  flex: 1 1 auto;
  min-width: 0;
  color: var(--fg);
  font-size: 11.5px;
  line-height: 1.45;
  overflow-wrap: anywhere;
  display: -webkit-box;
  -webkit-line-clamp: 3;
  -webkit-box-orient: vertical;
  overflow: hidden;
}

.confirm-actions {
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 7px;
  padding-top: 2px;
}

.modal .btn {
  border: 1px solid var(--line);
  border-radius: 5px;
  padding: 5px 10px;
  background: transparent;
  color: var(--fg);
  font-size: 11.5px;
  font-weight: 550;
  line-height: 1.2;
  cursor: pointer;
}

.modal .btn:hover:not(:disabled) {
  background: var(--soft);
}

.modal .btn.primary {
  color: var(--accent);
  border-color: color-mix(in srgb, var(--accent) 45%, var(--line));
}

.modal .btn.primary:hover:not(:disabled) {
  background: color-mix(in srgb, var(--accent) 12%, transparent);
}

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

@keyframes pulse {
  0%,
  100% {
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--accent) 12%, transparent);
  }
  50% {
    box-shadow: 0 0 0 4px color-mix(in srgb, var(--accent) 4%, transparent);
  }
}

@keyframes slide {
  0% {
    transform: translateX(-110%);
  }
  100% {
    transform: translateX(310%);
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin,
  .status-dot.live,
  .activity-bar span {
    animation: none;
  }
}
</style>
