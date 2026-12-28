<script setup lang="ts">
import {
  computed,
  nextTick,
  onBeforeUnmount,
  onMounted,
  ref,
  watch,
} from "vue";
import ImageLightbox from "./components/ImageLightbox.vue";
import CompactionDivider from "./components/CompactionDivider.vue";
import TimelineAttachments from "./components/TimelineAttachments.vue";
import TimelineHeader from "./components/TimelineHeader.vue";
import TimelineThinkingCard from "./components/TimelineThinkingCard.vue";
import TimelineToolCard from "./components/TimelineToolCard.vue";
import { toast } from "vue-sonner";
import {
  AlertTriangle,
  ArrowDown,
  Clock,
  LoaderCircle,
  MessageSquare,
  Search,
  Sparkles,
  Undo2,
} from "lucide-vue-next";
import { rpc, type CompactionMarker } from "./sync";
import { t } from "./i18n";
import { renderMarkdown, renderPrompt } from "./timeline/markdown";
import {
  arrayOf,
  errorText,
  imageNumber,
  isQueued,
  isRunning,
  newOperation,
  previewBlocks,
  replyImages,
  statusKey,
  stepKey,
  toolSummary,
  turnNote,
} from "./timeline/details";
import { useTimelineArchive } from "./timeline/useArchive";
import { useTimelineDetails } from "./timeline/useDetails";

const props = defineProps<{
  sync: any;
  view: boolean;
}>();

const emit = defineEmits<{
  (e: "draft", text: string, images?: any[]): void;
}>();

const syncRef = computed<any>(() => props.sync);
const observing = computed<boolean>(() => Boolean(props.sync?.observing));

const sessionId = computed<string>(() => {
  const snapshot = props.sync?.snapshot;
  if (snapshot && snapshot.id != null) return String(snapshot.id);
  if (props.sync?.current != null) return String(props.sync.current);
  return "";
});

const ready = computed<any>(() => props.sync?.ready ?? null);

const turns = computed<any[]>(() =>
  Array.isArray(props.sync?.snapshot?.turns) ? props.sync.snapshot.turns : [],
);

const query = ref("");
const searchActive = computed<boolean>(() => query.value.trim().length > 0);

const {
  archive,
  ensureArchiveForSession,
  loadArchive,
  imageSrc,
  imagesFor,
  ensureImagesForTurns,
  ensureImagesForTurn,
  resolvedImagesForTurn,
  loadToolArchive,
  resetArchive,
  disposeArchive,
} = useTimelineArchive({
  sessionId,
  turns,
  observing,
});

const {
  ensureLoadedTurnDetails,
  detailsFor,
  stepCall,
  stepPreview,
  stepInput,
  stepOutput,
  stepError,
  stepHasDetails,
  stepDuration,
  toolsFor,
  thoughtsFor,
  thinkingActive,
  activeLabel,
  haystackFor,
  toggleThinking,
  isThinkingOpen,
  isToolOpen,
  toolIsLoading,
  toggleTool,
  resetDetails,
  refreshDetailBookIfChanged,
  disposeDetails,
} = useTimelineDetails({
  sync: syncRef,
  sessionId,
  turns,
  archiveItems: computed(() => archive.items),
  loadToolArchive,
});

const visibleTurns = computed<any[]>(() => {
  const needle = query.value.trim().toLowerCase();
  if (!needle) return turns.value;
  return turns.value.filter((turn) => haystackFor(turn).includes(needle));
});

const EMPTY_MARKERS: CompactionMarker[] = [];
const markersByTurn = computed<Map<string, CompactionMarker[]>>(() => {
  const groups = new Map<string, CompactionMarker[]>();
  if (observing.value) return groups;
  const markers = props.sync?.compaction?.markers;
  if (!Array.isArray(markers)) return groups;
  for (const marker of markers as CompactionMarker[]) {
    if (
      !marker ||
      typeof marker.id !== "string" ||
      typeof marker.turn !== "string"
    ) {
      continue;
    }
    const group = groups.get(marker.turn);
    if (group) group.push(marker);
    else groups.set(marker.turn, [marker]);
  }
  return groups;
});

function markersForTurn(turnId: unknown): CompactionMarker[] {
  return markersByTurn.value.get(String(turnId ?? "")) ?? EMPTY_MARKERS;
}

const withdrawBusy = ref<string | null>(null);

