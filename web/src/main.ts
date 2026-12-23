import { createApp, watchEffect } from "vue";
import { locale } from "./i18n";
import { applyTheme, theme } from "./theme";
watchEffect(() => {
  document.documentElement.lang = locale.value;
  applyTheme(theme.value);
});
import { createRouter, createWebHashHistory } from "vue-router";
import "vue-sonner/style.css";
import "splitpanes/dist/splitpanes.css";
import "./style.css";
import App from "./App.vue";
import Workspace from "./Workspace.vue";
import Pair from "./Pair.vue";
const router = createRouter({
  history: createWebHashHistory(),
  routes: [
    { path: "/pair", component: Pair },
    { path: "/:session?", component: Workspace },
    { path: "/:pathMatch(.*)*", redirect: "/" },
  ],
});
import { clearSnapshots } from "./offline";
window.addEventListener("xh-logout", () => {
  localStorage.removeItem("xhOffline");
  localStorage.removeItem("xhPush");
  localStorage.removeItem("xhAlerts");
  localStorage.removeItem("xhDrafts");
  void clearSnapshots();
  router.replace("/pair");
});
createApp(App).use(router).mount("#app");
if ("serviceWorker" in navigator)
  navigator.serviceWorker
    .register("/sw.js")
    .then(() => navigator.serviceWorker.ready)
    .then((reg) => {
      const update = () => reg.active?.postMessage({ language: locale.value });
      navigator.serviceWorker.addEventListener("controllerchange", update);
      watchEffect(update);
    })
    .catch(() => {});
