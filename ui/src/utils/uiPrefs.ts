import { api } from '../api/client';
import type { UiLang } from '../i18n';

const LOCAL_PREFIX = 'h2n5:pref:';

/**
 * Unified persistent UI preferences store backed by BOTH `window.localStorage` (instant sync read)
 * AND server-side `config.sqlite::ui_prefs_json` (survives restarts, updates, and port changes).
 */
const memPrefs = new Map<string, unknown>();
const dirtyKeys = new Set<string>();
const pendingServerPatch: Record<string, unknown> = {};
const listeners = new Set<() => void>();
let flushTimer: number | null = null;
let hydratedFromServer = false;

function readLocalRaw(key: string): { found: boolean; value: unknown } {
  try {
    const raw = window.localStorage.getItem(LOCAL_PREFIX + key);
    if (raw == null) return { found: false, value: undefined };
    return { found: true, value: JSON.parse(raw) };
  } catch {
    return { found: false, value: undefined };
  }
}

function writeLocalRaw(key: string, value: unknown): void {
  try {
    if (value === undefined || value === null) {
      window.localStorage.removeItem(LOCAL_PREFIX + key);
    } else {
      window.localStorage.setItem(LOCAL_PREFIX + key, JSON.stringify(value));
    }
  } catch {
    // ignore storage quota errors
  }
}

function scheduleServerFlush(): void {
  if (flushTimer != null) return;
  flushTimer = window.setTimeout(() => {
    flushTimer = null;
    const keys = Object.keys(pendingServerPatch);
    if (keys.length === 0) return;
    const patch: Record<string, unknown> = {};
    for (const k of keys) {
      patch[k] = pendingServerPatch[k];
      delete pendingServerPatch[k];
    }
    api.saveSettings({ patch_ui_prefs: patch }).catch(() => {
      // ignore offline transient error
    });
  }, 220);
}

export function getUiPref<T>(key: string, fallback: T): T {
  if (memPrefs.has(key)) {
    const v = memPrefs.get(key);
    return (v === undefined || v === null ? fallback : (v as T));
  }
  const local = readLocalRaw(key);
  if (local.found && local.value !== undefined && local.value !== null) {
    memPrefs.set(key, local.value);
    return local.value as T;
  }
  return fallback;
}

export function hasUiPref(key: string): boolean {
  if (memPrefs.has(key)) {
    const v = memPrefs.get(key);
    return v !== undefined && v !== null;
  }
  const local = readLocalRaw(key);
  return local.found && local.value !== undefined && local.value !== null;
}

export function setUiPref(key: string, value: unknown): void {
  dirtyKeys.add(key);
  if (value === undefined || value === null) {
    memPrefs.delete(key);
    writeLocalRaw(key, null);
    pendingServerPatch[key] = null;
  } else {
    memPrefs.set(key, value);
    writeLocalRaw(key, value);
    pendingServerPatch[key] = value;
  }
  scheduleServerFlush();
}

