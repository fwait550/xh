<script lang="ts">
import { ref } from "vue";
import { t } from "../i18n";
import { errorMessage, fmtTokens } from "../inspector/format";
import {
  rpc,
  type CompactionMarker,
  type CompactionSummaryReply,
} from "../sync";

export type SummaryRequest = {
  op: "compaction_summary";
  session: string;
  id: string;
};

export function createCompactionSummary(
  target: () => { session: string; id: string },
  call: (request: SummaryRequest) => Promise<unknown> = (request) =>
    rpc<unknown>(request),
) {
  const open = ref(false);
  const loading = ref(false);
  const summary = ref<string | null>(null);
  const error = ref("");
  let seq = 0;

  function reset() {
    seq++;
    open.value = false;
    loading.value = false;
    summary.value = null;
    error.value = "";
  }

  async function load(session: string, id: string) {
    const ticket = ++seq;
    loading.value = true;
    error.value = "";
    try {
      const reply = await call({ op: "compaction_summary", session, id });
      if (ticket !== seq) return;
      const current = target();
      if (current.session !== session || current.id !== id) return;
      const value = reply as Partial<CompactionSummaryReply> | null;
      if (
        !value ||
        value.type !== "compaction_summary" ||
        value.session !== session ||
        value.id !== id ||
        typeof value.summary !== "string"
      ) {
        throw new Error(t("Could not load compaction summary"));
      }
      summary.value = value.summary;
    } catch (cause) {
      if (ticket !== seq) return;
      if (error.value === "") {
        error.value = errorMessage(
          cause,
          t("Could not load compaction summary"),
        );
      }
    } finally {
      if (ticket === seq) loading.value = false;
    }
  }

  async function toggle() {
    if (open.value) {
      open.value = false;
      return;
    }
    const { session, id } = target();
    if (!session || !id) return;
    open.value = true;
    if (summary.value === null && !loading.value && !error.value) {
      await load(session, id);
    }
  }

  async function retry() {
    const { session, id } = target();
    if (!session || !id) return;
    open.value = true;
    await load(session, id);
  }

  return { open, loading, summary, error, toggle, retry, reset };
}

export function compactionCoverage(marker: CompactionMarker): string {
  const parts: string[] = [];
  const turns = Number(marker.covered_turns);
  if (Number.isFinite(turns) && turns > 0) {
    parts.push(
      turns === 1 ? t("1 turn") : t("{count} turns", { count: turns }),
    );
  }
  const steps = Number(marker.covered_steps);
  if (Number.isFinite(steps) && steps > 0) {
    parts.push(
      steps === 1 ? t("1 step") : t("{count} steps", { count: steps }),
    );
  }
  return parts.join(" · ");
}

export function compactionTokenEstimate(marker: CompactionMarker): string {
  const value = (input: unknown) => {
    if (typeof input !== "number" && typeof input !== "string") return null;
    const number = Number(input);
    return Number.isFinite(number) && number >= 0 ? number : null;
  };
  const before = value(marker.before_tokens);
  const after = value(marker.after_tokens);
  if (before != null && after != null) {
    const text = t("~{before} → ~{after} tokens", {
      before: fmtTokens(before),
      after: fmtTokens(after),
    });
    const delta = before ? (100 * Math.abs(after - before)) / before : 0;
    const pct = Math.round(delta);
    if (!pct || (pct === 100 && delta !== 100)) return text;
    return `${text} (${after < before ? "−" : "+"}${pct}%)`;
  }
  if (before != null) {
    return t("~{before} tokens before", { before: fmtTokens(before) });
  }
  if (after != null) {
    return t("~{after} tokens after", { after: fmtTokens(after) });
  }
  return "";
}

export function compactionKindLabel(kind: unknown): string {
  switch (kind) {
    case "manual":
      return t("Manual");
    case "auto":
      return t("Automatic");
    case "rolling":
      return t("Rolling");
    case "legacy":
      return t("Legacy");
    default:
      return t("Compaction");
  }
}

export function compactionScrollTarget(input: {
  headTop: number;
  contentBottom: number;
  scrollerTop: number;
  scrollerBottom: number;
  scrollTop: number;
  scrollHeight: number;
  clientHeight: number;
}): number | null {
  const pad = 12;
  if (input.contentBottom <= input.scrollerBottom - pad) return null;
  const shift = input.contentBottom - (input.scrollerBottom - pad);
  const keepHead = Math.max(0, input.headTop - input.scrollerTop - pad);
  const max = Math.max(0, input.scrollHeight - input.clientHeight);
  const target = Math.min(input.scrollTop + Math.min(shift, keepHead), max);
  return Math.max(0, target);
}
</script>

<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, watch } from "vue";
import { ChevronDown, LoaderCircle, RefreshCw } from "lucide-vue-next";

const props = defineProps<{ marker: CompactionMarker; session: string }>();

const rootEl = ref<HTMLElement | null>(null);
const { open, loading, summary, error, toggle, retry, reset } =
  createCompactionSummary(() => ({
    session: props.session,
    id: props.marker.id,
  }));

const kindLabel = computed(() => compactionKindLabel(props.marker.kind));
const coverage = computed(() => compactionCoverage(props.marker));
const tokens = computed(() => compactionTokenEstimate(props.marker));
const panelId = computed(
  () => `compaction-panel-${props.session}-${props.marker.id}`,
);

watch(() => [props.session, props.marker.id, props.marker.turn], reset, {
  flush: "sync",
});

watch(
  () => [open.value, summary.value] as const,
  async ([isOpen, text]) => {
    if (!isOpen || text == null) return;
    await nextTick();
    revealSummary();
  },
  { flush: "post" },
);

onBeforeUnmount(reset);

