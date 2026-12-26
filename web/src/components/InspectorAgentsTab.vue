<script setup lang="ts">
import { computed, reactive, ref, watch } from "vue";
import {
  AlertTriangle,
  Check,
  LoaderCircle,
  RefreshCw,
  Square,
  X,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import { t, label as translate } from "../i18n";
import { rpc } from "../sync";
import {
  checkReply,
  errorMessage,
  fmtDuration,
  fmtTokens,
  titleCase,
} from "../inspector/format";
import {
  agentDisplayName,
  agentElapsedMs,
  agentPhaseLabelKey,
  agentStateView,
  canMessageAgent,
  isAgentArchived,
  mainAgentState,
  mainAgentTurn,
  type AgentStateView,
} from "../inspector/agents";

const props = defineProps<{
  sync: any;
  view: boolean;
  selectedAgent: string;
  sessionId: string;
  turns: any[];
  nowMs: number;
}>();

const emit = defineEmits<{
  (e: "agent", name: string): void;
}>();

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

const mainAgent = computed(() => {
  const list = Array.isArray(props.turns) ? props.turns : [];
  const active = mainAgentTurn(list);
  const ready = props.sync?.ready ?? {};
  const view = mainAgentState(list, props.sync?.mainStartedAtMs, props.nowMs);
  const state =
    view.key === "queued"
      ? `${t("Queued")} ${view.queued}`
      : view.key === "steering"
        ? `${t("Steering")} ${view.steering}`
        : translate(view.labelKey);
  return {
    running: view.running,
    queued: view.queued,
    state,
    tone: view.tone,
    elapsed: view.elapsedMs == null ? "" : fmtDuration(view.elapsedMs),
    elapsedMs: view.elapsedMs,
    task: active?.prompt
      ? active?.agent
        ? `@${active.agent} · ${String(active.prompt).trim()}`
        : String(active.prompt)
            .trim()
            .replace(/^\/agent (\S+) /, "@$1 · ")
      : "",
    model: ready.model ?? "",
    effort: ready.effort ?? "",
    provider: ready.provider ?? "",
  };
});

function selectAgent(name: string) {
  emit("agent", name);
}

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
  const sid = props.sessionId;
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
    toast.error(translate(errorMessage(error, failure)));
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
  if (!approval || !canMessageAgent(agent)) return;
  return sendAgentAction(
    { approve: { name: agent.name, id: approval.id } },
    `${agent.name}:approve`,
    t("Approved {tool}", { tool: approval.tool }),
  );
}

function denyAgent(agent: any) {
  const approval = agent.approval;
  if (!approval || !canMessageAgent(agent)) return;
  return sendAgentAction(
    { deny: { name: agent.name, id: approval.id } },
    `${agent.name}:deny`,
    t("Denied {tool}", { tool: approval.tool }),
  );
}

function stopAgent(agent: any) {
  if (!canMessageAgent(agent)) return;
  return sendAgentAction(
    { stop: agent.name },
    `${agent.name}:stop`,
    t("Stop requested for {name}", { name: agentDisplayName(agent) }),
  );
}

function closeAgent(agent: any) {
  if (!canMessageAgent(agent)) return;
  return sendAgentAction(
    { close: agent.name },
    `${agent.name}:close`,
    t("Closed {name}", { name: agentDisplayName(agent) }),
  );
}

function phaseLabel(phase?: string | null): string {
  if (!phase) return "";
  const key = agentPhaseLabelKey(phase);
  return key ? translate(key) : titleCase(String(phase));
}

function agentStateText(agent: any, view: AgentStateView): string {
  if (view.key === "queued" && (agent.queued ?? 0) > 0) {
    return `${t("Queued")} ${agent.queued}`;
  }
  return translate(view.labelKey);
}