async function withdrawQueued(turn: any) {
  if (props.view || withdrawBusy.value) return;
  const id = String(turn?.id ?? "");
  if (!id) return;
  withdrawBusy.value = id;
  const prompt = String(turn?.prompt ?? "");
  try {
    const reply = await rpc<any>({
      op: "withdraw",
      session: sessionId.value,
      id,
      operation: newOperation(),
    });
    let images = replyImages(reply);
    if (!images.length) {
      await ensureImagesForTurn(id);
      images = resolvedImagesForTurn(id);
    }
    emit("draft", prompt, images.length ? images : undefined);
  } catch (error) {
    toast.error(
      `${t("Could not withdraw message")}: ${errorText(error, t("the request failed"))}`,
    );
  } finally {
    withdrawBusy.value = null;
  }
}

const olderBusy = ref(false);
let suppressNew = false;
const olderLoading = computed<boolean>(
  () => olderBusy.value || props.sync?.loadingOlder === true,
);
const canLoadOlder = computed<boolean>(() => {
  if (typeof props.sync?.older !== "function") return false;
  if (props.sync?.hasOlder === false) return false;
  if (props.sync?.hasOlder === true) return true;
  return turns.value.length > 0;
});

async function loadOlder() {
  if (olderLoading.value) return;
  const scroller = scrollerEl.value;
  const previousHeight = scroller?.scrollHeight ?? 0;
  const previousTop = scroller?.scrollTop ?? 0;
  const wasAtBottom = atBottom.value;
  olderBusy.value = true;
  suppressNew = true;
  try {
    await props.sync.older();
    await nextTick();
    if (sessionId.value) {
      void ensureLoadedTurnDetails();
    }
    if (scroller && !wasAtBottom && !atBottom.value && previousHeight) {
      scroller.scrollTop =
        previousTop + (scroller.scrollHeight - previousHeight);
    }
    if (sessionId.value) {
      void loadArchive(true);
    }
  } catch (error) {
    toast.error(
      `${t("Could not load older messages")}: ${errorText(error, t("the request failed"))}`,
    );
  } finally {
    suppressNew = false;
    olderBusy.value = false;
  }
}

const scrollerEl = ref<HTMLElement | null>(null);
const atBottom = ref(true);
const hasNew = ref(false);

function isNearBottom(el: HTMLElement): boolean {
  return el.scrollHeight - el.scrollTop - el.clientHeight < 56;
}

function onScroll() {
  const el = scrollerEl.value;
  if (!el) return;
  const near = isNearBottom(el);
  atBottom.value = near;
  if (near) hasNew.value = false;
}

function jumpToBottom() {
  const el = scrollerEl.value;
  if (!el) return;
  el.scrollTop = el.scrollHeight;
  atBottom.value = true;
  hasNew.value = false;
}

function clearSearch() {
  query.value = "";
}

const contentKey = computed<string>(() => {
  const sid = sessionId.value;
  const list = visibleTurns.value;
  return (
    sid +
    "|" +
    list
      .map((turn) => {
        const details = detailsFor(turn?.id)
          .map(
            (detail) =>
              `${detail.type}:${detail.key}:${detail.thinking.length}:${
                detail.outputText.length
              }:${detail.inputText.length}:${detail.durationMs ?? ""}:${
                detail.status
              }:${detail.error.length}`,
          )
          .join(",");
        const tools = toolsFor(turn)
          .map((step: any) => `${step?.index}:${step?.name}:${step?.status}`)
          .join(",");
        const guidance = arrayOf(turn?.guidance)
          .map((item: any) => `${item?.id ?? ""}:${item?.prompt?.length ?? 0}`)
          .join(",");
        const markers = markersForTurn(turn?.id)
          .map((marker) => marker.id)
          .join(",");
        return [
          turn?.id,
          statusKey(turn?.status),
          String(turn?.prompt ?? "").length,
          String(turn?.output ?? "").length,
          String(turn?.error ?? "").length,
          tools,
          guidance,
          markers,
          details,
        ].join("~");
      })
      .join("|")
  );
});

watch(
  contentKey,
  async (key, previous) => {
    await nextTick();
    const el = scrollerEl.value;
    if (!el) return;
    if (searchActive.value) return;
    if (!previous || atBottom.value) {
      el.scrollTop = el.scrollHeight;
      hasNew.value = false;
    } else if (key !== previous && !suppressNew) {
      hasNew.value = true;
    }
  },
  { flush: "post" },
);

watch(query, async () => {
  await nextTick();
  const el = scrollerEl.value;
  if (!el) return;
  if (searchActive.value) {
    el.scrollTop = 0;
    hasNew.value = false;
  } else {
    atBottom.value = true;
    el.scrollTop = el.scrollHeight;
    hasNew.value = false;
  }
});

