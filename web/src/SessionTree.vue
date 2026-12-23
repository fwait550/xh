<script setup lang="ts">
import {
  computed,
  getCurrentInstance,
  nextTick,
  onMounted,
  ref,
  watch,
} from "vue";
import {
  Bot,
  Brain,
  ChevronDown,
  ChevronRight,
  GitBranch,
  Search,
  Sparkles,
  User,
  Wrench,
  X,
} from "lucide-vue-next";

import XInput from "./components/XInput.vue";
import { label, t } from "./i18n";
import {
  buildTree,
  isJumpableNode,
  nodeKey,
  nodeKind,
  summarizeNode,
  type TreeRow,
} from "./tree";

const PAGE_STEP = 10;

const props = defineProps<{
  nodes: any[];
  active: string | null;
  view: boolean;
}>();

const emit = defineEmits<{
  (event: "jump", node: any): void;
}>();

const treeId = `session-tree-${getCurrentInstance()?.uid ?? 0}`;
const query = ref("");
const folded = ref<Set<string>>(new Set());
const selectedId = ref<string | null>(
  props.active != null ? String(props.active) : null,
);
const listEl = ref<HTMLElement | null>(null);
const searchEl = ref<InstanceType<typeof XInput> | null>(null);

const rows = computed<TreeRow[]>(() =>
  buildTree(props.nodes, {
    active: props.active,
    query: query.value,
    folded: folded.value,
  }),
);

const selectedIndex = computed(() => {
  const list = rows.value;
  if (!list.length) return 0;
  const id = selectedId.value;
  if (id != null) {
    const found = list.findIndex((row) => rowKey(row) === id);
    if (found >= 0) return found;
  }
  const activeIndex = list.findIndex((row) => row.current);
  if (activeIndex >= 0) return activeIndex;
  return list.length - 1;
});

const selectedRow = computed<TreeRow | null>(
  () => rows.value[selectedIndex.value] ?? null,
);

watch(
  () => props.active,
  (active) => {
    selectedId.value = active != null ? String(active) : null;
  },
);

watch(query, () => {
  if (folded.value.size) folded.value = new Set();
});

function rowKey(row: TreeRow): string {
  return nodeKey(row.node, row.index);
}

function rowDomId(row: TreeRow): string {
  return `${treeId}-${row.index}`;
}

function kindLabel(node: any): string {
  const kind = nodeKind(node);
  if (kind === "user") return t("User");
  if (kind === "assistant") return t("Assistant");
  if (kind === "worker") return t("Worker");
  if (kind === "tool") return t("Tool");
  if (kind === "thinking") return t("Thinking");
  return kind ? kind.charAt(0).toUpperCase() + kind.slice(1) : "Node";
}

function displayLabel(node: any): string {
  return summarizeNode(node) || kindLabel(node);
}

function rowTitle(node: any): string {
  const text = displayLabel(node);
  if (nodeKind(node) !== "thinking") return text;
  return `${kindLabel(node)}: ${text}`;
}

function nodeIcon(node: any) {
  switch (nodeKind(node)) {
    case "user":
      return User;
    case "assistant":
      return Sparkles;
    case "worker":
      return Bot;
    case "tool":
      return Wrench;
    case "thinking":
      return Brain;
    default:
      return GitBranch;
  }
}

function scrollSelectedIntoView() {
  const selected =
    listEl.value?.querySelector<HTMLElement>(".tree-row.selected");
  if (selected && typeof selected.scrollIntoView === "function") {
    selected.scrollIntoView({ block: "nearest", inline: "nearest" });
  }
}

function scheduleScroll() {
  void nextTick(scrollSelectedIntoView);
}

watch([rows, selectedIndex], scheduleScroll);
onMounted(scheduleScroll);

function focusList() {
  const el = listEl.value;
  if (!el || !rows.value.length) return;
  el.focus({ preventScroll: true });
}

function selectIndex(index: number) {
  const row = rows.value[index];
  if (!row) return;
  selectedId.value = rowKey(row);
}

function maybeJump(node: any) {
  if (props.view || !isJumpableNode(node)) return;
  if (props.active != null && String(node.id) === String(props.active)) return;
  emit("jump", node);
}

function onRowClick(row: TreeRow) {
  selectedId.value = rowKey(row);
  focusList();
  maybeJump(row.node);
}

