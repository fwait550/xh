<script lang="ts">
export interface XSelectOption {
  value: string;
  label: string;
  disabled?: boolean;
}

export interface XSelectRect {
  left: number;
  top: number;
  right: number;
  bottom: number;
  width: number;
}

export interface XSelectPlacement {
  left: number;
  top: number;
  maxHeight: number;
  minWidth: number;
  maxWidth: number;
  placement: "top" | "bottom";
}

export function firstEnabledIndex(options: readonly XSelectOption[]): number {
  return options.findIndex((option) => !option.disabled);
}

export function lastEnabledIndex(options: readonly XSelectOption[]): number {
  for (let index = options.length - 1; index >= 0; index--) {
    if (!options[index].disabled) return index;
  }
  return -1;
}

export function moveEnabledIndex(
  options: readonly XSelectOption[],
  current: number,
  step: 1 | -1,
): number {
  const length = options.length;
  if (!length) return -1;
  if (current < 0 || current >= length) {
    return step > 0 ? firstEnabledIndex(options) : lastEnabledIndex(options);
  }
  for (let offset = 1; offset < length; offset++) {
    const index = current + step * offset;
    if (index < 0 || index >= length) break;
    if (!options[index].disabled) return index;
  }
  return options[current].disabled ? -1 : current;
}

export function typeaheadIndex(
  options: readonly XSelectOption[],
  query: string,
  current = -1,
): number {
  const needle = query.toLocaleLowerCase();
  if (!needle) return current;
  const length = options.length;
  if (!length) return -1;
  for (let offset = 1; offset <= length; offset++) {
    const index = current < 0 ? offset - 1 : (current + offset) % length;
    const option = options[index];
    if (!option.disabled && option.label.toLocaleLowerCase().startsWith(needle))
      return index;
  }
  return current;
}

export function placeMenu(
  trigger: XSelectRect,
  menu: { width: number; height: number },
  viewport: { width: number; height: number },
  {
    padding = 8,
    gap = 4,
    maxHeight: maxHeightCap = 320,
  }: { padding?: number; gap?: number; maxHeight?: number } = {},
): XSelectPlacement {
  const maxWidth = Math.max(0, viewport.width - padding * 2);
  const minWidth = Math.min(Math.max(0, trigger.width), maxWidth);
  const width = Math.min(Math.max(menu.width, minWidth), maxWidth);
  const maxHeight = Math.min(
    Math.max(0, maxHeightCap),
    Math.max(0, viewport.height - padding * 2),
  );
  const naturalHeight = Math.min(Math.max(0, menu.height), maxHeight);
  const below = Math.max(0, viewport.height - padding - trigger.bottom - gap);
  const above = Math.max(0, trigger.top - gap - padding);
  const placement = naturalHeight > below && above > below ? "top" : "bottom";
  const available = placement === "top" ? above : below;
  const height = Math.min(naturalHeight, available);
  let top =
    placement === "top" ? trigger.top - gap - height : trigger.bottom + gap;
  top = Math.max(padding, Math.min(top, viewport.height - padding - height));
  let left = trigger.left;
  if (left + width > viewport.width - padding)
    left = viewport.width - padding - width;
  left = Math.max(padding, left);
  return {
    left,
    top,
    maxHeight: Math.max(0, Math.min(maxHeight, available)),
    minWidth,
    maxWidth,
    placement,
  };
}
</script>

<script setup lang="ts">
import {
  computed,
  nextTick,
  onBeforeUnmount,
  ref,
  useId,
  watch,
  type CSSProperties,
} from "vue";
import { Check, ChevronDown } from "lucide-vue-next";

defineOptions({ inheritAttrs: false });

const props = withDefaults(
  defineProps<{
    modelValue: string;
    options: XSelectOption[];
    disabled?: boolean;
  }>(),
  { disabled: false },
);

const emit = defineEmits<{
  "update:modelValue": [value: string];
}>();

type OpenTarget = "selected" | "first" | "last";

const trigger = ref<HTMLButtonElement | null>(null);
const menu = ref<HTMLDivElement | null>(null);
const open = ref(false);
const active = ref(-1);
const positioned = ref(false);
const menuStyle = ref<CSSProperties>({});
const teleportTarget = ref<Element | string>("body");
const id = useId();
const listboxId = `${id}-listbox`;

const selectedLabel = computed(
  () =>
    props.options.find((option) => option.value === props.modelValue)?.label ??
    props.modelValue,
);
const activeDescendant = computed(() =>
  open.value && active.value >= 0 ? optionId(active.value) : undefined,
);

