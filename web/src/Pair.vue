<script setup lang="ts">
import { ref, watchEffect } from "vue";
import { label, t } from "./i18n";
import Language from "./Language.vue";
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
        <img src="/icon.svg" width="38" alt="xh" /> {{ t("Workspace")
        }}<Language />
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
        <Terminal :size="18" /><code>xh web pair</code
        ><button type="button" :aria-label="t('Copy command')" @click="copy">
          <Check v-if="copied" /><Copy v-else />
        </button>
      </div>
      <form @submit.prevent="pair">
        <label
          >{{ t("Device name") }}
          <div>
            <MonitorSmartphone /><XInput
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
          <div>
            <KeyRound /><XInput
              type="password"
              required
              autocomplete="off"
              :placeholder="t('Paste code')"
              v-model="code"
            /></div
        ></label>
        <span role="alert" v-if="error">{{ label(error) }}</span
        ><button
          class="primary"
          :disabled="busy || !name.trim() || !code.trim()"
        >
          {{ busy ? t("Connecting…") : t("Connect device") }} <ArrowRight />
        </button>
      </form>
      <footer>
        {{
          t(
            "Only pair devices you trust. Control access lets this device run tasks on your machine.",
          )
        }}
      </footer>
    </section>
  </main>
</template>
<style scoped>
.pair {
  background:
    radial-gradient(ellipse at 50% 0%, var(--soft), transparent 70%),
    var(--panel);
  display: grid;
  place-items: center;
  min-height: 100%;
  padding: 24px 18px;
  overflow: auto;
  height: 100%;
}
section {
  width: min(408px, 100%);
  background: var(--bg);
  padding: 34px;
  border-radius: 20px;
  border: 1px solid var(--line);
  box-shadow: 0 18px 60px #12352d0c;
}
header,
.command,
label div {
  display: flex;
  align-items: center;
  gap: 10px;
}
header {
  font-size: 18px;
  font-weight: 650;
  letter-spacing: -0.5px;
}
h1 {
  font-size: 26px;
  letter-spacing: -1px;
  margin: 28px 0 8px;
}
p,
footer {
  color: var(--muted);
  font-size: 14px;
  line-height: 1.55;
  margin: 0;
}
.command {
  margin: 18px 0 24px;
  background: var(--panel);
  padding: 8px 10px 8px 14px;
  border: 1px solid var(--line);
  border-radius: 10px;
}
.command code {
  flex: 1;
}
form {
  display: grid;
  gap: 17px;
}
label {
  font-weight: 550;
  font-size: 13px;
}
label div {
  margin-top: 7px;
  border: 1px solid var(--line);
  padding: 0 12px;
  border-radius: 9px;
  color: var(--muted);
}
label div:focus-within {
  border-color: var(--accent);
}
input {
  padding: 12px 0;
  flex: 1;
  min-width: 0;
  font-weight: 400;
  color: var(--fg);
}
footer {
  font-size: 12px;
  margin-top: 18px;
}
form button {
  height: 44px;
}
span {
  color: var(--danger);
}
@media (max-width: 480px) {
  section {
    padding: 23px;
  }
  input {
    font-size: 16px;
  }
}
</style>
