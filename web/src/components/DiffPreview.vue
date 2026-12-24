<script setup lang="ts">
import { FileDiff } from "lucide-vue-next";
import { t, label as translate } from "../i18n";
import {
  diffLineKind,
  diffLineSign,
  diffLineText,
  hunkLabel,
  type PreviewBlock,
} from "../timeline/details";

defineProps<{
  blocks: PreviewBlock[];
}>();
</script>

<template>
  <div v-for="(block, bi) in blocks" :key="bi" class="preview-block">
    <div v-if="block.kind === 'diff'" class="diff-card">
      <div class="diff-head">
        <FileDiff :size="13" aria-hidden="true" />
        <span class="diff-path">
          {{ block.path || t("Diff") }}
        </span>
        <span class="diff-stats">
          <span class="diff-added"> +{{ block.added ?? 0 }} </span>
          <span class="diff-removed"> −{{ block.removed ?? 0 }} </span>
        </span>
        <span v-if="block.truncated" class="diff-truncated">
          {{ t("truncated") }}
        </span>
      </div>
      <div v-if="block.hunks && block.hunks.length" class="diff-table">
        <template v-for="(hunk, hi) in block.hunks" :key="hi">
          <div class="hunk-head">
            {{ hunkLabel(hunk) }}
          </div>
          <div
            v-for="(line, li) in Array.isArray(hunk?.lines) ? hunk.lines : []"
            :key="li"
            class="diff-line"
            :class="diffLineKind(line)"
          >
            <span class="ln">
              {{ line.old_line ?? line.oldLine ?? "" }}
            </span>
            <span class="ln">
              {{ line.new_line ?? line.newLine ?? "" }}
            </span>
            <span class="diff-sign">
              {{ diffLineSign(line) }}
            </span>
            <span class="diff-code">
              {{ diffLineText(line) }}
            </span>
          </div>
        </template>
      </div>
      <div v-else class="diff-empty">
        {{ translate(block.note || "No diff hunks") }}
      </div>
    </div>
    <div v-else class="preview-note">
      {{ block.text }}
    </div>
  </div>
</template>

<style scoped>
.preview-block {
  min-width: 0;
}

.preview-note {
  padding: 7px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--muted);
  font-size: 12px;
}

.diff-card {
  border: 1px solid var(--line);
  border-radius: 9px;
  overflow: hidden;
  background: var(--surface);
  min-width: 0;
}

.diff-head {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 7px 10px;
  border-bottom: 1px solid var(--line);
  background: var(--bg-subtle);
  color: var(--muted);
  font-size: 11.5px;
  min-width: 0;
}

.diff-path {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--fg);
  font-family: var(--font-mono);
  font-weight: 550;
}

.diff-stats {
  flex: none;
  display: inline-flex;
  gap: 6px;
  font-family: var(--font-mono);
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}

.diff-added {
  color: var(--accent);
}

.diff-removed {
  color: var(--danger);
}

.diff-truncated {
  flex: none;
  font-size: 10.5px;
  color: var(--muted);
}

.diff-table {
  overflow-x: auto;
  padding-bottom: 2px;
}

.hunk-head {
  padding: 4px 10px;
  background: var(--panel);
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 11px;
  white-space: pre;
}

.diff-line {
  display: flex;
  width: max-content;
  min-width: 100%;
  align-items: stretch;
  font-family: var(--font-mono);
  font-size: 11.5px;
  line-height: 1.55;
  color: var(--fg);
}

.diff-line .ln {
  flex: none;
  width: 36px;
  padding-right: 6px;
  text-align: right;
  color: var(--muted);
  opacity: 0.7;
  user-select: none;
  font-variant-numeric: tabular-nums;
}

.diff-sign {
  flex: none;
  width: 16px;
  text-align: center;
  user-select: none;
}

.diff-code {
  flex: 1 1 auto;
  min-width: 0;
  padding-right: 12px;
  white-space: pre;
}

.diff-line.added {
  background: color-mix(in srgb, var(--live) 12%, transparent);
}

.diff-line.added .diff-sign {
  color: var(--live);
}

.diff-line.removed {
  background: var(--danger-soft);
}

.diff-line.removed .diff-sign {
  color: var(--danger);
}

.diff-empty {
  padding: 8px 10px;
  color: var(--muted);
  font-size: 11.5px;
}
</style>
