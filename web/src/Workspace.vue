<script setup lang="ts">
import { computed, ref, watch, onMounted, onUnmounted } from "vue";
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
} from "lucide-vue-next";
import { toast } from "vue-sonner";
import { useSync, rpc, type Summary, type Snapshot } from "./sync";
import { clearSnapshots, loadSnapshots, saveSnapshot } from "./offline";
import { push } from "./push";
import { HardDrive, Download } from "lucide-vue-next";
const sync = useSync(),
  transfer = ref<HTMLInputElement>();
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
    toast.error((e as Error).message);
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
      ? "Offline copies enabled for up to 10 sessions on this device"
      : "Offline copies removed",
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
import Timeline from "./Timeline.vue";
import Inspector from "./Inspector.vue";
import Composer from "./Composer.vue";
const router = useRouter(),
  route = useRoute();
const mobile = matchMedia("(max-width: 900px)"),
  small = ref(mobile.matches),
  left = ref(!small.value),
  right = ref(!small.value),
  search = ref(""),
  create = ref<HTMLDialogElement>(),
  title = ref(""),
  directory = ref(""),
  mode = ref("read"),
  creating = ref(false),
  user = ref<{
    id: string;
    name: string;
    view: boolean;
    hosts: boolean;
    version: string;
  }>(),
  offline = ref(false),
  composer = ref<InstanceType<typeof Composer>>(),
  collapsed = ref(new Set<string>());
