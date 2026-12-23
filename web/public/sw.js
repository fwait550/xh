// Cache only the application shell. Never put authenticated responses into CacheStorage.
const cacheName = "xh-shell-v1";
const shell = [
  "/",
  "/app.js",
  "/app.css",
  "/icon.svg",
  "/manifest.webmanifest",
];
self.addEventListener("install", (e) =>
  e.waitUntil(
    caches
      .open(cacheName)
      .then((c) => c.addAll(shell))
      .then(() => self.skipWaiting()),
  ),
);
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));
self.addEventListener("fetch", (e) => {
  const u = new URL(e.request.url);
  if (
    u.origin !== location.origin ||
    !shell.includes(u.pathname) ||
    e.request.method !== "GET"
  )
    return;
  e.respondWith(
    fetch(e.request)
      .then(async (res) => {
        if (res.ok) {
          const c = await caches.open(cacheName);
          await c.put(e.request, res.clone());
        }
        return res;
      })
      .catch(() => caches.match(e.request)),
  );
});
// Workers can restart while the page is closed. Keep only the language preference.
self.addEventListener("message", (e) => {
  const language = e.data?.language;
  if (language === "zh-CN" || language === "en")
    e.waitUntil(
      caches
        .open(cacheName)
        .then((c) => c.put("/xh-language", new Response(language))),
    );
});
self.addEventListener("push", (e) =>
  e.waitUntil(
    (async () => {
      const saved = await caches.match("/xh-language");
      const language = saved ? await saved.text() : navigator.language;
      await self.registration.showNotification("xh", {
        body: /^zh(?:-|$)/i.test(language) ? "任务已结束" : "A task finished",
        icon: "/icon.svg",
        tag: "xh-finished",
      });
    })(),
  ),
);
self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  e.waitUntil(self.clients.openWindow("/"));
});
