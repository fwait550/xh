<script setup lang="ts">
import { t, label as translate } from "./i18n";
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import {
  Activity,
  AlertTriangle,
  Bot,
  Eye,
  FileDiff,
  GitBranch,
  LoaderCircle,
  RefreshCw,
  X,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import { rpc } from "./sync";
import SessionTree from "./SessionTree.vue";
import InspectorAgentsTab from "./components/InspectorAgentsTab.vue";
import InspectorStatsTab from "./components/InspectorStatsTab.vue";
import InspectorChangesTab from "./components/InspectorChangesTab.vue";
import { checkReply, errorMessage, titleCase } from "./inspector/format";

const props = defineProps<{
  sync: any;
  view: boolean;
  selectedAgent: string;
  closable?: boolean;
}>();

const emit = defineEmits<{
  (e: "draft", value: string): void;
  (e: "agent", name: string): void;
  (e: "close"): void;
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

// ---------- tree ----------

const rawNodes = ref<any[]>([]);
const treeNodes = computed(() => {
  const targets = new Map<string, string>();
  for (const row of details.value) {
    const index = row.kind?.Call ?? row.kind?.call;
    if (index == null) continue;
    try {
      const args = JSON.parse(row.text);
      const target =
        args.command ?? args.path ?? args.pattern ?? args.files?.[0]?.path;
      if (typeof target === "string") {
        targets.set(
          `${row.turn}:t${index}`,
          target.replace(/\s+/g, " ").slice(0, 160),
        );
      }
    } catch {
      // A bounded preview may end in the middle of the arguments.
    }
  }
  return rawNodes.value.map((node) => {
    const target = node.kind === "tool" && targets.get(node.id);
    return target ? { ...node, label: `${node.label} · ${target}` } : node;
  });
});
const treeActive = ref<string | null>(null);
const treeSeq = ref<number>(0);
const treeLoading = ref(false);
let treeReloadPending = false;
const treeError = ref("");
const jumpTarget = ref<any | null>(null);
const jumping = ref(false);

function nodeKindLabel(node: any): string {
  const kind = String(node?.kind ?? "").toLowerCase();
  if (kind === "user") return t("User");
  if (kind === "assistant") return t("Assistant");
  if (kind === "worker") return t("Worker");
  if (kind === "tool") return t("Tool");
  if (kind === "thinking") return t("Thinking");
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
    rawNodes.value = [];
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
      rawNodes.value = Array.isArray(reply.nodes) ? reply.nodes : [];
      treeActive.value = reply.active ?? null;
    } else {
      treeError.value = "Unexpected tree response.";
    }
  } catch (error) {
    const message = errorMessage(error, "Could not load branch tree");
    treeError.value = message;
    if (!silent) toast.error(translate(message));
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
      toast.success(t("Switched branch"));
      await loadTree(true);
    } else if (reply?.type !== "error") {
      toast.success(t("Switched branch"));
      jumpTarget.value = null;
      await loadTree(true);
    }
  } catch (error) {
    toast.error(translate(errorMessage(error, "Could not switch branch")));
  } finally {
    jumping.value = false;
  }
}

// ---------- lifecycle ----------

watch([activeTab, sessionId], ([tab, sid], [previousTab, previousSid]) => {
  if (sid !== previousSid) {
    rawNodes.value = [];
    treeActive.value = null;
    treeSeq.value = 0;
    treeError.value = "";
    jumpTarget.value = null;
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
  }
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
});
</script>