function optionId(index: number): string {
  return `${id}-option-${index}`;
}

function initialActive(preferred: OpenTarget): number {
  if (preferred === "selected") {
    const selected = props.options.findIndex(
      (option) => option.value === props.modelValue && !option.disabled,
    );
    if (selected >= 0) return selected;
  }
  return preferred === "last"
    ? lastEnabledIndex(props.options)
    : firstEnabledIndex(props.options);
}

function overlayTarget(): Element {
  return trigger.value?.closest("dialog[open]") ?? document.body;
}

function showTopLayer(element: HTMLElement | null) {
  const popup = element as (HTMLElement & { showPopover?: () => void }) | null;
  if (typeof popup?.showPopover === "function") {
    try {
      popup.showPopover();
    } catch {
      // Older or restricted contexts keep the fixed-position fallback.
    }
  }
}

function hideTopLayer(element: HTMLElement | null) {
  const popup = element as (HTMLElement & { hidePopover?: () => void }) | null;
  if (typeof popup?.hidePopover === "function") {
    try {
      popup.hidePopover();
    } catch {
      // Ignore elements that are not currently showing as a popover.
    }
  }
}

function updatePosition() {
  const el = trigger.value;
  const popup = menu.value;
  if (!open.value || !el || !popup) return;
  const rect = el.getBoundingClientRect();
  const viewportWidth =
    window.innerWidth || document.documentElement.clientWidth;
  const viewportHeight =
    window.innerHeight || document.documentElement.clientHeight;
  const menuRect = popup.getBoundingClientRect();
  const placed = placeMenu(
    rect,
    {
      width: menuRect.width || popup.offsetWidth,
      height: popup.scrollHeight,
    },
    { width: viewportWidth, height: viewportHeight },
  );
  menuStyle.value = {
    left: `${placed.left}px`,
    top: `${placed.top}px`,
    minWidth: `${placed.minWidth}px`,
    maxWidth: `${placed.maxWidth}px`,
    maxHeight: `${placed.maxHeight}px`,
  };
  positioned.value = true;
}

function scrollActiveIntoView() {
  void nextTick(() => {
    if (!open.value || active.value < 0) return;
    const option = document.getElementById(optionId(active.value));
    if (option && typeof option.scrollIntoView === "function") {
      option.scrollIntoView({ block: "nearest" });
    }
  });
}

function onOutsidePointer(event: Event) {
  if (!open.value) return;
  const target = event.target as Node | null;
  if (!target) return;
  if (trigger.value?.contains(target) || menu.value?.contains(target)) return;
  close(false);
}

function onFocusIn(event: FocusEvent) {
  if (!open.value) return;
  const target = event.target as Node | null;
  if (!target) return;
  if (trigger.value?.contains(target) || menu.value?.contains(target)) return;
  close(false);
}

function onViewportChange(event: Event) {
  if (!open.value) return;
  const target = event.target;
  if (
    event.type === "scroll" &&
    target instanceof Node &&
    menu.value?.contains(target)
  )
    return;
  updatePosition();
}

function attachMenuListeners() {
  document.addEventListener("pointerdown", onOutsidePointer, true);
  document.addEventListener("mousedown", onOutsidePointer, true);
  document.addEventListener("focusin", onFocusIn);
  window.addEventListener("resize", onViewportChange);
  window.addEventListener("scroll", onViewportChange, true);
  window.visualViewport?.addEventListener("resize", onViewportChange);
  window.visualViewport?.addEventListener("scroll", onViewportChange);
}

function detachMenuListeners() {
  document.removeEventListener("pointerdown", onOutsidePointer, true);
  document.removeEventListener("mousedown", onOutsidePointer, true);
  document.removeEventListener("focusin", onFocusIn);
  window.removeEventListener("resize", onViewportChange);
  window.removeEventListener("scroll", onViewportChange, true);
  window.visualViewport?.removeEventListener("resize", onViewportChange);
  window.visualViewport?.removeEventListener("scroll", onViewportChange);
}

let search = "";
let searchTimer: number | undefined;

function searchQuery(key: string): string {
  search += key.toLocaleLowerCase();
  if (searchTimer !== undefined) window.clearTimeout(searchTimer);
  searchTimer = window.setTimeout(() => {
    search = "";
    searchTimer = undefined;
  }, 500);
  return search;
}

function clearSearch() {
  search = "";
  if (searchTimer !== undefined) window.clearTimeout(searchTimer);
  searchTimer = undefined;
}