function revealSummary() {
  const root = rootEl.value;
  const summaryEl = root?.querySelector<HTMLElement>(".compaction-summary");
  const scroller = root?.closest<HTMLElement>(".scroller");
  if (!root || !summaryEl || !scroller) return;
  const head = root.querySelector<HTMLElement>(".compaction-head") ?? root;
  const scrollerRect = scroller.getBoundingClientRect();
  const target = compactionScrollTarget({
    headTop: head.getBoundingClientRect().top,
    contentBottom: summaryEl.getBoundingClientRect().bottom,
    scrollerTop: scrollerRect.top,
    scrollerBottom: scrollerRect.bottom,
    scrollTop: scroller.scrollTop,
    scrollHeight: scroller.scrollHeight,
    clientHeight: scroller.clientHeight,
  });
  if (target != null) scroller.scrollTop = target;
}
</script>

<template>
  <div ref="rootEl" class="compaction">
    <button
      class="compaction-head"
      type="button"
      :aria-expanded="open"
      :aria-controls="panelId"
      @click="toggle"
    >
      <span class="compaction-rule" aria-hidden="true"></span>
      <span class="compaction-label">
        <span class="compaction-title">{{ t("Context compacted") }}</span>
        <span class="compaction-kind">{{ kindLabel }}</span>
        <span v-if="coverage" class="compaction-meta">{{ coverage }}</span>
        <span v-if="tokens" class="compaction-meta compaction-tokens">
          {{ tokens }}
        </span>
        <LoaderCircle
          v-if="loading"
          class="spin compaction-chevron"
          :size="12"
          aria-hidden="true"
        />
        <ChevronDown
          v-else
          class="compaction-chevron"
          :class="{ open }"
          :size="13"
          aria-hidden="true"
        />
      </span>
      <span class="compaction-rule" aria-hidden="true"></span>
    </button>
    <div
      v-if="open"
      :id="panelId"
      class="compaction-panel"
      role="region"
      :aria-label="t('Compaction summary')"
    >
      <div v-if="loading" class="compaction-status" role="status">
        <LoaderCircle class="spin" :size="12" aria-hidden="true" />
        <span>{{ t("Loading summary…") }}</span>
      </div>
      <div
        v-else-if="error"
        class="compaction-status compaction-error"
        role="alert"
      >
        <span class="compaction-error-text">{{ error }}</span>
        <button type="button" class="compaction-retry" @click="retry">
          <RefreshCw :size="11" aria-hidden="true" />
          <span>{{ t("Retry") }}</span>
        </button>
      </div>
      <div v-else-if="summary != null" class="compaction-summary">
        {{ summary }}
      </div>
    </div>
  </div>
</template>

<style scoped>
.compaction {
  min-width: 0;
}

.compaction-head {
  width: 100%;
  display: flex;
  align-items: center;
  gap: 10px;
  margin: 2px 0 0;
  padding: 7px 0;
  border: 0;
  border-radius: 8px;
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 11.5px;
  line-height: 1.4;
  text-align: center;
  cursor: pointer;
}

.compaction-head:hover:not(:disabled) {
  background: transparent;
  border-color: transparent;
}

.compaction-head:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 2px;
}

.compaction-rule {
  flex: 1 1 16px;
  min-width: 8px;
  height: 1px;
  background: var(--line);
}

.compaction-label {
  flex: 0 1 auto;
  min-width: 0;
  display: inline-flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: center;
  gap: 3px 8px;
  padding: 3px 10px;
  border: 1px solid transparent;
  border-radius: 999px;
  transition:
    background 0.15s ease,
    border-color 0.15s ease,
    color 0.15s ease;
}

.compaction-head:hover .compaction-label {
  background: var(--bg-subtle);
  border-color: var(--line);
  color: var(--fg);
}

.compaction-title {
  color: var(--fg-secondary);
  font-weight: 600;
  white-space: nowrap;
}

.compaction-kind {
  padding: 0 5px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--bg-subtle);
  color: var(--muted);
  font-size: 10px;
  letter-spacing: 0.02em;
  white-space: nowrap;
}

.compaction-meta {
  color: var(--muted);
  font-size: 11px;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.compaction-tokens {
  font-family: var(--font-mono);
  font-size: 11px;
}

.compaction-chevron {
  flex: none;
  color: var(--muted);
  transition: transform 0.15s ease;
}

.compaction-chevron.open {
  transform: rotate(180deg);
}

.compaction-panel {
  min-width: 0;
  margin: 2px 0;
  padding: 10px 13px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--bg-subtle);
  color: var(--fg);
  font-size: 13px;
  line-height: 1.6;
}

.compaction-status {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  color: var(--muted);
  font-size: 12px;
}

.compaction-error {
  color: var(--danger);
}

.compaction-error-text {
  min-width: 0;
  overflow-wrap: anywhere;
}

.compaction-retry {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 2px 8px;
  border: 1px solid color-mix(in srgb, var(--danger) 35%, var(--line));
  border-radius: 6px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 11.5px;
  cursor: pointer;
}

.compaction-retry:hover {
  background: var(--surface-hover);
}

.compaction-retry:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 1px;
}

.compaction-summary {
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.spin {
  animation: compaction-spin 0.9s linear infinite;
}

@keyframes compaction-spin {
  to {
    transform: rotate(360deg);
  }
}

@media (max-width: 560px) {
  .compaction-head {
    gap: 6px;
  }

  .compaction-rule {
    flex-basis: 6px;
    min-width: 4px;
  }

  .compaction-label {
    padding: 3px 6px;
    gap: 3px 6px;
  }

  .compaction-meta {
    white-space: normal;
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin {
    animation-duration: 0.01ms !important;
    animation-iteration-count: 1 !important;
  }

  .compaction-chevron,
  .compaction-label {
    transition: none;
  }
}
</style>
