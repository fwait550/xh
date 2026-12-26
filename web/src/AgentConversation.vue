<script setup lang="ts">
import { computed, reactive, watch, onUnmounted } from "vue";
import { ArrowLeft, ArrowUp, Bot } from "lucide-vue-next";
import { toast } from "vue-sonner";
import { useSync, rpc, type AgentInfo } from "./sync";
import { label, t } from "./i18n";
import Timeline from "./Timeline.vue";
import {
  agentDisplayName,
  agentDraftKey,
  canMessageAgent,
  isAgentArchived,
} from "./inspector/agents";

const props = defineProps<{
  session: string;
  agent?: AgentInfo;
  view: boolean;
  steering?: boolean;
}>();
defineEmits<{ back: [] }>();
const preview = useSync();
const displayName = computed(() =>
  props.agent ? agentDisplayName(props.agent) : "",
);
const archived = computed(() => isAgentArchived(props.agent));
const drafts = new Map<
  string,
  {
    text: string;
    retry?: {
      agent: string;
      prompt: string;
      id: string;
      op: "steer" | "submit";
    };
    sending: boolean;
  }
>();
const draft = computed(() => {
  const key = agentDraftKey(props.agent);
  if (!drafts.has(key)) drafts.set(key, reactive({ text: "", sending: false }));
  return drafts.get(key)!;
});
watch(
  [
    () => props.session,
    () => props.agent?.name,
    () => agentDraftKey(props.agent),
  ],
  () => {
    const name = props.agent?.name;
    if (name) preview.observe(props.session, name);
    else preview.watch("");
  },
  { immediate: true },
);
onUnmounted(() => preview.stop());
async function send(queue = false) {
  const entry = draft.value;
  if (
    !props.agent ||
    !canMessageAgent(props.agent) ||
    entry.sending ||
    !entry.text.trim() ||
    props.view ||
    !preview.snapshot ||
    !preview.online
  )
    return;
  const agent = props.agent.name;
  const prompt = entry.text;
  const op = !queue && props.steering !== false ? "steer" : "submit";
  if (
    entry.retry?.agent !== agent ||
    entry.retry?.prompt !== prompt ||
    entry.retry?.op !== op
  )
    entry.retry = { agent, prompt, id: crypto.randomUUID(), op };
  entry.sending = true;
  try {
    await rpc({ ...entry.retry, session: props.session });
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
        <ArrowLeft :size="14" />{{ t("Main agent") }}
      </button>
      <span class="agent-badge">
        <Bot :size="14" /><strong :title="displayName">{{
          displayName
        }}</strong>
      </span>
      <span v-if="archived" class="archived-badge">{{ t("Archived") }}</span>
      <span class="agent-model">{{
        preview.online ? agent.model : t("Reconnecting…")
      }}</span>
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
    <div class="view" v-if="archived">
      {{ t("Archived agent is read-only") }}
    </div>
    <div class="view" v-else-if="view">{{ t("Read-only device") }}</div>
    <div class="agent-compose-wrap" v-else>
      <form class="agent-compose" @submit.prevent="send()">
        <textarea
          class="x-textarea"
          v-model="draft.text"
          :disabled="draft.sending"
          rows="2"
          :placeholder="t('Message {name}…', { name: displayName })"
          :aria-label="t('Message {name}…', { name: displayName })"
          @keydown.enter="
            (e) => {
              if (!e.isComposing && !e.shiftKey && !e.ctrlKey && !e.metaKey) {
                e.preventDefault();
                send(e.altKey);
              }
            }
          "
        />
        <button
          class="primary send-btn"
          :disabled="
            !preview.snapshot ||
            !preview.online ||
            draft.sending ||
            !draft.text.trim()
          "
          :aria-label="t('Send to {name}', { name: displayName })"
        >
          <ArrowUp :size="16" :stroke-width="2.2" />
        </button>
      </form>
    </div>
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
  height: 42px;
  flex: none;
  border-bottom: 1px solid var(--line);
  padding: 0 14px;
  background: var(--bg-subtle);
  font-size: 12.5px;
}

.back-main {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  height: 28px;
  padding: 0 9px;
  border-radius: 7px;
  border: 1px solid var(--line);
  background: var(--surface);
  color: var(--fg-secondary);
  font-size: 12px;
  font-weight: 550;
  flex: none;
}

.back-main:hover {
  background: var(--surface-hover);
  color: var(--fg);
}

.agent-badge {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  color: var(--accent);
}

.agent-badge strong {
  color: var(--fg);
  font-weight: 620;
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
}

.archived-badge {
  flex: none;
  padding: 1px 7px;
  border-radius: 999px;
  border: 1px solid var(--line);
  background: var(--soft);
  color: var(--muted);
  font-size: 10.5px;
  font-weight: 600;
  white-space: nowrap;
}

.agent-model {
  margin-left: auto;
  padding: 2px 8px;
  border-radius: 999px;
  background: var(--panel);
  border: 1px solid var(--line);
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 11px;
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
}

.agent-compose-wrap {
  width: 100%;
  max-width: 840px;
  margin: 0 auto;
  padding: 6px 24px max(18px, env(safe-area-inset-bottom));
  flex: none;
}

.agent-compose {
  display: flex;
  align-items: flex-end;
  gap: 10px;
  padding: 10px 12px;
  border-radius: 16px;
  border: 1px solid var(--line-strong);
  background: var(--surface);
  box-shadow: var(--shadow-md);
  transition:
    border-color 0.15s ease,
    box-shadow 0.15s ease;
}

.agent-compose:focus-within {
  border-color: var(--accent);
  box-shadow:
    0 0 0 3px var(--soft),
    var(--shadow-md);
}

.agent-compose textarea {
  flex: 1;
  border: 0;
  background: none;
  resize: none;
  field-sizing: content;
  max-height: 25dvh;
  outline: none;
  min-height: 40px;
  padding: 4px;
  font-size: 14.5px;
  line-height: 1.55;
  color: var(--fg);
}

.send-btn {
  width: 32px;
  height: 32px;
  padding: 0;
  border-radius: 9px;
  flex: none;
}

@media (max-width: 900px) {
  .agent-compose-wrap {
    padding: 6px 12px max(12px, env(safe-area-inset-bottom));
  }

  .agent-compose textarea {
    font-size: 16px;
  }
}
</style>