watch(
  sessionId,
  async (sid) => {
    resetArchive();
    query.value = "";
    resetDetails();
    withdrawBusy.value = null;
    olderBusy.value = false;
    atBottom.value = true;
    hasNew.value = false;
    if (sid) void loadArchive();
    await nextTick();
    const el = scrollerEl.value;
    if (el) el.scrollTop = el.scrollHeight;
  },
  { immediate: true },
);

watch(
  () => turns.value.map((turn: any) => String(turn?.id ?? "")).join("|"),
  async (key, previous) => {
    if (!sessionId.value) return;
    void ensureLoadedTurnDetails();
    if (!archive.loaded && !archive.loading) {
      await loadArchive();
    } else if (previous !== undefined && !archive.loading) {
      await loadArchive(true);
    }
    ensureImagesForTurns();
    if (key !== previous) await nextTick();
  },
  { immediate: true },
);

watch(
  () => archive.images,
  () => ensureImagesForTurns(),
  { immediate: true },
);

watch(
  [
    sessionId,
    () => props.sync?.observing ?? "",
    () => Number(props.sync?.detailEpoch ?? 0),
  ],
  async () => {
    refreshDetailBookIfChanged();
    if (!sessionId.value) {
      return;
    }
    await nextTick();
    await ensureLoadedTurnDetails();
  },
  { immediate: true },
);

const lightbox = ref<{ src: string; alt: string } | null>(null);

function openLightbox(entry: any) {
  const src = imageSrc(entry);
  if (!src) return;
  const number = imageNumber(entry);
  lightbox.value = { src, alt: `${t("Attached image")} ${number}` };
}

function closeLightbox() {
  lightbox.value = null;
}

onMounted(() => {
  if (sessionId.value) void loadArchive();
  else ensureArchiveForSession();
  const el = scrollerEl.value;
  if (el) el.scrollTop = el.scrollHeight;
});

onBeforeUnmount(() => {
  disposeDetails();
  disposeArchive();
});
</script>

