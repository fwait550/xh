<script setup lang="ts">
import { computed, nextTick, ref, watch, onMounted, onUnmounted } from "vue";
import { useRoute, useRouter } from "vue-router";
import { Splitpanes, Pane } from "splitpanes";
import {
  Plus,
  Search,
  Folder,
  MessagesSquare,
  PanelLeft,
  PanelRight,
  Bell,
  BellRing,
  LogOut,
  UsersRound,
  X,
  Terminal,
  ChevronDown,
  Check,
  HardDrive,
  Download,
  KeyRound,
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import {
  useSync,
  rpc,
  type AuthRpcReply,
  type Summary,
  type Snapshot,
  type AgentInfo,
} from "./sync";
import { clearSnapshots, loadSnapshots, saveSnapshot } from "./offline";
import { push } from "./push";
import { canMessageAgent, resolveSelectedAgent } from "./inspector/agents";
import { t, label } from "./i18n";
import Language from "./Language.vue";
import ThemeToggle from "./ThemeToggle.vue";
import { applyServerTheme, type ServerTheme } from "./theme";
import DirectoryField from "./DirectoryField.vue";
import XInput from "./components/XInput.vue";
import XSelect from "./components/XSelect.vue";
import AuthModal from "./components/AuthModal.vue";
import UsageModal from "./components/UsageModal.vue";
import AgentConversation from "./AgentConversation.vue";
import Timeline from "./Timeline.vue";
import Inspector from "./Inspector.vue";
import Composer from "./Composer.vue";

const sync = useSync();
async function exportSession() {
  try {
    const { data } = await rpc<{ data: unknown }>({
      op: "export",
      session: session.value,
    });
    const link = document.createElement("a");
    link.href = URL.createObjectURL(
      new Blob([JSON.stringify(data)], { type: "application/json" }),
    );
    link.download = `xh-${session.value}.json`;
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 3000);
  } catch (e) {
    toast.error(label((e as Error).message));
  }
}
const caching = ref(localStorage.xhOffline === "1"),
  saved = ref<Snapshot[]>([]);
let cacheTimer = 0;
async function toggleOffline() {
  caching.value = !caching.value;
  localStorage.xhOffline = caching.value ? "1" : "0";
  if (!caching.value) await clearSnapshots();
  else await cacheCurrent();
  toast.info(
    caching.value
      ? t("Offline copies enabled for up to 10 sessions on this device")
      : t("Offline copies removed"),
  );
}
async function cacheCurrent() {
  if (caching.value && sync.snapshot && user.value)
    await saveSnapshot(user.value.id, sync.snapshot);
}
watch(
  () => sync.snapshot?.seq,
  () => {
    clearTimeout(cacheTimer);
    cacheTimer = window.setTimeout(cacheCurrent, 500);
  },
);
const router = useRouter(),
  route = useRoute();
const mobile = matchMedia("(max-width: 900px)"),
  small = ref(mobile.matches),
  left = ref(!small.value),
  right = ref(!small.value),
  search = ref(""),
  create = ref<HTMLDialogElement>(),
  picking = ref(false),
  formError = ref(""),
  directory = ref(""),
  mode = ref("full"),
  selectedProvider = ref(""),
  creating = ref(false),
  authOpen = ref(false),
  authInitialProvider = ref<string | undefined>(undefined),
  usageOpen = ref(false),
  usageProvider = ref<string | undefined>(undefined),
  knownProviders = ref<string[]>([]),
  user = ref<{
    id: string;
    name: string;
    view: boolean;
    hosts: boolean;
    version: string;
    theme?: ServerTheme;
  }>(),
  offline = ref(false),
  composer = ref<InstanceType<typeof Composer>>(),
  collapsed = ref(new Set<string>());
function displayTitle(title: string) {
  return title === "New session" ? t("New session") : title;
}
const session = computed(() => String(route.params.session || "")),
  current = computed(() => sync.sessions.find((s) => s.id === session.value)),
  heading = computed(() =>
    current.value?.title ? displayTitle(current.value.title) : t("Workspace"),
  ),
  groups = computed(() => {
    const result = new Map<string, Summary[]>();
    for (const s of sync.sessions) {
      const key = s.directory || "";
      if (
        !`${displayTitle(s.title)} ${s.id} ${key}`
          .toLowerCase()
          .includes(search.value.trim().toLowerCase())
      )
        continue;
      if (!result.has(key)) result.set(key, []);
      result.get(key)!.push(s);
    }
    return [...result];
  });