function agentProgressText(agent: any): string {
  const progress = agent?.progress;
  if (!progress) return "";
  if (progress.note) return String(progress.note);
  if (progress.waiting_reason)
    return titleCase(String(progress.waiting_reason));
  const tool = progress.current_tool ?? progress.last_tool;
  if (tool?.name) {
    return progress.current_tool
      ? t("Running {name}", { name: tool.name })
      : t("Last {name}", { name: tool.name });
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
  let text = t("{done}/{total} tools", { done: finished, total: started });
  if (failed) text += ` · ${t("{count} failed", { count: failed })}`;
  return text;
}

function agentContextSummary(agent: any): string {
  const progress = agent?.progress;
  if (!progress || progress.context_tokens == null) return "";
  if (agent.context_window) {
    return `${fmtTokens(progress.context_tokens)} / ${fmtTokens(agent.context_window)}`;
  }
  return t("{count} ctx", { count: fmtTokens(progress.context_tokens) });
}

const agentCards = computed(() => {
  const now = props.nowMs;
  return agents.value.map((agent: any) => {
    const archived = isAgentArchived(agent);
    const view = agentStateView(agent);
    const state = agentStateText(agent, view);
    const elapsedMs = agentElapsedMs(agent, now);
    const elapsed = elapsedMs == null ? "" : fmtDuration(elapsedMs);
    const progress = agent?.progress;
    const progressText = agentProgressText(agent);
    const toolSummary = agentToolSummary(agent);
    const contextSummary = agentContextSummary(agent);
    const waiting =
      !!agent?.approval || progress?.phase === "waiting_for_approval";
    const rawPhase = archived ? "" : phaseLabel(progress?.phase);
    const phase = rawPhase && rawPhase !== state ? rawPhase : "";
    return {
      agent,
      archived,
      name: agentDisplayName(agent),
      view,
      state,
      showState: !archived || view.key !== "archived",
      tone: view.tone,
      elapsed,
      phase,
      progressText,
      toolSummary,
      contextSummary,
      showProgress: !!(
        agent.running ||
        waiting ||
        phase ||
        progressText ||
        toolSummary ||
        elapsed
      ),
      showProgressLine: !!(phase || toolSummary || elapsed),
    };
  });
});
</script>

<template>
  <section
    id="inspector-agents"
    class="panel-section"
    role="tabpanel"
    :aria-label="t('Agents')"
  >
    <div class="section-head">
      <div class="section-title">
        <span>{{ t("Agents") }}</span>
        <span class="count">{{ agents.length + 1 }}</span>
        <span v-if="localParentWaiting" class="parent-wait">{{
          t("Parent waiting")
        }}</span>
      </div>
      <button
        type="button"
        class="icon-btn"
        :title="t('Refresh agents')"
        :aria-label="t('Refresh agents')"
        :disabled="loadingAgents || !sessionId"
        @click="refreshAgents"
      >
        <RefreshCw :size="13" :class="{ spin: loadingAgents }" />
      </button>
    </div>

    <div class="stack">
      <article
        class="agent-card selectable"
        :class="{
          running: mainAgent.running,
          selected: selectedAgent === '',
        }"
        @click="selectAgent('')"
      >
        <button
          type="button"
          class="agent-select"
          data-agent=""
          :aria-pressed="selectedAgent === ''"
          @click.stop="selectAgent('')"
        >
          <span class="agent-id">
            <span
              class="status-dot"
              :class="mainAgent.running ? 'live' : mainAgent.tone"
              aria-hidden="true"
            />
            <span class="agent-name">{{ t("Main agent") }}</span>
          </span>
          <span class="badge" :class="mainAgent.tone">{{
            mainAgent.state
          }}</span>
        </button>
        <div
          v-if="
            mainAgent.model ||
            mainAgent.effort ||
            mainAgent.provider ||
            mainAgent.elapsed
          "
          class="agent-meta"
        >
          <span v-if="mainAgent.provider">{{ mainAgent.provider }}</span>
          <span v-if="mainAgent.model">{{ mainAgent.model }}</span>
          <span v-if="mainAgent.effort">
            {{ t("Effort") }} {{ mainAgent.effort }}
          </span>
          <span v-if="mainAgent.elapsed" class="mono-num">{{
            mainAgent.elapsed
          }}</span>
        </div>
        <p v-if="mainAgent.task" class="agent-task" :title="mainAgent.task">
          {{ mainAgent.task }}
        </p>
      </article>

      <article
        v-for="card in agentCards"
        :key="card.agent.name"
        class="agent-card selectable"
        :class="{
          running: card.agent.running,
          archived: card.archived,
          selected: selectedAgent === card.agent.name,
        }"
        @click="selectAgent(card.agent.name)"
      >
        <button
          type="button"
          class="agent-select"
          :data-agent="card.agent.name"
          :aria-pressed="selectedAgent === card.agent.name"
          @click.stop="selectAgent(card.agent.name)"
        >
          <span class="agent-id">
            <span class="status-dot" :class="card.tone" aria-hidden="true" />
            <span class="agent-name" :title="card.agent.name">{{
              card.name
            }}</span>
            <span v-if="card.archived" class="badge muted">{{
              t("Archived")
            }}</span>
            <span v-if="card.agent.profile" class="agent-profile">{{
              card.agent.profile
            }}</span>
          </span>
          <span v-if="card.showState" class="badge" :class="card.tone">{{
            card.state
          }}</span>
        </button>

        <div
          v-if="
            card.agent.provider ||
            card.agent.model ||
            card.agent.effort ||
            card.contextSummary
          "
          class="agent-meta"
        >
          <span v-if="card.agent.provider">{{ card.agent.provider }}</span>
          <span v-if="card.agent.model">{{ card.agent.model }}</span>
          <span v-if="card.agent.effort">
            {{ t("Effort") }} {{ card.agent.effort }}
          </span>
          <span v-if="card.contextSummary" class="mono-num">
            {{ card.contextSummary }}
          </span>
        </div>

        <p v-if="card.agent.task" class="agent-task" :title="card.agent.task">
          {{ card.agent.task }}
        </p>

        <div v-if="card.showProgress" class="agent-progress">
          <div v-if="card.showProgressLine" class="progress-line">
            <span v-if="card.phase" class="progress-phase">{{
              card.phase
            }}</span>
            <span v-if="card.toolSummary" class="progress-extra">
              {{ card.toolSummary }}
            </span>
            <span class="flex-spacer" />
            <span v-if="card.elapsed" class="mono-num">
              {{ card.elapsed }}
            </span>
          </div>
          <div
            v-if="card.progressText"
            class="progress-note"
            :title="card.progressText"
          >
            {{ card.progressText }}
          </div>
          <div
            v-if="card.agent.running"
            class="activity-bar"
            aria-hidden="true"
          >
            <span />
          </div>
        </div>

        <div
          v-if="card.agent.approval && !card.archived"
          class="approval"
          @click.stop
        >
          <div class="approval-head">
            <AlertTriangle :size="13" />
            <span class="approval-tool">{{ card.agent.approval.tool }}</span>
            <span v-if="card.agent.approval.user_only" class="badge warn">{{
              t("User only")
            }}</span>
          </div>
          <p v-if="card.agent.approval.summary" class="approval-summary">
            {{ card.agent.approval.summary }}
          </p>
          <div class="approval-actions">
            <button
              type="button"
              class="btn primary"
              :disabled="
                view ||
                isAgentBusy(card.agent.name, 'approve') ||
                isAgentBusy(card.agent.name, 'deny')
              "
              @click="approveAgent(card.agent)"
            >
              <LoaderCircle
                v-if="isAgentBusy(card.agent.name, 'approve')"
                class="spin"
                :size="12"
              />
              <Check v-else :size="12" />
              {{ t("Approve") }}
            </button>
            <button
              type="button"
              class="btn"
              :disabled="
                view ||
                isAgentBusy(card.agent.name, 'approve') ||
                isAgentBusy(card.agent.name, 'deny')
              "
              @click="denyAgent(card.agent)"
            >
              <LoaderCircle
                v-if="isAgentBusy(card.agent.name, 'deny')"
                class="spin"
                :size="12"
              />
              <X v-else :size="12" />
              {{ t("Deny") }}
            </button>
          </div>
        </div>

        <div v-if="!card.archived" class="agent-actions" @click.stop>
          <span class="flex-spacer" />
          <button
            v-if="card.agent.running"
            type="button"
            class="action-btn"
            :title="t('Stop agent')"
            :disabled="view || isAgentBusy(card.agent.name, 'stop')"
            @click="stopAgent(card.agent)"
          >
            <LoaderCircle
              v-if="isAgentBusy(card.agent.name, 'stop')"
              class="spin"
              :size="12"
            />
            <Square v-else :size="11" />
            {{ t("Stop") }}
          </button>
          <button
            type="button"
            class="action-btn danger"
            :title="t('Close agent')"
            :disabled="view || isAgentBusy(card.agent.name, 'close')"
            @click="closeAgent(card.agent)"
          >
            <LoaderCircle
              v-if="isAgentBusy(card.agent.name, 'close')"
              class="spin"
              :size="12"
            />
            <X v-else :size="12" />
            {{ t("Close") }}
          </button>
        </div>
      </article>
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

