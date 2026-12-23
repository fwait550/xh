<script setup lang="ts">
import { ref, watchEffect } from "vue";
import { label, t } from "./i18n";
import Language from "./Language.vue";
import ThemeToggle from "./ThemeToggle.vue";
import XInput from "./components/XInput.vue";
watchEffect(() => {
  document.title = `${t("Connect this device")} · xh`;
});
import { useRoute, useRouter } from "vue-router";
import {
  ArrowRight,
  Copy,
  Check,
  Terminal,
  MonitorSmartphone,
  KeyRound,
  ShieldCheck,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
const router = useRouter(),
  route = useRoute(),
  code = ref(String(route.query.code || "")),
  name = ref(""),
  busy = ref(false),
  copied = ref(false),
  error = ref("");
if (code.value) router.replace("/pair");
async function copy() {
  try {
    await navigator.clipboard.writeText("xh web pair");
    copied.value = true;
    setTimeout(() => (copied.value = false), 2000);
  } catch {
    toast.error(t("Select the command to copy it manually."));
  }
}
async function pair() {
  busy.value = true;
  error.value = "";
  try {
    const res = await fetch("/api/v1/pair", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-XH": "1" },
      body: JSON.stringify({
        name: name.value.trim(),
        code: code.value.trim(),
      }),
    });
    if (!res.ok) throw Error((await res.json()).message);
    await router.replace("/");
    toast.success(t("Device paired"));
  } catch (e) {
    error.value = (e as Error).message;
  } finally {
    busy.value = false;
  }
}
</script>
<template>
  <main class="pair">
    <section>
      <header>
        <img src="/icon.svg" width="30" height="30" alt="xh" />
        <span class="brand-name">{{ t("Workspace") }}</span>
        <div class="header-actions">
          <ThemeToggle />
          <Language />
        </div>
      </header>
      <h1>{{ t("Connect this device") }}</h1>
      <p>
        {{
          t(
            "Run this command in your terminal to get a single-use code. It expires in two minutes.",
          )
        }}
      </p>
      <div class="command">
        <Terminal :size="15" /><code>xh web pair</code
        ><button type="button" :aria-label="t('Copy command')" @click="copy">
          <Check v-if="copied" :size="15" /><Copy v-else :size="15" />
        </button>
      </div>
      <form @submit.prevent="pair">
        <label
          >{{ t("Device name") }}
          <div class="field">
            <MonitorSmartphone :size="16" /><XInput
              required
              maxlength="64"
              :placeholder="t('My laptop')"
              v-model="name"
              autocomplete="off"
              autofocus
            /></div
        ></label>
        <label
          >{{ t("Pairing code") }}
          <div class="field">
            <KeyRound :size="16" /><XInput
              type="password"
              required
              autocomplete="off"
              :placeholder="t('Paste code')"
              v-model="code"
            /></div
        ></label>
        <span class="alert" role="alert" v-if="error">{{ label(error) }}</span
        ><button
          class="primary"
          :disabled="busy || !name.trim() || !code.trim()"
        >
          {{ busy ? t("Connecting…") : t("Connect device") }}
          <ArrowRight :size="16" />
        </button>
      </form>
      <footer>
        <ShieldCheck :size="14" />
        <span>{{
          t(
            "Only pair devices you trust. Control access lets this device run tasks on your machine.",
          )
        }}</span>
      </footer>
    </section>
  </main>
</template>
<style scoped>
.pair {
  background:
    radial-gradient(
      ellipse 80% 50% at 50% -10%,
      var(--soft-strong),
      transparent
    ),
    var(--panel);
  display: grid;
  place-items: center;
  min-height: 100%;
  padding: 24px 16px;
  overflow: auto;
  height: 100%;
}

section {
  width: min(416px, 100%);
  background: var(--surface);
  padding: 28px;
  border-radius: 18px;
  border: 1px solid var(--line);
  box-shadow: var(--shadow-lg);
}

header,
.command,
.field {
  display: flex;
  align-items: center;
  gap: 9px;
}

header img {
  border-radius: 8px;
  box-shadow: var(--shadow-xs);
}

.brand-name {
  font-size: 15px;
  font-weight: 650;
  letter-spacing: -0.02em;
  color: var(--fg);
}

.header-actions {
  margin-left: auto;
  display: flex;
  align-items: center;
  gap: 2px;
}

h1 {
  font-size: 22px;
  font-weight: 700;
  letter-spacing: -0.03em;
  margin: 22px 0 6px;
  color: var(--fg);
}

p {
  color: var(--muted);
  font-size: 13.5px;
  line-height: 1.55;
  margin: 0;
}

.command {
  margin: 16px 0 20px;
  background: var(--bg-subtle);
  padding: 6px 6px 6px 12px;
  border: 1px solid var(--line);
  border-radius: 10px;
  color: var(--muted);
}

.command code {
  flex: 1;
  font-family: var(--font-mono);
  font-size: 13px;
  font-weight: 550;
  color: var(--fg);
}

.command button {
  width: 30px;
  height: 30px;
  padding: 0;
  border-radius: 7px;
}

form {
  display: grid;
  gap: 14px;
}

label {
  display: grid;
  gap: 6px;
  font-weight: 560;
  font-size: 12.5px;
  color: var(--fg-secondary);
}

.field {
  height: 40px;
  border: 1px solid var(--line);
  padding: 0 11px;
  border-radius: 10px;
  background: var(--bg-subtle);
  color: var(--muted);
  transition:
    border-color 0.14s ease,
    box-shadow 0.14s ease,
    background-color 0.14s ease;
}

.field:focus-within {
  border-color: var(--accent);
  background: var(--surface);
  box-shadow: 0 0 0 3px var(--soft);
  color: var(--accent);
}

.field :deep(input) {
  height: 100%;
  flex: 1;
  min-width: 0;
  font-size: 13.5px;
  font-weight: 450;
  color: var(--fg);
}

form button.primary {
  height: 42px;
  margin-top: 2px;
  border-radius: 10px;
  font-size: 13.5px;
}

.alert {
  padding: 8px 10px;
  border-radius: 8px;
  background: var(--danger-soft);
  color: var(--danger);
  font-size: 12.5px;
  line-height: 1.45;
}

footer {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  margin-top: 18px;
  padding-top: 14px;
  border-top: 1px solid var(--line);
  color: var(--muted);
  font-size: 12px;
  line-height: 1.5;
}

footer svg {
  flex: none;
  margin-top: 2px;
  color: var(--accent);
}

@media (max-width: 480px) {
  section {
    padding: 22px 18px;
  }

  .field :deep(input) {
    font-size: 16px;
  }
}
</style>
