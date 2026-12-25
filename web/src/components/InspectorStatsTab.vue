<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { Cpu, LoaderCircle, Minimize2, X } from "lucide-vue-next";
import { toast } from "vue-sonner";
import { t, label as translate } from "../i18n";
import { rpc } from "../sync";
import {
  checkReply,
  errorMessage,
  fmtAgo,
  fmtBytes,
  fmtDuration,
  fmtNum,
  fmtTokens,
  titleCase,
} from "../inspector/format";

const props = defineProps<{
  sync: any;
  view: boolean;
  sessionId: string;
  turns: any[];
  nowMs: number;
}>();

function aggregateStats() {
  const list = props.turns;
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
  const provider = choice?.provider ?? ready?.provider ?? "";
  const model = choice?.model ?? choice?.id ?? ready?.model ?? "";
  const effort = choice?.effort ?? ready?.effort ?? "";
  if (!model) return "";
  const base = provider ? `[${provider}] ${model}` : String(model);
  return effort ? `${base} · ${effort}` : base;
});

const contextWindow = computed<number | null>(() => {
  const ready = props.sync?.ready;
  const choice = activeModel.value;
  const models = Array.isArray(ready?.models) ? ready.models : [];
  if (choice?.context_window != null) return Number(choice.context_window);
  const provider = choice?.provider ?? ready?.provider ?? "";
  const modelId = choice?.model ?? choice?.id ?? ready?.model;
  const match =
    models.find(
      (item: any) =>
        item?.id === modelId &&
        (!item?.provider || !provider || item.provider === provider),
    ) ?? models.find((item: any) => item?.id === modelId);
  if (match?.context_window != null) return Number(match.context_window);
  return null;
});

const contextPercent = computed(() => {
  const used = statsSummary.value.contextTokens;
  const window = contextWindow.value;
  if (used == null || !window || window <= 0) return 0;
  return Math.min(100, Math.max(0, Math.round((used / window) * 100)));
});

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
  const sid = props.sessionId;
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
    toast.success(
      cancelling ? t("Cancellation requested") : t("Compaction started"),
    );
  } catch (error) {
    toast.error(
      errorMessage(
        error,
        cancelling
          ? t("Could not cancel compaction")
          : t("Could not start compaction"),
      ),
    );
  } finally {
    compactBusy.value = false;
  }
}
</script>