const selectedAgent = ref("");
const previousAgents = ref<AgentInfo[]>([]);
watch(
  () => sync.agents,
  (_current, previous) => {
    previousAgents.value = Array.isArray(previous) ? previous : [];
  },
  { flush: "sync" },
);
const resolvedAgentName = computed(() =>
  resolveSelectedAgent(sync.agents, selectedAgent.value, previousAgents.value),
);
const agent = computed(() =>
  resolvedAgentName.value
    ? sync.agents.find((a) => a.name === resolvedAgentName.value)
    : undefined,
);
function showAgent(name: string) {
  selectedAgent.value = name;
  if (small.value) right.value = false;
}
watch(resolvedAgentName, (name) => {
  if (name !== selectedAgent.value) selectedAgent.value = name;
});
const projects = computed(() => [
  ...new Set(sync.sessions.map((s) => s.directory || "").filter(Boolean)),
]);
const providerList = computed(() => {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const name of [
    ...knownProviders.value,
    ...(sync.ready?.providers ?? []),
  ]) {
    if (name && !seen.has(name)) {
      seen.add(name);
      out.push(name);
    }
  }
  return out;
});
const providerOptions = computed(() => {
  const list = [...providerList.value];
  if (selectedProvider.value && !list.includes(selectedProvider.value)) {
    list.unshift(selectedProvider.value);
  }
  return [
    { value: "", label: t("Default provider") },
    ...list.map((p) => ({ value: p, label: p })),
  ];
});
function openAuth(provider?: string) {
  authInitialProvider.value = provider;
  authOpen.value = true;
  if (small.value) left.value = false;
}
function closeAuth() {
  authOpen.value = false;
  authInitialProvider.value = undefined;
}
function openUsage(provider?: string) {
  usageProvider.value = provider;
  usageOpen.value = true;
  if (small.value) left.value = false;
}
function closeUsage() {
  usageOpen.value = false;
  usageProvider.value = undefined;
}
function onAuthUpdated(providers: string[]) {
  knownProviders.value = providers;
}
function onNewSessionFromAuth(providerName: string) {
  closeAuth();
  showNew(providerName);
}
async function refreshKnownProviders() {
  try {
    const reply = await rpc<AuthRpcReply>({
      op: "auth",
      action: { kind: "status" },
    });
    if (reply?.type === "auth" && reply.data?.kind === "status") {
      knownProviders.value = reply.data.available_providers;
    }
  } catch {
    // Ignore when auth status is unavailable.
  }
}
const alerting = ref(localStorage.xhAlerts === "1"),
  unread = ref(new Set<string>());
function resize() {
  small.value = mobile.matches;
  left.value = right.value = !small.value;
}
const machines = ref<
    { name: string; url: string; sessions: Summary[] | null }[]
  >([]),
  machinesOpen = ref(false);
