<script setup lang="ts">
import { Image as ImageIcon, LoaderCircle } from "lucide-vue-next";
import { t } from "../i18n";
import { imageEntryIndex, imageNumber } from "../timeline/details";

defineProps<{
  images: any[];
  imageSrc: (img: any) => string;
  loadingItems: Record<string, boolean>;
  missing: Record<string, boolean>;
}>();

const emit = defineEmits<{
  (e: "open", img: any): void;
}>();
</script>

<template>
  <div v-if="images.length" class="attachments">
    <template v-for="img in images" :key="img.id ?? imageEntryIndex(img)">
      <button
        v-if="imageSrc(img)"
        class="thumb"
        type="button"
        :title="`${t('Attached image')} #${imageNumber(img)}`"
        @click="emit('open', img)"
      >
        <img
          :src="imageSrc(img)"
          :alt="`${t('Attached image')} ${imageNumber(img)}`"
          loading="lazy"
        />
      </button>
      <div
        v-else
        class="thumb thumb-state"
        :class="{ missing: missing[img.id] }"
      >
        <LoaderCircle
          v-if="loadingItems[img.id]"
          class="spin"
          :size="16"
          aria-hidden="true"
        />
        <template v-else>
          <ImageIcon :size="15" aria-hidden="true" />
          <span>{{ t("Unavailable") }}</span>
        </template>
      </div>
    </template>
  </div>
</template>

<style scoped>
.attachments {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 8px;
}

.thumb {
  width: 76px;
  height: 76px;
  padding: 0;
  border: 1px solid var(--line);
  border-radius: 9px;
  overflow: hidden;
  background: var(--surface);
  cursor: zoom-in;
  display: block;
  box-shadow: var(--shadow-xs);
}

.thumb img {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}

.thumb-state {
  cursor: default;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 3px;
  color: var(--muted);
  font-size: 9.5px;
  text-align: center;
}

.spin {
  animation: spin 0.9s linear infinite;
}

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

@media (max-width: 640px) {
  .thumb {
    width: 68px;
    height: 68px;
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin {
    animation-duration: 0.01ms !important;
    animation-iteration-count: 1 !important;
  }
}
</style>
