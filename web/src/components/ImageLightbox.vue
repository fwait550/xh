<script setup lang="ts">
import { onBeforeUnmount, onMounted } from "vue";
import { X } from "lucide-vue-next";
import { t } from "../i18n";

const props = defineProps<{
  image: { src: string; alt: string } | null;
}>();

const emit = defineEmits<{
  (e: "close"): void;
}>();

function onKeydown(event: KeyboardEvent) {
  if (event.key === "Escape" && props.image) {
    event.preventDefault();
    emit("close");
  }
}

onMounted(() => {
  window.addEventListener("keydown", onKeydown);
});

onBeforeUnmount(() => {
  window.removeEventListener("keydown", onKeydown);
});
</script>

<template>
  <Teleport to="body">
    <div
      v-if="image"
      class="lightbox"
      role="dialog"
      aria-modal="true"
      :aria-label="t('Attached image preview')"
      @click.self="emit('close')"
    >
      <button
        class="lightbox-close"
        type="button"
        :aria-label="t('Close image preview')"
        :title="t('Close')"
        @click="emit('close')"
      >
        <X :size="18" aria-hidden="true" />
      </button>
      <img class="lightbox-image" :src="image.src" :alt="image.alt" />
    </div>
  </Teleport>
</template>

<style scoped>
.lightbox {
  position: fixed;
  inset: 0;
  z-index: 100;
  padding: 24px;
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgba(9, 14, 24, 0.78);
  backdrop-filter: blur(4px);
}

.lightbox-image {
  max-width: 100%;
  max-height: 100%;
  border: 1px solid var(--line);
  border-radius: 12px;
  box-shadow: var(--shadow-lg);
  object-fit: contain;
}

.lightbox-close {
  position: absolute;
  top: 16px;
  right: 16px;
  width: 36px;
  height: 36px;
  padding: 0;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--surface);
  color: var(--fg);
  box-shadow: var(--shadow-sm);
  cursor: pointer;
}

.lightbox-close:hover {
  background: var(--surface-hover);
}
</style>
