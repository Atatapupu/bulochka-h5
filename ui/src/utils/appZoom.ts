import { api } from '../api/client';
import { getUiPref, setUiPref, subscribeUiPrefs } from './uiPrefs';

export const APP_ZOOM_CHANGED_EVENT = 'h2n5:app-zoom-changed';
export const APP_ZOOM_PRESETS = [0.75, 0.85, 1.0, 1.15, 1.25] as const;

const APP_ZOOM_STORAGE_KEY = 'h2n5:app-zoom';

let nativeDesktopZoom: boolean | null = null;
let currentZoom = 1.0;

/**
 * Clamp and round interface zoom factor to 2 decimal places (`0.50`–`2.00`), falling back to `1.0`.
 */
export function normalizeAppZoom(raw: unknown): number {
  const n = Number(raw);
  if (!Number.isFinite(n) || n <= 0) return 1.0;
  const clamped = Math.max(0.5, Math.min(2.0, n));
  return Math.round(clamped * 100) / 100;
}

function applyCssZoomIfStandalone(z: number): void {
  if (typeof document === 'undefined') return;
  const rootStyle = document.documentElement.style as CSSStyleDeclaration & { zoom?: string };
  if (nativeDesktopZoom === true) {
    // Native WebView2 handles ZoomFactor natively — CSS zoom must stay empty to prevent double-zoom.
    rootStyle.zoom = '';
    rootStyle.removeProperty('--pd-app-zoom');
    return;
  }
  if (nativeDesktopZoom === false) {
    const isDefault = Math.abs(z - 1.0) < 0.005;
    rootStyle.zoom = isDefault ? '' : String(z);
    if (isDefault) rootStyle.removeProperty('--pd-app-zoom');
    else rootStyle.setProperty('--pd-app-zoom', String(z));
  }
}

function emitZoomChanged(zoom: number): void {
  if (typeof window === 'undefined') return;
  window.dispatchEvent(
    new CustomEvent<{ zoom: number }>(APP_ZOOM_CHANGED_EVENT, { detail: { zoom } })
  );
}

export function getCurrentAppZoom(): number {
  return currentZoom;
}

export function isNativeAppZoom(): boolean {
  return nativeDesktopZoom === true;
}

export function subscribeAppZoom(listener: (zoom: number) => void): () => void {
  if (typeof window === 'undefined') return () => {};
  const handler = (e: Event) => {
    const detailZoom = (e as CustomEvent<{ zoom?: number }>).detail?.zoom;
    listener(detailZoom !== undefined ? normalizeAppZoom(detailZoom) : currentZoom);
  };
  window.addEventListener(APP_ZOOM_CHANGED_EVENT, handler);
  return () => {
    window.removeEventListener(APP_ZOOM_CHANGED_EVENT, handler);
  };
}

/**
 * Initialize app-wide zoom state from `/api/windows/zoom` and keep standalone/native views synced.
 */
export function initAppZoom(): () => void {
  if (typeof window === 'undefined') return () => {};
  let disposed = false;

  const onNativeEvent = (e: Event) => {
    const detailZoom = (e as CustomEvent<{ zoom?: number }>).detail?.zoom;
    if (detailZoom === undefined) return;
    const z = normalizeAppZoom(detailZoom);
    if (Math.abs(z - currentZoom) >= 0.005) {
      currentZoom = z;
      if (nativeDesktopZoom === false) {
        applyCssZoomIfStandalone(z);
      }
    }
  };
  window.addEventListener(APP_ZOOM_CHANGED_EVENT, onNativeEvent);

  const unsubPrefs = subscribeUiPrefs(() => {
    if (nativeDesktopZoom !== false) return;
    const pref = getUiPref<unknown>('app_zoom', null);
    const next = pref !== null ? normalizeAppZoom(pref) : 1.0;
    if (Math.abs(next - currentZoom) >= 0.005) {
      currentZoom = next;
      applyCssZoomIfStandalone(next);
      emitZoomChanged(next);
    }
  });

  void api
    .getWindowZoom()
    .then((res) => {
      if (disposed) return;
      nativeDesktopZoom = Boolean(res.native);
      let next = normalizeAppZoom(res.zoom);
      if (!nativeDesktopZoom && Math.abs(next - 1.0) < 0.005) {
        // Fallback to localStorage if server config had not stored standalone zoom yet.
        try {
          const rawLocal = window.localStorage.getItem(APP_ZOOM_STORAGE_KEY);
          if (rawLocal) {
            next = normalizeAppZoom(rawLocal);
          }
        } catch {
          // ignore
        }
      }
      currentZoom = next;
      applyCssZoomIfStandalone(next);
      emitZoomChanged(next);
    })
    .catch(() => {
      // ignore transient startup errors
    });

  return () => {
    disposed = true;
    window.removeEventListener(APP_ZOOM_CHANGED_EVENT, onNativeEvent);
    unsubPrefs();
  };
}

/**
 * Set whole-app interface zoom factor (`0.50`–`2.00`), persisting to desktop settings or `ui_prefs`.
 */
export async function setAppZoom(next: number): Promise<number> {
  const z = normalizeAppZoom(next);
  try {
    const res = await api.setWindowZoom(z);
    nativeDesktopZoom = Boolean(res.native);
    currentZoom = normalizeAppZoom(res.zoom);
    if (!nativeDesktopZoom) {
      setUiPref('app_zoom', Math.abs(currentZoom - 1.0) < 0.005 ? null : currentZoom);
      try {
        if (Math.abs(currentZoom - 1.0) < 0.005) {
          window.localStorage.removeItem(APP_ZOOM_STORAGE_KEY);
        } else {
          window.localStorage.setItem(APP_ZOOM_STORAGE_KEY, String(currentZoom));
        }
      } catch {
        // ignore
      }
    }
    applyCssZoomIfStandalone(currentZoom);
    emitZoomChanged(currentZoom);
    return currentZoom;
  } catch {
    return currentZoom;
  }
}

export function stepAppZoom(delta: number): Promise<number> {
  const stepped = Math.round((currentZoom + delta) * 20) / 20;
  return setAppZoom(stepped);
}
