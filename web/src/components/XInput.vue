<script setup lang="ts">
import { ref } from "vue";
const value = defineModel<string>({ required: true });
const input = ref<HTMLInputElement>();
defineExpose({
  focus: () => input.value?.focus(),
  select: () => input.value?.select(),
});
</script>
<template>
  <input ref="input" class="x-input" v-model="value" />
</template>
<style>
:where(.x-input, .x-textarea) {
  appearance: none;
  background: transparent;
  border: 0;
  border-radius: 0;
  color: inherit;
  min-width: 0;
  padding: 0;
  caret-color: var(--accent);
  font: inherit;
  line-height: 1.5;
}
.x-input::-webkit-search-cancel-button,
.x-input::-webkit-search-decoration {
  appearance: none;
}
.x-input::placeholder,
.x-textarea::placeholder {
  color: var(--muted);
  opacity: 1;
}
@media (pointer: coarse) {
  input.x-input,
  textarea.x-textarea {
    font-size: max(16px, 1em);
  }
}
</style>
