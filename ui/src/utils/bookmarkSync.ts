/**
 * Lightweight cross-window bookmark synchronization helper.
 * Keeps `★` state and folder assignments synchronized across the main window,
 * detached popup windows, and detached hand windows on the same origin.
 */
const BOOKMARKS_CHANNEL = 'bulochka_bookmarks';
const BOOKMARKS_STORAGE_KEY = 'bulochka:bookmarks_sync';
const TAB_ID = Math.random().toString(36).slice(2, 10);
let seqCounter = 0;

export function notifyBookmarksChanged(dbIdentity?: string | null): void {
  seqCounter += 1;
  const payload = JSON.stringify({
    tab: TAB_ID,
    seq: seqCounter,
    ts: Date.now(),
    db: dbIdentity ?? '',
  });
  try {
    if (typeof BroadcastChannel !== 'undefined') {
      const ch = new BroadcastChannel(BOOKMARKS_CHANNEL);
      ch.postMessage(payload);
      ch.close();
    }
  } catch {
    // ignore channel errors
  }
  try {
    window.localStorage.setItem(BOOKMARKS_STORAGE_KEY, payload);
  } catch {
    // ignore storage errors
  }
}

export function subscribeBookmarksChanged(onChanged: () => void): () => void {
  let lastHandled = '';
  const handlePayload = (raw: unknown) => {
    if (typeof raw === 'string' && raw) {
      if (raw === lastHandled) return;
      try {
        const parsed = JSON.parse(raw) as { tab?: string };
        if (parsed?.tab === TAB_ID) return;
      } catch {
        // ignore malformed payload
      }
      lastHandled = raw;
    }
    onChanged();
  };

  let ch: BroadcastChannel | null = null;
  try {
    if (typeof BroadcastChannel !== 'undefined') {
      ch = new BroadcastChannel(BOOKMARKS_CHANNEL);
      ch.onmessage = (ev: MessageEvent) => handlePayload(ev.data);
    }
  } catch {
    ch = null;
  }

  const onStorage = (ev: StorageEvent) => {
    if (ev.key === BOOKMARKS_STORAGE_KEY && ev.newValue) {
      handlePayload(ev.newValue);
    }
  };
  window.addEventListener('storage', onStorage);

  return () => {
    window.removeEventListener('storage', onStorage);
    if (ch) {
      try {
        ch.close();
      } catch {
        // ignore
      }
    }
  };
}