const session = computed(() => String(route.params.session || "")),
  current = computed(() => sync.sessions.find((s) => s.id === session.value)),
  groups = computed(() => {
    const result = new Map<string, Summary[]>();
    for (const s of sync.sessions) {
      const key = s.directory || "";
      if (
        !`${s.title} ${s.id} ${key}`
          .toLowerCase()
          .includes(search.value.trim().toLowerCase())
      )
        continue;
      if (!result.has(key)) result.set(key, []);
      result.get(key)!.push(s);
    }
    return [...result];
  });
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
    toast.error((e as Error).message);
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
function showNew() {
  directory.value = current.value?.directory || "";
  if (transfer.value) transfer.value.value = "";
  title.value = "";
  create.value?.showModal();
}
function go(id: string) {
  router.push("/" + encodeURIComponent(id));
  if (small.value) left.value = right.value = false;
  unread.value.delete(id);
}
async function newSession() {
  creating.value = true;
  try {
    const target = {
      title: title.value.trim() || undefined,
      directory: directory.value.trim() || undefined,
      mode: mode.value,
    };
    const file = transfer.value?.files?.[0];
    if (file && file.size > 2 * 1024 * 1024)
      throw Error("Choose an xh archive up to 2 MiB");
    const reply = await rpc<{ session: string }>(
      file
        ? { op: "import", target, data: JSON.parse(await file.text()) }
        : { op: "create", ...target },
    );
    create.value?.close();
    go(reply.session);
  } catch (e) {
    toast.error((e as Error).message);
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
    toast.error((e as Error).message);
  }
}
async function connect() {
  try {
    const r = await fetch("/api/v1/me");
    if (r.status === 401) return window.dispatchEvent(new Event("xh-logout"));
    if (!r.ok) throw Error();
    user.value = await r.json();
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
    return toast.info("System notifications are unavailable on this device.");
  if (!alerting.value && (await Notification.requestPermission()) !== "granted")
    return toast.info("Enable notifications in your browser settings.");
  const registered = await push(!alerting.value);
  if (alerting.value && !registered)
    return toast.error("Unable to disable push. Check the connection.");
  alerting.value = !alerting.value;
  localStorage.xhPush = registered && alerting.value ? "1" : "0";
  localStorage.xhAlerts = alerting.value ? "1" : "0";
  toast.success(
    alerting.value
      ? registered
        ? "Push notifications enabled"
        : "Notifications on while connected"
      : "Notifications off",
  );
}
function notify(message: string) {
  if (message !== "Task finished" || document.hidden) toast.info(message);
  if (message === "Task finished" && localStorage.xhPush === "1") return;
  if (
    document.hidden &&
    alerting.value &&
    "Notification" in window &&
    Notification.permission === "granted"
  )
    navigator.serviceWorker?.ready
      .then((reg) =>
        reg.showNotification("xh", { body: message, icon: "/icon.svg" }),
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
    if (msg) toast.error(msg);
  },
);
watch(
  () => [unread.value.size, current.value?.title],
  () =>
    (document.title = `${unread.value.size ? "(" + unread.value.size + ") " : ""}${current.value?.title || "Workspace"} · xh`),
);
function draft(text: string, images?: any[]) {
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
        :size="small ? 0 : 20"
        :min-size="small ? 0 : 17"
        :max-size="small ? 0 : 28"
      >
        <div class="brand">
          <img src="/icon.svg" alt="xh" width="29" />Workspace<button
            v-if="small"
            @click="left = false"
            aria-label="Close sessions"
          >
            <X />
          </button>
        </div>
        <button v-if="!user.view" class="primary new" @click="showNew">
          <Plus />New session
        </button>
        <label class="search"
          ><Search /><input placeholder="Search sessions" v-model="search"
        /></label>
        <nav>
          <div v-if="user.hosts" class="project">
            <button @click="toggleMachines">
              <UsersRound />Other hosts<ChevronDown
                :class="{ fold: !machinesOpen }"
              />
            </button>
            <template v-if="machinesOpen"
              ><p v-if="!machines.length">Pair hosts with xh remote.</p>
              <div v-for="host in machines" :key="host.name" class="project">
                <a :href="host.url" target="_blank" rel="noreferrer"
                  >{{ host.name }} ·
                  {{
                    host.sessions ? host.sessions.length + " active" : "offline"
                  }}</a
                ><a
                  v-for="s in host.sessions || []"
                  :key="s.id"
                  :href="host.url + '/#/' + encodeURIComponent(s.id)"
                  target="_blank"
                  rel="noreferrer"
                  ><span class="dot working" /><span>{{ s.title }}</span></a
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
                dir.split(/[/\\]/).pop() || dir || "Sessions"
              }}</strong
              ><ChevronDown :class="{ fold: collapsed.has(dir) }" />
            </button>
            <template v-if="!collapsed.has(dir)"
              ><a
                v-for="s in items"
                :key="s.id"
                :href="'#/' + s.id"
                :title="s.title"
                @click.prevent="go(s.id)"
                :class="{ chosen: s.id === session }"
                ><span
                  class="dot"
                  :class="{ working: s.running, unread: unread.has(s.id) }"
                /><span>{{ s.title || s.id }}</span
                ><small v-if="s.queued">{{ s.queued }}</small></a
              ></template
            >
          </div>
          <p v-if="!groups.length && sync.listed">
            {{ search ? "No matches" : "No sessions yet" }}
          </p>
        </nav>
        <footer>
          <button
            aria-label="Offline history"
            :title="
              caching
                ? 'Remove offline copies'
                : 'Save offline history on this device'
            "
            @click="toggleOffline"
          >
            <HardDrive :style="{ color: caching ? 'var(--accent)' : '' }" />
          </button>
          <div>
            <i :class="{ live: sync.online }" /><span>{{ user.name }}</span>
          </div>
          <button
            title="Notifications"
            aria-label="Notifications"
            @click="alerts"
          >
            <BellRing v-if="alerting" /><Bell v-else /></button
          ><button
            title="Disconnect this device"
            aria-label="Disconnect this device"
            @click="logout"
          >
            <LogOut />
          </button>
        </footer>
      </Pane>
      <Pane class="center" :min-size="small ? 100 : 38"
        ><header>
          <button aria-label="Sessions" title="Sessions" @click="left = !left">
            <PanelLeft />
          </button>
          <div>
            <b>{{ current?.title || "Workspace" }}</b
            ><small>{{
              sync.online
                ? current?.directory || `xh ${user.version}`
                : "Reconnecting…"
            }}</small>
          </div>
          <button
            v-if="session && !user.view"
            aria-label="Export session"
            title="Download text history"
            @click="exportSession"
          >
            <Download />
          </button>
          <span class="people" v-if="session"
            ><UsersRound />{{ sync.connected }}</span
          ><button
            aria-label="Session details"
            title="Session details"
            v-if="session"
            @click="right = !right"
          >
            <PanelRight /><i
              v-if="sync.agents.some((a) => a.approval)"
              class="live"
            />
          </button>
        </header>
        <template v-if="session && sync.snapshot?.id === session"
          ><Timeline
            :sync="sync"
            :view="user.view"
            :key="session"
            @draft="draft"
          /><Composer
            v-if="!user.view"
            :sync="sync"
            :device="user.id"
            ref="composer"
            :key="session + '-composer'"
          />
          <div v-else class="view">Read-only device</div></template
        >
        <div class="empty" v-else>
          <MessagesSquare :size="34" />
          <h2>
            {{
              session
                ? sync.error || "Connecting…"
                : sync.listed
                  ? "Your sessions"
                  : "Connecting…"
            }}
          </h2>
          <p v-if="!session">
            Open a session from the sidebar{{
              user.view ? "." : " or start one on this machine."
            }}
          </p>
          <button
            class="primary"
            v-if="!user.view && !session"
            @click="showNew"
          >
            <Plus />New session</button
          ><button v-if="session && sync.error" @click="go('')">
            Back to workspace
          </button>
        </div>
      </Pane>
      <Pane
        class="details"
        v-if="right && session && sync.snapshot"
        :size="small ? 0 : 25"
        :max-size="small ? 0 : 40"
        :min-size="small ? 0 : 24"
        ><button class="close" v-if="small" @click="right = false">
          <X /> Close</button
        ><Inspector
          :sync="sync"
          :view="user.view"
          @draft="draft"
          :key="session"
      /></Pane>
    </Splitpanes>
    <dialog ref="create">
      <form @submit.prevent="newSession">
        <div>
          <Terminal /><b>New session</b
          ><button type="button" @click="create?.close()" aria-label="Close">
            <X />
          </button>
        </div>
        <label
          >Title<input
            autofocus
            placeholder="Session name"
            maxlength="100"
            v-model="title"
        /></label>
        <label
          >Working directory<input
            required
            placeholder="Absolute path on the host"
            list="projects"
            v-model="directory" /><datalist id="projects">
            <option
              v-for="[path] in groups"
              :key="path"
              :value="path"
            /></datalist
        ></label>
        <label
          >Import text history (optional)<input
            ref="transfer"
            type="file"
            accept="application/json,.json" /></label
        ><label
          >Tool access<select v-model="mode">
            <option value="read">Read files</option>
            <option value="edit">Read and edit files</option>
            <option value="full">Full access including shell</option>
          </select></label
        ><small
          >Tools run with the host account’s permissions, including outside this
          directory.</small
        >
        <button class="primary" :disabled="creating">
          <Check />Create session
        </button>
      </form>
    </dialog>
  </main>
  <div class="empty" v-else-if="offline">
    <p>Cannot reach xh server.</p>
    <details
      v-for="row in saved"
      :key="row.id"
      style="max-width: 750px; width: 100%; text-align: left; overflow: auto"
    >
      <summary>Offline · {{ row.title }}</summary>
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
    <button class="primary" @click="connect">Retry</button>
  </div>
</template>
