import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, ChevronLeft, ChevronRight, Eye, EyeOff, Pin, PinOff } from 'lucide-react';
import { api } from '../../api/client';
import type { HandDetailResponse } from '../../api/types';
import { useI18n } from '../../i18n';
import { initAppZoom } from '../../utils/appZoom';
import { cleanPath, fileBasename, isTournamentFormatKey } from '../../utils/format';
import { hydrateUiPrefsFromServer } from '../../utils/uiPrefs';
import type { HandViewerMode } from './HandViewerModal';
import { PlainHandCard } from './PlainHandCard';
import { getReplayStartStepIdx, stepReplayNav } from './replayerSteps';
import { VisualTableReplayer } from './VisualTableReplayer';

function normalizeDbPath(p: string | null | undefined): string {
  return cleanPath(p).trim().replace(/[\\/]+$/, '').replace(/\//g, '\\').toLowerCase();
}

/**
 * Shared helper: spawns an independent floating OS window via `pd-desktop` (`POST /api/windows/hand`),
 * or cleanly falls back to a sized browser popup (`window.open`) in standalone HTTP server mode.
 */
export async function detachHandToWindow(opts: {
  handUid: number;
  targetPlayerId?: number | null;
  aliasId?: number | null;
  handList?: number[];
  handTargets?: (number | null)[];
  handAliases?: (number | null)[];
  mode?: HandViewerMode;
  unitMode?: 'bb' | 'cash';
  maskNames?: boolean;
  dbPath?: string | null;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}): Promise<void> {
  const mode: HandViewerMode = opts.mode ?? 'plain';
  try {
    const res = await api.openHandWindow({
      hand_uid: opts.handUid,
      target_player_id: opts.targetPlayerId ?? null,
      alias_id: opts.aliasId ?? null,
      hand_list: opts.handList ?? [],
      hand_targets: opts.handTargets ?? [],
      hand_aliases: opts.handAliases ?? [],
      mode,
      unit: opts.unitMode ?? 'bb',
      mask: Boolean(opts.maskNames),
      db_path: opts.dbPath ?? null,
      title: `Bulochka-h5 · #${opts.handUid}`,
    });
    if (!res.native) {
      const url = `${window.location.origin}/?${res.query}`;
      const left = Math.max(40, Math.round(window.screenX + 60 + ((opts.handUid % 5) * 34)));
      const top = Math.max(40, Math.round(window.screenY + 50 + ((opts.handUid % 4) * 26)));
      window.open(
        url,
        `h2n5_hand_${opts.handUid}_${Date.now()}`,
        `popup=yes,width=${res.width},height=${res.height},left=${left},top=${top},resizable=yes`
      );
    }
  } catch (err: unknown) {
    opts.onNotify?.(
      'bad',
      err instanceof Error ? err.message : 'Failed to open detached hand window'
    );
  }
}

function parseInitialParams() {
  const sp = new URLSearchParams(window.location.search);
  const handUidRaw = Number(sp.get('hand_uid') ?? '0');
  const handUid = Number.isFinite(handUidRaw) && handUidRaw > 0 ? handUidRaw : null;
  const targetRaw = sp.get('target');
  const targetNum = targetRaw != null && targetRaw !== '' ? Number(targetRaw) : NaN;
  const targetPlayerId = Number.isFinite(targetNum) && targetNum > 0 ? targetNum : null;
  const aliasRaw = sp.get('alias_id');
  const aliasNum = aliasRaw != null && aliasRaw !== '' ? Number(aliasRaw) : NaN;
  const aliasId = Number.isFinite(aliasNum) && aliasNum > 0 ? aliasNum : null;
  const winIdRaw = sp.get('win_id');
  const winIdNum = winIdRaw != null && winIdRaw !== '' ? Number(winIdRaw) : NaN;
  const windowId = Number.isFinite(winIdNum) && winIdNum > 0 ? winIdNum : null;
  const viewRaw = sp.get('view');
  const initialMode: HandViewerMode =
    viewRaw === 'table' || viewRaw === 'both' || viewRaw === 'plain' ? viewRaw : 'plain';
  const unitRaw = sp.get('unit');
  const initialUnit: 'bb' | 'cash' = unitRaw === 'cash' ? 'cash' : 'bb';
  const initialMask = sp.get('mask') === '1';
  const hasSavedSize = sp.get('saved_size') === '1';
  const savedModesRaw = (sp.get('saved_modes') || '')
    .split(',')
    .map((s) => s.trim())
    .filter((s): s is HandViewerMode => s === 'plain' || s === 'table' || s === 'both');
  const savedModes = new Set<HandViewerMode>(savedModesRaw);
  if (hasSavedSize) savedModes.add(initialMode);
  const handsCsv = sp.get('hands') || '';
  const rawHands = handsCsv.split(',');
  const hasPerHandTargetsRaw = sp.has('hand_targets');
  const rawTargets = hasPerHandTargetsRaw ? (sp.get('hand_targets') || '').split(',') : [];
  const hasPerHandTargets = hasPerHandTargetsRaw && rawTargets.length === rawHands.length;
  const hasPerHandAliasesRaw = sp.has('hand_aliases');
  const rawAliases = hasPerHandAliasesRaw ? (sp.get('hand_aliases') || '').split(',') : [];
  const hasPerHandAliases = hasPerHandAliasesRaw && rawAliases.length === rawHands.length;
  const targetByHandUid: Record<number, number | null> = {};
  const aliasByHandUid: Record<number, number | null> = {};
  const parseOptPosId = (raw: string | undefined): number | null => {
    const s = (raw ?? '').trim();
    if (!s) return null;
    const n = Number(s);
    return Number.isFinite(n) && n > 0 ? n : null;
  };
  const handList: number[] = [];
  const seen = new Set<number>();
  rawHands.forEach((part, idx) => {
    const n = Number(part.trim());
    if (Number.isFinite(n) && n > 0 && !seen.has(n)) {
      seen.add(n);
      handList.push(n);
      if (hasPerHandTargets) {
        targetByHandUid[n] = parseOptPosId(rawTargets[idx]);
      }
      if (hasPerHandAliases) {
        aliasByHandUid[n] = parseOptPosId(rawAliases[idx]);
      }
    }
  });
  if (handUid != null && !seen.has(handUid)) {
    handList.unshift(handUid);
  }
  const dbPath = sp.get('db_path')?.trim() || null;
  return {
    handUid,
    targetPlayerId,
    aliasId,
    windowId,
    initialMode,
    initialUnit,
    initialMask,
    hasSavedSize,
    savedModes,
    handList,
    hasPerHandTargets,
    targetByHandUid,
    hasPerHandAliases,
    aliasByHandUid,
    dbPath,
  };
}

export const DetachedHandWindow: React.FC = () => {
  const { tr } = useI18n();
  const initial = useMemo(() => parseInitialParams(), []);

  const [handUid, setHandUid] = useState<number | null>(initial.handUid);
  const [mode, setMode] = useState<HandViewerMode>(initial.initialMode);
  const [unitMode, setUnitMode] = useState<'bb' | 'cash'>(initial.initialUnit);
  const [maskNames, setMaskNames] = useState<boolean>(initial.initialMask);
  const [pinned, setPinned] = useState(false);
  const [hand, setHand] = useState<HandDetailResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [stepIdx, setStepIdx] = useState(0);
  const [healthDbPath, setHealthDbPath] = useState<string | null>(initial.dbPath);
  const [toast, setToast] = useState<{ tone: 'info' | 'good' | 'bad'; msg: string } | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const modeRef = useRef<HandViewerMode>(initial.initialMode);
  modeRef.current = mode;
  const userSizedByModeRef = useRef<Set<HandViewerMode>>(new Set(initial.savedModes));
  const ignoreResizeUntilRef = useRef<number>(Date.now() + 550);
  const switchingToPlainRef = useRef<boolean>(false);
  const switchModeTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (switchModeTimerRef.current != null) {
        window.clearTimeout(switchModeTimerRef.current);
        switchModeTimerRef.current = null;
      }
    };
  }, []);

  useEffect(() => {
    let alive = true;
    void api
      .getSettings()
      .then((s) => {
        if (alive) hydrateUiPrefsFromServer(s.ui_prefs);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  useEffect(() => {
    if (!initial.dbPath) return;
    let alive = true;
    const poll = () => {
      void api
        .health()
        .then((h) => {
          if (alive) setHealthDbPath(h.active_db_path);
        })
        .catch(() => {});
    };
    poll();
    const timer = window.setInterval(poll, 15_000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [initial.dbPath]);

  const dbMismatch = useMemo(() => {
    const orig = normalizeDbPath(initial.dbPath);
    const cur = normalizeDbPath(healthDbPath);
    return Boolean(orig && cur && orig !== cur);
  }, [initial.dbPath, healthDbPath]);

  // Detect manual user window resize per view mode so auto-fit never fights user's preferred dimensions
  useEffect(() => {
    const onResize = () => {
      if (Date.now() > ignoreResizeUntilRef.current) {
        userSizedByModeRef.current.add(modeRef.current);
      }
    };
    window.addEventListener('resize', onResize);
    return () => window.removeEventListener('resize', onResize);
  }, []);

  // Smart Auto-Fit height in Plain mode when the user hasn't manually resized Plain yet:
  // short hands open compact, deep River + All-in EV hands open tall enough to fit Summary cleanly!
  useEffect(() => {
    if (
      !hand ||
      mode !== 'plain' ||
      initial.windowId == null ||
      userSizedByModeRef.current.has('plain') ||
      switchingToPlainRef.current
    ) {
      return;
    }
    let raf2 = 0;
    const raf1 = window.requestAnimationFrame(() => {
      raf2 = window.requestAnimationFrame(() => {
        const root = rootRef.current;
        if (!root || userSizedByModeRef.current.has('plain') || switchingToPlainRef.current) return;
        const barH = root.querySelector<HTMLElement>('.dh-bar')?.offsetHeight ?? 36;
        const cardH = root.querySelector<HTMLElement>('.h2n-card')?.scrollHeight ?? 0;
        const footerH = root.querySelector<HTMLElement>('.h2n-footer')?.offsetHeight ?? 44;
        if (cardH <= 0) return;
        const maxH = Math.min(960, Math.max(520, Math.floor((window.screen?.availHeight ?? 900) * 0.88)));
        const fitH = Math.max(420, Math.min(maxH, Math.ceil(barH + cardH + footerH + 6)));
        const curW = Math.max(460, Math.min(540, Math.round(window.innerWidth)));
        if (Math.abs(fitH - window.innerHeight) >= 18) {
          ignoreResizeUntilRef.current = Date.now() + 650;
          void api
            .resizeDetachedWindow(initial.windowId!, curW, fitH, { mode: 'plain', auto_fit: true })
            .catch(() => {})
            .finally(() => {
              ignoreResizeUntilRef.current = Math.max(ignoreResizeUntilRef.current, Date.now() + 450);
            });
        }
      });
    });
    return () => {
      window.cancelAnimationFrame(raf1);
      if (raf2) window.cancelAnimationFrame(raf2);
    };
  }, [hand, mode, initial.windowId]);

  const notify = useCallback((tone: 'info' | 'good' | 'bad', msg: string) => {
    setToast({ tone, msg });
  }, []);

  useEffect(() => {
    if (!toast) return;
    const t = window.setTimeout(() => setToast(null), 2200);
    return () => window.clearTimeout(t);
  }, [toast]);

  useEffect(() => {
    if (handUid != null) {
      document.title = `Bulochka-h5 · #${handUid}`;
    }
  }, [handUid]);

  const trRef = useRef(tr);
  trRef.current = tr;
  useEffect(() => initAppZoom(), []);

  const activeTargetPlayerId =
    handUid != null &&
    initial.hasPerHandTargets &&
    Object.prototype.hasOwnProperty.call(initial.targetByHandUid, handUid)
      ? initial.targetByHandUid[handUid]
      : initial.targetPlayerId;
  const activeAliasId =
    handUid != null &&
    initial.hasPerHandAliases &&
    Object.prototype.hasOwnProperty.call(initial.aliasByHandUid, handUid)
      ? initial.aliasByHandUid[handUid]
      : initial.aliasId;

  useEffect(() => {
    if (handUid == null) {
      setHand(null);
      return;
    }
    const ac = new AbortController();
    setLoading(true);
    setError(null);
    api
      .getHand(handUid, activeTargetPlayerId, ac.signal, activeAliasId)
      .then((data) => {
        if (ac.signal.aborted) return;
        setHand(data);
        setStepIdx(getReplayStartStepIdx(data.steps));
      })
      .catch((err: unknown) => {
        if (ac.signal.aborted) return;
        setError(err instanceof Error ? err.message : trRef.current('Не удалось загрузить раздачу', 'Failed to load hand'));
      })
      .finally(() => {
        if (!ac.signal.aborted) setLoading(false);
      });
    return () => ac.abort();
  }, [handUid, activeTargetPlayerId, activeAliasId]);

  const idx = handUid != null ? initial.handList.indexOf(handUid) : -1;
  const hasList = initial.handList.length > 1;
  const hasPrev = idx > 0;
  const hasNext = idx >= 0 && idx < initial.handList.length - 1;

  const goPrev = useCallback(() => {
    if (hasPrev) setHandUid(initial.handList[idx - 1]);
  }, [hasPrev, initial.handList, idx]);

  const goNext = useCallback(() => {
    if (hasNext) setHandUid(initial.handList[idx + 1]);
  }, [hasNext, initial.handList, idx]);

  const switchMode = useCallback(
    (nextMode: HandViewerMode) => {
      if (nextMode === modeRef.current) return;
      if (nextMode === 'plain') switchingToPlainRef.current = true;
      setMode(nextMode);
      if (initial.windowId != null) {
        const dims: Record<HandViewerMode, [number, number]> = {
          plain: [472, 780],
          table: [780, 620],
          both: [1100, 680],
        };
        const [w, h] = dims[nextMode];
        ignoreResizeUntilRef.current = Date.now() + 650;
        void api
          .resizeDetachedWindow(initial.windowId, w, h, { mode: nextMode, auto_fit: false })
          .catch(() => {})
          .finally(() => {
            ignoreResizeUntilRef.current = Math.max(ignoreResizeUntilRef.current, Date.now() + 450);
            if (nextMode === 'plain') {
              if (switchModeTimerRef.current != null) {
                window.clearTimeout(switchModeTimerRef.current);
              }
              switchModeTimerRef.current = window.setTimeout(() => {
                switchModeTimerRef.current = null;
                switchingToPlainRef.current = false;
              }, 120);
            }
          });
      } else {
        switchingToPlainRef.current = false;
      }
    },
    [initial.windowId]
  );

  const togglePin = useCallback(() => {
    const next = !pinned;
    setPinned(next);
    if (initial.windowId != null) {
      void api.pinDetachedWindow(initial.windowId, next).catch((err: unknown) => {
        setPinned(!next);
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : tr('Не удалось изменить закрепление окна', 'Failed to toggle always-on-top')
        );
      });
    }
  }, [pinned, initial.windowId, notify, tr]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const tag = (e.target as HTMLElement | null)?.tagName;
      if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;
      if (e.key === 'ArrowLeft') {
        e.preventDefault();
        setStepIdx((i) => stepReplayNav(hand, i, -1));
      } else if (e.key === 'ArrowRight') {
        e.preventDefault();
        setStepIdx((i) => stepReplayNav(hand, i, 1));
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        goPrev();
      } else if (e.key === 'ArrowDown') {
        e.preventDefault();
        goNext();
      } else if (e.key === 'p' || e.key === 'P' || e.key === 'з' || e.key === 'З') {
        e.preventDefault();
        switchMode(mode === 'plain' ? 'table' : mode === 'table' ? 'both' : 'plain');
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [hand, goPrev, goNext, mode, switchMode]);

  return (
    <div className="dh-root" ref={rootRef}>
      <header className="dh-bar">
        <div className="dh-bar-left">
          <span className="pd-badge gold">#{handUid ?? '--'}</span>
          {hasList && idx >= 0 ? (
            <div className="dh-nav-pair">
              <button
                type="button"
                className="pd-btn xs ghost"
                disabled={!hasPrev}
                onClick={goPrev}
                title={tr('Предыдущая раздача (↑)', 'Previous hand (↑)')}
              >
                <ChevronLeft size={14} />
              </button>
              <span className="faint num" style={{ fontSize: 11.5 }}>
                {idx + 1}/{initial.handList.length}
              </span>
              <button
                type="button"
                className="pd-btn xs ghost"
                disabled={!hasNext}
                onClick={goNext}
                title={tr('Следующая раздача (↓)', 'Next hand (↓)')}
              >
                <ChevronRight size={14} />
              </button>
            </div>
          ) : null}
        </div>

        <div className="dh-bar-right">
          {mode === 'plain' ? (
            <>
              <div className="pd-seg" role="group" aria-label={tr('Единицы', 'Units')}>
                <button type="button" aria-pressed={unitMode === 'bb'} onClick={() => setUnitMode('bb')}>
                  bb
                </button>
                <button type="button" aria-pressed={unitMode === 'cash'} onClick={() => setUnitMode('cash')}>
                  {isTournamentFormatKey(hand?.format)
                    ? tr('Фиш', 'Ch')
                    : hand?.currency === 'other'
                      ? tr('Деньги', 'Cash')
                      : hand?.currency_symbol || '$'}
                </button>
              </div>
              <button
                type="button"
                className={`pd-btn xs ${maskNames ? 'active' : 'ghost'}`}
                aria-pressed={maskNames}
                onClick={() => setMaskNames((v) => !v)}
                title={tr('Скрыть ники игроков', 'Mask player names')}
              >
                {maskNames ? <EyeOff size={13} /> : <Eye size={13} />}
              </button>
            </>
          ) : null}

          <div className="pd-seg" role="group" aria-label={tr('Вид', 'View mode')}>
            <button type="button" aria-pressed={mode === 'plain'} onClick={() => switchMode('plain')}>
              {tr('Текст', 'Text')}
            </button>
            <button type="button" aria-pressed={mode === 'table'} onClick={() => switchMode('table')}>
              {tr('Стол', 'Table')}
            </button>
            <button type="button" aria-pressed={mode === 'both'} onClick={() => switchMode('both')}>
              {tr('Оба', 'Split')}
            </button>
          </div>

          {initial.windowId != null ? (
            <button
              type="button"
              className={`pd-btn xs ${pinned ? 'active' : 'ghost'}`}
              aria-pressed={pinned}
              onClick={togglePin}
              title={
                pinned
                  ? tr('Открепить поверх всех окон', 'Unpin always on top')
                  : tr('Закрепить поверх всех окон', 'Pin always on top')
              }
            >
              {pinned ? <PinOff size={13} /> : <Pin size={13} />}
            </button>
          ) : null}
        </div>
      </header>

      {dbMismatch ? (
        <div className="dh-warn-banner" role="alert">
          <AlertTriangle size={14} style={{ flex: 'none' }} />
          <span>
            {tr(
              `Основное окно переключилось на другую базу (${fileBasename(healthDbPath)}). Раздача может быть недоступна или относиться к прежней базе.`,
              `Main window switched to a different database (${fileBasename(healthDbPath)}). This hand may belong to the previous database.`
            )}
          </span>
        </div>
      ) : null}

      <main className={`dh-body hv-body mode-${mode}`}>
        {loading && !hand ? (
          <div className="pd-empty" style={{ margin: 'auto' }}>
            {tr(`Загрузка раздачи #${handUid}...`, `Loading hand #${handUid}...`)}
          </div>
        ) : error ? (
          <div className="pd-empty" style={{ margin: 'auto', color: 'var(--a-allin)' }}>
            {error}
          </div>
        ) : hand ? (
          <>
            {(mode === 'table' || mode === 'both') && (
              <VisualTableReplayer
                hand={hand}
                stepIdx={stepIdx}
                onStepChange={setStepIdx}
                unitMode={unitMode}
                onUnitModeChange={setUnitMode}
                maskNames={maskNames}
                onMaskNamesChange={setMaskNames}
                showTableMeta={mode === 'table'}
                showHandActions={mode === 'table'}
                onNotify={notify}
                handNav={
                  hasList && idx >= 0
                    ? {
                        index: idx + 1,
                        total: initial.handList.length,
                        hasPrev,
                        hasNext,
                        onPrev: goPrev,
                        onNext: goNext,
                      }
                    : null
                }
              />
            )}
            {(mode === 'plain' || mode === 'both') && (
              <PlainHandCard
                hand={hand}
                unitMode={unitMode}
                maskNames={maskNames}
                currentStepIdx={stepIdx}
                onSelectStep={(s) => setStepIdx(s)}
                onNotify={notify}
              />
            )}
          </>
        ) : (
          <div className="pd-empty" style={{ margin: 'auto' }}>
            {tr('Раздача не указана', 'No hand selected')}
          </div>
        )}
      </main>

      {toast ? (
        <div className={`dh-toast ${toast.tone}`}>{toast.msg}</div>
      ) : null}
    </div>
  );
};