function isTypeaheadKey(event: KeyboardEvent): boolean {
  if (event.ctrlKey || event.metaKey || event.altKey) return false;
  return event.key.length === 1 && event.key !== " ";
}

async function show(preferred: OpenTarget = "selected") {
  if (props.disabled || open.value || !props.options.length) return;
  teleportTarget.value = overlayTarget();
  active.value = initialActive(preferred);
  positioned.value = false;
  menuStyle.value = {};
  open.value = true;
  attachMenuListeners();
  await nextTick();
  if (!open.value) return;
  showTopLayer(menu.value);
  updatePosition();
  scrollActiveIntoView();
}

function close(focusTrigger = true) {
  if (!open.value) return;
  hideTopLayer(menu.value);
  open.value = false;
  positioned.value = false;
  active.value = -1;
  menuStyle.value = {};
  detachMenuListeners();
  clearSearch();
  if (focusTrigger) trigger.value?.focus({ preventScroll: true });
}

function toggle() {
  if (props.disabled) return;
  if (open.value) close();
  else void show();
}

function choose(option: XSelectOption) {
  if (option.disabled) return;
  close();
  if (option.value !== props.modelValue)
    emit("update:modelValue", option.value);
}

function hoverOption(index: number, option: XSelectOption) {
  if (!option.disabled && active.value !== index) active.value = index;
}

function onKeydown(event: KeyboardEvent) {
  if (props.disabled || event.isComposing) return;
  const { key } = event;
  if (!open.value) {
    if (
      key === "ArrowDown" ||
      key === "ArrowUp" ||
      key === "Enter" ||
      key === " "
    ) {
      event.preventDefault();
      void show();
      return;
    }
    if (key === "Home" || key === "End") {
      event.preventDefault();
      void show(key === "End" ? "last" : "first");
      return;
    }
    if (isTypeaheadKey(event)) {
      const query = searchQuery(key);
      const currentIndex = props.options.findIndex(
        (option) => option.value === props.modelValue,
      );
      const next = typeaheadIndex(props.options, query, currentIndex);
      if (next >= 0) {
        event.preventDefault();
        const option = props.options[next];
        if (option.value !== props.modelValue)
          emit("update:modelValue", option.value);
      }
    }
    return;
  }
  if (key === "ArrowDown" || key === "ArrowUp") {
    event.preventDefault();
    const next = moveEnabledIndex(
      props.options,
      active.value,
      key === "ArrowDown" ? 1 : -1,
    );
    if (next >= 0) active.value = next;
    return;
  }
  if (key === "Home" || key === "End") {
    event.preventDefault();
    const next =
      key === "Home"
        ? firstEnabledIndex(props.options)
        : lastEnabledIndex(props.options);
    if (next >= 0) active.value = next;
    return;
  }
  if (key === "Enter" || key === " ") {
    event.preventDefault();
    const option = props.options[active.value];
    if (option && !option.disabled) choose(option);
    else if (key === "Enter") close();
    return;
  }
  if (key === "Escape") {
    event.preventDefault();
    event.stopPropagation();
    close();
    return;
  }
  if (key === "Tab") {
    close(false);
    return;
  }
  if (isTypeaheadKey(event)) {
    const query = searchQuery(key);
    const next = typeaheadIndex(props.options, query, active.value);
    if (next >= 0) {
      event.preventDefault();
      active.value = next;
    }
  }
}

watch(active, () => {
  if (open.value) scrollActiveIntoView();
});

watch(
  () => props.modelValue,
  () => {
    if (open.value) active.value = initialActive("selected");
  },
);

watch(
  () => props.options,
  (next) => {
    if (!next.length) {
      if (open.value) close(false);
      return;
    }
    if (!open.value) return;
    if (
      active.value < 0 ||
      active.value >= next.length ||
      next[active.value]?.disabled
    )
      active.value = initialActive("selected");
    void nextTick(() => {
      if (open.value) updatePosition();
    });
  },
);

watch(
  () => props.disabled,
  (disabled) => {
    if (disabled && open.value) close(false);
  },
);

onBeforeUnmount(() => {
  hideTopLayer(menu.value);
  detachMenuListeners();
  clearSearch();
});
</script>

