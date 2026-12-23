<script setup lang="ts">
import { Languages } from "lucide-vue-next";
import { locale } from "./i18n";
function toggle() {
  locale.value = locale.value === "en" ? "zh-CN" : "en";
  localStorage.xhLanguage = locale.value;
}
</script>
<template>
  <button
    type="button"
    class="language"
    @click="toggle"
    :title="locale === 'en' ? '切换到简体中文' : 'Switch to English'"
  >
    <Languages :size="14" /><span>{{ locale === "en" ? "中文" : "EN" }}</span>
  </button>
</template>
<style scoped>
.language {
  height: 30px;
  gap: 4px;
  white-space: nowrap;
  font-size: 12px;
  font-weight: 550;
  padding: 0 8px;
  border-radius: 7px;
  color: var(--muted);
}
.language:hover {
  background: var(--surface-hover);
  color: var(--fg);
}
</style>