<template>
  <section
    class="timeline"
    :class="{ 'is-view': view }"
    :aria-label="t('Transcript')"
  >
    <TimelineHeader
      v-model="query"
      :search-active="searchActive"
      :visible-count="visibleTurns.length"
      :total-count="turns.length"
      :can-load-older="canLoadOlder"
      :older-loading="olderLoading"
      @clear="clearSearch"
      @older="loadOlder"
    />

    <div class="main">
      <div
        ref="scrollerEl"
        class="scroller"
        role="log"
        aria-live="polite"
        @scroll.passive="onScroll"
      >
        <div class="stack">
          <div v-if="!visibleTurns.length" class="empty">
            <template v-if="searchActive">
              <Search :size="22" aria-hidden="true" />
              <p>
                {{
                  t("No loaded messages match “{query}”", {
                    query: query.trim(),
                  })
                }}
              </p>
              <button type="button" class="empty-btn" @click="clearSearch">
                {{ t("Clear search") }}
              </button>
            </template>
            <template v-else-if="!props.sync?.snapshot">
              <LoaderCircle
                v-if="!ready"
                class="spin"
                :size="22"
                aria-hidden="true"
              />
              <MessageSquare v-else :size="22" aria-hidden="true" />
              <p>
                {{ ready ? t("No messages yet") : t("Connecting to session…") }}
              </p>
            </template>
            <template v-else>
              <MessageSquare :size="22" aria-hidden="true" />
              <p>{{ t("No messages yet") }}</p>
              <span>{{
                t("Send a prompt from the composer to start the transcript.")
              }}</span>
            </template>
          </div>

          <ol v-else class="turns">
            <li
              v-for="turn in visibleTurns"
              :key="turn.id"
              class="turn"
              :class="statusKey(turn.status)"
            >
              <template v-if="isQueued(turn)">
                <div
                  class="user-bubble"
                  :class="turn.steering ? 'is-steering' : 'is-queued'"
                >
                  <div
                    v-if="turn.prompt"
                    class="markdown user-markdown"
                    v-html="renderPrompt(turn)"
                  ></div>
                  <TimelineAttachments
                    :images="imagesFor(turn.id)"
                    :image-src="imageSrc"
                    :loading-items="archive.loadingItems"
                    :missing="archive.missing"
                    @open="openLightbox"
                  />
                  <div class="queued-foot">
                    <span class="queued-label">
                      <Clock :size="12" aria-hidden="true" />
                      {{ t(turn.steering ? "Steering" : "Queued") }}
                    </span>
                    <button
                      v-if="!view"
                      class="withdraw-btn"
                      type="button"
                      :disabled="withdrawBusy === turn.id"
                      :title="t('Withdraw and restore as draft')"
                      @click="withdrawQueued(turn)"
                    >
                      <LoaderCircle
                        v-if="withdrawBusy === turn.id"
                        class="spin"
                        :size="12"
                        aria-hidden="true"
                      />
                      <Undo2 v-else :size="12" aria-hidden="true" />
                      <span>{{ t("Withdraw") }}</span>
                    </button>
                  </div>
                </div>
              </template>

              <template v-else>
                <div class="user-bubble">
                  <div
                    v-if="turn.prompt"
                    class="markdown user-markdown"
                    v-html="renderPrompt(turn)"
                  ></div>
                  <TimelineAttachments
                    :images="imagesFor(turn.id)"
                    :image-src="imageSrc"
                    :loading-items="archive.loadingItems"
                    :missing="archive.missing"
                    @open="openLightbox"
                  />
                </div>

                <div class="assistant-area">
                  <template
                    v-for="guidance in Array.isArray(turn.guidance)
                      ? turn.guidance
                      : []"
                    :key="
                      guidance.id ?? `${turn.id}:guidance:${guidance.prompt}`
                    "
                  >
                    <div class="guidance">
                      <div class="guidance-label">
                        <Sparkles :size="11" aria-hidden="true" />
                        {{ t("Guidance") }}
                      </div>
                      <div
                        class="markdown guidance-markdown"
                        v-html="renderMarkdown(guidance.prompt)"
                      ></div>
                    </div>
                  </template>

                  <TimelineThinkingCard
                    v-for="detail in thoughtsFor(turn.id)"
                    :key="detail.key"
                    :detail="detail"
                    :active="thinkingActive(detail, turn)"
                    :open="isThinkingOpen(detail)"
                    @toggle="toggleThinking(detail)"
                  />

                  <div v-if="toolsFor(turn).length" class="tools">
                    <TimelineToolCard
                      v-for="step in toolsFor(turn)"
                      :key="stepKey(step, turn.id)"
                      :step="step"
                      :summary="toolSummary(stepCall(turn.id, step.index))"
                      :duration="stepDuration(turn.id, step)"
                      :open="isToolOpen(turn.id, step)"
                      :loading="toolIsLoading(turn.id, step)"
                      :has-details="stepHasDetails(turn.id, step.index)"
                      :input-text="stepInput(turn.id, step.index)"
                      :error-text="stepError(turn.id, step.index)"
                      :output-text="stepOutput(turn.id, step.index)"
                      :blocks="previewBlocks(stepPreview(turn.id, step.index))"
                      @toggle="toggleTool(turn, step)"
                    />
                  </div>

                  <div
                    v-if="turn.output"
                    class="markdown assistant-output"
                    v-html="renderMarkdown(turn.output)"
                  ></div>

                  <div v-if="turn.error" class="error-box" role="alert">
                    <AlertTriangle :size="14" aria-hidden="true" />
                    <span>{{ turn.error }}</span>
                  </div>

                  <div
                    v-if="turnNote(turn)"
                    class="turn-note"
                    :class="statusKey(turn.status)"
                  >
                    {{ turnNote(turn) }}
                  </div>

                  <div v-if="isRunning(turn)" class="active" aria-live="polite">
                    <span class="active-dot" aria-hidden="true"></span>
                    <span>{{ activeLabel(turn) }}</span>
                  </div>
                </div>
              </template>

              <CompactionDivider
                v-for="marker in markersForTurn(turn.id)"
                :key="marker.id"
                :marker="marker"
                :session="sessionId"
              />
            </li>
          </ol>
        </div>
      </div>

      <button
        v-if="!atBottom && !searchActive"
        class="jump-btn"
        type="button"
        @click="jumpToBottom"
      >
        <ArrowDown :size="13" aria-hidden="true" />
        <span>{{ hasNew ? t("New messages") : t("Jump to latest") }}</span>
      </button>
    </div>

    <ImageLightbox :image="lightbox" @close="closeLightbox" />
  </section>
</template>

<style scoped>
.timeline {
  flex: 1 1 0;
  height: 100%;
  min-height: 0;
  min-width: 0;
  width: 100%;
  display: flex;
  flex-direction: column;
  background: var(--bg);
  color: var(--fg);
  font-size: 14px;
  line-height: 1.55;
}

