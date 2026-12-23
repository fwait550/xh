<script setup lang="ts">
import { computed, nextTick, onUnmounted, ref, watch } from "vue";
import {
  ArrowUp,
  House,
  Folder,
  FolderOpen,
  ChevronRight,
  Check,
  X,
} from "lucide-vue-next";
import { t } from "./i18n";
import XInput from "./components/XInput.vue";
const path = defineModel<string>({ required: true });
const props = defineProps<{ projects: string[] }>();
interface Listing {
  path: string;
  parent: string | null;
  directories: { path: string; name: string }[];
}
const open = defineModel<boolean>("open", { required: true }),
  busy = ref(false),
  listing = ref<Listing>(),
  failed = ref(false),
  suggestionsOpen = ref(false),
  highlighted = ref(-1);
const directoryInput = ref<InstanceType<typeof XInput>>();
const folders = ref<HTMLElement>();
const listingPanel = ref<HTMLElement>();
const retryButton = ref<HTMLButtonElement>();
let pending: AbortController | undefined;
let request = 0;
let target = "";
let keyboardNavigation = false;
const suggestions = computed(() => {
  const query = path.value.trim().toLowerCase();
  return props.projects.filter(
    (project) =>
      project !== path.value &&
      (!query || project.toLowerCase().includes(query)),
  );
});
const menuOpen = computed(
  () => suggestionsOpen.value && suggestions.value.length > 0,
);
function hideSuggestions() {
  suggestionsOpen.value = false;
  highlighted.value = -1;
}
function cancelPending() {
  request += 1;
  pending?.abort();
  pending = undefined;
  busy.value = false;
}
function focusInput() {
  nextTick(() => directoryInput.value?.focus());
}
function resetListing() {
  listing.value = undefined;
  failed.value = false;
  target = "";
}
function markKeyboard() {
  keyboardNavigation = true;
}
function markPointer() {
  keyboardNavigation = false;
}
function close(restoreFocus = false) {
  cancelPending();
  resetListing();
  hideSuggestions();
  open.value = false;
  if (restoreFocus) focusInput();
}
watch(open, (visible) => {
  if (!visible) {
    cancelPending();
    resetListing();
  }
});
watch(suggestions, (rows) => {
  if (highlighted.value >= rows.length) highlighted.value = rows.length - 1;
});
onUnmounted(cancelPending);
async function browse(next: string) {
  hideSuggestions();
  const focused =
    document.activeElement instanceof HTMLElement
      ? document.activeElement
      : undefined;
  const keepFocus = !!focused && !!listingPanel.value?.contains(focused);
  const keepBrowserFocus = !!focused?.closest(".browser");
  const restoreKeyboardFocus =
    keyboardNavigation && (keepFocus || keepBrowserFocus);
  pending?.abort();
  const controller = new AbortController();
  pending = controller;
  const id = ++request;
  target = next;
  open.value = true;
  busy.value = true;
  failed.value = false;
  try {
    const query = next ? "?" + new URLSearchParams({ path: next }) : "";
    const response = await fetch("/api/v1/directories" + query, {
      signal: controller.signal,
    });
    if (id !== request) return;
    if (response.status === 401) window.dispatchEvent(new Event("xh-logout"));
    if (!response.ok) throw new Error();
    const data: Listing = await response.json();
    if (id !== request) return;
    listing.value = data;
    if (folders.value) folders.value.scrollTop = 0;
    if (restoreKeyboardFocus)
      nextTick(() => {
        if (
          focused?.isConnected &&
          focused.closest(".browser") &&
          !focused.matches(":disabled")
        ) {
          focused.focus({ preventScroll: true });
          return;
        }
        folders.value
          ?.querySelector<HTMLElement>("button:not(:disabled)")
          ?.focus({ preventScroll: true });
        if (!document.activeElement?.closest(".folders"))
          folders.value?.focus({ preventScroll: true });
      });
  } catch {
    if (id === request) {
      failed.value = true;
      nextTick(() => {
        if (open.value && failed.value) retryButton.value?.focus();
      });
    }
  } finally {
    if (id === request) {
      busy.value = false;
      if (pending === controller) pending = undefined;
    }
  }
}
function retry() {
  browse(target);
}
function toggleBrowser() {
  hideSuggestions();
  if (open.value) close();
  else browse(path.value);
}
function goToParent() {
  if (busy.value || !listing.value?.parent) return;
  browse(listing.value.parent);
}
function accept() {
  if (!listing.value || busy.value || failed.value) return;
  path.value = listing.value.path;
  close(true);
}
function choose(project: string) {
  path.value = project;
  hideSuggestions();
  if (open.value) close(true);
  else focusInput();
}
function onInput() {
  if (open.value) close();
  suggestionsOpen.value = true;
  highlighted.value = -1;
}
function onFocus() {
  suggestionsOpen.value = true;
  highlighted.value = -1;
}
function onKeydown(event: KeyboardEvent) {
  if (event.isComposing) return;
  const rows = suggestions.value;
  if (event.key === "ArrowDown" || event.key === "ArrowUp") {
    if (!rows.length) return;
    event.preventDefault();
    suggestionsOpen.value = true;
    if (event.key === "ArrowDown")
      highlighted.value =
        highlighted.value < 0 ? 0 : (highlighted.value + 1) % rows.length;
    else
      highlighted.value =
        highlighted.value <= 0 ? rows.length - 1 : highlighted.value - 1;
    nextTick(() =>
      document
        .getElementById(`directory-option-${highlighted.value}`)
        ?.scrollIntoView({ block: "nearest" }),
    );
  } else if (
    event.key === "Enter" &&
    menuOpen.value &&
    highlighted.value >= 0
  ) {
    event.preventDefault();
    choose(rows[highlighted.value]);
  } else if (event.key === "Tab") {
    hideSuggestions();
  }
}
function escape(event: KeyboardEvent) {
  if (menuOpen.value) {
    event.preventDefault();
    event.stopPropagation();
    hideSuggestions();
  } else if (open.value) {
    event.preventDefault();
    event.stopPropagation();
    close(true);
  }
}
</script>
<template>
  <section class="chooser" @keydown.esc="escape">
    <label for="directory">{{ t("Working directory") }}</label>
    <div class="picker">
      <div class="path">
        <XInput
          id="directory"
          ref="directoryInput"
          v-model="path"
          required
          autofocus
          autocomplete="off"
          :placeholder="t('Absolute path on the host')"
          role="combobox"
          aria-autocomplete="list"
          :aria-expanded="menuOpen"
          :aria-controls="menuOpen ? 'recent-directories' : undefined"
          :aria-activedescendant="
            menuOpen && highlighted >= 0
              ? `directory-option-${highlighted}`
              : undefined
          "
          @input="onInput"
          @focus="onFocus"
          @blur="hideSuggestions"
          @keydown="onKeydown"
        />
        <button
          type="button"
          :aria-label="t('Browse directories')"
          :title="t('Browse directories')"
          :aria-expanded="open"
          @click="toggleBrowser"
        >
          <FolderOpen />
        </button>
      </div>
      <div
        v-if="menuOpen"
        id="recent-directories"
        class="recent"
        role="listbox"
        :aria-label="t('Recent directories')"
      >
        <button
          v-for="(project, index) in suggestions"
          :id="`directory-option-${index}`"
          :key="project"
          type="button"
          role="option"
          :aria-selected="index === highlighted"
          :title="project"
          @mousedown.prevent
          @mouseenter="highlighted = index"
          @click="choose(project)"
        >
          <Folder /><bdi>{{ project }}</bdi>
        </button>
      </div>
    </div>
    <div
      v-if="open"
      class="browser"
      :aria-label="t('Browse directories')"
      role="group"
      @keydown="markKeyboard"
      @pointerdown="markPointer"
    >
      <div class="bar">
        <button
          type="button"
          :aria-label="t('Home directory')"
          :title="t('Home directory')"
          @click="browse('')"
        >
          <House />
        </button>
        <button
          type="button"
          :aria-label="t('Parent directory')"
          :title="t('Parent directory')"
          :disabled="!listing?.parent"
          :aria-disabled="busy || !listing?.parent || undefined"
          @click="goToParent"
        >
          <ArrowUp />
        </button>
        <bdi :title="listing?.path ?? target">{{
          listing?.path ?? target
        }}</bdi>
        <button type="button" :aria-label="t('Close')" @click="close(true)">
          <X />
        </button>
      </div>
      <div ref="listingPanel" class="listing">
        <div ref="folders" class="folders" :aria-busy="busy" tabindex="-1">
          <template v-if="listing">
            <p v-if="!listing.directories.length">
              {{ t("No subdirectories") }}
            </p>
            <button
              type="button"
              v-for="folder in listing.directories"
              :key="folder.path"
              :title="folder.path"
              @click="browse(folder.path)"
            >
              <Folder /><bdi>{{ folder.name }}</bdi
              ><ChevronRight />
            </button>
          </template>
          <p v-else-if="!busy && !failed">{{ t("No subdirectories") }}</p>
        </div>
        <p v-if="busy" class="notice" role="status">
          {{ t("Loading directories…") }}
        </p>
        <div v-else-if="failed" class="notice error" role="alert">
          <span>{{ t("Cannot open this directory.") }}</span>
          <button ref="retryButton" type="button" @click="retry">
            {{ t("Retry") }}
          </button>
        </div>
      </div>
      <button
        type="button"
        class="accept"
        :disabled="!listing"
        :aria-disabled="busy || failed || !listing || undefined"
        @click="accept"
      >
        <Check />{{ t("Select this directory") }}
      </button>
    </div>
  </section>
