<script lang="ts">
export type ComposerSlashCommand =
  | { kind: "login"; provider?: string }
  | { kind: "logout"; provider?: string }
  | { kind: "usage"; provider?: string };

export function parseSlashCommand(raw: string): ComposerSlashCommand | null {
  const trimmed = raw.trim();
  const match = /^\/(login|logout|usage)(?:\s+(\S+))?$/i.exec(trimmed);
  if (!match) return null;
  const kind = match[1].toLowerCase() as ComposerSlashCommand["kind"];
  const provider = match[2] || undefined;
  return provider ? { kind, provider } : { kind };
}
</script>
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
  KeyRound,
  Gauge,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import { t, label } from "./i18n";
import { rpc, type AuthRpcReply, type Sync } from "./sync";
import XSelect from "./components/XSelect.vue";
const props = defineProps<{ sync: Sync; device: string }>(),
  emit = defineEmits<{
    "open-auth": [provider?: string];
    "open-usage": [provider?: string];
    "auth-updated": [providers: string[]];
  }>(),
  session = props.sync.snapshot!.id;
const running = computed(() =>
    props.sync.snapshot?.turns.find((t) => t.status === "running"),
  ),
  activeProvider = computed(
    () =>
      props.sync.snapshot?.choice?.provider || props.sync.ready?.provider || "",
  ),
  model = computed(
    () => props.sync.snapshot?.choice?.model || props.sync.ready?.model || "",
  ),
  sortedModels = computed(() =>
    [...(props.sync.ready?.models || [])].sort((a, b) => {
      const pa = (a.provider || "").toLowerCase();
      const pb = (b.provider || "").toLowerCase();
      if (pa !== pb) return pa.localeCompare(pb);
      if ((a.provider || "") !== (b.provider || "")) {
        return (a.provider || "").localeCompare(b.provider || "");
      }
      const ia = a.id.toLowerCase();
      const ib = b.id.toLowerCase();
      if (ia !== ib) return ia.localeCompare(ib);
      return a.id.localeCompare(b.id);
    }),
  ),
  modelKey = computed(() => {
    const match = sortedModels.value.find(
      (m) =>
        m.id === model.value &&
        (!m.provider || !activeProvider.value || m.provider === activeProvider.value),
    );
    if (match) {
      return match.provider ? `${match.provider}\0${match.id}` : match.id;
    }
    return activeProvider.value && model.value
      ? `${activeProvider.value}\0${model.value}`
      : model.value;
  }),
  options = computed(
    () =>
      sortedModels.value.find(
        (m) =>
          m.id === model.value &&
          (!m.provider ||
            !activeProvider.value ||
            m.provider === activeProvider.value),
      )?.efforts || [],
  ),
  modelOptions = computed(() =>
    sortedModels.value.map((m) => ({
      value: m.provider ? `${m.provider}\0${m.id}` : m.id,
      label: m.provider ? `[${m.provider}] ${m.id}` : m.id,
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
  if (!images.value.length) {
    const cmd = parseSlashCommand(text.value);
    if (cmd) {
      if (cmd.kind === "login") {
        text.value = "";
        retry = undefined;
        save();
        emit("open-auth", cmd.provider);
        return;
      }
      if (cmd.kind === "usage") {
        text.value = "";
        retry = undefined;
        save();
        emit("open-usage", cmd.provider);
        return;
      }
      if (cmd.kind === "logout") {
        if (!cmd.provider) {
          text.value = "";
          retry = undefined;
          save();
          emit("open-auth");
          return;
        }
        busy.value = true;
        try {
          const reply = await rpc<AuthRpcReply>({
            op: "auth",
            action: { kind: "logout", provider: cmd.provider },
          });
          text.value = "";
          retry = undefined;
          save();
          if (reply?.type === "auth" && reply.data?.kind === "logged_out") {
            emit("auth-updated", reply.data.available_providers);
            if (reply.data.removed) {
              toast.success(t("Logged out of {name}", { name: cmd.provider }));
            } else {
              toast.info(
                t("No saved credentials for {name}", { name: cmd.provider }),
              );
            }
          } else {
            toast.success(t("Logged out of {name}", { name: cmd.provider }));
          }
        } catch (e) {
          showError(e);
        } finally {
          busy.value = false;
          input.value?.focus();
        }
        return;
      }
    }
  }
  const request = {
    session,
    prompt: text.value,
    ...(images.value.length ? { images: images.value } : {}),
    op:
      !queue && running.value && props.sync.ready?.steering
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
  let choice: { provider?: string; model: string; effort?: string } | undefined;
  if (kind === "model") {
    const sep = value.indexOf("\0");
    choice =
      sep >= 0
        ? { provider: value.slice(0, sep), model: value.slice(sep + 1) }
        : { model: value };
  } else if (kind === "effort") {
    choice = {
      ...(activeProvider.value ? { provider: activeProvider.value } : {}),
      model: model.value,
      effort: value || undefined,
    };
  }
  rpc(
    kind === "mode"
      ? { op: "set_tools", mode: value, seq: props.sync.snapshot?.seq, session }
      : {
          op: "select",
          session,
          choice,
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
          :class="{ 'is-active': cloud }"
          :title="t('Sync text drafts')"
          :aria-label="t('Sync text drafts')"
          @click="toggle"
        >
          <Cloud v-if="cloud" /><CloudOff v-else />
        </button>
        <button
          v-if="activeProvider"
          type="button"
          class="provider-badge"
          :title="t('Subscriptions & Providers')"
          :aria-label="t('Provider: {name}', { name: activeProvider })"
          @click="emit('open-auth')"
        >
          <KeyRound :size="12" /><span>{{ activeProvider }}</span>
        </button>
        <button
          type="button"
          :title="t('Account Usage & Quota')"
          :aria-label="t('Account Usage & Quota')"
          @click="emit('open-usage')"
        >
          <Gauge :size="15" />
        </button>
        <XSelect
          v-if="sync.ready?.models?.length"
          :aria-label="t('Model')"
          :model-value="modelKey"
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
            class="stop-btn"
            :title="t('Cancel task')"
            :aria-label="t('Cancel task')"
            @click="
              rpc({ op: 'cancel', session, id: running.id }).catch(showError)
            "
          >
            <Square :size="14" /></button
          ><button
            v-if="running"
            class="queue-btn"
            :title="t('Queue (Alt+Enter)')"
            :aria-label="t('Queue')"
            :disabled="!enabled"
            @click="send(true)"
          >
            <ListPlus :size="15" /></button
          ><button
            class="primary send-btn"
            :disabled="!enabled"
            :aria-label="t('Send')"
            :title="t('Send (Enter)')"
            @click="send()"
          >
            <ArrowUp :size="16" :stroke-width="2.2" />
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
  margin: 0 auto;
  padding: 6px 24px max(18px, env(safe-area-inset-bottom));
  flex: none;
}

.box {
  border: 1px solid var(--line-strong);
  border-radius: 16px;
  box-shadow: var(--shadow-md);
  padding: 10px 12px 9px;
  background: var(--surface);
  transition:
    border-color 0.15s ease,
    box-shadow 0.15s ease;
}

.box:focus-within {
  border-color: var(--accent);
  box-shadow:
    0 0 0 3px var(--soft),
    var(--shadow-md);
}

textarea {
  width: 100%;
  border: none;
  outline: none;
  background: none;
  resize: none;
  field-sizing: content;
  min-height: 44px;
  max-height: 25dvh;
  padding: 4px 4px 8px;
  font-size: 14.5px;
  line-height: 1.55;
  color: var(--fg);
}

.bar,
.thumbs,
.drafts,
.actions {
  display: flex;
  align-items: center;
  gap: 6px;
}

.thumbs {
  flex-wrap: wrap;
  gap: 8px;
  padding: 2px 4px 8px;
}

.thumbs button {
  position: relative;
  padding: 0;
  border-radius: 9px;
  border: 1px solid var(--line);
  overflow: hidden;
}

.thumbs img {
  display: block;
  object-fit: cover;
  border-radius: 8px;
}

.thumbs button :deep(svg) {
  position: absolute;
  top: 3px;
  right: 3px;
  width: 16px;
  height: 16px;
  padding: 2px;
  border-radius: 999px;
  background: rgba(15, 23, 42, 0.72);
  color: #fff;
}

.bar {
  flex-wrap: nowrap;
  padding-top: 2px;
  min-width: 0;
}

.bar > button {
  width: 30px;
  height: 30px;
  padding: 0;
  border-radius: 8px;
  flex: none;
}

.bar > button.is-active {
  color: var(--accent);
  background: var(--soft);
}

.bar > button.provider-badge {
  width: auto;
  height: 28px;
  max-width: 150px;
  padding: 3px 8px;
  border-radius: 7px;
  border: 1px solid var(--line);
  background: var(--bg-subtle);
  color: var(--fg-secondary);
  font-size: 11.5px;
  font-weight: 550;
  gap: 5px;
  flex: 0 1 auto;
  min-width: 0;
}

.bar > button.provider-badge:enabled:hover {
  background: var(--surface-hover);
  border-color: var(--line-strong);
  color: var(--fg);
}

.bar > button.provider-badge svg {
  width: 12px;
  height: 12px;
  color: var(--accent);
}

.bar > button.provider-badge span {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.actions {
  margin-left: auto;
  gap: 6px;
  flex: none;
}

.actions button {
  width: 32px;
  height: 32px;
  padding: 0;
  border-radius: 9px;
}

.actions .stop-btn {
  background: var(--danger-soft);
  color: var(--danger);
}

.actions .stop-btn:enabled:hover {
  background: color-mix(in srgb, var(--danger) 18%, transparent);
  color: var(--danger);
}

.actions .queue-btn {
  border: 1px solid var(--line);
  background: var(--bg-subtle);
  color: var(--fg-secondary);
}

.bar :deep(.xselect) {
  flex: 0 1 auto;
  min-width: 0;
  max-width: 220px;
}

.bar :deep(.xselect-trigger) {
  min-height: 28px;
  background: var(--bg-subtle);
  color: var(--fg-secondary);
  font-size: 11.5px;
  font-weight: 550;
  cursor: pointer;
  border: 1px solid var(--line);
  max-width: 100%;
  padding: 3px 8px;
  border-radius: 7px;
  gap: 4px;
}

.bar :deep(.xselect-trigger:hover:not(:disabled)) {
  background: var(--surface-hover);
  border-color: var(--line-strong);
  color: var(--fg);
}

.drafts {
  margin-top: 6px;
  padding: 4px 6px;
  border-radius: 10px;
  background: var(--bg-subtle);
  border: 1px solid var(--line);
  font-size: 12px;
  overflow: auto;
}

.drafts button:last-child {
  margin-left: auto;
  width: 24px;
  height: 24px;
  padding: 0;
}

@media (max-width: 900px) {
  .composer {
    padding: 6px 12px max(12px, env(safe-area-inset-bottom));
  }

  textarea {
    font-size: 16px;
  }

  .bar {
    gap: 4px;
  }

  .bar > button {
    width: 28px;
    height: 28px;
  }

  .bar > button.provider-badge {
    width: auto;
    height: 28px;
    max-width: 110px;
    padding: 2px 6px;
  }

  .bar :deep(.xselect) {
    max-width: none;
  }

  .bar :deep(.xselect-trigger) {
    min-height: 28px;
    padding: 2px 6px;
    font-size: 11.5px;
    gap: 3px;
  }
}
</style>
