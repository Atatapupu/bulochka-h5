import { useCallback, useEffect, useState } from 'react';
import { api } from '../../api/client';

export const BULOCHKA_ASK_FONT_STORAGE_KEY = 'h2n5_bulochka_ask_font_px';
export const BULOCHKA_ASK_FONT_MIN = 12;
export const BULOCHKA_ASK_FONT_MAX = 22;
export const BULOCHKA_ASK_FONT_DEFAULT = 14;

const CHANNEL_NAME = 'h2n5_bulochka_ask_v1';
const LOCAL_SYNC_EVENT = 'h2n5:bulochka-ask-sync';

export interface BulochkaHandSummarySnapshot {
  room?: string | null;
  tournamentTitle?: string | null;
  roomHandId?: string | null;
  heroName?: string | null;
  position?: string | null;
  holeCards?: string[] | null;
  boardCards?: string[] | null;
}

export interface ActiveBulochkaHandTarget {
  src: 'local' | 'cabinet' | 'study';
  handUid?: number | null;
  targetPlayerId?: number | null;
  aliasId?: number | null;
  cabinetHandId?: string | null;
  studyEvalKey?: string | null;
  focusDecIndex?: number | null;
  dbPath?: string | null;
  dbUuid?: string | null;
  summary?: BulochkaHandSummarySnapshot | null;
}

export type BulochkaAskSyncEvent =
  | { type: 'active-hand'; target: ActiveBulochkaHandTarget; ts: number }
  | { type: 'ask-updated'; handKey: string; sourceId?: string; ts: number }
  | { type: 'font-px'; fontPx: number; ts: number };

let sharedChannel: BroadcastChannel | null = null;
function getChannel(): BroadcastChannel | null {
  if (typeof BroadcastChannel === 'undefined') return null;
  if (!sharedChannel) {
    try {
      sharedChannel = new BroadcastChannel(CHANNEL_NAME);
    } catch {
      return null;
    }
  }
  return sharedChannel;
}

function postSyncEvent(ev: BulochkaAskSyncEvent): void {
  try {
    getChannel()?.postMessage(ev);
  } catch {
    // ignore channel failures
  }
  if (typeof window !== 'undefined') {
    window.dispatchEvent(new CustomEvent<BulochkaAskSyncEvent>(LOCAL_SYNC_EVENT, { detail: ev }));
  }
}

export function clampBulochkaAskFontPx(raw: unknown): number {
  const n = Number(raw);
  if (!Number.isFinite(n)) return BULOCHKA_ASK_FONT_DEFAULT;
  return Math.max(BULOCHKA_ASK_FONT_MIN, Math.min(BULOCHKA_ASK_FONT_MAX, Math.round(n)));
}

export function readBulochkaAskFontPx(): number {
  if (typeof window === 'undefined') return BULOCHKA_ASK_FONT_DEFAULT;
  try {
    const raw = window.localStorage.getItem(BULOCHKA_ASK_FONT_STORAGE_KEY);
    if (raw == null || raw === '') return BULOCHKA_ASK_FONT_DEFAULT;
    return clampBulochkaAskFontPx(raw);
  } catch {
    return BULOCHKA_ASK_FONT_DEFAULT;
  }
}

export function writeBulochkaAskFontPx(next: number): number {
  const clamped = clampBulochkaAskFontPx(next);
  if (typeof window !== 'undefined') {
    try {
      window.localStorage.setItem(BULOCHKA_ASK_FONT_STORAGE_KEY, String(clamped));
    } catch {
      // ignore storage failures
    }
  }
  postSyncEvent({ type: 'font-px', fontPx: clamped, ts: Date.now() });
  return clamped;
}

export function useBulochkaAskFontPx(): [
  number,
  (next: number | ((cur: number) => number)) => void,
] {
  const [fontPx, setFontPxState] = useState<number>(() => readBulochkaAskFontPx());

  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === BULOCHKA_ASK_FONT_STORAGE_KEY) {
        setFontPxState(clampBulochkaAskFontPx(e.newValue ?? BULOCHKA_ASK_FONT_DEFAULT));
      }
    };
    window.addEventListener('storage', onStorage);
    const unsub = subscribeBulochkaAskSync((ev) => {
      if (ev.type === 'font-px') {
        setFontPxState(clampBulochkaAskFontPx(ev.fontPx));
      }
    });
    return () => {
      window.removeEventListener('storage', onStorage);
      unsub();
    };
  }, []);

  const setFontPx = useCallback((next: number | ((cur: number) => number)) => {
    setFontPxState((prev) => {
      const target = typeof next === 'function' ? next(prev) : next;
      return writeBulochkaAskFontPx(target);
    });
  }, []);

  return [fontPx, setFontPx];
}