.timeline *,
.timeline *::before,
.timeline *::after {
  box-sizing: border-box;
}

.main {
  position: relative;
  flex: 1 1 auto;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

.scroller {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.scroller::-webkit-scrollbar {
  width: 8px;
}

.scroller::-webkit-scrollbar-thumb {
  background: var(--line-strong);
  border-radius: 999px;
  border: 2px solid var(--bg);
}

.stack {
  width: 100%;
  max-width: 840px;
  margin: 0 auto;
  padding: 14px 24px 36px;
}

.empty {
  min-height: 260px;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 10px;
  padding: 40px 16px;
  text-align: center;
  color: var(--muted);
  font-size: 13px;
}

.empty p {
  margin: 0;
  color: var(--fg);
  font-size: 14.5px;
  font-weight: 600;
}

.empty span {
  max-width: 320px;
  line-height: 1.55;
}

.empty-btn {
  margin-top: 4px;
  padding: 6px 12px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 12.5px;
  font-weight: 550;
  cursor: pointer;
}

.empty-btn:hover {
  background: var(--surface-hover);
}

.turns {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 28px;
}

.turn {
  display: flex;
  flex-direction: column;
  gap: 12px;
  min-width: 0;
}

.user-bubble {
  align-self: flex-end;
  margin-left: auto;
  max-width: min(84%, 640px);
  min-width: 0;
  padding: 10px 15px;
  border: 1px solid var(--user-border);
  border-radius: 18px 18px 4px 18px;
  background: var(--user-bg);
  color: var(--fg);
  box-shadow: var(--shadow-xs);
  overflow-wrap: anywhere;
}

.user-bubble.is-queued {
  background: var(--bg-subtle);
  border-style: dashed;
  border-color: var(--line-strong);
  box-shadow: none;
}

.user-bubble.is-steering {
  background: var(--soft);
  border-color: color-mix(in srgb, var(--accent) 45%, var(--line));
  box-shadow: var(--shadow-xs);
}

.user-bubble.is-steering .queued-foot {
  border-top-color: color-mix(in srgb, var(--accent) 28%, var(--line));
}

.user-bubble.is-steering .queued-label {
  color: var(--accent);
}

.assistant-area {
  display: flex;
  flex-direction: column;
  gap: 10px;
  min-width: 0;
}

.markdown {
  overflow-wrap: anywhere;
}

.markdown :deep(p) {
  margin: 0.65em 0;
}

.markdown :deep(p:first-child) {
  margin-top: 0;
}

.markdown :deep(p:last-child) {
  margin-bottom: 0;
}

.markdown :deep(a) {
  color: var(--accent);
  text-decoration: underline;
  text-underline-offset: 2px;
}

.markdown :deep(h1),
.markdown :deep(h2),
.markdown :deep(h3),
.markdown :deep(h4) {
  margin: 1em 0 0.45em;
  line-height: 1.3;
  font-weight: 650;
  letter-spacing: -0.015em;
  color: var(--fg);
}

.markdown :deep(h1) {
  font-size: 1.28em;
}

.markdown :deep(h2) {
  font-size: 1.16em;
}

.markdown :deep(h3) {
  font-size: 1.06em;
}

.markdown :deep(ul),
.markdown :deep(ol) {
  margin: 0.55em 0;
  padding-left: 1.4em;
}

.markdown :deep(li) {
  margin: 0.24em 0;
}

.markdown :deep(code) {
  padding: 0.14em 0.4em;
  border-radius: 5px;
  background: var(--panel);
  border: 1px solid var(--line);
  font-family: var(--font-mono);
  font-size: 0.87em;
}

.markdown :deep(pre) {
  margin: 0.65em 0;
  padding: 12px 14px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--bg-subtle);
  overflow-x: auto;
  font-family: var(--font-mono);
  font-size: 12.5px;
  line-height: 1.55;
}

.markdown :deep(pre code) {
  padding: 0;
  border: 0;
  background: transparent;
  font-size: inherit;
}

.markdown :deep(blockquote) {
  margin: 0.65em 0;
  padding: 2px 0 2px 12px;
  border-left: 3px solid var(--accent);
  color: var(--fg-secondary);
}

.markdown :deep(hr) {
  border: 0;
  border-top: 1px solid var(--line);
  margin: 1em 0;
}

.markdown :deep(table) {
  display: block;
  max-width: 100%;
  overflow-x: auto;
  border-collapse: collapse;
  font-size: 12.5px;
  margin: 0.65em 0;
}

.markdown :deep(th),
.markdown :deep(td) {
  padding: 6px 10px;
  border: 1px solid var(--line);
  text-align: left;
}

.markdown :deep(th) {
  background: var(--bg-subtle);
  font-weight: 600;
}

.markdown :deep(img) {
  max-width: 100%;
  border-radius: 8px;
}

.markdown :deep(.blocked-image) {
  display: inline-flex;
  align-items: center;
  padding: 1px 7px;
  border: 1px dashed var(--line-strong);
  border-radius: 5px;
  color: var(--muted);
  font-size: 0.86em;
}

.user-markdown {
  font-size: 14px;
  line-height: 1.55;
}

.user-markdown :deep(.image-chip) {
  display: inline-block;
  padding: 0 6px;
  border: 1px solid var(--line);
  border-radius: 5px;
  background: var(--surface);
  color: var(--fg-secondary);
  font-size: 0.85em;
  line-height: 1.5;
}

.queued-foot {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-top: 8px;
  padding-top: 7px;
  border-top: 1px dashed var(--line-strong);
  color: var(--muted);
  font-size: 11.5px;
}

.queued-label {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}

.withdraw-btn {
  margin-left: auto;
  padding: 3px 9px;
  display: inline-flex;
  align-items: center;
  gap: 4px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 11.5px;
  font-weight: 550;
  cursor: pointer;
}

.withdraw-btn:hover:not(:disabled) {
  background: var(--danger-soft);
  border-color: color-mix(in srgb, var(--danger) 40%, var(--line));
  color: var(--danger);
}

.withdraw-btn:disabled {
  opacity: 0.65;
  cursor: default;
}

.guidance {
  align-self: flex-end;
  max-width: min(84%, 620px);
  margin-left: auto;
  padding: 8px 13px;
  border: 1px solid var(--line);
  border-radius: 12px;
  background: var(--bg-subtle);
  min-width: 0;
}

.guidance-label {
  display: flex;
  align-items: center;
  gap: 4px;
  margin-bottom: 3px;
  color: var(--accent);
  font-size: 10px;
  font-weight: 650;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.guidance-markdown {
  font-size: 13.5px;
  line-height: 1.5;
}

.tools {
  border: 1px solid var(--line);
  border-radius: 11px;
  overflow: hidden;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
  min-width: 0;
}

.assistant-output {
  font-size: 14.5px;
  line-height: 1.68;
  color: var(--fg);
  min-width: 0;
}

.error-box {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  padding: 10px 12px;
  border: 1px solid color-mix(in srgb, var(--danger) 35%, var(--line));
  border-radius: 10px;
  background: var(--danger-soft);
  color: var(--danger);
  font-size: 12.5px;
  line-height: 1.5;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.error-box svg {
  flex: none;
  margin-top: 2px;
}

.turn-note {
  align-self: flex-start;
  padding: 2px 8px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--bg-subtle);
  color: var(--muted);
  font-size: 11.5px;
  font-weight: 550;
}

.turn-note.failed {
  border-color: color-mix(in srgb, var(--danger) 35%, var(--line));
  background: var(--danger-soft);
  color: var(--danger);
}

.active {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 2px 0;
  color: var(--muted);
  font-size: 12.5px;
  font-weight: 500;
}

.active-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--accent);
  flex: none;
  animation: pulse 1.2s ease-in-out infinite;
}

.jump-btn {
  position: absolute;
  left: 50%;
  bottom: 14px;
  transform: translateX(-50%);
  z-index: 5;
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 7px 13px;
  border: 1px solid var(--line-strong);
  border-radius: 999px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 12px;
  font-weight: 560;
  cursor: pointer;
  box-shadow: var(--shadow-md);
  white-space: nowrap;
}

.jump-btn:hover {
  background: var(--surface-hover);
}

.spin {
  animation: spin 0.9s linear infinite;
}

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

@keyframes pulse {
  0%,
  100% {
    opacity: 0.35;
    transform: scale(0.85);
  }
  50% {
    opacity: 1;
    transform: scale(1);
  }
}

@media (max-width: 640px) {
  .stack {
    padding: 12px 12px 32px;
  }

  .turns {
    gap: 20px;
  }

  .user-bubble {
    max-width: 90%;
    padding: 9px 13px;
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin,
  .active-dot {
    animation-duration: 0.01ms !important;
    animation-iteration-count: 1 !important;
  }
}
</style>