function setFold(row: TreeRow, value: boolean) {
  if (!row.hasChildren) return;
  const id = rowKey(row);
  const next = new Set(folded.value);
  if (value) next.add(id);
  else next.delete(id);
  folded.value = next;
  selectedId.value = id;
}

function toggleRow(row: TreeRow) {
  if (!row.hasChildren) return;
  setFold(row, !row.folded);
}

function clearQuery() {
  query.value = "";
  void nextTick(() => searchEl.value?.focus());
}

function onSearchKeydown(event: KeyboardEvent) {
  if (event.defaultPrevented || event.isComposing) return;
  if (event.key === "Escape") {
    event.preventDefault();
    if (query.value) clearQuery();
    else if (event.target instanceof HTMLElement) event.target.blur();
    return;
  }
  if (event.altKey || event.ctrlKey || event.metaKey) return;
  if (event.key === "ArrowDown") {
    event.preventDefault();
    focusList();
    return;
  }
  if (event.key === "Enter") {
    const row = selectedRow.value;
    if (row) {
      event.preventDefault();
      maybeJump(row.node);
    }
  }
}

function onListKeydown(event: KeyboardEvent) {
  if (
    event.defaultPrevented ||
    event.isComposing ||
    event.altKey ||
    event.ctrlKey ||
    event.metaKey
  ) {
    return;
  }
  const list = rows.value;
  const row = selectedRow.value;
  switch (event.key) {
    case "ArrowDown":
      event.preventDefault();
      if (selectedIndex.value < list.length - 1) {
        selectIndex(selectedIndex.value + 1);
      }
      break;
    case "ArrowUp":
      event.preventDefault();
      if (selectedIndex.value > 0) selectIndex(selectedIndex.value - 1);
      break;
    case "Home":
      event.preventDefault();
      selectIndex(0);
      break;
    case "End":
      event.preventDefault();
      selectIndex(list.length - 1);
      break;
    case "PageUp":
      event.preventDefault();
      selectIndex(Math.max(0, selectedIndex.value - PAGE_STEP));
      break;
    case "PageDown":
      event.preventDefault();
      selectIndex(Math.min(list.length - 1, selectedIndex.value + PAGE_STEP));
      break;
    case "ArrowRight": {
      if (!row?.hasChildren) break;
      event.preventDefault();
      if (row.folded) {
        setFold(row, false);
        break;
      }
      const child = list[selectedIndex.value + 1];
      if (child && child.parent === row.index) {
        selectedId.value = rowKey(child);
      }
      break;
    }
    case "ArrowLeft": {
      if (!row) break;
      if (row.hasChildren && !row.folded) {
        event.preventDefault();
        setFold(row, true);
        break;
      }
      if (row.parent != null) {
        const parent = list.find((item) => item.index === row.parent);
        if (parent) {
          event.preventDefault();
          selectedId.value = rowKey(parent);
        }
      }
      break;
    }
    case "Enter":
      if (row) {
        event.preventDefault();
        maybeJump(row.node);
      }
      break;
    case " ":
      if (row?.hasChildren) {
        event.preventDefault();
        setFold(row, !row.folded);
      }
      break;
    case "Escape":
      if (query.value) {
        event.preventDefault();
        clearQuery();
      }
      break;
  }
}
</script>

