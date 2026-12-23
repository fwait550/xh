<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount, ref, watch } from "vue";
import {
  Paperclip,
  ArrowUp,
  Square,
  ListPlus,
  X,
  Cloud,
  CloudOff,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import { t, label } from "./i18n";
import { rpc, type Sync } from "./sync";
import XSelect from "./components/XSelect.vue";
const props = defineProps<{ sync: Sync; device: string }>(),
  session = props.sync.snapshot!.id;
const running = computed(() =>
    props.sync.snapshot?.turns.find((t) => t.status === "running"),
  ),
  model = computed(
    () => props.sync.snapshot?.choice?.model || props.sync.ready?.model,
  ),
  options = computed(
    () =>
      props.sync.ready?.models?.find((m) => m.id === model.value)?.efforts ||
      [],
  ),
  modelOptions = computed(() =>
    (props.sync.ready?.models || []).map((m) => ({
      value: m.id,
      label: m.id,
    })),
  ),
  effortOptions = computed(() => [
    { value: "", label: t("Auto") },
    ...options.value.map((v) => ({ value: v, label: label(v) })),
  ]),
  modeOptions = computed(() => [
    { value: "read", label: t("Read") },
    { value: "edit", label: t("Edit") },
    { value: "full", label: t("Full") },
  ]);
interface Image {
  mime: string;
  data: string;
}
interface Draft {
  device: string;
  revision: number;
  name: string;
  text: string;
}
const text = ref(""),
  images = ref<Image[]>([]),
  busy = ref(false),
  input = ref<HTMLTextAreaElement>(),
  files = ref<HTMLInputElement>(),
  ready = ref(false),
  drafts = ref<Draft[]>([]),
  cloud = ref(localStorage.xhDrafts === "1"),
  uploading = ref(0);
const enabled = computed(
  () =>
    props.sync.online &&
    !busy.value &&
    !uploading.value &&
    (text.value.trim() || images.value.length),
);
let revision = 0,
  last = "",
  timer = 0,
  pending: Promise<void> = Promise.resolve(),
  retry: { body: string; id: string } | undefined;
function restore(value: string, imgs: Image[] = []) {
  if (text.value && value) text.value += "\n";
  text.value += value;
  images.value.push(...imgs);
  input.value?.focus();
}
defineExpose({ restore });
function showError(e: unknown) {
  toast.error(label((e as Error).message));
}
async function load() {
  if (!cloud.value) return;
  try {
    const res = await fetch(
      "/api/v1/drafts?session=" + encodeURIComponent(session),
    );
    if (!res.ok) throw Error("Drafts unavailable");
    const rows: Draft[] = (await res.json()).drafts;
    const own = rows.find((row) => row.device === props.device);
    revision = own?.revision || 0;
    last = own?.text || "";
    drafts.value = rows.filter((r) => r.text && (r !== own || text.value));
    if (!text.value && own) text.value = own.text;
    ready.value = true;
  } catch (e) {
    showError(e);
  }
}
function save() {
  clearTimeout(timer);
  if (!ready.value || !cloud.value) return;
  const value = text.value;
  pending = pending
    .then(async () => {
      if (last === value || !ready.value) return;
      const res = await fetch("/api/v1/drafts", {
        method: "POST",
        headers: { "X-XH": "1", "Content-Type": "application/json" },
        body: JSON.stringify({ session, text: value, revision }),
        keepalive: true,
      });
      const reply = await res.json();
      if (!res.ok) throw Error(reply.message);
      revision = reply.revision;
      last = value;
    })
    .catch((e) => {
      ready.value = false;
      showError(e);
    });
}
async function toggle() {
  cloud.value = !cloud.value;
  localStorage.xhDrafts = cloud.value ? "1" : "0";
  ready.value = false;
  drafts.value = [];
  if (cloud.value) {
    await load();
    save();
  }
  toast.info(
    cloud.value
      ? t("Text drafts sync to paired control devices")
      : t("Draft sync off. Previous copies expire in 30 days."),
  );
}
watch(
  text,
  () => {
    clearTimeout(timer);
    timer = window.setTimeout(save, 800);
  },
  { flush: "sync" },
);
onMounted(() => {
  load();
  window.addEventListener("pagehide", save);
});
onBeforeUnmount(() => {
  save();
  window.removeEventListener("pagehide", save);
});
async function attach(items: FileList | null) {
  if (!items) return;
  uploading.value++;
  try {
    for (const file of [...items]) {
      if (images.value.length >= 4) throw Error("Attach up to four images");
      if (file.size > 32 * 1024 * 1024 || !file.type.startsWith("image/"))
        throw Error("Choose an image up to 32 MB");
      const bitmap = await createImageBitmap(file);
      const canvas = document.createElement("canvas");
      const scale = Math.min(1, 1600 / Math.max(bitmap.width, bitmap.height));
      canvas.width = Math.max(1, Math.round(bitmap.width * scale));
      canvas.height = Math.max(1, Math.round(bitmap.height * scale));
      const ctx = canvas.getContext("2d")!;
      ctx.fillStyle = "#fff";
      ctx.fillRect(0, 0, canvas.width, canvas.height);
      ctx.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
      bitmap.close();
      let url = canvas.toDataURL("image/png");
      for (const quality of [0.86, 0.7, 0.5]) {
        if (url.length <= 1300000) break;
        url = canvas.toDataURL("image/jpeg", quality);
      }
      if (url.length > 1300000)
        throw Error("Image exceeds the upload limit. Choose a smaller image.");
      images.value.push({
        mime: url.slice(5, url.indexOf(";")),
        data: url.split(",")[1],
      });
    }
  } catch (e) {
    showError(e);
  } finally {
    if (files.value) files.value.value = "";
    uploading.value--;
  }
}
async function send(queue = false) {
  if (!enabled.value) return;
  const request = {
    session,
    prompt: text.value,
    ...(images.value.length ? { images: images.value } : {}),
    op:
      !queue &&
      running.value &&
      props.sync.ready?.steering &&
      !images.value.length
        ? "steer"
        : "submit",
  };
  const body = JSON.stringify(request);
  if (retry?.body !== body) retry = { body, id: crypto.randomUUID() };
  busy.value = true;
  try {
    await rpc({ ...request, id: retry.id });
    text.value = "";
    images.value = [];
    retry = undefined;
    save();
  } catch (e) {
    showError(e);
  } finally {
    busy.value = false;
    input.value?.focus();
  }
}
function key(e: KeyboardEvent) {
  if (!e.isComposing && !e.shiftKey && !e.ctrlKey && !e.metaKey) {
    e.preventDefault();
    send(e.altKey);
  }
}
function select(kind: "mode" | "model" | "effort", value: string) {
  rpc(
    kind === "mode"
      ? { op: "set_tools", mode: value, seq: props.sync.snapshot?.seq, session }
      : {
          op: "select",
          session,
          choice:
            kind === "model"
              ? { model: value }
              : { model: model.value, effort: value || undefined },
        },
  ).catch(showError);
}
</script>
<template>
  <section class="composer">
    <div class="box">
      <div v-if="images.length" class="thumbs">
        <button
          v-for="(image, i) in images"
          :key="i"
          :disabled="busy"
          @click="images.splice(i, 1)"
          :title="t('Remove image')"
        >
          <img
            width="52"
            height="52"
            :src="`data:${image.mime};base64,${image.data}`"
          /><X />
        </button>
      </div>
      <textarea
        class="x-textarea"
        ref="input"
        :disabled="busy"
        v-model="text"
        rows="2"
        @keydown.enter="key"
        @paste="
          (e) => {
            if (e.clipboardData?.files.length) {
              e.preventDefault();
              attach(e.clipboardData.files);
            }
          }
        "
        :placeholder="running ? t('Add instructions…') : t('Message xh…')"
      />
      <div class="bar">
        <input
          hidden
          multiple
          type="file"
          accept="image/*"
          ref="files"
          @change="attach(files?.files || null)"
        /><button
          :disabled="busy"
          :aria-label="t('Attach image')"
          :title="t('Attach image')"
          @click="files?.click()"
        >
          <Paperclip />
        </button>
        <button
          :title="t('Sync text drafts')"
          :aria-label="t('Sync text drafts')"
          @click="toggle"
        >
          <Cloud v-if="cloud" /><CloudOff v-else />
        </button>
        <XSelect
          v-if="sync.ready?.models?.length"
          :aria-label="t('Model')"
          :model-value="model || ''"
          :options="modelOptions"
          @update:model-value="select('model', $event)"
        />
        <XSelect
          v-if="options.length"
          :aria-label="t('Effort')"
          :model-value="
            sync.snapshot?.choice?.effort || sync.ready?.effort || ''
          "
          :options="effortOptions"
          @update:model-value="select('effort', $event)"
        />
        <XSelect
          v-if="sync.workspace"
          :aria-label="t('Access mode')"
          :model-value="sync.workspace.mode"
          :options="modeOptions"
          @update:model-value="select('mode', $event)"
        />
        <div class="actions">
          <button
            v-if="running"
            :title="t('Cancel task')"
            :aria-label="t('Cancel task')"
            @click="
              rpc({ op: 'cancel', session, id: running.id }).catch(showError)
            "
          >
            <Square /></button
          ><button
            v-if="running"
            :title="t('Queue (Alt+Enter)')"
            :aria-label="t('Queue')"
            :disabled="!enabled"
            @click="send(true)"
          >
            <ListPlus /></button
          ><button
            class="primary"
            :disabled="!enabled"
            :aria-label="t('Send')"
            :title="t('Send (Enter)')"
            @click="send()"
          >
            <ArrowUp />
          </button>
        </div>
      </div>
    </div>
    <div v-if="drafts.length" class="drafts">
      <button
        v-for="row in drafts"
        :key="row.device"
        @click="
          restore(row.text);
          drafts = [];
        "
      >
        {{ t("Append draft from {name}", { name: row.name }) }}</button
      ><button :aria-label="t('Close')" @click="drafts = []">
        <X />
      </button>
    </div>
  </section>
</template>
<style scoped>
.composer {
  width: 100%;
  max-width: 840px;
  margin: auto;
  padding: 10px 22px max(20px, env(safe-area-inset-bottom));
  flex: none;
}
.box {
  border: 1px solid var(--line);
  border-radius: 16px;
  box-shadow: 0 3px 16px #22312e09;
  padding: 10px;
  background: var(--bg);
}
.box:focus-within {
  border-color: var(--accent);
}
textarea {
  width: 100%;
  border: none;
  outline: none;
  background: none;
  resize: none;
  field-sizing: content;
  min-height: 46px;
  max-height: 25dvh;
  padding: 5px 7px;
  font-size: 15px;
  line-height: 1.55;
}
.bar,
.thumbs,
.drafts,
.actions {
  display: flex;
  align-items: center;
  gap: 2px;
}
.bar {
  flex-wrap: wrap;
}
.bar button {
  padding: 8px;
}
.actions {
  margin-left: auto;
}
.bar :deep(.xselect) {
  max-width: 31%;
}
.bar :deep(.xselect-trigger) {
  background: var(--panel);
  color: var(--muted);
  font-size: 12px;
  cursor: pointer;
  border: 0;
  max-width: 100%;
  padding: 6px;
  border-radius: 7px;
  gap: 3px;
}
.bar :deep(.xselect-trigger:hover:not(:disabled)) {
  background: var(--panel);
  color: var(--muted);
}
.thumbs img {
  object-fit: cover;
  border-radius: 7px;
}
.drafts {
  font-size: 12px;
  overflow: auto;
}
@media (max-width: 900px) {
  .composer {
    padding: 8px 10px max(12px, env(safe-area-inset-bottom));
  }
  textarea {
    font-size: 16px;
  }
  .bar button {
    padding: 6px;
  }
  .bar :deep(.xselect) {
    max-width: 26%;
  }
}
</style>
