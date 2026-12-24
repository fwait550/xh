<script setup lang="ts">
import DiffPreview from "./DiffPreview.vue";
import {
  AlertTriangle,
  ChevronDown,
  FilePen,
  FileText,
  LoaderCircle,
  Search,
  Terminal,
  Wrench,
} from "lucide-vue-next";
import { t } from "../i18n";
import {
  isToolFailed,
  isToolRunning,
  isToolStopped,
  type PreviewBlock,
} from "../timeline/details";

defineProps<{
  step: any;
  summary: string;
  duration: string;
  open: boolean;
  loading: boolean;
  hasDetails: boolean;
  inputText: string;
  errorText: string;
  outputText: string;
  blocks: PreviewBlock[];
}>();

const emit = defineEmits<{
  (e: "toggle"): void;
}>();

const toolIconMap: Record<string, any> = {
  file: FileText,
  edit: FilePen,
  terminal: Terminal,
  search: Search,
};

function toolIcon(name: unknown): any {
  const lower = String(name ?? "").toLowerCase();
  if (/shell|bash|exec|terminal|command|run/.test(lower))
    return toolIconMap.terminal;
  if (/edit|write|patch|replace|apply/.test(lower)) return toolIconMap.edit;
  if (/read|file|view|open|cat/.test(lower)) return toolIconMap.file;
  if (/grep|search|find|glob|list|query/.test(lower)) return toolIconMap.search;
  return Wrench;
}
</script>

<template>
  <div class="tool">
    <button
      class="tool-row"
      type="button"
      :aria-expanded="open"
      :title="`${t('Tool')} ${step.name ?? 'call'}`"
      @click="emit('toggle')"
    >
      <component
        :is="toolIcon(step.name)"
        class="tool-icon"
        :size="14"
        aria-hidden="true"
      />
      <span class="tool-name">{{ step.name || "tool" }}</span>
      <span class="tool-arg">
        {{ summary }}
      </span>
      <span
        class="tool-meta"
        :class="{
          failed: isToolFailed(step),
          stopped: isToolStopped(step),
        }"
      >
        <span v-if="isToolFailed(step)" class="tool-failed">
          <AlertTriangle :size="12" aria-hidden="true" />
          {{ t("Failed") }}
        </span>
        <span v-else-if="isToolStopped(step)" class="tool-stopped">
          {{ t("Stopped") }}
        </span>
        <LoaderCircle
          v-if="isToolRunning(step)"
          class="spin"
          :size="12"
          aria-hidden="true"
        />
        <span v-if="duration" class="tool-duration">
          {{ duration }}
        </span>
      </span>
      <ChevronDown
        class="chevron tool-chevron"
        :class="{ open }"
        :size="14"
        aria-hidden="true"
      />
    </button>

    <div v-if="open" class="tool-detail">
      <div
        v-if="loading && !hasDetails && !blocks.length"
        class="detail-loading"
      >
        <LoaderCircle class="spin" :size="14" aria-hidden="true" />
        {{ t("Loading details…") }}
      </div>
      <template v-else>
        <div v-if="inputText" class="detail-block">
          <div class="detail-label">{{ t("Input") }}</div>
          <pre>{{ inputText }}</pre>
        </div>

        <div v-if="errorText" class="detail-block detail-error">
          <div class="detail-label">{{ t("Error") }}</div>
          <pre>{{ errorText }}</pre>
        </div>

        <div v-if="outputText" class="detail-block">
          <div class="detail-label">{{ t("Result") }}</div>
          <pre>{{ outputText }}</pre>
        </div>

        <DiffPreview :blocks="blocks" />

        <div v-if="!hasDetails && !blocks.length" class="detail-empty">
          {{ t("No details available for this tool call.") }}
        </div>
      </template>
    </div>
  </div>
</template>

<style scoped>
.tool + .tool {
  border-top: 1px solid var(--line);
}

.tool-row {
  width: 100%;
  min-width: 0;
  min-height: 36px;
  padding: 7px 12px;
  border: 0;
  border-radius: 0;
  background: transparent;
  color: var(--fg);
  font: inherit;
  font-size: 12.5px;
  line-height: 1.35;
  text-align: left;
  display: flex;
  align-items: center;
  gap: 8px;
  cursor: pointer;
}

.tool-row:hover {
  background: var(--bg-subtle);
}

.tool-icon {
  flex: none;
  color: var(--accent);
  opacity: 0.85;
}

.tool-name {
  flex: none;
  max-width: 36%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--font-mono);
  font-size: 12px;
  font-weight: 600;
  color: var(--fg);
}

.tool-arg {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 11.5px;
}

.tool-meta {
  flex: none;
  margin-left: auto;
  display: inline-flex;
  align-items: center;
  gap: 6px;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 11px;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.tool-meta.failed {
  color: var(--danger);
}

.tool-failed {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  padding: 1px 6px;
  border-radius: 999px;
  background: var(--danger-soft);
  font-family: var(--font-sans);
  font-weight: 600;
}

.tool-meta.failed .tool-duration {
  color: var(--danger);
  opacity: 0.85;
}

.tool-meta.stopped {
  opacity: 0.8;
}

.chevron {
  flex: none;
  color: var(--muted);
  transition: transform 0.15s ease;
}

.chevron.tool-chevron.open {
  transform: rotate(180deg);
}

.tool-detail {
  padding: 11px 13px 13px;
  border-top: 1px solid var(--line);
  background: var(--bg-subtle);
  display: flex;
  flex-direction: column;
  gap: 10px;
  font-size: 12px;
  min-width: 0;
}

.detail-loading,
.detail-empty {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--muted);
  font-size: 12px;
}

.detail-block {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
}

.detail-label {
  color: var(--muted);
  font-size: 10px;
  font-weight: 650;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.detail-block pre {
  margin: 0;
  padding: 9px 11px;
  max-height: 260px;
  overflow: auto;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--fg);
  font-family: var(--font-mono);
  font-size: 11.5px;
  line-height: 1.55;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.detail-error .detail-label {
  color: var(--danger);
}

.detail-error pre {
  border-color: color-mix(in srgb, var(--danger) 35%, var(--line));
  background: var(--danger-soft);
  color: var(--danger);
}

.spin {
  animation: spin 0.9s linear infinite;
}

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

@media (max-width: 640px) {
  .tool-row {
    gap: 6px;
    padding: 7px 10px;
  }

  .tool-name {
    max-width: 42%;
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin {
    animation-duration: 0.01ms !important;
    animation-iteration-count: 1 !important;
  }

  .chevron {
    transition: none;
  }
}
</style>
