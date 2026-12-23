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
    <Languages />{{ locale === "en" ? "中文" : "EN" }}
  </button>
</template>
<style scoped>
.language {
  margin-left: auto;
  gap: 4px;
  white-space: nowrap;
  font-size: 12px;
  font-weight: 500;
  padding: 7px 4px;
}
</style>
