import React, { createContext, useCallback, useContext, useEffect, useMemo, useState } from 'react';
import { api } from './api/client';

export type UiTheme = 'dark' | 'light' | 'neon' | 'aqua';

export const THEME_STORAGE_KEY = 'h2n5:ui-theme';

const THEME_META_COLOR: Record<UiTheme, string> = {
  dark: '#111315',
  light: '#efede8',
  neon: '#070a14',
  aqua: '#0c1417',
};

export function normalizeUiTheme(raw: unknown): UiTheme | null {
  if (raw === 'dark' || raw === 'light' || raw === 'neon' || raw === 'aqua') return raw;
  return null;
}

function readInitialTheme(): UiTheme {
  try {
    const saved = normalizeUiTheme(window.localStorage.getItem(THEME_STORAGE_KEY));
    if (saved) return saved;
  } catch {
    // ignore storage errors
  }
  return 'dark';
}

export function applyThemeToDocument(theme: UiTheme): void {
  if (typeof document === 'undefined') return;
  const root = document.documentElement;
  if (theme === 'dark') {
    root.removeAttribute('data-theme');
  } else {
    root.setAttribute('data-theme', theme);
  }
  const meta = document.querySelector<HTMLMetaElement>('meta[name="theme-color"]');
  if (meta) {
    meta.content = THEME_META_COLOR[theme];
  }
}

interface ThemeContextValue {
  theme: UiTheme;
  setTheme: (next: UiTheme, persistToServer?: boolean) => void;
}

const ThemeContext = createContext<ThemeContextValue>({
  theme: 'dark',
  setTheme: () => {},
});

export const ThemeProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const [theme, setThemeState] = useState<UiTheme>(() => {
    const init = readInitialTheme();
    applyThemeToDocument(init);
    return init;
  });

  const setTheme = useCallback((next: UiTheme, persistToServer = true) => {
    setThemeState(next);
    applyThemeToDocument(next);
    try {
      window.localStorage.setItem(THEME_STORAGE_KEY, next);
    } catch {
      // ignore storage errors
    }
    if (persistToServer) {
      api.saveSettings({ ui_theme: next }).catch(() => {});
    }
  }, []);

  useEffect(() => {
    applyThemeToDocument(theme);
  }, [theme]);

  // Sync theme across popped-out detached hand windows in real time
  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key !== THEME_STORAGE_KEY) return;
      const next = normalizeUiTheme(e.newValue);
      if (next) {
        setThemeState(next);
        applyThemeToDocument(next);
      }
    };
    window.addEventListener('storage', onStorage);
    return () => window.removeEventListener('storage', onStorage);
  }, []);

  // Sync persisted server setting on startup when localStorage has no value yet (e.g. fresh port)
  useEffect(() => {
    let hasLocal = false;
    try {
      hasLocal = normalizeUiTheme(window.localStorage.getItem(THEME_STORAGE_KEY)) != null;
    } catch {
      // ignore
    }
    if (hasLocal) return;
    api
      .getSettings()
      .then((s) => {
        const srv = normalizeUiTheme(s.ui_theme);
        if (srv) {
          setTheme(srv, false);
        }
      })
      .catch(() => {});
  }, [setTheme]);

  const value = useMemo<ThemeContextValue>(() => ({ theme, setTheme }), [theme, setTheme]);

  return <ThemeContext.Provider value={value}>{children}</ThemeContext.Provider>;
};

export function useTheme(): ThemeContextValue {
  return useContext(ThemeContext);
}
