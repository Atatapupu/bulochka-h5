import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, ChevronLeft, ChevronRight, Eye, EyeOff, Pin, PinOff, Star } from 'lucide-react';
import { ApiError, api } from '../../api/client';
import { IS_OFFLINE_BUILD, getAppBrandName, setRuntimeOfflineEdition } from '../../config/edition';
import type { HandBookmarkDto, HandDetailResponse } from '../../api/types';
import { useI18n } from '../../i18n';
import { initAppZoom } from '../../utils/appZoom';
import { notifyBookmarksChanged, subscribeBookmarksChanged } from '../../utils/bookmarkSync';
import { cleanPath, fileBasename, fmtInt, isTournamentFormatKey } from '../../utils/format';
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
      title: `${getAppBrandName()} · #${opts.handUid}`,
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

interface DetachedHandEntry {
  uid: number;
  targetPlayerId: number | null;
  aliasId: number | null;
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
  const parseOptPosId = (raw: string | undefined): number | null => {
    const s = (raw ?? '').trim();
    if (!s) return null;
    const n = Number(s);
    return Number.isFinite(n) && n > 0 ? n : null;
  };
  const handEntries: DetachedHandEntry[] = [];
  const seenKeys = new Set<string>();
  rawHands.forEach((part, idx) => {
    const n = Number(part.trim());
    if (!Number.isFinite(n) || n <= 0) return;
    const tPid = hasPerHandTargets ? parseOptPosId(rawTargets[idx]) : targetPlayerId;
    const aId = hasPerHandAliases ? parseOptPosId(rawAliases[idx]) : aliasId;
    const compositeKey = `${n}:${tPid ?? ''}:${aId ?? ''}`;
    if (seenKeys.has(compositeKey)) return;
    seenKeys.add(compositeKey);
    handEntries.push({ uid: n, targetPlayerId: tPid, aliasId: aId });
  });
  let initialIndex = -1;
  if (handUid != null) {
    initialIndex = handEntries.findIndex(
      (e) =>
        e.uid === handUid &&
        e.targetPlayerId === targetPlayerId &&
        (aliasId == null || e.aliasId === aliasId)
    );
    if (initialIndex < 0) {
      initialIndex = handEntries.findIndex(
        (e) => e.uid === handUid && e.targetPlayerId === targetPlayerId
      );
    }
    if (initialIndex < 0) {
      handEntries.unshift({ uid: handUid, targetPlayerId, aliasId });
      initialIndex = 0;
    }
  } else if (handEntries.length > 0) {
    initialIndex = 0;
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
    handEntries,
    initialIndex,
    dbPath,
  };
}

