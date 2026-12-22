import type { Snapshot } from "./sync";

const DB = "xh-offline";
const STORE = "snapshots";
const MAX_ENTRIES = 10;
const MAX_BYTES = 1024 * 1024;
const PRIVATE = /^(details?|thinking|images?|preview|rows)$/i;

interface Stored {
  key: string;
  device: string;
  at: number;
  snapshot: Snapshot;
}

function clean(snapshot: Snapshot): Snapshot | null {
  const json = JSON.stringify(snapshot, (key, value) =>
    PRIVATE.test(key) ? undefined : value,
  );
  if (new TextEncoder().encode(json).byteLength > MAX_BYTES) return null;
  return JSON.parse(json) as Snapshot;
}

function open(): Promise<IDBDatabase | null> {
  if (typeof indexedDB === "undefined") return Promise.resolve(null);
  return new Promise((resolve, reject) => {
    const req = indexedDB.open(DB, 1);
    req.onupgradeneeded = () => {
      if (!req.result.objectStoreNames.contains(STORE))
        req.result.createObjectStore(STORE, { keyPath: "key" });
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error ?? new Error("IndexedDB open failed"));
    req.onblocked = () => reject(new Error("IndexedDB blocked"));
  });
}

function done(tx: IDBTransaction): Promise<void> {
  return new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error ?? new Error("IndexedDB failed"));
    tx.onabort = () => reject(tx.error ?? new Error("IndexedDB aborted"));
  });
}

function read<T>(req: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error ?? new Error("IndexedDB failed"));
  });
}

export async function saveSnapshot(
  device: string,
  snapshot: Snapshot,
): Promise<void> {
  const safe = clean(snapshot);
  if (!safe) return;
  const db = await open();
  if (!db) return;
  try {
    const key = `${device}\0${safe.id}`;
    const tx = db.transaction(STORE, "readwrite");
    const store = tx.objectStore(STORE);
    const all = store.getAll();
    all.onsuccess = () => {
      const rows = all.result as Stored[];
      const at = Math.max(Date.now(), ...rows.map((row) => row.at + 1));
      const row = { key, device, at, snapshot: safe };
      store.put(row);
      const kept = [...rows.filter((x) => x.key !== key), row].sort(
        (a, b) => b.at - a.at,
      );
      for (const old of kept.slice(MAX_ENTRIES)) store.delete(old.key);
    };
    await done(tx);
  } finally {
    db.close();
  }
}

export async function loadSnapshots(): Promise<Snapshot[]> {
  const db = await open();
  if (!db) return [];
  try {
    const tx = db.transaction(STORE, "readonly");
    const finished = done(tx);
    const rows = (await read(tx.objectStore(STORE).getAll())) as Stored[];
    await finished;
    return rows
      .sort((a, b) => b.at - a.at)
      .slice(0, MAX_ENTRIES)
      .map((row) => row.snapshot);
  } finally {
    db.close();
  }
}

export async function clearSnapshots(): Promise<void> {
  const db = await open();
  if (!db) return;
  try {
    const tx = db.transaction(STORE, "readwrite");
    tx.objectStore(STORE).clear();
    await done(tx);
  } finally {
    db.close();
  }
}