<template>
  <section
    id="inspector-stats"
    class="panel-section"
    role="tabpanel"
    :aria-label="t('Session statistics')"
  >
    <div class="section-head">
      <div class="section-title">
        <span>{{ t("Stats") }}</span>
      </div>
    </div>

    <div class="metric-grid">
      <div class="metric">
        <span class="metric-value">{{ fmtNum(statsSummary.requests) }}</span>
        <span class="metric-label">{{ t("Requests") }}</span>
      </div>
      <div class="metric">
        <span class="metric-value">
          {{
            statsSummary.tokens != null ? fmtTokens(statsSummary.tokens) : "—"
          }}
        </span>
        <span class="metric-label">{{ t("Tokens") }}</span>
      </div>
      <div class="metric">
        <span class="metric-value">{{ fmtNum(statsSummary.tools) }}</span>
        <span class="metric-label">{{ t("Tools") }}</span>
      </div>
      <div class="metric">
        <span class="metric-value">{{
          fmtDuration(statsSummary.elapsedMs)
        }}</span>
        <span class="metric-label">{{ t("Elapsed") }}</span>
      </div>
    </div>

    <div class="card">
      <div class="card-head">
        <div class="card-title"><Cpu :size="12" /> {{ t("Context") }}</div>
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
              ? t("{count} tokens used", {
                  count: fmtNum(statsSummary.contextTokens),
                })
              : t("No context usage recorded yet")
          }}
        </span>
      </div>
    </div>

    <div class="card">
      <dl class="stat-list">
        <div class="stat-row">
          <dt>{{ t("Turns") }}</dt>
          <dd>{{ fmtNum(turns.length) }}</dd>
        </div>
        <div class="stat-row">
          <dt>{{ t("Model requests") }}</dt>
          <dd>
            {{ fmtNum(statsSummary.requestsMain) }}
            <span v-if="statsSummary.requestsWorker" class="muted-inline">
              / {{ fmtNum(statsSummary.requestsWorker) }} worker
            </span>
          </dd>
        </div>
        <div class="stat-row">
          <dt>{{ t("Failed requests") }}</dt>
          <dd :class="{ 'value-danger': statsSummary.failedRequests > 0 }">
            {{ fmtNum(statsSummary.failedRequests) }}
          </dd>
        </div>
        <div v-if="statsSummary.workerTools" class="stat-row">
          <dt>{{ t("Worker tools") }}</dt>
          <dd>{{ fmtNum(statsSummary.workerTools) }}</dd>
        </div>
        <div class="stat-row">
          <dt>{{ t("Failed tools") }}</dt>
          <dd :class="{ 'value-danger': statsSummary.toolsFailed > 0 }">
            {{ fmtNum(statsSummary.toolsFailed) }}
          </dd>
        </div>
        <div class="stat-row">
          <dt>{{ t("Model time") }}</dt>
          <dd>{{ fmtDuration(statsSummary.modelMs) }}</dd>
        </div>
        <div class="stat-row">
          <dt>{{ t("Tool time") }}</dt>
          <dd>{{ fmtDuration(statsSummary.toolMs) }}</dd>
        </div>
        <div class="stat-row">
          <dt>{{ t("Peak request") }}</dt>
          <dd>{{ fmtBytes(statsSummary.peakRequestBytes) }}</dd>
        </div>
        <div class="stat-row">
          <dt>{{ t("Compacted") }}</dt>
          <dd>{{ fmtBytes(statsSummary.compactedBytes) }}</dd>
        </div>
        <div v-if="statsSummary.duplicateResults" class="stat-row">
          <dt>{{ t("Duplicate results") }}</dt>
          <dd>{{ fmtNum(statsSummary.duplicateResults) }}</dd>
        </div>
      </dl>
    </div>

    <div class="card">
      <div class="card-head">
        <div class="card-title">
          <Minimize2 :size="12" /> {{ t("Compaction") }}
        </div>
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
          {{ compactionActive ? t("Cancel") : t("Compact") }}
        </button>
      </div>

      <template v-if="!compactionIdle">
        <div class="compaction-state">
          <span class="badge" :class="compactionTone">{{
            translate(compactionLabel)
          }}</span>
          <span v-if="compaction.automatic" class="badge muted">{{
            t("Automatic")
          }}</span>
          <span class="flex-spacer" />
          <span v-if="compaction.started_at_ms" class="muted-inline">
            {{ fmtAgo(compaction.started_at_ms, nowMs) }}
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
        {{ t("Summarize older turns to free context space.") }}
      </p>
    </div>
  </section>
</template>

<style scoped>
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

.panel-section {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.section-head {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 4px 8px;
  min-width: 0;
  min-height: 24px;
}

.section-title {
  display: flex;
  flex: 1 1 auto;
  align-items: center;
  gap: 6px;
  min-width: 0;
  max-width: 100%;
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 650;
  letter-spacing: 0.06em;
  text-transform: uppercase;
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

.badge.danger {
  color: var(--danger);
  background: color-mix(in srgb, var(--danger) 11%, transparent);
}

.badge.muted {
  color: var(--muted);
  background: var(--soft);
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

.metric-grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 8px;
}

.metric {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
  padding: 10px 11px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
}

.metric-value {
  color: var(--fg);
  font-size: 16px;
  font-weight: 680;
  letter-spacing: -0.02em;
  line-height: 1.25;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.metric-label {
  color: var(--muted);
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0.05em;
  text-transform: uppercase;
}

.card {
  display: flex;
  flex-direction: column;
  gap: 7px;
  padding: 11px 12px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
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

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin {
    animation: none;
  }
}
</style>
