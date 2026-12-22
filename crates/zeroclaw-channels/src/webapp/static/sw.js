// Service worker for the chat PWA.
//
// App shell is cache-first so the UI opens instantly offline; everything
// under /api/ always goes to the network. Push notifications are shown by
// the `push` handler at the bottom of this file.


const CACHE_NAME = "chat-shell-13"; // bumped 2026-12-12: retires the pre-retention-cache shell from phones

// The app may live under a reverse-proxy prefix (/nick/), so every path is
// taken relative to this worker's scope.
const BASE = new URL(self.registration.scope).pathname;
const SHELL = ["", "app.js", "style.css", "icon.png", "manifest.webmanifest"].map(
  (name) => BASE + name
);

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(CACHE_NAME)
      .then((cache) => cache.addAll(SHELL))
      .then(() => self.skipWaiting())
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE_NAME).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

// Stale-while-revalidate: open instantly from the cache, and refresh the
// cache in the background, so an upgraded zeroclaw reaches the phone on the
// next launch instead of never.
self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (url.pathname.startsWith(BASE + "api/")) return; // network only
  if (event.request.method !== "GET") return;
  if (!SHELL.includes(url.pathname)) return;
  event.respondWith(
    caches.open(CACHE_NAME).then((cache) =>
      cache.match(url.pathname).then((hit) => {
        const refresh = fetch(event.request)
          .then((res) => {
            if (res.ok) cache.put(url.pathname, res.clone());
            return res;
          })
          .catch(() => hit);
        if (hit) {
          event.waitUntil(refresh);
          return hit;
        }
        return refresh;
      })
    )
  );
});

self.addEventListener("push", (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch {
    // A push without valid JSON still shows a neutral notification.
  }
  event.waitUntil(
    self.registration.showNotification(data.title || "Chat", {
      body: data.body || "",
      tag: data.tag || "webapp",
      renotify: true,
      icon: BASE + "icon.png",
      data: { seq: data.seq },
    })
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(
    self.clients
      .matchAll({ type: "window", includeUncontrolled: true })
      .then((clientList) => {
        for (const client of clientList) {
          if ("focus" in client) return client.focus();
        }
        return self.clients.openWindow(BASE);
      })
  );
});
