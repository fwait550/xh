<script setup lang="ts">
import { Brain, ChevronRight, LoaderCircle } from "lucide-vue-next";
import { t } from "../i18n";
import {
  formatDuration,
  thinkingPreview,
  type NormalDetail,
} from "../timeline/details";

defineProps<{
  detail: NormalDetail;
  active: boolean;
  open: boolean;
}>();

const emit = defineEmits<{
  (e: "toggle"): void;
}>();
</script>

<template>
  <div class="thinking" :class="{ active }">
    <button
      class="thinking-head"
      type="button"
      :aria-expanded="open"
      @click="emit('toggle')"
    >
      <Brain :size="14" aria-hidden="true" />
      <span class="thinking-label">
        {{ active ? t("Thinking") : t("Thought") }}
      </span>
      <span class="thinking-preview">
        {{ thinkingPreview(detail, active) }}
      </span>
      <LoaderCircle v-if="active" class="spin" :size="13" aria-hidden="true" />
      <span v-else-if="formatDuration(detail.durationMs)" class="thinking-time">
        {{ formatDuration(detail.durationMs) }}
      </span>
      <ChevronRight
        class="chevron"
        :class="{ open }"
        :size="14"
        aria-hidden="true"
      />
    </button>
    <div v-if="open" class="thinking-body">
      {{ detail.thinking || "…" }}
    </div>
  </div>
</template>

<style scoped>
.thinking {
  min-width: 0;
}

.thinking-head {
  width: 100%;
  padding: 5px 9px;
  border: 1px solid transparent;
  border-radius: 8px;
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 12.5px;
  text-align: left;
  display: flex;
  align-items: center;
  gap: 7px;
  cursor: pointer;
}

.thinking-head:hover {
  background: var(--bg-subtle);
  border-color: var(--line);
  color: var(--fg);
}

.thinking.active .thinking-head > svg:first-child {
  color: var(--accent);
}

.thinking-label {
  flex: none;
  color: var(--fg-secondary);
  font-size: 12px;
  font-weight: 600;
}

.thinking-preview {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--muted);
}

.thinking-time {
  flex: none;
  font-family: var(--font-mono);
  font-size: 11px;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
}

.thinking-body {
  margin: 4px 0 4px 10px;
  padding: 10px 13px;
  max-height: 280px;
  overflow: auto;
  border: 1px solid var(--line);
  border-left: 3px solid var(--line-strong);
  border-radius: 4px 10px 10px 4px;
  background: var(--bg-subtle);
  color: var(--fg-secondary);
  font-size: 12.5px;
  line-height: 1.6;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.chevron {
  flex: none;
  color: var(--muted);
  transition: transform 0.15s ease;
}

.chevron.open {
  transform: rotate(90deg);
}

.spin {
  animation: spin 0.9s linear infinite;
}

@keyframes spin {
  to {
    transform: rotate(360deg);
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
