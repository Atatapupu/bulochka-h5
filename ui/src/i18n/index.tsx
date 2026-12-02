import React, { createContext, useCallback, useContext, useEffect, useMemo, useState } from 'react';
import { api } from '../api/client';

export type UiLang = 'ru' | 'en';

const LANG_STORAGE_KEY = 'h2n5:ui-lang';

let activeLangRef: UiLang = 'ru';

export function getActiveUiLang(): UiLang {
  return activeLangRef;
}

function readInitialLang(): UiLang {
  try {
    const saved = window.localStorage.getItem(LANG_STORAGE_KEY);
    if (saved === 'en' || saved === 'ru') {
      activeLangRef = saved;
      return saved;
    }
  } catch {
    // ignore storage errors
  }
  return 'ru';
}

interface I18nContextValue {
  lang: UiLang;
  isEn: boolean;
  setLang: (next: UiLang, persistToServer?: boolean) => void;
  tr: (ru: string, en: string) => string;
}

const I18nContext = createContext<I18nContextValue>({
  lang: 'ru',
  isEn: false,
  setLang: () => {},
  tr: (ru) => ru,
});

export const I18nProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const [lang, setLangState] = useState<UiLang>(readInitialLang);
  activeLangRef = lang;

  const setLang = useCallback((next: UiLang, persistToServer = true) => {
    activeLangRef = next;
    setLangState(next);
    try {
      window.localStorage.setItem(LANG_STORAGE_KEY, next);
    } catch {
      // ignore storage errors
    }
    if (persistToServer) {
      api.saveSettings({ ui_language: next }).catch(() => {});
    }
  }, []);

  useEffect(() => {
    activeLangRef = lang;
    document.documentElement.lang = lang;
  }, [lang]);

  // Sync language across open native / browser windows immediately
  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === LANG_STORAGE_KEY && (e.newValue === 'ru' || e.newValue === 'en')) {
        activeLangRef = e.newValue;
        setLangState(e.newValue);
      }
    };
    window.addEventListener('storage', onStorage);
    return () => window.removeEventListener('storage', onStorage);
  }, []);

  // Sync persisted server setting on startup ONLY if user has no explicit local override yet
  useEffect(() => {
    let hasLocal = false;
    try {
      const saved = window.localStorage.getItem(LANG_STORAGE_KEY);
      hasLocal = saved === 'ru' || saved === 'en';
    } catch {
      // ignore
    }
    if (hasLocal) return;
    api
      .getSettings()
      .then((s) => {
        if (s.ui_language === 'en' || s.ui_language === 'ru') {
          setLang(s.ui_language, false);
        }
      })
      .catch(() => {});
  }, [setLang]);

  const tr = useCallback((ru: string, en: string) => (lang === 'en' ? en : ru), [lang]);

  const value = useMemo<I18nContextValue>(
    () => ({ lang, isEn: lang === 'en', setLang, tr }),
    [lang, setLang, tr]
  );

  return <I18nContext.Provider value={value}>{children}</I18nContext.Provider>;
};

export function useI18n(): I18nContextValue {
  return useContext(I18nContext);
}

/** 19-class postflop hand-strength labels localized for RU / EN. */
const STRENGTH_EN: Record<string, string> = {
  trash: 'Trash',
  air_1_over: '1 Overcard',
  air_2_over: '2 Overcards',
  gutshot: 'Gutshot',
  oesd: 'Straight Draw',
  flush_draw: 'Flush Draw',
  underpair: 'Underpair',
  weak_pair: 'Weak Pair',
  third_pair: 'Third Pair',
  second_pair: 'Second Pair',
  top_pair_weak: 'TP Weak',
  top_pair_strong: 'TP Strong',
  overpair: 'Overpair',
  two_pair: 'Two Pair',
  trips: 'Trips',
  set: 'Set',
  straight: 'Straight',
  flush: 'Flush',
  full_house_plus: 'Full House+',
};

export function strengthLabelForLang(key: string, ruLabel: string, lang: UiLang): string {
  if (lang === 'en') {
    return STRENGTH_EN[key] ?? ruLabel;
  }
  return ruLabel;
}