.mono-num {
  font-variant-numeric: tabular-nums;
}

.flex-spacer {
  flex: 1 1 auto;
}

.spin {
  animation: spin 0.9s linear infinite;
}

.agent-card {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 10px 11px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
  transition:
    border-color 0.14s ease,
    background-color 0.14s ease,
    box-shadow 0.14s ease;
}

.agent-card.selectable {
  cursor: pointer;
}

.agent-card.selectable:hover:not(.selected) {
  border-color: var(--line-strong);
}

.agent-card.running {
  border-color: color-mix(in srgb, var(--accent) 30%, var(--line));
}

.agent-card.selected {
  border-color: color-mix(in srgb, var(--accent) 46%, var(--line));
  background: color-mix(in srgb, var(--accent) 4%, var(--surface));
  box-shadow:
    inset 3px 0 0 var(--accent),
    var(--shadow-xs);
}

.agent-select {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  width: 100%;
  min-height: 24px;
  padding: 0;
  border: 0;
  background: transparent;
  color: inherit;
  font: inherit;
  text-align: left;
  cursor: pointer;
  border-radius: 4px;
}

.agent-select:hover {
  background: transparent;
}

.agent-select:focus-visible {
  outline: 1px solid var(--accent);
  outline-offset: 2px;
}

.agent-id {
  display: flex;
  align-items: center;
  gap: 7px;
  min-width: 0;
}

