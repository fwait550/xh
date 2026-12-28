<script lang="ts">
export type NewSessionMode = "read" | "edit" | "full";

export function mergeProviderNames(
  knownProviders: readonly string[] = [],
  availableProviders: readonly string[] = [],
): string[] {
  return [
    ...new Set([...knownProviders, ...availableProviders].filter(Boolean)),
  ];
}

export function buildProviderOptions(
  providers: readonly string[],
  selectedProvider: string,
  defaultLabel: string,
) {
  const list = [...providers];
  if (selectedProvider && !list.includes(selectedProvider)) {
    list.unshift(selectedProvider);
  }
  return [
    { value: "", label: defaultLabel },
    ...list.map((provider) => ({ value: provider, label: provider })),
  ];
}

export function canSubmitNewSession(
  directory: string,
  creating: boolean,
  picking: boolean,
): boolean {
  return !creating && !picking && directory.trim().length > 0;
}

export function createSessionRequest(
  directory: string,
  mode: NewSessionMode,
  provider: string,
) {
  return {
    op: "create",
    directory,
    mode,
    ...(provider ? { provider } : {}),
  };
}
</script>

<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { Terminal, X, Check } from "lucide-vue-next";
import { rpc } from "../sync";
import { label, t } from "../i18n";
import DirectoryField from "../DirectoryField.vue";
import XSelect from "./XSelect.vue";

const props = defineProps<{
  projects: string[];
  initialDirectory?: string;
  initialProvider?: string;
  knownProviders?: string[];
  availableProviders?: string[];
}>();

const emit = defineEmits<{
  close: [];
  created: [session: string];
  "refresh-providers": [];
}>();

const dialog = ref<HTMLDialogElement>();
const picking = ref(false);
const formError = ref("");
const directory = ref(props.initialDirectory ?? "");
const mode = ref<NewSessionMode>("full");
const selectedProvider = ref(props.initialProvider ?? "");
const creating = ref(false);
const canSubmit = computed(() =>
  canSubmitNewSession(directory.value, creating.value, picking.value),
);

const providerList = computed(() =>
  mergeProviderNames(props.knownProviders, props.availableProviders),
);
const providerOptions = computed(() =>
  buildProviderOptions(
    providerList.value,
    selectedProvider.value,
    t("Default provider"),
  ),
);
const modeOptions = computed(() => [
  { value: "read", label: t("Read") },
  { value: "edit", label: t("Edit") },
  { value: "full", label: t("Full") },
]);

onMounted(() => {
  if (!providerList.value.length) emit("refresh-providers");
  dialog.value?.showModal();
});

async function submit() {
  if (!canSubmit.value) return;
  creating.value = true;
  formError.value = "";
  try {
    const reply = await rpc<{ session: string }>(
      createSessionRequest(directory.value, mode.value, selectedProvider.value),
    );
    if (dialog.value?.open) {
      dialog.value.close();
      emit("created", reply.session);
    }
  } catch (e) {
    formError.value = (e as Error).message;
  } finally {
    creating.value = false;
  }
}
</script>
<template>
  <dialog
    ref="dialog"
    aria-labelledby="create-title"
    @close="emit('close')"
    @keydown.esc.stop
  >
    <form @submit.prevent="submit">
      <div class="dialog-head">
        <span class="dialog-badge"><Terminal :size="15" /></span>
        <b id="create-title">{{ t("New session") }}</b>
        <button type="button" @click="dialog?.close()" :aria-label="t('Close')">
          <X />
        </button>
      </div>
      <DirectoryField
        v-model="directory"
        v-model:open="picking"
        :projects="projects"
      />
      <div class="mode-field">
        <span>{{ t("Access mode") }}</span>
        <XSelect
          v-model="mode"
          :aria-label="t('Access mode')"
          :options="modeOptions"
        />
      </div>
      <div v-if="providerList.length || selectedProvider" class="mode-field">
        <span>{{ t("Provider") }}</span>
        <XSelect
          v-model="selectedProvider"
          :aria-label="t('Provider')"
          :options="providerOptions"
        />
      </div>
      <small
        >{{
          t(
            "Tools run with the host account’s permissions, including outside this directory.",
          )
        }}
        <template v-if="mode === 'full'">{{
          t("Full access includes running shell commands.")
        }}</template></small
      >
      <span v-if="formError" role="alert">{{ label(formError) }}</span>
      <button class="primary" :disabled="!canSubmit">
        <Check />{{ t("Create session") }}
      </button>
    </form>
  </dialog>
</template>