export function normalizeAskDbPath(raw?: string | null): string {
  return (raw ?? '')
    .trim()
    .replace(/^\\\\\?\\/, '')
    .replace(/\\/g, '/')
    .replace(/\/+$/, '')
    .toLowerCase();
}

export function bulochkaHandTargetKey(t: ActiveBulochkaHandTarget): string {
  const cab = t.cabinetHandId?.trim();
  if (t.src === 'cabinet' && cab) return `cab:${cab}`;
  const ev = t.studyEvalKey?.trim();
  if (t.src === 'study' && ev) return `study:${ev}`;
  if (cab) return `cab:${cab}`;
  if (ev) return `study:${ev}`;
  const uid = t.handUid ?? 0;
  if (uid > 0) {
    const dbIdent = t.dbUuid?.trim() || normalizeAskDbPath(t.dbPath);
    return `local:${dbIdent}:${uid}:${t.targetPlayerId ?? 0}:${t.aliasId ?? 0}`;
  }
  return '';
}

export function broadcastActiveBulochkaHand(target: ActiveBulochkaHandTarget): void {
  if (!bulochkaHandTargetKey(target)) return;
  postSyncEvent({ type: 'active-hand', target, ts: Date.now() });
}

export function broadcastBulochkaAskUpdated(handKey: string, sourceId?: string): void {
  const k = handKey.trim();
  if (!k) return;
  postSyncEvent({ type: 'ask-updated', handKey: k, sourceId, ts: Date.now() });
}

export function subscribeBulochkaAskSync(cb: (ev: BulochkaAskSyncEvent) => void): () => void {
  let ch: BroadcastChannel | null = null;
  const onMsg = (msg: MessageEvent<BulochkaAskSyncEvent>) => {
    if (msg?.data && typeof msg.data === 'object') cb(msg.data);
  };
  if (typeof BroadcastChannel !== 'undefined') {
    try {
      ch = new BroadcastChannel(CHANNEL_NAME);
      ch.addEventListener('message', onMsg);
    } catch {
      ch = null;
    }
  }
  const onLocal = (e: Event) => {
    const det = (e as CustomEvent<BulochkaAskSyncEvent>).detail;
    if (det) cb(det);
  };
  if (typeof window !== 'undefined') {
    window.addEventListener(LOCAL_SYNC_EVENT, onLocal);
  }
  return () => {
    if (ch) {
      ch.removeEventListener('message', onMsg);
      ch.close();
    }
    if (typeof window !== 'undefined') {
      window.removeEventListener(LOCAL_SYNC_EVENT, onLocal);
    }
  };
}

export async function detachBulochkaAskToWindow(opts: {
  src?: 'local' | 'cabinet' | 'study';
  handUid?: number | null;
  targetPlayerId?: number | null;
  aliasId?: number | null;
  cabinetHandId?: string | null;
  studyEvalKey?: string | null;
  focusDecIndex?: number | null;
  dbPath?: string | null;
  dbUuid?: string | null;
  title?: string | null;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}): Promise<void> {
  const cab = opts.cabinetHandId?.trim() || null;
  const study = opts.studyEvalKey?.trim() || null;
  const src: 'local' | 'cabinet' | 'study' =
    opts.src ?? (cab ? 'cabinet' : study ? 'study' : 'local');
  try {
    const res = await api.openBulochkaAskWindow({
      src,
      hand_uid: opts.handUid ?? null,
      target_player_id: opts.targetPlayerId ?? null,
      alias_id: opts.aliasId ?? null,
      cabinet_hand_id: cab,
      study_eval_key: study,
      focus_dec_index: opts.focusDecIndex ?? null,
      db_path: opts.dbPath ?? null,
      db_uuid: opts.dbUuid ?? null,
      title: opts.title ?? null,
    });
    if (!res.native) {
      const url = `${window.location.origin}/?${res.query}`;
      const left = Math.max(40, Math.round(window.screenX + 80));
      const top = Math.max(40, Math.round(window.screenY + 40));
      window.open(
        url,
        'h2n5_bulochka_ask',
        `popup=yes,width=${res.width},height=${res.height},left=${left},top=${top},resizable=yes`
      );
    }
  } catch (err: unknown) {
    opts.onNotify?.(
      'bad',
      err instanceof Error ? err.message : 'Failed to open detached Bulochka window'
    );
  }
}