let refresh = 0;
async function refreshHosts() {
  if (!machinesOpen.value || document.hidden) return;
  try {
    const r = await fetch("/api/v1/hosts");
    if (!r.ok) throw Error("Unable to retrieve hosts");
    const rows = await r.json();
    if (machinesOpen.value) machines.value = rows;
  } catch (e) {
    toast.error(label((e as Error).message));
  }
}
function toggleMachines() {
  machinesOpen.value = !machinesOpen.value;
  clearInterval(refresh);
  if (machinesOpen.value) {
    refreshHosts();
    refresh = window.setInterval(refreshHosts, 30000);
  }
}
function showNew(preferredProvider?: string) {
  directory.value = current.value?.directory || "";
  picking.value = false;
  formError.value = "";
  mode.value = "full";
  selectedProvider.value = preferredProvider ?? sync.ready?.provider ?? "";
  if (!providerList.value.length) void refreshKnownProviders();
  nextTick(() => create.value?.showModal());
}
function go(id: string) {
  selectedAgent.value = "";
  router.push("/" + encodeURIComponent(id));
  if (small.value) left.value = right.value = false;
  unread.value.delete(id);
}
async function newSession() {
  if (creating.value || picking.value || !directory.value.trim()) return;
  creating.value = true;
  formError.value = "";
  try {
    const reply = await rpc<{ session: string }>({
      op: "create",
      directory: directory.value,
      mode: mode.value,
      ...(selectedProvider.value ? { provider: selectedProvider.value } : {}),
    });
    create.value?.close();
    go(reply.session);
  } catch (e) {
    formError.value = (e as Error).message;
  } finally {
    creating.value = false;
  }
}
async function logout() {
  try {
    const res = await fetch("/api/v1/logout", {
      method: "POST",
      headers: { "X-XH": "1" },
    });
    if (!res.ok && res.status !== 401)
      throw Error("Unable to revoke this device");
    window.dispatchEvent(new Event("xh-logout"));
  } catch (e) {
    toast.error(label((e as Error).message));
  }
}
async function connect() {
  try {
    const r = await fetch("/api/v1/me");
    if (r.status === 401) return window.dispatchEvent(new Event("xh-logout"));
    if (!r.ok) throw Error();
    user.value = await r.json();
    applyServerTheme(user.value?.theme);
    offline.value = false;
    sync.start();
    if (session.value) sync.watch(session.value);
  } catch {
    offline.value = true;
    if (caching.value) saved.value = await loadSnapshots();
  }
}
async function alerts() {
  if (!("Notification" in window))
    return toast.info(
      t("System notifications are unavailable on this device."),
    );
  if (!alerting.value && (await Notification.requestPermission()) !== "granted")
    return toast.info(t("Enable notifications in your browser settings."));
  const registered = await push(!alerting.value);
  if (alerting.value && !registered)
    return toast.error(t("Unable to disable push. Check the connection."));
  alerting.value = !alerting.value;
  localStorage.xhPush = registered && alerting.value ? "1" : "0";
  localStorage.xhAlerts = alerting.value ? "1" : "0";
  toast.success(
    alerting.value
      ? registered
        ? t("Push notifications enabled")
        : t("Notifications on while connected")
      : t("Notifications off"),
  );
}
function notify(message: "Task finished" | "Agent approval requested") {
  if (message !== "Task finished" || document.hidden) toast.info(t(message));
  if (message === "Task finished" && localStorage.xhPush === "1") return;
  if (
    document.hidden &&
    alerting.value &&
    "Notification" in window &&
    Notification.permission === "granted"
  )
    navigator.serviceWorker?.ready
      .then((reg) =>
        reg.showNotification("xh", { body: t(message), icon: "/icon.svg" }),
      )
      .catch(() => {});
}
watch(
  () => sync.sessions,
  (next, prev) => {
    for (const s of next) {
      const before = prev.find((x) => x.id === s.id);
      if (before?.running && !s.running) notify("Task finished");
      if (
        before &&
        before.seq !== s.seq &&
        (session.value !== s.id || document.hidden)
      )
        unread.value.add(s.id);
    }
  },
);
watch(
  () => sync.agents.some((a) => a.approval),
  (v) => {
    if (v) notify("Agent approval requested");
  },
);
watch(session, (id) => {
  selectedAgent.value = "";
  if (user.value) sync.watch(id);
  if (id) unread.value.delete(id);
});
watch(
  () => sync.listed,
  (loaded) => {
    if (loaded && !session.value && sync.sessions.length)
      go(sync.sessions[0].id);
  },
);
watch(
  () => sync.error,
  (msg) => {
    if (msg) toast.error(label(msg));
  },
);
watch(
  () => [unread.value.size, heading.value],
  () =>
    (document.title = `${unread.value.size ? "(" + unread.value.size + ") " : ""}${heading.value} · xh`),
  { immediate: true },
);
function draft(text: string, images?: any[]) {
  showAgent("");
  composer.value?.restore(text, images);
  if (small.value) right.value = false;
}
function visible() {
  if (!document.hidden) unread.value.delete(session.value);
}
onMounted(() => {
  connect();
  mobile.addEventListener("change", resize);
  document.addEventListener("visibilitychange", visible);
});
onUnmounted(() => {
  clearTimeout(cacheTimer);
  clearInterval(refresh);
  sync.stop();
  mobile.removeEventListener("change", resize);
  document.removeEventListener("visibilitychange", visible);
});
</script>
<template>
  <main class="desk" v-if="user" @keydown.esc="small && (left = right = false)">
    <div
      v-if="small && (left || right)"
      class="scrim"
      @click="left = right = false"
    />
    <Splitpanes>
      <Pane
        v-if="left"
        class="rail"
        :size="small ? 0 : 19"
        :min-size="small ? 0 : 16"
        :max-size="small ? 0 : 28"
      >
        <div class="brand">
          <img src="/icon.svg" alt="xh" width="24" height="24" /><span>{{
            t("Workspace")
          }}</span>
          <div class="brand-actions">
            <ThemeToggle />
            <Language />
            <button
              v-if="small"
              @click="left = false"
              :aria-label="t('Close sessions')"
            >
              <X />
            </button>
          </div>
        </div>
        <div class="rail-controls">
          <button v-if="!user.view" class="primary new" @click="showNew()">
            <Plus />{{ t("New session") }}
          </button>
          <button v-if="!user.view" class="auth-btn" @click="openAuth()">
            <KeyRound />{{ t("Subscriptions & Providers") }}
          </button>
          <label class="search"
            ><Search /><XInput
              :placeholder="t('Search sessions')"
              v-model="search"
          /></label>
        </div>
        <nav>
          <div v-if="user.hosts" class="project">
            <button @click="toggleMachines">
              <UsersRound />{{ t("Other hosts")
              }}<ChevronDown :class="{ fold: !machinesOpen }" />
            </button>
            <template v-if="machinesOpen"
              ><p v-if="!machines.length">
                {{ t("Pair hosts with xh remote.") }}
              </p>
              <div v-for="host in machines" :key="host.name" class="project">
                <a :href="host.url" target="_blank" rel="noreferrer"
                  >{{ host.name }} ·
                  {{
                    host.sessions
                      ? t("{count} active", { count: host.sessions.length })
                      : t("offline")
                  }}</a
                ><a
                  v-for="s in host.sessions || []"
                  :key="s.id"
                  :href="host.url + '/#/' + encodeURIComponent(s.id)"
                  target="_blank"
                  rel="noreferrer"
                  ><span class="dot working" /><span>{{
                    displayTitle(s.title)
                  }}</span></a
                >
              </div></template
            >
          </div>
          <div class="project" v-for="[dir, items] in groups" :key="dir">
            <button
              :title="dir"
              @click="
                collapsed.has(dir) ? collapsed.delete(dir) : collapsed.add(dir)
              "
            >
              <Folder /><strong>{{
                dir.split(/[/\\]/).pop() || dir || t("Sessions")
              }}</strong
              ><ChevronDown :class="{ fold: collapsed.has(dir) }" />
            </button>
            <template v-if="!collapsed.has(dir)"
              ><a
                v-for="s in items"
                :key="s.id"
                :href="'#/' + s.id"
                :title="displayTitle(s.title)"
                @click.prevent="go(s.id)"
                :class="{ chosen: s.id === session }"
                ><span
                  class="dot"
                  :class="{ working: s.running, unread: unread.has(s.id) }"
                /><span>{{ displayTitle(s.title) || s.id }}</span
                ><small v-if="s.queued">{{ s.queued }}</small></a
              ></template
            >
          </div>
          <p class="sessions-empty" v-if="!groups.length && sync.listed">
            {{ search ? t("No matches") : t("No sessions yet") }}
          </p>
        </nav>
        <footer>
          <div class="device-pill">
            <i :class="{ live: sync.online }" /><span>{{ user.name }}</span>
          </div>
          <button
            :aria-label="t('Offline history')"
            :title="
              caching
                ? t('Remove offline copies')
                : t('Save offline history on this device')
            "
            @click="toggleOffline"
          >
            <HardDrive :style="{ color: caching ? 'var(--accent)' : '' }" />
          </button>
          <button
            :title="t('Notifications')"
            :aria-label="t('Notifications')"
            @click="alerts"
          >
            <BellRing
              v-if="alerting"
              :style="{ color: 'var(--accent)' }"
            /><Bell v-else /></button
          ><button
            :title="t('Disconnect this device')"
            :aria-label="t('Disconnect this device')"
            @click="logout"
          >
            <LogOut />
          </button>
        </footer>
      </Pane>
      <Pane class="center" :min-size="small ? 100 : 40"
        ><header>
          <button
            class="icon-toggle"
            :aria-label="t('Sessions')"
            :title="t('Sessions')"
            @click="left = !left"
          >
            <PanelLeft />
          </button>
          <div class="title-group">
            <b>{{ heading }}</b
            ><small>{{
              sync.online
                ? current?.directory || `xh ${user.version}`
                : t("Reconnecting…")
            }}</small>
          </div>
          <span class="people" v-if="session"
            ><UsersRound />{{ sync.connected }}</span
          >
          <button
            class="icon-toggle"
            v-if="!user.view"
            :aria-label="t('Subscriptions & Providers')"
            :title="t('Subscriptions & Providers')"
            @click="openAuth()"
          >
            <KeyRound />
          </button>
          <button
            class="icon-toggle"
            v-if="session && !user.view"
            :aria-label="t('Export session')"
            :title="t('Download text history')"
            @click="exportSession"
          >
            <Download />
          </button>
          <button
            class="icon-toggle"
            :aria-label="t('Session details')"
            :title="t('Session details')"
            v-if="session"
            @click="right = !right"
          >
            <PanelRight /><i
              v-if="sync.agents.some((a) => a.approval && canMessageAgent(a))"
              class="live"
            />
          </button>
        </header>
        <template v-if="session && sync.snapshot?.id === session">
          <AgentConversation
            :session="session"
            :key="session + '-agent'"
            :agent="agent"
            :view="user.view"
            :steering="Boolean(sync.ready?.steering)"
            @back="showAgent('')"
          />
          <Timeline
            v-show="!agent"
            :sync="sync"
            :view="user.view"
            :key="session"
            @draft="draft"
          /><Composer
            v-if="!user.view"
            v-show="!agent"
            :sync="sync"
            :device="user.id"
            ref="composer"
            :key="session + '-composer'"
            @open-auth="openAuth"
            @open-usage="openUsage"
            @auth-updated="onAuthUpdated"
          />
          <div v-else-if="!agent" class="view">
            {{ t("Read-only device") }}
          </div></template
        >
        <div class="empty" v-else>
          <span class="empty-icon"><MessagesSquare :size="22" /></span>
          <h2>
            {{
              session
                ? label(sync.error || "") || t("Connecting…")
                : sync.listed
                  ? t("Your sessions")
                  : t("Connecting…")
            }}
          </h2>
          <p v-if="!session">
            {{
              user.view
                ? t("Open a session from the sidebar.")
                : t(
                    "Open a session from the sidebar or start one on this machine.",
                  )
            }}
          </p>
          <button
            class="primary"
            v-if="!user.view && !session"
            @click="showNew()"
          >
            <Plus />{{ t("New session") }}</button
          ><button v-if="session && sync.error" @click="go('')">
            {{ t("Back to workspace") }}
          </button>
        </div>
      </Pane>
      <Pane
        class="details"
        v-if="right && session && sync.snapshot"
        :size="small ? 0 : 24"
        :max-size="small ? 0 : 40"
        :min-size="small ? 0 : 22"
        ><Inspector
          :selected-agent="selectedAgent"
          :closable="small"
          @close="right = false"
          @agent="showAgent"
          :sync="sync"
          :view="user.view"
          @draft="draft"
          :key="session"
      /></Pane>
    </Splitpanes>
    <dialog
      ref="create"
      aria-labelledby="create-title"
      @close="picking = false"
      @keydown.esc.stop
    >
      <form @submit.prevent="newSession">
        <div class="dialog-head">
          <span class="dialog-badge"><Terminal :size="15" /></span>
          <b id="create-title">{{ t("New session") }}</b>
          <button
            type="button"
            @click="create?.close()"
            :aria-label="t('Close')"
          >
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
            :options="[
              { value: 'read', label: t('Read') },
              { value: 'edit', label: t('Edit') },
              { value: 'full', label: t('Full') },
            ]"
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
        <button
          class="primary"
          :disabled="creating || picking || !directory.trim()"
        >
          <Check />{{ t("Create session") }}
        </button>
      </form>
    </dialog>
    <AuthModal
      v-if="!user.view"
      :open="authOpen"
      :initial-provider="authInitialProvider"
      @close="closeAuth"
      @updated="onAuthUpdated"
      @new-session="onNewSessionFromAuth"
    />
    <UsageModal
      :open="usageOpen"
      :provider="usageProvider"
      @close="closeUsage"
    />
  </main>
  <div class="empty" v-else-if="offline">
    <p>{{ t("Cannot reach xh server.") }}</p>
    <details
      v-for="row in saved"
      :key="row.id"
      style="max-width: 750px; width: 100%; text-align: left; overflow: auto"
    >
      <summary>{{ t("Offline") }} · {{ displayTitle(row.title) }}</summary>
      <div
        v-for="turn in row.turns"
        :key="turn.id"
        style="white-space: pre-wrap; overflow-wrap: anywhere"
      >
        <p>
          <b>{{ turn.prompt }}</b>
        </p>
        {{ turn.output }}
      </div>
    </details>
    <button class="primary" @click="connect">{{ t("Retry") }}</button>
  </div>
</template>
