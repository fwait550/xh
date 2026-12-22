const PUSH_URL = "/api/v1/push";

type PushRequest =
  | { action: "key" }
  | { action: "unsubscribe" }
  | { action: "subscribe"; subscription: PushSubscriptionJSON };

type PushResponse = Record<string, unknown>;

async function post(body: PushRequest): Promise<PushResponse | null> {
  try {
    const response = await fetch(
      new URL(PUSH_URL, location.origin).toString(),
      {
        method: "POST",
        credentials: "same-origin",
        cache: "no-store",
        headers: { "Content-Type": "application/json", "X-XH": "1" },
        body: JSON.stringify(body),
      },
    );
    if (!response.ok) return null;
    const value: unknown = await response.json();
    return typeof value === "object" && value !== null
      ? (value as PushResponse)
      : null;
  } catch {
    return null;
  }
}

function supported(): boolean {
  return (
    typeof navigator !== "undefined" &&
    "serviceWorker" in navigator &&
    typeof window !== "undefined" &&
    "PushManager" in window &&
    "Notification" in window
  );
}

function decodeBase64Url(value: string): Uint8Array<ArrayBuffer> {
  const raw = value.replace(/=+$/, "");
  if (!raw || !/^[A-Za-z0-9_-]+$/.test(raw)) {
    throw new Error("Invalid push key");
  }
  const padded =
    raw.replace(/-/g, "+").replace(/_/g, "/") +
    "=".repeat((4 - (raw.length % 4)) % 4);
  const binary = atob(padded);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function encodeBase64Url(buffer: ArrayBuffer): string {
  const bytes = new Uint8Array(buffer);
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary)
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "");
}

async function subscriptionBody(
  subscription: PushSubscription,
): Promise<PushSubscriptionJSON | null> {
  const json = subscription.toJSON();
  let p256dh = json.keys?.p256dh;
  let auth = json.keys?.auth;
  if (!p256dh) {
    const key = await subscription.getKey("p256dh");
    if (key) p256dh = encodeBase64Url(key);
  }
  if (!auth) {
    const key = await subscription.getKey("auth");
    if (key) auth = encodeBase64Url(key);
  }
  const endpoint = json.endpoint ?? subscription.endpoint;
  if (!endpoint || !p256dh || !auth) return null;
  return {
    endpoint,
    expirationTime: json.expirationTime ?? null,
    keys: { p256dh, auth },
  };
}

async function usesKey(
  subscription: PushSubscription,
  applicationServerKey: Uint8Array<ArrayBuffer>,
): Promise<boolean> {
  const current = subscription.options.applicationServerKey;
  if (!current) return false;
  const existing = new Uint8Array(current);
  return (
    existing.length === applicationServerKey.length &&
    existing.every((byte, index) => byte === applicationServerKey[index])
  );
}

async function disablePush(): Promise<boolean> {
  let subscription: PushSubscription | null = null;
  try {
    if (typeof navigator !== "undefined" && "serviceWorker" in navigator) {
      const registration = await navigator.serviceWorker.getRegistration();
      subscription =
        (await registration?.pushManager.getSubscription()) ?? null;
    }
  } catch {
    // The server-side subscription is authoritative.
  }
  const response = await post({ action: "unsubscribe" });
  if (response?.ok !== true) return false;
  if (subscription) {
    try {
      await subscription.unsubscribe();
    } catch {
      // The server will no longer send to this endpoint.
    }
  }
  return true;
}

/**
 * Enables or disables Web Push notifications for this browser device.
 * Returns true only when the server accepted the change.
 */
export async function push(enable: boolean): Promise<boolean> {
  if (!enable) return disablePush();
  if (!supported()) return false;
  try {
    if (Notification.permission === "denied") return false;
    if (
      Notification.permission === "default" &&
      (await Notification.requestPermission()) !== "granted"
    ) {
      return false;
    }
    if (Notification.permission !== "granted") return false;

    const keyResponse = await post({ action: "key" });
    if (typeof keyResponse?.key !== "string") return false;
    const applicationServerKey = decodeBase64Url(keyResponse.key);
    const registration = await navigator.serviceWorker.ready;
    let subscription = await registration.pushManager.getSubscription();
    if (subscription && !(await usesKey(subscription, applicationServerKey))) {
      await subscription.unsubscribe();
      subscription = null;
    }
    subscription ??= await registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey,
    });
    const subscriptionJson = await subscriptionBody(subscription);
    if (!subscriptionJson) return false;
    const response = await post({
      action: "subscribe",
      subscription: subscriptionJson,
    });
    return response?.ok === true;
  } catch {
    return false;
  }
}