</template>
<style scoped>
.chooser {
  min-width: 0;
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  gap: 6px;
  font-size: 12.5px;
}

.chooser > label {
  font-weight: 560;
  color: var(--fg-secondary);
}

.picker {
  position: relative;
  min-width: 0;
}

.path,
.bar {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}

.path input {
  min-width: 0;
  flex: 1;
}

.path button {
  height: 38px;
  width: 38px;
  padding: 0;
  border-radius: 9px;
  background: var(--bg-subtle);
  border: 1px solid var(--line);
  color: var(--fg-secondary);
  flex: none;
}

.path button[aria-expanded="true"],
.path button:enabled:hover {
  background: var(--soft);
  border-color: color-mix(in srgb, var(--accent) 40%, var(--line));
  color: var(--accent);
}

.recent {
  position: absolute;
  z-index: 10;
  top: calc(100% + 4px);
  left: 0;
  right: 0;
  max-height: min(32dvh, 220px);
  overflow: auto;
  overscroll-behavior: contain;
  display: grid;
  gap: 2px;
  padding: 5px;
  border: 1px solid var(--line);
  border-radius: 11px;
  background: var(--surface);
  box-shadow: var(--shadow-lg);
}

.recent button {
  width: 100%;
  justify-content: flex-start;
  padding: 7px 9px;
  border-radius: 7px;
  color: var(--fg);
  font-family: var(--font-mono);
  font-size: 12px;
}

