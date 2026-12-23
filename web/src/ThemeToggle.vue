<script setup lang="ts">
import { Moon, Sun } from "lucide-vue-next";
import { t } from "./i18n";
import { isDark, toggleTheme } from "./theme";
</script>
<template>
  <button
    type="button"
    class="theme-toggle"
    :aria-label="isDark ? t('Light theme') : t('Dark theme')"
    :title="isDark ? t('Light theme') : t('Dark theme')"
    @click="toggleTheme"
  >
    <Sun v-if="isDark" :size="15" />
    <Moon v-else :size="15" />
  </button>
</template>
<style scoped>
.theme-toggle {
  width: 30px;
  height: 30px;
  padding: 0;
  border-radius: 7px;
  color: var(--muted);
  flex: none;
}
.theme-toggle:hover {
  background: var(--surface-hover);
  color: var(--fg);
}
</style>