<template>
  <aside class="inspector" :aria-label="t('Session inspector')">
    <div class="tab-header">
      <nav class="tab-bar" role="tablist" :aria-label="t('Inspector sections')">
        <button
          v-for="tab in tabs"
          :key="tab.id"
          type="button"
          class="tab"
          :class="{ active: activeTab === tab.id }"
          role="tab"
          :aria-selected="activeTab === tab.id"
          :aria-controls="`inspector-${tab.id}`"
          :data-tab="tab.id"
          @click="activeTab = tab.id"
        >
          <component :is="tab.icon" :size="13" :stroke-width="1.8" />
          <span>{{ translate(tab.label) }}</span>
        </button>
      </nav>
      <button
        v-if="closable"
        type="button"
        class="drawer-close"
        :aria-label="t('Close')"
        :title="t('Close')"
        @click="emit('close')"
      >
        <X :size="16" />
      </button>
    </div>

    <div v-if="view" class="readonly-strip">
      <Eye :size="11" />
      <span>{{ t("Read-only device") }}</span>
    </div>

    <div class="panel-body">
      <!-- Agents -->
      <InspectorAgentsTab
        v-if="activeTab === 'agents'"
        :sync="sync"
        :view="view"
        :selected-agent="selectedAgent"
        :session-id="sessionId"
        :turns="turns"
        :now-ms="nowMs"
        @agent="emit('agent', $event)"
      />

      <!-- Tree -->
      <section
        v-else-if="activeTab === 'tree'"
        id="inspector-tree"
        class="panel-section"
        role="tabpanel"
        :aria-label="t('Conversation tree')"
      >
        <div class="section-head">
          <div class="section-title">
            <span>{{ t("Conversation tree") }}</span>
            <span v-if="treeNodes.length" class="count">{{
              treeNodes.length
            }}</span>
          </div>
          <button
            type="button"
            class="icon-btn"
            :title="t('Refresh tree')"
            :aria-label="t('Refresh tree')"
            :disabled="treeLoading || !sessionId"
            @click="loadTree()"
          >
            <RefreshCw :size="13" :class="{ spin: treeLoading }" />
          </button>
        </div>

        <div v-if="treeError && !treeNodes.length" class="empty">
          <AlertTriangle :size="22" :stroke-width="1.5" />
          <span>{{ translate(treeError) }}</span>
          <button type="button" class="btn" @click="loadTree()">
            {{ t("Retry") }}
          </button>
        </div>
        <div v-else-if="treeLoading && !treeNodes.length" class="empty">
          <LoaderCircle class="spin" :size="20" />
          <span>{{ t("Loading branches…") }}</span>
        </div>
        <div v-else-if="!treeNodes.length" class="empty">
          <GitBranch :size="24" :stroke-width="1.5" />
          <span v-if="!sessionId">{{
            t("Open a session to inspect its branches.")
          }}</span>
          <span v-else>{{ t("No branch points yet.") }}</span>
        </div>
        <SessionTree
          v-else
          :key="sessionId"
          :nodes="treeNodes"
          :active="treeActive"
          :view="view"
          @jump="askJump"
        />
      </section>

      <!-- Stats -->
      <InspectorStatsTab
        v-else-if="activeTab === 'stats'"
        :sync="sync"
        :view="view"
        :session-id="sessionId"
        :turns="turns"
        :now-ms="nowMs"
      />

      <!-- Changes -->
      <InspectorChangesTab v-else :details="details" :session-id="sessionId" />
    </div>

    <!-- Branch switch confirmation -->
    <Teleport to="body">
      <div v-if="jumpTarget" class="overlay" @mousedown.self="closeConfirm">
        <section
          class="modal confirm-dialog"
          role="dialog"
          aria-modal="true"
          :aria-label="t('Switch branch')"
        >
          <header class="confirm-head">
            <GitBranch :size="15" />
            <h2>{{ t("Switch branch?") }}</h2>
          </header>
          <p class="confirm-text">
            {{
              t(
                "Jump to this point in the conversation tree. The active branch changes and any saved draft for that branch is restored.",
              )
            }}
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
              {{ t("Cancel") }}
            </button>
            <button
              type="button"
              class="btn primary"
              :disabled="jumping"
              @click="confirmJump"
            >
              <LoaderCircle v-if="jumping" class="spin" :size="12" />
              <GitBranch v-else :size="12" />
              {{ t("Switch branch") }}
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
  background: var(--bg-subtle);
  color: var(--fg);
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

.tab-header {
  flex: 0 0 auto;
  height: var(--header-h);
  display: flex;
  align-items: stretch;
  padding: 0 8px;
  border-bottom: 1px solid var(--line);
  background: var(--bg-subtle);
  min-width: 0;
}

.tab-bar {
  flex: 1 1 auto;
  min-width: 0;
  display: flex;
  align-items: stretch;
  gap: 2px;
  overflow-x: auto;
  scrollbar-width: none;
}

.tab-bar::-webkit-scrollbar {
  display: none;
}

.tab {
  position: relative;
  display: inline-flex;
  align-items: center;
  gap: 5px;
  padding: 0 7px;
  border-radius: 0;
  color: var(--muted);
  font-size: 12px;
  font-weight: 560;
  letter-spacing: -0.005em;
  white-space: nowrap;
  transition: color 0.15s ease;
}

.drawer-close {
  margin-left: 4px;
  align-self: center;
  width: 30px;
  height: 30px;
  border-radius: 7px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--muted);
  flex: none;
}

.drawer-close:hover {
  background: var(--surface-hover);
  color: var(--fg);
}

@container (max-width: 350px) {
  .tab svg {
    display: none;
  }
  .tab {
    padding-inline: 6px;
  }
}

.tab:hover {
  background: transparent;
  color: var(--fg);
}

.tab.active {
  color: var(--fg);
  font-weight: 620;
}

.tab.active::after {
  content: "";
  position: absolute;
  left: 6px;
  right: 6px;
  bottom: -1px;
  height: 2px;
  border-radius: 2px 2px 0 0;
  background: var(--accent);
}

.readonly-strip {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 5px;
  padding: 5px 8px;
  border-bottom: 1px solid var(--line);
  background: var(--soft);
  color: var(--accent);
  font-size: 10.5px;
  font-weight: 620;
  letter-spacing: 0.03em;
  text-transform: uppercase;
}

.panel-body {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  overflow-x: hidden;
  padding: 12px 12px 22px;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.panel-body::-webkit-scrollbar {
  width: 6px;
  height: 6px;
}

.panel-body::-webkit-scrollbar-thumb {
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

.badge.muted {
  color: var(--muted);
  background: var(--soft);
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

.spin {
  animation: spin 0.9s linear infinite;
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
  background: var(--surface);
  color: var(--fg);
  border: 1px solid var(--line);
  border-radius: 14px;
  box-shadow: var(--shadow-lg);
  overflow: hidden;
  font-family: inherit;
  font-size: 12.5px;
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

@media (prefers-reduced-motion: reduce) {
  .spin {
    animation: none;
  }
}
</style>
