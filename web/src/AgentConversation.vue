<script setup lang="ts">
import { computed, reactive, watch, onUnmounted } from "vue";
import { ArrowLeft, ArrowUp, Bot } from "lucide-vue-next";
import { toast } from "vue-sonner";
import { useSync, rpc, type AgentInfo } from "./sync";
import { label, t } from "./i18n";
import Timeline from "./Timeline.vue";

const props = defineProps<{
  session: string;
  agent?: AgentInfo;
  view: boolean;
}>();
defineEmits<{ back: [] }>();
const preview = useSync();
const drafts = new Map<
  string,
  { text: string; retry?: { prompt: string; id: string }; sending: boolean }
>();
const draft = computed(() => {
  const key = props.agent?.name || "";
  if (!drafts.has(key)) drafts.set(key, reactive({ text: "", sending: false }));
  return drafts.get(key)!;
});
watch(
  () => props.agent?.name,
  (name) => {
    if (name) preview.observe(props.session, name);
    else preview.watch("");
  },
  { immediate: true },
);
onUnmounted(() => preview.stop());
async function send() {
  const entry = draft.value;
  if (
    !props.agent ||
    entry.sending ||
    !entry.text.trim() ||
    props.view ||
    !preview.snapshot ||
    !preview.online
  )
    return;
  const prompt = `/agent ${props.agent.name} ${entry.text}`;
  if (entry.retry?.prompt !== prompt)
    entry.retry = { prompt, id: crypto.randomUUID() };
  entry.sending = true;
  try {
    await rpc({ op: "submit", session: props.session, ...entry.retry });
    entry.retry = undefined;
    entry.text = "";
  } catch (e) {
    toast.error(label(e instanceof Error ? e.message : String(e)));
  } finally {
    entry.sending = false;
  }
}
</script>
<template>
  <section v-if="agent" class="agent-conversation">
    <div class="agent-heading">
      <button class="back-main" type="button" @click="$emit('back')">
        <ArrowLeft />{{ t("Main agent") }}
      </button>
      <Bot /><strong>{{ agent.name }}</strong>
      <span>{{ preview.online ? agent.model : t("Reconnecting…") }}</span>
    </div>
    <Timeline
      v-if="preview.snapshot"
      :key="agent.name"
      :sync="preview"
      :view="true"
    />
    <div class="empty" role="status" v-else>
      {{ label(preview.error || "") || t("Connecting…") }}
    </div>
    <div class="view" v-if="view">{{ t("Read-only device") }}</div>
    <form class="agent-compose" v-else @submit.prevent="send">
      <textarea
        class="x-textarea"
        v-model="draft.text"
        :disabled="draft.sending"
        rows="2"
        :placeholder="t('Message {name}…', { name: agent.name })"
        :aria-label="t('Message {name}…', { name: agent.name })"
        @keydown.enter.exact="
          (e) => {
            if (!e.isComposing) {
              e.preventDefault();
              send();
            }
          }
        "
      />
      <button
        class="primary"
        :disabled="
          !preview.snapshot ||
          !preview.online ||
          draft.sending ||
          !draft.text.trim()
        "
        :aria-label="t('Send to {name}', { name: agent.name })"
      >
        <ArrowUp />
      </button>
    </form>
  </section>
</template>
<style scoped>
.agent-conversation {
  display: flex;
  flex-direction: column;
  min-height: 0;
  flex: 1;
}
.agent-heading {
  display: flex;
  gap: 8px;
  align-items: center;
  border-bottom: 1px solid var(--line);
  padding: 6px 15px;
  background: var(--panel);
  color: var(--accent);
  font-size: 13px;
}
.agent-heading > svg {
  width: 16px;
  flex: none;
}
.agent-heading strong,
.agent-heading span {
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
}
.agent-heading span {
  color: var(--muted);
  font-size: 12px;
  margin-left: auto;
}
.back-main {
  display: flex;
  align-items: center;
  gap: 5px;
  flex: none;
  margin-right: 4px;
}
.agent-compose {
  display: flex;
  align-items: flex-end;
  gap: 10px;
  margin: 10px 14px max(14px, env(safe-area-inset-bottom));
  padding: 12px;
  border-radius: 14px;
  border: 1px solid var(--line);
  background: var(--panel);
}
.agent-compose:focus-within {
  border-color: var(--accent);
}
.agent-compose textarea {
  flex: 1;
  resize: none;
  max-height: 25vh;
  outline: none;
  min-height: 2lh;
}
</style>