export const DetachedHandWindow: React.FC = () => {
  const { tr } = useI18n();
  const initial = useMemo(() => parseInitialParams(), []);

  const [entryIdx, setEntryIdx] = useState<number>(initial.initialIndex);
  const activeEntry =
    entryIdx >= 0 && entryIdx < initial.handEntries.length ? initial.handEntries[entryIdx] : null;
  const handUid = activeEntry?.uid ?? initial.handUid;
  const [mode, setMode] = useState<HandViewerMode>(initial.initialMode);
  const [unitMode, setUnitMode] = useState<'bb' | 'cash'>(initial.initialUnit);
  const [maskNames, setMaskNames] = useState<boolean>(initial.initialMask);
  const [pinned, setPinned] = useState(false);
  const [hand, setHand] = useState<HandDetailResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [stepIdx, setStepIdx] = useState(0);
  const [healthDbPath, setHealthDbPath] = useState<string | null>(initial.dbPath);
  const [healthDbUuid, setHealthDbUuid] = useState<string | null>(null);
  const [anchorDbUuid, setAnchorDbUuid] = useState<string | null>(null);
  const anchorDbUuidRef = useRef<string | null>(null);
  const [starredMap, setStarredMap] = useState<Map<number, HandBookmarkDto>>(() => new Map());
  const starredMapRef = useRef(starredMap);
  starredMapRef.current = starredMap;
  const starredSeqRef = useRef(0);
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

  const syncHealthSnapshot = useCallback(async () => {
    try {
      const h = await api.health();
      setRuntimeOfflineEdition(IS_OFFLINE_BUILD || Boolean(h.offline_edition));
      setHealthDbPath(h.active_db_path);
      const nextUuid = h.active_db_uuid ?? null;
      setHealthDbUuid(nextUuid);
      if (!anchorDbUuidRef.current && nextUuid) {
        const orig = normalizeDbPath(initial.dbPath);
        const cur = normalizeDbPath(h.active_db_path);
        if (!orig || !cur || orig === cur) {
          anchorDbUuidRef.current = nextUuid;
          setAnchorDbUuid(nextUuid);
        }
      }
      return h;
    } catch {
      return null;
    }
  }, [initial.dbPath]);

  useEffect(() => {
    let alive = true;
    const poll = () => {
      if (!alive) return;
      void syncHealthSnapshot();
    };
    poll();
    const timer = window.setInterval(poll, 15_000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [syncHealthSnapshot]);

  const dbMismatch = useMemo(() => {
    const orig = normalizeDbPath(initial.dbPath);
    const cur = normalizeDbPath(healthDbPath);
    if (orig && cur && orig !== cur) return true;
    const handOrAnchorUuid = hand?.db_uuid ?? anchorDbUuid;
    if (handOrAnchorUuid && healthDbUuid && handOrAnchorUuid !== healthDbUuid) return true;
    if (hand?.db_uuid && anchorDbUuid && hand.db_uuid !== anchorDbUuid) return true;
    return false;
  }, [initial.dbPath, healthDbPath, anchorDbUuid, healthDbUuid, hand?.db_uuid]);
  const dbMismatchRef = useRef(dbMismatch);
  dbMismatchRef.current = dbMismatch;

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

  const refreshStarredIds = useCallback(async () => {
    if (dbMismatchRef.current) return;
    const seq = ++starredSeqRef.current;
    try {
      const res = await api.listStarredHandIds();
      if (starredSeqRef.current !== seq || dbMismatchRef.current) return;
      const next = new Map<number, HandBookmarkDto>();
      for (const item of res.items) next.set(item.hand_uid, item);
      setStarredMap(next);
    } catch {
      // ignore transient bookmark load error in detached window
    }
  }, []);

  useEffect(() => {
    if (!dbMismatch) {
      void refreshStarredIds();
    }
  }, [refreshStarredIds, healthDbPath, healthDbUuid, dbMismatch]);

  useEffect(
    () =>
      subscribeBookmarksChanged(() => {
        void syncHealthSnapshot().then((h) => {
          const orig = normalizeDbPath(initial.dbPath);
          const cur = normalizeDbPath(h?.active_db_path);
          const pathChanged = Boolean(orig && cur && orig !== cur);
          const uuidChanged = Boolean(
            anchorDbUuidRef.current && h?.active_db_uuid && anchorDbUuidRef.current !== h.active_db_uuid
          );
          if (!pathChanged && !uuidChanged && !dbMismatchRef.current) {
            void refreshStarredIds();
          }
        });
      }),
    [initial.dbPath, refreshStarredIds, syncHealthSnapshot]
  );

  useEffect(() => {
    if (!toast) return;
    const t = window.setTimeout(() => setToast(null), 2200);
    return () => window.clearTimeout(t);
  }, [toast]);

  useEffect(() => {
    if (handUid != null) {
      document.title = `${getAppBrandName()} · #${handUid}`;
    }
  }, [handUid]);

  const trRef = useRef(tr);
  trRef.current = tr;
  useEffect(() => initAppZoom(), []);

  const activeTargetPlayerId = activeEntry ? activeEntry.targetPlayerId : initial.targetPlayerId;

  const isStarred = handUid != null && starredMap.has(handUid);
  const currentHandLoaded = Boolean(
    handUid != null && hand && hand.hand_uid === handUid && !loading && !dbMismatch
  );

  const toggleStar = useCallback(async () => {
    if (handUid == null || !hand || hand.hand_uid !== handUid || loading) return;
    if (dbMismatchRef.current) {
      notify(
        'bad',
        trRef.current(
          'Основное окно переключилось на другую базу — откройте раздачу заново из активной базы',
          'Main window switched databases — reopen this hand from the active database'
        )
      );
      return;
    }
    const expectedDbUuid = hand.db_uuid ?? anchorDbUuidRef.current ?? null;
    const existing = starredMapRef.current.get(handUid);
    if (existing) {
      setStarredMap((prev) => {
        const next = new Map(prev);
        next.delete(handUid);
        return next;
      });
      try {
        const res = await api.deleteStarredHand(handUid, expectedDbUuid);
        notifyBookmarksChanged(healthDbPath);
        void refreshStarredIds();
        notify(
          'info',
          trRef.current(
            `Раздача #${handUid} снята с избранного (осталось ${fmtInt(res.total_starred)})`,
            `Removed hand #${handUid} from starred (${fmtInt(res.total_starred)} left)`
          )
        );
      } catch (err: unknown) {
        setStarredMap((prev) => {
          const next = new Map(prev);
          next.set(handUid, existing);
          return next;
        });
        if (err instanceof ApiError && err.status === 409) {
          void syncHealthSnapshot();
        }
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось снять отметку с раздачи', 'Failed to remove star')
        );
      }
      return;
    }

    const now = Math.floor(Date.now() / 1000);
    const optimistic: HandBookmarkDto = {
      hand_uid: handUid,
      target_player_id: activeTargetPlayerId ?? null,
      note: '',
      folder_id: null,
      folder_name: null,
      created_at: now,
      updated_at: now,
    };
    setStarredMap((prev) => {
      const next = new Map(prev);
      next.set(handUid, optimistic);
      return next;
    });
    try {
      const res = await api.upsertStarredHand(handUid, {
        target_player_id: activeTargetPlayerId ?? null,
        expected_db_uuid: expectedDbUuid,
      });
      setStarredMap((prev) => {
        const next = new Map(prev);
        next.set(handUid, res.bookmark);
        return next;
      });
      notifyBookmarksChanged(healthDbPath);
      void refreshStarredIds();
      notify(
        'good',
        trRef.current(
          `Раздача #${handUid} сохранена в ★ Избранные (${fmtInt(res.total_starred)})`,
          `Saved hand #${handUid} to ★ Starred (${fmtInt(res.total_starred)})`
        )
      );
    } catch (err: unknown) {
      setStarredMap((prev) => {
        const next = new Map(prev);
        next.delete(handUid);
        return next;
      });
      if (err instanceof ApiError && err.status === 409) {
        void syncHealthSnapshot();
      }
      notify(
        'bad',
        err instanceof Error
          ? err.message
          : trRef.current('Не удалось сохранить раздачу в избранное', 'Failed to save starred hand')
      );
    }
  }, [handUid, hand, loading, activeTargetPlayerId, healthDbPath, notify, refreshStarredIds, syncHealthSnapshot]);
  const activeAliasId = activeEntry ? activeEntry.aliasId : initial.aliasId;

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
        const incomingUuid = data.db_uuid ?? null;
        if (anchorDbUuidRef.current && incomingUuid && incomingUuid !== anchorDbUuidRef.current) {
          void syncHealthSnapshot();
          setError(
            trRef.current(
              'Активная база данных была переключена — эта раздача относится к прежней базе.',
              'Active database changed — this hand window belongs to the previous database.'
            )
          );
          return;
        }
        if (!anchorDbUuidRef.current && incomingUuid) {
          anchorDbUuidRef.current = incomingUuid;
          setAnchorDbUuid(incomingUuid);
        }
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

  const idx = entryIdx;
  const hasList = initial.handEntries.length > 1;
  const hasPrev = idx > 0;
  const hasNext = idx >= 0 && idx < initial.handEntries.length - 1;

  const goPrev = useCallback(() => {
    if (hasPrev) setEntryIdx((i) => Math.max(0, i - 1));
  }, [hasPrev]);

  const goNext = useCallback(() => {
    if (hasNext) setEntryIdx((i) => Math.min(initial.handEntries.length - 1, i + 1));
  }, [hasNext, initial.handEntries.length]);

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
      } else if (e.key === 'm' || e.key === 'M' || e.key === 'ь' || e.key === 'Ь') {
        e.preventDefault();
        void toggleStar();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [hand, goPrev, goNext, mode, switchMode, toggleStar]);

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
                {idx + 1}/{initial.handEntries.length}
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
                    : hand?.currency_symbol ||
                      (hand?.currency === 'other' ? tr('Деньги', 'Cash') : '$')}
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

          {handUid != null ? (
            <button
              type="button"
              className={`pd-btn xs ${isStarred ? 'active' : 'ghost'}`}
              data-testid="dh-star-btn"
              aria-pressed={isStarred}
              disabled={!currentHandLoaded}
              onClick={() => void toggleStar()}
              title={
                dbMismatch
                  ? tr(
                      'Основное окно переключилось на другую базу — отметка недоступна',
                      'Main window switched databases — bookmarking disabled'
                    )
                  : isStarred
                    ? tr('Убрать из избранного (M)', 'Remove star (M)')
                    : tr('В избранное ★ (M)', 'Bookmark hand ★ (M)')
              }
            >
              <Star size={13} fill={isStarred ? 'currentColor' : 'none'} />
            </button>
          ) : null}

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
                canBookmark={handUid != null}
                onNotify={notify}
                handNav={
                  hasList && idx >= 0
                    ? {
                        index: idx + 1,
                        total: initial.handEntries.length,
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