.recent button bdi {
  text-align: left;
}

.recent button[aria-selected="true"],
.recent button:enabled:hover {
  background: var(--soft);
  color: var(--accent);
}

.browser {
  min-width: 0;
  max-width: 100%;
  border: 1px solid var(--line);
  border-radius: 11px;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
  overflow: hidden;
}

.bar {
  height: 36px;
  gap: 2px;
  background: var(--bg-subtle);
  border-bottom: 1px solid var(--line);
  padding: 0 5px;
}

.bar button {
  width: 28px;
  height: 28px;
  padding: 0;
  border-radius: 6px;
  flex: none;
}

.bar button svg {
  width: 15px;
  height: 15px;
}

bdi {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: pre;
  text-align: left;
  direction: ltr;
}

.bar bdi {
  padding: 0 6px;
  font-family: var(--font-mono);
  font-size: 11.5px;
  color: var(--fg-secondary);
  text-overflow: clip;
  overflow: auto;
  scrollbar-width: thin;
}

.listing {
  position: relative;
  min-width: 0;
}

.folders {
  height: clamp(148px, 26dvh, 224px);
  overflow: auto;
  overscroll-behavior: contain;
  padding: 5px;
  outline: none;
}

.folders p {
  margin: 44px 0 0;
  text-align: center;
  color: var(--muted);
  font-size: 12.5px;
}

.folders button {
  width: 100%;
  justify-content: flex-start;
  height: 34px;
  padding: 0 9px;
  border-radius: 7px;
  color: var(--fg);
  font-size: 13px;
}

.folders button svg:first-child {
  width: 15px;
  height: 15px;
  color: var(--accent);
  opacity: 0.85;
}

.folders button svg:last-child {
  width: 14px;
  height: 14px;
  color: var(--muted);
  opacity: 0.65;
}

.accept {
  width: 100%;
  height: 36px;
  padding: 0 12px;
  background: var(--bg-subtle);
  color: var(--accent);
  font-size: 12.5px;
  font-weight: 600;
  border-top: 1px solid var(--line);
  border-radius: 0;
}

.accept:enabled:hover {
  background: var(--soft);
  color: var(--accent);
}

.accept[aria-disabled="true"],
.bar button[aria-disabled="true"] {
  cursor: default;
}

.notice {
  position: absolute;
  top: 6px;
  left: 6px;
  right: 6px;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 8px;
  margin: 0;
  padding: 7px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--muted);
  font-size: 12px;
  box-shadow: var(--shadow-sm);
  pointer-events: none;
  animation: notice-in 120ms ease-out 200ms both;
}

@keyframes notice-in {
  from {
    visibility: hidden;
    opacity: 0;
  }
  to {
    visibility: visible;
    opacity: 1;
  }
}

.notice.error {
  justify-content: space-between;
  color: var(--danger);
  border-color: color-mix(in srgb, var(--danger) 35%, var(--line));
  text-align: left;
  pointer-events: auto;
  animation: none;
}

.notice.error span {
  min-width: 0;
  overflow-wrap: anywhere;
}

.notice button {
  flex: none;
  width: auto;
  padding: 4px 9px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: var(--bg-subtle);
  color: var(--accent);
  font-size: 12px;
  font-weight: 550;
}
</style>
