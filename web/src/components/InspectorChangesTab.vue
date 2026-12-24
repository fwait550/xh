<script setup lang="ts">
import { computed, reactive, watch } from "vue";
import {
  ChevronDown,
  ChevronRight,
  FileCode2,
  FileDiff,
} from "lucide-vue-next";
import { t } from "../i18n";
import {
  aggregateWrites,
  diffSign,
  fileBase,
  fileDir,
  fmtBytes,
  type WriteChange,
} from "../inspector/format";

const props = defineProps<{
  details: any[];
  sessionId: string;
}>();

const changedFiles = computed<WriteChange[]>(() =>
  aggregateWrites(props.details),
);

const expandedPaths = reactive(new Set<string>());

function toggleChange(path: string) {
  if (expandedPaths.has(path)) expandedPaths.delete(path);
  else expandedPaths.add(path);
}

watch(
  () => props.sessionId,
  () => {
    expandedPaths.clear();
  },
);
</script>

<template>
  <section
    id="inspector-changes"
    class="panel-section"
    role="tabpanel"
    :aria-label="t('File changes')"
  >
    <div class="section-head">
      <div class="section-title">
        <span>{{ t("Changes") }}</span>
        <span v-if="changedFiles.length" class="count">{{
          changedFiles.length
        }}</span>
      </div>
    </div>

    <div v-if="!changedFiles.length" class="empty">
      <FileDiff :size="24" :stroke-width="1.5" />
      <span>{{ t("No file changes in this session yet.") }}</span>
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
            <span v-if="file.created" class="badge live">{{
              t("Created")
            }}</span>
            <span v-if="file.lines" class="muted-inline">{{
              t("{count} lines", { count: file.lines })
            }}</span>
            <span v-if="file.bytes" class="muted-inline">{{
              fmtBytes(file.bytes)
            }}</span>
          </div>

          <template v-if="file.diff && file.diff.hunks?.length">
            <div v-if="file.diff.truncated" class="diff-note">
              {{ t("Preview truncated") }}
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
                  ? t("Diff preview truncated")
                  : t("No diff hunks")
              }}
            </div>
            <p v-if="file.text" class="diff-fallback">{{ file.text }}</p>
          </template>
          <p v-else class="diff-fallback">
            {{ file.text || t("Diff preview unavailable.") }}
          </p>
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

.badge.muted {
  color: var(--muted);
  background: var(--soft);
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

.muted-inline {
  color: var(--muted);
}

.change-card {
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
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

.diff-hunks::-webkit-scrollbar {
  width: 6px;
  height: 6px;
}

.diff-hunks::-webkit-scrollbar-thumb {
  background: var(--line);
  border-radius: 3px;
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
</style>
