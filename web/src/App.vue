<script setup lang="ts">
import { Toaster } from "vue-sonner";
import { theme } from "./theme";
</script>
<template>
  <RouterView /><Toaster
    position="top-center"
    :duration="2200"
    :offset="64"
    :mobile-offset="60"
    :theme="theme"
    rich-colors
  />
</template>
