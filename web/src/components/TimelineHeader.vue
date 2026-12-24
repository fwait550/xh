<script setup lang="ts">
import XInput from "./XInput.vue";
import { History, LoaderCircle, Search, X } from "lucide-vue-next";
import { t } from "../i18n";

defineProps<{
  modelValue: string;
  searchActive: boolean;
  visibleCount: number;
  totalCount: number;
  canLoadOlder: boolean;
  olderLoading: boolean;
}>();

const emit = defineEmits<{
  (e: "update:modelValue", value: string): void;
  (e: "clear"): void;
  (e: "older"): void;
}>();
</script>

<template>
  <header class="bar">
    <div class="bar-inner">
      <div class="search-box">
        <Search class="search-icon" :size="14" aria-hidden="true" />
        <XInput
          :model-value="modelValue"
          class="search-input"
          type="search"
          :placeholder="t('Search loaded history')"
          :aria-label="t('Search loaded history')"
          autocomplete="off"
          spellcheck="false"
          @update:model-value="emit('update:modelValue', $event)"
        />
        <button
          v-if="modelValue"
          class="clear-search"
          type="button"
          :aria-label="t('Clear search')"
          :title="t('Clear search')"
          @click="emit('clear')"
        >
          <X :size="13" aria-hidden="true" />
        </button>
      </div>
      <span v-if="searchActive" class="match-count" aria-live="polite">
        {{ visibleCount }} / {{ totalCount }}
      </span>
      <button
        v-if="canLoadOlder"
        class="older-btn"
        type="button"
        :disabled="olderLoading"
        :title="t('Load older messages')"
        @click="emit('older')"
      >
        <LoaderCircle
          v-if="olderLoading"
          class="spin"
          :size="14"
          aria-hidden="true"
        />
        <History v-else :size="14" aria-hidden="true" />
        <span>{{ olderLoading ? t("Loading") : t("Older") }}</span>
      </button>
    </div>
  </header>
</template>

<style scoped>
.bar {
  flex: none;
  background: var(--bg);
}

.bar-inner {
  max-width: 840px;
  margin: 0 auto;
  padding: 10px 24px 4px;
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 8px;
}

.search-box {
  position: relative;
  flex: 0 1 240px;
  min-width: 0;
  transition: flex-basis 0.18s ease;
}

.search-box:focus-within {
  flex-basis: 340px;
}

.search-icon {
  position: absolute;
  left: 10px;
  top: 50%;
  transform: translateY(-50%);
  color: var(--muted);
  opacity: 0.85;
  pointer-events: none;
}

.search-input {
  width: 100%;
  height: 30px;
  padding: 0 28px 0 30px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--bg-subtle);
  color: var(--fg);
  font: inherit;
  font-size: 12.5px;
  outline: none;
  transition:
    border-color 0.14s ease,
    background-color 0.14s ease,
    box-shadow 0.14s ease;
}

.search-input::placeholder {
  color: var(--muted);
}

.search-input:focus {
  border-color: var(--accent);
  background: var(--surface);
  box-shadow: 0 0 0 3px var(--soft);
}

.search-input::-webkit-search-cancel-button {
  display: none;
}

.clear-search {
  position: absolute;
  right: 4px;
  top: 50%;
  transform: translateY(-50%);
  width: 22px;
  height: 22px;
  padding: 0;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: 0;
  border-radius: 999px;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
}

.clear-search:hover {
  background: var(--surface-hover);
  color: var(--fg);
}

.match-count {
  flex: none;
  padding: 2px 8px;
  border-radius: 999px;
  background: var(--soft);
  color: var(--accent);
  font-size: 11px;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.older-btn {
  flex: none;
  height: 30px;
  padding: 0 11px;
  display: inline-flex;
  align-items: center;
  gap: 5px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--bg-subtle);
  color: var(--fg-secondary);
  font: inherit;
  font-size: 12px;
  font-weight: 550;
  cursor: pointer;
  white-space: nowrap;
}

.older-btn:hover:not(:disabled) {
  background: var(--surface-hover);
  border-color: var(--line-strong);
  color: var(--fg);
}

.older-btn:disabled {
  cursor: default;
  color: var(--muted);
  opacity: 0.7;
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
  .bar-inner {
    padding: 8px 12px 2px;
    gap: 6px;
  }

  .search-box,
  .search-box:focus-within {
    flex: 1 1 auto;
  }

  .older-btn {
    padding: 0 9px;
  }

  .match-count {
    display: none;
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin {
    animation-duration: 0.01ms !important;
    animation-iteration-count: 1 !important;
  }

  .search-box {
    transition: none;
  }
}
</style>