<template>
  <div class="session-tree" :class="{ readonly: view }">
    <div class="tree-toolbar">
      <div class="tree-search">
        <Search class="tree-search-icon" :size="12" aria-hidden="true" />
        <XInput
          ref="searchEl"
          v-model="query"
          class="tree-search-input"
          type="search"
          :placeholder="label('Search tree')"
          :aria-label="label('Search tree')"
          autocomplete="off"
          spellcheck="false"
          @keydown="onSearchKeydown"
        />
        <button
          v-if="query"
          type="button"
          class="tree-clear"
          :aria-label="t('Clear search')"
          :title="t('Clear search')"
          @click="clearQuery"
        >
          <X :size="11" aria-hidden="true" />
        </button>
      </div>
      <span v-if="query.trim()" class="tree-count" aria-live="polite">
        {{ rows.length }}
      </span>
    </div>

    <div v-if="!rows.length" class="tree-empty">
      <component
        :is="query.trim() ? Search : GitBranch"
        :size="18"
        :stroke-width="1.5"
        aria-hidden="true"
      />
      <span>
        {{
          query.trim() ? label("No matching nodes") : t("No branch points yet.")
        }}
      </span>
    </div>

    <div
      v-else
      ref="listEl"
      class="tree-rows"
      role="tree"
      :aria-label="t('Conversation tree')"
      :aria-activedescendant="selectedRow ? rowDomId(selectedRow) : undefined"
      tabindex="0"
      @keydown="onListKeydown"
    >
      <div
        v-for="row in rows"
        :id="rowDomId(row)"
        :key="rowKey(row)"
        class="tree-row"
        :data-kind="nodeKind(row.node)"
        :class="{
          active: row.active,
          current: row.current,
          selected: selectedRow === row,
          folded: row.folded,
          readonly: view && !row.current,
          'non-jumpable': nodeKind(row.node) === 'thinking',
        }"
        role="treeitem"
        :aria-level="row.level"
        :aria-expanded="row.hasChildren ? !row.folded : undefined"
        :aria-selected="selectedRow === row"
        :aria-current="row.current ? 'true' : undefined"
        :title="rowTitle(row.node)"
        @click="onRowClick(row)"
      >
        <span class="tree-guides" aria-hidden="true">
          <span
            v-for="(continues, lane) in row.lanes"
            :key="lane"
            class="tree-guide"
            :class="{ continues }"
          ></span>
          <span
            v-if="row.fork"
            class="tree-elbow"
            :class="{ last: row.last }"
          ></span>
        </span>
        <button
          v-if="row.hasChildren"
          type="button"
          class="tree-toggle"
          :aria-label="row.folded ? label('Expand') : label('Fold')"
          :title="row.folded ? label('Expand') : label('Fold')"
          @click.stop="toggleRow(row)"
        >
          <ChevronRight
            v-if="row.folded"
            :size="11"
            :stroke-width="2"
            aria-hidden="true"
          />
          <ChevronDown v-else :size="11" :stroke-width="2" aria-hidden="true" />
        </button>
        <span v-else class="tree-dot" aria-hidden="true">
          <span></span>
        </span>
        <component
          :is="nodeIcon(row.node)"
          class="tree-kind"
          :size="12"
          :stroke-width="1.75"
          aria-hidden="true"
        />
        <span class="tree-label">{{ displayLabel(row.node) }}</span>
        <span v-if="row.current" class="tree-current">
          {{ t("Current") }}
        </span>
      </div>
    </div>
  </div>
</template>

<style scoped>
.session-tree {
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
  container-type: inline-size;
  color: var(--fg);
  font-size: 12.5px;
  line-height: 1.4;
  -webkit-font-smoothing: antialiased;
}

.session-tree *,
.session-tree *::before,
.session-tree *::after {
  box-sizing: border-box;
}

.tree-toolbar {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}

.tree-search {
  position: relative;
  display: flex;
  align-items: center;
  flex: 1 1 auto;
  min-width: 0;
}

.tree-search-icon {
  position: absolute;
  left: 9px;
  top: 50%;
  transform: translateY(-50%);
  color: var(--muted);
  pointer-events: none;
}

.tree-search :deep(input) {
  width: 100%;
  height: 31px;
  min-width: 0;
  padding: 0 28px 0 28px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 12px;
  line-height: 1.4;
  outline: none;
  transition:
    border-color 0.14s ease,
    box-shadow 0.14s ease;
}

.tree-search :deep(input::placeholder) {
  color: var(--muted);
}

.tree-search :deep(input:focus) {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--soft);
}

.tree-clear {
  position: absolute;
  right: 4px;
  top: 50%;
  transform: translateY(-50%);
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 22px;
  height: 22px;
  padding: 0;
  border: 0;
  border-radius: 6px;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
}

.tree-clear:hover {
  background: var(--surface-hover);
  color: var(--fg);
}

.tree-clear:focus-visible {
  outline: 1px solid var(--accent);
  outline-offset: -1px;
}

.tree-count {
  flex: none;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-width: 20px;
  height: 20px;
  padding: 0 6px;
  border-radius: 999px;
  background: var(--soft);
  color: var(--accent);
  font-size: 10.5px;
  font-weight: 650;
  font-variant-numeric: tabular-nums;
}

.tree-empty {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 6px;
  padding: 20px 10px;
  border: 1px dashed var(--line);
  border-radius: 10px;
  background: var(--surface);
  color: var(--muted);
  font-size: 12px;
  text-align: center;
}