export function subscribeUiPrefs(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/**
 * Hydrates in-memory & localStorage prefs from server `config.sqlite::ui_prefs_json`.
 * Keys already modified by the user in the current session are never overwritten.
 */
export function hydrateUiPrefsFromServer(serverPrefs: Record<string, unknown> | null | undefined): void {
  if (!serverPrefs || typeof serverPrefs !== 'object') {
    hydratedFromServer = true;
    return;
  }
  let changed = false;
  for (const [k, v] of Object.entries(serverPrefs)) {
    if (dirtyKeys.has(k)) continue;
    if (v === undefined || v === null) {
      if (memPrefs.has(k) || readLocalRaw(k).found) {
        memPrefs.delete(k);
        writeLocalRaw(k, null);
        changed = true;
      }
      continue;
    }
    const prev = memPrefs.get(k);
    if (JSON.stringify(prev) !== JSON.stringify(v)) {
      memPrefs.set(k, v);
      writeLocalRaw(k, v);
      changed = true;
    }
  }
  hydratedFromServer = true;
  if (changed) {
    for (const fn of listeners) {
      try {
        fn();
      } catch {
        // ignore listener errors
      }
    }
  }
}

if (typeof window !== 'undefined') {
  window.addEventListener('storage', (e) => {
    if (e.storageArea !== window.localStorage || !e.key || !e.key.startsWith(LOCAL_PREFIX)) return;
    const prefKey = e.key.slice(LOCAL_PREFIX.length);
    if (e.newValue == null) {
      if (!memPrefs.has(prefKey)) return;
      memPrefs.delete(prefKey);
    } else {
      try {
        const parsed = JSON.parse(e.newValue);
        if (memPrefs.has(prefKey) && JSON.stringify(memPrefs.get(prefKey)) === JSON.stringify(parsed)) {
          return;
        }
        memPrefs.set(prefKey, parsed);
      } catch {
        return;
      }
    }
    for (const fn of listeners) {
      try {
        fn();
      } catch {
        // ignore listener errors
      }
    }
  });
}

export function isUiPrefsHydrated(): boolean {
  return hydratedFromServer;
}

/* ============================================================================
 * Canonical Date Range Specification (All | Rolling Last X Hours/Days | Range)
 * ============================================================================ */

export type RollingUnit = 'hours' | 'days';

export type DateRangeSpec =
  | { mode: 'all' }
  | { mode: 'rolling'; amount: number; unit: RollingUnit }
  | { mode: 'range'; from: string; to: string };

export const EMPTY_DATE_RANGE: DateRangeSpec = { mode: 'all' };

export function normalizeDateRangeSpec(raw: unknown): DateRangeSpec {
  if (!raw || typeof raw !== 'object') return EMPTY_DATE_RANGE;
  const obj = raw as Record<string, unknown>;
  if (obj.mode === 'rolling') {
    const amount = Math.floor(Number(obj.amount));
    const unit: RollingUnit = obj.unit === 'hours' ? 'hours' : 'days';
    if (Number.isFinite(amount) && amount >= 1 && amount <= 9999) {
      return { mode: 'rolling', amount, unit };
    }
    return EMPTY_DATE_RANGE;
  }
  if (obj.mode === 'range') {
    const from = typeof obj.from === 'string' ? obj.from.trim() : '';
    const to = typeof obj.to === 'string' ? obj.to.trim() : '';
    if (from || to) {
      return { mode: 'range', from, to };
    }
    return EMPTY_DATE_RANGE;
  }
  return EMPTY_DATE_RANGE;
}

export function isDateRangeActive(spec: DateRangeSpec): boolean {
  if (spec.mode === 'rolling') return spec.amount >= 1;
  if (spec.mode === 'range') return Boolean(spec.from.trim() || spec.to.trim());
  return false;
}

export function dateStrToUtcStart(dateStr: string): number | null {
  const s = dateStr.trim();
  if (!s) return null;
  const ms = Date.parse(`${s}T00:00:00`);
  return Number.isFinite(ms) ? Math.floor(ms / 1000) : null;
}

export function dateStrToUtcEnd(dateStr: string): number | null {
  const s = dateStr.trim();
  if (!s) return null;
  const ms = Date.parse(`${s}T23:59:59`);
  return Number.isFinite(ms) ? Math.floor(ms / 1000) : null;
}

export function resolveDateRangeTimestamps(
  spec: DateRangeSpec,
  nowMs: number = Date.now()
): { minTs: number | null; maxTs: number | null } {
  if (spec.mode === 'rolling') {
    const multSec = spec.unit === 'hours' ? 3600 : 86400;
    const minTs = Math.floor(nowMs / 1000) - Math.max(1, Math.floor(spec.amount)) * multSec;
    return { minTs, maxTs: null };
  }
  if (spec.mode === 'range') {
    return {
      minTs: dateStrToUtcStart(spec.from),
      maxTs: dateStrToUtcEnd(spec.to),
    };
  }
  return { minTs: null, maxTs: null };
}

function fmtShortDay(isoDate: string): string {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(isoDate.trim());
  if (!m) return isoDate;
  return `${m[3]}.${m[2]}`;
}

export function formatDateRangeBadge(spec: DateRangeSpec, lang: UiLang): string {
  if (spec.mode === 'rolling') {
    if (spec.unit === 'hours') {
      return lang === 'en' ? `${spec.amount}h` : `${spec.amount}ч`;
    }
    return lang === 'en' ? `${spec.amount}d` : `${spec.amount}д`;
  }
  if (spec.mode === 'range') {
    const f = spec.from.trim();
    const t = spec.to.trim();
    if (f && t) return `${fmtShortDay(f)}–${fmtShortDay(t)}`;
    if (f) return `${lang === 'en' ? 'from' : 'с'} ${fmtShortDay(f)}`;
    if (t) return `${lang === 'en' ? 'to' : 'до'} ${fmtShortDay(t)}`;
  }
  return '';
}

export function dateRangeEquals(a: DateRangeSpec, b: DateRangeSpec): boolean {
  if (a.mode !== b.mode) return false;
  if (a.mode === 'rolling' && b.mode === 'rolling') {
    return a.amount === b.amount && a.unit === b.unit;
  }
  if (a.mode === 'range' && b.mode === 'range') {
    return a.from === b.from && a.to === b.to;
  }
  return true;
}