.agent-name {
  color: var(--fg);
  font-size: 12.5px;
  font-weight: 620;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.agent-select[aria-pressed="true"] .agent-name {
  color: var(--accent);
}

.agent-profile {
  flex: 0 0 auto;
  padding: 1px 6px;
  border-radius: 5px;
  background: var(--panel);
  border: 1px solid var(--line);
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 10px;
  line-height: 1.4;
}

.agent-meta {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 2px 6px;
  min-width: 0;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 10.5px;
  line-height: 1.4;
}

.agent-meta > span:not(:last-child)::after {
  content: "·";
  margin-left: 6px;
  opacity: 0.55;
}

.agent-task {
  margin: 0;
  color: var(--fg-secondary);
  font-size: 11.5px;
  line-height: 1.45;
  overflow-wrap: anywhere;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
}

@media (pointer: coarse) {
  .agent-select {
    min-height: 32px;
  }
  .agent-actions .action-btn,
  .approval-actions .action-btn {
    padding: 6px 8px;
  }
}

@container (max-width: 260px) {
  .agent-card {
    padding: 6px;
  }
  .agent-actions {
    gap: 0;
  }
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

.approval-summary::-webkit-scrollbar {
  width: 6px;
  height: 6px;
}

.approval-summary::-webkit-scrollbar-thumb {
  background: var(--line);
  border-radius: 3px;
}

.approval-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  padding-top: 2px;
}

.agent-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 2px;
  min-width: 0;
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