.tree-rows {
  display: flex;
  flex-direction: column;
  gap: 1px;
  min-width: 0;
  padding: 4px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
  outline: none;
}

.tree-rows:focus-visible {
  border-color: color-mix(in srgb, var(--accent) 45%, var(--line));
}

.tree-row {
  position: relative;
  display: flex;
  align-items: center;
  gap: 5px;
  min-width: 0;
  min-height: 31px;
  padding: 0 7px 0 4px;
  border-radius: 7px;
  color: var(--fg-secondary);
  cursor: pointer;
  transition:
    background-color 0.12s ease,
    color 0.12s ease;
}

.tree-row:hover {
  background: var(--surface-hover);
  color: var(--fg);
}

.tree-row.selected {
  background: var(--surface-hover);
  color: var(--fg);
}

.tree-row.current {
  background: var(--soft);
  color: var(--fg);
}

.tree-row.selected.current {
  background: var(--soft-strong);
}

.tree-row.readonly,
.tree-row.non-jumpable {
  cursor: default;
}

.session-tree.readonly .tree-row:not(.selected):not(.current):hover {
  background: transparent;
}

.tree-guides {
  display: inline-flex;
  align-self: stretch;
  flex: none;
  pointer-events: none;
}

.tree-guide,
.tree-elbow {
  position: relative;
  flex: none;
  width: 12px;
  height: 100%;
  min-height: 26px;
}

.tree-guide.continues::before {
  content: "";
  position: absolute;
  top: 0;
  bottom: 0;
  left: 5px;
  width: 1px;
  background: var(--line-strong);
}

.tree-elbow::before {
  content: "";
  position: absolute;
  top: 50%;
  left: 5px;
  right: 0;
  height: 1px;
  background: var(--line-strong);
}

.tree-elbow::after {
  content: "";
  position: absolute;
  top: 0;
  left: 5px;
  width: 1px;
  height: 50%;
  background: var(--line-strong);
}

.tree-elbow:not(.last)::after {
  height: 100%;
}

.tree-toggle,
.tree-dot {
  flex: none;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 16px;
  height: 20px;
}

.tree-toggle {
  padding: 0;
  border: 0;
  border-radius: 4px;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
}

.tree-toggle:hover {
  background: var(--surface-hover);
  color: var(--fg);
}

.tree-toggle:focus-visible {
  outline: 1px solid var(--accent);
  outline-offset: -1px;
}

.tree-dot span {
  display: block;
  width: 4px;
  height: 4px;
  border-radius: 50%;
  background: var(--line-strong);
}

.tree-kind {
  flex: none;
  color: var(--muted);
  transition: color 0.12s ease;
}

.tree-row[data-kind="tool"] .tree-label {
  font-family: var(--font-mono);
  font-size: 11.5px;
}

.tree-row[data-kind="thinking"] .tree-label {
  color: var(--muted);
  font-style: italic;
}

.tree-row:hover .tree-kind {
  color: var(--fg);
}

.tree-row.active .tree-toggle,
.tree-row.active .tree-kind {
  color: var(--accent);
}

.tree-row.active .tree-dot span {
  background: var(--accent);
}

.tree-row.current .tree-dot span {
  width: 5px;
  height: 5px;
  box-shadow: 0 0 0 2px var(--soft-strong);
}

.tree-label {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  color: inherit;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.tree-row.active .tree-label {
  color: var(--fg);
  font-weight: 540;
}

.tree-row.current .tree-label {
  color: var(--fg);
  font-weight: 640;
}

.tree-current {
  flex: 0 0 auto;
  display: inline-flex;
  align-items: center;
  height: 16px;
  padding: 0 6px;
  border-radius: 999px;
  background: var(--soft-strong);
  color: var(--accent);
  font-size: 9px;
  font-weight: 700;
  letter-spacing: 0.03em;
  line-height: 1;
  text-transform: uppercase;
  white-space: nowrap;
}

@container (max-width: 240px) {
  .tree-row {
    gap: 3px;
    padding-right: 4px;
  }

  .tree-kind {
    display: none;
  }

  .tree-current {
    padding: 0 4px;
    font-size: 8.5px;
  }
}

@container (max-width: 170px) {
  .tree-count {
    display: none;
  }

  .tree-current {
    display: none;
  }
}
</style>