<template>
  <div class="xselect" :class="{ 'is-open': open, 'is-disabled': disabled }">
    <button
      ref="trigger"
      type="button"
      class="xselect-trigger"
      role="combobox"
      aria-haspopup="listbox"
      :aria-expanded="open ? 'true' : 'false'"
      :aria-controls="open ? listboxId : undefined"
      :aria-activedescendant="activeDescendant"
      :disabled="disabled"
      v-bind="$attrs"
      @click="toggle"
      @keydown="onKeydown"
    >
      <span class="xselect-value">{{ selectedLabel }}</span>
      <ChevronDown class="xselect-chevron" aria-hidden="true" />
    </button>
    <Teleport :to="teleportTarget">
      <div
        v-if="open"
        :id="listboxId"
        ref="menu"
        class="xselect-menu"
        role="listbox"
        popover="manual"
        :data-positioned="positioned ? 'true' : 'false'"
        :style="menuStyle"
        @mousedown.prevent
      >
        <div
          v-for="(option, index) in options"
          :id="optionId(index)"
          :key="option.value"
          class="xselect-option"
          role="option"
          :aria-selected="option.value === modelValue ? 'true' : 'false'"
          :aria-disabled="option.disabled ? 'true' : undefined"
          :data-active="index === active ? 'true' : undefined"
          @mousemove="hoverOption(index, option)"
          @click="choose(option)"
        >
          <span class="xselect-option-label">{{ option.label }}</span>
          <Check
            v-if="option.value === modelValue"
            class="xselect-check"
            aria-hidden="true"
          />
        </div>
      </div>
    </Teleport>
  </div>
</template>

<style scoped>
.xselect {
  position: relative;
  display: inline-flex;
  min-width: 0;
  max-width: 100%;
  vertical-align: middle;
}
.xselect-trigger {
  display: inline-flex;
  align-items: center;
  justify-content: space-between;
  gap: 5px;
  min-width: 0;
  max-width: 100%;
  min-height: 30px;
  padding: 4px 8px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 12px;
  font-weight: 500;
  line-height: 1.4;
  text-align: left;
  white-space: nowrap;
  transition:
    background-color 0.14s ease,
    border-color 0.14s ease,
    color 0.14s ease,
    box-shadow 0.14s ease;
}
.xselect-trigger:hover:not(:disabled),
.xselect.is-open .xselect-trigger {
  background: var(--surface-hover);
  border-color: var(--line-strong);
  color: var(--fg);
}
.xselect.is-open .xselect-trigger {
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--soft);
}
.xselect-trigger:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 1px;
}
.xselect-trigger:disabled {
  opacity: 0.5;
  cursor: default;
}
.xselect-value {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.xselect-trigger .xselect-chevron,
.xselect-option .xselect-check {
  flex: none;
  width: 13px;
  height: 13px;
}
.xselect-chevron {
  opacity: 0.65;
  transition: transform 0.14s ease;
}
.xselect.is-open .xselect-chevron {
  transform: rotate(180deg);
}
.xselect-menu {
  position: fixed;
  inset: auto;
  z-index: 1000;
  display: flex;
  flex-direction: column;
  width: max-content;
  height: auto;
  max-width: calc(100vw - 16px);
  margin: 0;
  padding: 5px;
  overflow-x: hidden;
  overflow-y: auto;
  overscroll-behavior: contain;
  border: 1px solid var(--line);
  border-radius: 11px;
  background: var(--surface);
  color: var(--fg);
  box-shadow: var(--shadow-lg);
  font-size: 12.5px;
  line-height: 1.45;
  text-align: left;
  -webkit-user-select: none;
  user-select: none;
}
.xselect-menu[data-positioned="false"] {
  visibility: hidden;
  pointer-events: none;
}
.xselect-option {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  min-width: 0;
  padding: 6px 8px;
  border-radius: 6px;
  color: var(--fg);
  white-space: nowrap;
  cursor: pointer;
}
.xselect-option[data-active="true"] {
  background: var(--soft);
}
.xselect-option[aria-selected="true"] {
  color: var(--accent);
  font-weight: 550;
}
.xselect-option[aria-disabled="true"] {
  opacity: 0.45;
  cursor: default;
}
.xselect-option[aria-disabled="true"][data-active="true"] {
  background: none;
}
.xselect-option-label {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.xselect-check {
  color: var(--accent);
}
@media (max-width: 900px) {
  .xselect-trigger {
    min-height: 34px;
    font-size: 13px;
  }
  .xselect-menu {
    padding: 5px;
  }
  .xselect-option {
    min-height: 40px;
    padding: 8px 10px;
    font-size: 14px;
  }
}
@media (prefers-reduced-motion: reduce) {
  .xselect-trigger,
  .xselect-chevron {
    transition: none;
  }
}
</style>
