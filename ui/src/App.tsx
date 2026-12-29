import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Database,
  Download,
  Filter,
  FlaskConical,
  LayoutGrid,
  RotateCcw,
  Settings,
  Star,
  TrendingUp,
  UserCheck,
  X,
} from 'lucide-react';
import { api, ApiError } from './api/client';
import { IS_OFFLINE_BUILD, getAppBrandName, isOfflineEdition, setRuntimeOfflineEdition } from './config/edition';
import type {
  AliasDto,
  AllInMode,
  BattleRoyaleStage,
  BulochkaStatusDto,
  CohortDto,
  CompactJobStatus,
  DatabaseInfo,
  ExportModalPreset,
  FilterSpec,
  GameFormat,
  GameType,
  HandBookmarkDto,
  HandBookmarkFolderDto,
  HandListPager,
  HandPreviewItemDto,
  ImportJobStatus,
  MysteryBountyPhase,
  OpenHandFn,
  Room,
  StatCatalogItem,
  StudySetMode,
  UpdateStatusDto,
} from './api/types';
import { registerEscapeHandler } from './utils/escapeStack';
import { initAppZoom, subscribeAppZoom } from './utils/appZoom';
import { notifyBookmarksChanged, subscribeBookmarksChanged } from './utils/bookmarkSync';
import { DateRangeControl } from './components/DateRangeControl';
import { ExportHandsModal } from './components/hand/ExportHandsModal';
import { HandViewerModal } from './components/hand/HandViewerModal';
import { StarredHandsModal } from './components/hand/StarredHandsModal';
import { ToastStack, type ToastMessage } from './components/Modal';
import { ErrorBoundary } from './components/ErrorBoundary';
import { PdSelect } from './components/PdSelect';
import { PlayerGraphModal } from './components/PlayerGraphModal';
import { SettingsModal } from './components/SettingsModal';
import {
  SubjectPickerModal,
  type ActiveSubjectInfo,
} from './components/SubjectPickerModal';
import { useI18n } from './i18n';
import { DatabaseView } from './views/DatabaseView';
import { detachPopupToWindow } from './components/popups/DetachedPopupWindow';
import { PopupsView } from './views/PopupsView';
import { ResearchView } from './views/ResearchView';
import {
  BUYIN_QUICK_PRESETS,
  FORMAT_OPTIONS,
  ROOM_OPTIONS,
  fileBasename,
  fmtInt,
  formatLabel,
  gameTypeLabel,
  isCashFormatKey,
  parseBuyinUsdRange,
  roomLabel,
  ruPlural,
} from './utils/format';
import {
  type DateRangeSpec,
  dateRangeEquals,
  EMPTY_DATE_RANGE,
  formatDateRangeBadge,
  getUiPref,
  hydrateUiPrefsFromServer,
  isDateRangeActive,
  normalizeDateRangeSpec,
  resolveDateRangeTimestamps,
  setUiPref,
  subscribeUiPrefs,
} from './utils/uiPrefs';

type NavTab = 'popups' | 'research' | 'database';

const H2N_CONFIG_KEY = 'h2n5:config-path';
const LAST_SUBJECT_BY_DB_KEY = 'h2n5:last-subject-by-db';
const TOPBAR_BASE_MIN_WIDE = 1380;
const TOPBAR_BASE_MIN_COMPACT = 820;
const TOPBAR_BASE_MIN_WRAP = 600;

function normalizeDbKeyPath(p: string): string {
  return p.trim().replace(/^\\\\\?\\/, '').replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
}

function parseSeatCountBound(raw: string): number | null {
  const t = raw.trim();
  if (!t) return null;
  const n = Number(t);
  if (!Number.isFinite(n)) return null;
  const i = Math.round(n);
  return i >= 2 && i <= 10 ? i : null;
}

function parseSavedSubjectEntry(hit: unknown): ActiveSubjectInfo | null {
  if (!hit || typeof hit !== 'object') return null;
  const obj = hit as Partial<ActiveSubjectInfo>;
  if (!obj.spec || typeof obj.spec !== 'object' || typeof obj.spec.kind !== 'string') return null;
  return {
    spec: obj.spec,
    label: typeof obj.label === 'string' ? obj.label : '',
    kindLabel: typeof obj.kindLabel === 'string' ? obj.kindLabel : '',
    hands: typeof obj.hands === 'number' ? obj.hands : undefined,
  };
}

function readSavedSubjectFromMap(
  map: Record<string, unknown> | undefined | null,
  dbPath: string
): ActiveSubjectInfo | null {
  if (!map || typeof map !== 'object') return null;
  const targetKey = normalizeDbKeyPath(dbPath);
  if (!targetKey) return null;
  const direct = parseSavedSubjectEntry(map[targetKey]);
  if (direct) return direct;
  for (const [k, v] of Object.entries(map)) {
    if (normalizeDbKeyPath(k) === targetKey) {
      return parseSavedSubjectEntry(v);
    }
  }
  return null;
}

function readSavedSubjectForDb(dbPath: string): ActiveSubjectInfo | null {
  try {
    const raw = window.localStorage.getItem(LAST_SUBJECT_BY_DB_KEY);
    if (!raw) return null;
    const map = JSON.parse(raw) as Record<string, unknown>;
    return readSavedSubjectFromMap(map, dbPath);
  } catch {
    return null;
  }
}

function writeSavedSubjectForDb(dbPath: string, info: ActiveSubjectInfo): void {
  try {
    const raw = window.localStorage.getItem(LAST_SUBJECT_BY_DB_KEY);
    const map: Record<string, ActiveSubjectInfo> = raw ? (JSON.parse(raw) as Record<string, ActiveSubjectInfo>) : {};
    map[normalizeDbKeyPath(dbPath)] = info;
    window.localStorage.setItem(LAST_SUBJECT_BY_DB_KEY, JSON.stringify(map));
  } catch {
    // ignore storage errors
  }
}

const GAME_OPTIONS: Array<{ id: GameType; label: string }> = [
  { id: 'nlh', label: "NL Hold'em" },
  { id: 'plo4', label: 'PLO4' },
  { id: 'plo5', label: 'PLO5' },
  { id: 'plo6', label: 'PLO6' },
  { id: 'short_deck', label: 'Short Deck' },
];

export const App: React.FC = () => {
  const { lang, setLang, tr } = useI18n();
  const [nav, setNav] = useState<NavTab>('popups');
  const [appVersion, setAppVersion] = useState<string>('');
  const [agentGuidePath, setAgentGuidePath] = useState<string | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [graphOpen, setGraphOpen] = useState(false);
  const [starredModalOpen, setStarredModalOpen] = useState(false);
  const [exportModalPreset, setExportModalPreset] = useState<ExportModalPreset | null>(null);
  const [starredMap, setStarredMap] = useState<Map<number, HandBookmarkDto>>(() => new Map());
  const [starredFolders, setStarredFolders] = useState<HandBookmarkFolderDto[]>([]);
  const [starredRev, setStarredRev] = useState(0);
  const [popupsRev, setPopupsRev] = useState(0);
  const [sizingRev, setSizingRev] = useState(0);
  const [presetsRev, setPresetsRev] = useState(0);
  const [pendingPopupSelectId, setPendingPopupSelectId] = useState<number | null>(null);
  const handleConsumedSelectPopupId = useCallback(() => setPendingPopupSelectId(null), []);
  const [bulochkaStatus, setBulochkaStatus] = useState<BulochkaStatusDto | null>(null);
  const [pendingResearchTab, setPendingResearchTab] = useState<'vychitka' | null>(null);
  const [pendingVychitkaSpot, setPendingVychitkaSpot] = useState<{ handUids: number[]; label: string } | null>(null);
  const [pendingStudySetId, setPendingStudySetId] = useState<string | null>(null);
  const [pendingVychitkaMode, setPendingVychitkaMode] = useState<'mistakes' | 'study' | null>(null);
  const [updateInfo, setUpdateInfo] = useState<UpdateStatusDto | null>(null);
  const [updatePromptBusy, setUpdatePromptBusy] = useState(false);

  const lastFocusBulochkaSyncRef = useRef<number>(0);
  const refreshBulochkaStatus = useCallback(async (forceRefresh = false) => {
    if (IS_OFFLINE_BUILD || isOfflineEdition()) return;
    try {
      const st = await api.bulochkaStatus(forceRefresh);
      setBulochkaStatus(st);
      lastFocusBulochkaSyncRef.current = Date.now();
    } catch {
      // ignore transient error
    }
  }, []);

  useEffect(() => {
    if (!bulochkaStatus?.connected) return;
    const onFocusBack = () => {
      if (document.visibilityState === 'hidden') return;
      const now = Date.now();
      if (now - lastFocusBulochkaSyncRef.current < 15_000) return;
      void refreshBulochkaStatus(true);
    };
    window.addEventListener('focus', onFocusBack);
    document.addEventListener('visibilitychange', onFocusBack);
    return () => {
      window.removeEventListener('focus', onFocusBack);
      document.removeEventListener('visibilitychange', onFocusBack);
    };
  }, [bulochkaStatus?.connected, refreshBulochkaStatus]);

  const openVychitkaTab = useCallback((handUids?: number[], spotLabel?: string) => {
    setPendingStudySetId(null);
    setPendingVychitkaMode('mistakes');
    if (handUids && handUids.length > 0) {
      setPendingVychitkaSpot({ handUids, label: spotLabel || '' });
    }
    setPendingResearchTab('vychitka');
    setNav('research');
  }, []);

  const openVychitkaStudySet = useCallback(
    (setId: string, mode: StudySetMode) => {
      setPendingVychitkaSpot(null);
      setPendingStudySetId(setId);
      setPendingVychitkaMode(mode === 'study_all' ? 'study' : 'mistakes');
      setPendingResearchTab('vychitka');
      setNav('research');
      void refreshBulochkaStatus(true);
    },
    [refreshBulochkaStatus]
  );

  // Shared H2N3 Config directory setting (clean empty default on OSS installs; empty = disconnected)
  const [h2nConfigPath, setH2nConfigPathState] = useState<string>(() => {
    try {
      return window.localStorage.getItem(H2N_CONFIG_KEY) ?? '';
    } catch {
      return '';
    }
  });

  const setH2nConfigPath = useCallback((next: string) => {
    const trimmed = next.trim();
    setH2nConfigPathState(trimmed);
    try {
      window.localStorage.setItem(H2N_CONFIG_KEY, trimmed);
    } catch {
      // ignore storage errors
    }
    api.saveSettings({ h2n_config_dir: trimmed }).catch(() => {});
  }, []);

  // Databases & catalog
  const [databases, setDatabases] = useState<DatabaseInfo[]>([]);
  const [activeDbPath, setActiveDbPath] = useState<string | null>(null);
  const [dbSwitching, setDbSwitching] = useState(false);
  const dbSwitchingRef = useRef(false);
  dbSwitchingRef.current = dbSwitching;
  const [dbLoaded, setDbLoaded] = useState(false);
  const [dbLoadError, setDbLoadError] = useState<string | null>(null);
  const [serverOffline, setServerOffline] = useState(false);
  const [openingDb, setOpeningDb] = useState<{
    path: string | null;
    done: number;
    total: number;
    error: string | null;
  } | null>(null);
  const openingDbPathRef = useRef<string | null>(null);
  openingDbPathRef.current = openingDb?.path ?? null;
  const activeDbUuidRef = useRef<string | null>(null);
  const [openingElapsedSec, setOpeningElapsedSec] = useState(0);
  const [autoImportEnabled, setAutoImportEnabled] = useState<boolean>(false);
  const [catalog, setCatalog] = useState<StatCatalogItem[]>([]);
  const [numericFields, setNumericFields] = useState<string[]>([]);
  const activateDbSeqRef = useRef(0);
  const refreshSubjectsSeqRef = useRef(0);
  const trRef = useRef(tr);
  trRef.current = tr;

  // Active subject (Player / Alias / Cohort / All) — defaults to last selected per DB or top-hands player (NEVER Pool!)
  const [subjectInfo, setSubjectInfoState] = useState<ActiveSubjectInfo>(() => ({
    spec: { kind: 'all' },
    label: tr('Вся база', 'All Hands'),
    kindLabel: tr('Пул', 'Pool'),
  }));
  const [subjectReady, setSubjectReady] = useState(false);
  const [subjectDeferred, setSubjectDeferred] = useState(false);
  const subjectDeferredRef = useRef(false);
  const [aliases, setAliases] = useState<AliasDto[]>([]);
  const [aliasFolders, setAliasFolders] = useState<string[]>([]);
  const [cohorts, setCohorts] = useState<CohortDto[]>([]);
  const [cohortFolders, setCohortFolders] = useState<string[]>([]);
  const [subjectsRev, setSubjectsRev] = useState(0);
  const [subjectPickerOpen, setSubjectPickerOpen] = useState(false);

  const serverLastSubjectsRef = useRef<Record<string, unknown>>({});

  const persistSubjectForDb = useCallback((dbPath: string, next: ActiveSubjectInfo) => {
    writeSavedSubjectForDb(dbPath, next);
    serverLastSubjectsRef.current[normalizeDbKeyPath(dbPath)] = next;
    api.saveSettings({ set_last_subject: { db_path: dbPath, subject: next } }).catch(() => {});
  }, []);

  const setSubjectInfo = useCallback(
    (next: ActiveSubjectInfo) => {
      subjectDeferredRef.current = false;
      setSubjectDeferred(false);
      setSubjectInfoState(next);
      setSubjectReady(true);
      if (activeDbPath) {
        persistSubjectForDb(activeDbPath, next);
      }
    },
    [activeDbPath, persistSubjectForDb]
  );

  // Filters (live inside ONE compact popover; active game is ALWAYS strictly isolated — NEVER mixes NLH + PLO!)
  const [roomFilter, setRoomFilter] = useState<Room | ''>('');
  const [gameFilter, setGameFilter] = useState<GameType>('nlh');
  const [formatFilter, setFormatFilter] = useState<GameFormat | 'all_mtt' | ''>('');
  const [dateRange, setDateRangeState] = useState<DateRangeSpec>(() =>
    normalizeDateRangeSpec(getUiPref('global_date_range', EMPTY_DATE_RANGE))
  );
  const dateRangeRef = useRef(dateRange);
  dateRangeRef.current = dateRange;
  const [dateRangeStampMs, setDateRangeStampMs] = useState<number>(() => Date.now());
  const [allinMode, setAllinModeState] = useState<AllInMode>(() => {
    const saved = getUiPref<string>('global_allin_mode', 'strict');
    return saved === 'h2n_15bb' ? 'h2n_15bb' : 'strict';
  });
  const [stackMinBb, setStackMinBb] = useState<string>('');
  const [stackMaxBb, setStackMaxBb] = useState<string>('');
  const [buyinMinUsd, setBuyinMinUsd] = useState<string>('');
  const [buyinMaxUsd, setBuyinMaxUsd] = useState<string>('');
  const [onlyUnknownBuyin, setOnlyUnknownBuyin] = useState<boolean>(false);
  const [tableMaxMin, setTableMaxMin] = useState<string>('');
  const [tableMaxMax, setTableMaxMax] = useState<string>('');
  const [playersMin, setPlayersMin] = useState<string>('');
  const [playersMax, setPlayersMax] = useState<string>('');
  const [brStages, setBrStages] = useState<BattleRoyaleStage[]>([]);
  const [stageMinX, setStageMinX] = useState<string>('');
  const [stageMaxX, setStageMaxX] = useState<string>('');
  const [mysteryPhase, setMysteryPhase] = useState<MysteryBountyPhase | ''>('');
  const [filtersOpen, setFiltersOpen] = useState(false);

  const setDateRange = useCallback((next: DateRangeSpec) => {
    const norm = normalizeDateRangeSpec(next);
    setDateRangeState(norm);
    setDateRangeStampMs(Date.now());
    setUiPref('global_date_range', norm.mode === 'all' ? null : norm);
  }, []);

  const setAllinMode = useCallback((next: AllInMode) => {
    setAllinModeState(next);
    setUiPref('global_allin_mode', next === 'strict' ? null : next);
  }, []);

  useEffect(() => {
    return subscribeUiPrefs(() => {
      const srvDate = normalizeDateRangeSpec(getUiPref('global_date_range', EMPTY_DATE_RANGE));
      if (!dateRangeEquals(dateRangeRef.current, srvDate)) {
        setDateRangeState(srvDate);
        setDateRangeStampMs(Date.now());
      }
      const srvAllin = getUiPref<string>('global_allin_mode', 'strict');
      const nextAllin = srvAllin === 'h2n_15bb' ? 'h2n_15bb' : 'strict';
      setAllinModeState((prev) => (prev === nextAllin ? prev : nextAllin));
    });
  }, []);

  const topbarRef = useRef<HTMLElement | null>(null);
  const [topbarMode, setTopbarMode] = useState<'wide' | 'compact' | 'wrap' | 'mobile'>(() => {
    if (typeof window === 'undefined') return 'wide';
    const w = window.innerWidth;
    if (w <= TOPBAR_BASE_MIN_WRAP) return 'mobile';
    if (w < TOPBAR_BASE_MIN_COMPACT) return 'wrap';
    if (w < TOPBAR_BASE_MIN_WIDE) return 'compact';
    return 'wide';
  });
  const topbarModeRef = useRef(topbarMode);
  topbarModeRef.current = topbarMode;
  const minWideWidthRef = useRef(TOPBAR_BASE_MIN_WIDE);
  const minCompactWidthRef = useRef(TOPBAR_BASE_MIN_COMPACT);
  const minWrapWidthRef = useRef(TOPBAR_BASE_MIN_WRAP);

  const filterPopoverRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!filtersOpen) return;
    const onDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null;
      if (!target) return;
      if (filterPopoverRef.current?.contains(target)) return;
      if (target.closest('.pd-select-menu')) return;
      setFiltersOpen(false);
    };
    const unregEsc = registerEscapeHandler(() => setFiltersOpen(false));
    window.addEventListener('mousedown', onDown);
    return () => {
      unregEsc();
      window.removeEventListener('mousedown', onDown);
    };
  }, [filtersOpen]);

  useLayoutEffect(() => {
    if (!filtersOpen) return;
    const fit = () => {
      const el = filterPopoverRef.current?.querySelector<HTMLElement>('.pd-filter-popover');
      if (!el) return;
      el.style.transform = '';
      el.style.maxHeight = '';
      el.style.maxWidth = '';
      const rawRect = el.getBoundingClientRect();
      const zoom = el.offsetWidth > 0 ? rawRect.width / el.offsetWidth : 1;
      if (Math.abs(zoom - 1) > 0.01) el.style.setProperty('--pd-popover-zoom', String(zoom));
      else el.style.removeProperty('--pd-popover-zoom');
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      el.style.maxWidth = `${Math.max(220, Math.floor((vw - 16) / zoom))}px`;
      const rect = el.getBoundingClientRect();
      let dx = 0;
      if (rect.left < 8) dx = 8 - rect.left;
      else if (rect.right > vw - 8) dx = vw - 8 - rect.right;
      if (dx !== 0) el.style.transform = `translateX(${dx / zoom}px)`;
      const availH = Math.max(160, Math.floor((vh - rect.top - 10) / zoom));
      el.style.maxHeight = `${availH}px`;
    };
    fit();
    const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(() => requestAnimationFrame(fit)) : null;
    if (topbarRef.current) ro?.observe(topbarRef.current);
    const onResize = () => requestAnimationFrame(fit);
    window.addEventListener('resize', onResize);
    const unsubZoom = subscribeAppZoom(() => {
      requestAnimationFrame(fit);
      window.setTimeout(fit, 60);
    });
    return () => {
      ro?.disconnect();
      window.removeEventListener('resize', onResize);
      unsubZoom();
    };
  }, [filtersOpen, topbarMode]);

  // Global Hand Viewer Modal (with full clickable Hand List previews + live on-demand pagination!)
  const [viewerHand, setViewerHand] = useState<{
    uid: number;
    list: number[];
    previews?: HandPreviewItemDto[];
    targetPlayerId?: number | null;
    aliasId?: number | null;
    pager?: HandListPager | null;
  } | null>(null);
  const [loadingMoreViewerHands, setLoadingMoreViewerHands] = useState(false);
  const viewerHandRef = useRef(viewerHand);
  viewerHandRef.current = viewerHand;
  const viewerLoadLockRef = useRef(false);
  const viewerSessionRef = useRef(0);

  // Toasts
  const [toasts, setToasts] = useState<ToastMessage[]>([]);
  const toastSeq = useRef(1);

  const notify = useCallback((tone: 'info' | 'good' | 'bad', text: string) => {
    const id = toastSeq.current++;
    setToasts((prev) => [...prev.slice(-3), { id, tone, text }]);
    window.setTimeout(
      () => {
        setToasts((prev) => prev.filter((t) => t.id !== id));
      },
      tone === 'bad' ? 4500 : 3000
    );
  }, []);

  const handleOpenStarterSpinPopup = useCallback(async () => {
    const created = await api.createStarterSpinPopup();
    setPendingPopupSelectId(created.popup_id);
    setPopupsRev((r) => r + 1);
    setNav('popups');
    notify(
      'good',
      tr(`Открыт попап «${created.name}»`, `Opened popup "${created.name}"`)
    );
  }, [notify, tr]);

  // Hoisted streaming import job state (survives tab switches, refreshes DB/subject on completion!)
  const [activeImportJob, setActiveImportJob] = useState<ImportJobStatus | null>(null);
  const [startingImport, setStartingImport] = useState(false);
  const [cancellingImport, setCancellingImport] = useState(false);
  const importPollTimerRef = useRef<number | null>(null);
  const importPollAbortRef = useRef<AbortController | null>(null);

  // Hoisted non-blocking compaction job state (survives tab switches & F5 reload, shows live progress!)
  const [activeCompactJob, setActiveCompactJob] = useState<CompactJobStatus | null>(null);
  const [startingCompact, setStartingCompact] = useState(false);
  const [cancellingCompact, setCancellingCompact] = useState(false);
  const compactPollTimerRef = useRef<number | null>(null);
  const compactPollAbortRef = useRef<AbortController | null>(null);

  const subjectInfoRef = useRef<ActiveSubjectInfo>(subjectInfo);
  subjectInfoRef.current = subjectInfo;
  const activeDbPathRef = useRef<string | null>(activeDbPath);
  activeDbPathRef.current = activeDbPath;

  const isImportRunning = activeImportJob?.status === 'running';
  const isCompactRunning = activeCompactJob?.status === 'running';
  const isDbBusy = isImportRunning || isCompactRunning || dbSwitching || Boolean(openingDb?.path);

  const refreshCatalog = useCallback(async () => {
    try {
      const res = await api.getStatsCatalog();
      setCatalog(res.stats);
      setNumericFields(res.numeric_fields);
    } catch {
      // ignore transient error
    }
  }, []);

  const bgSummaryRefreshTimerRef = useRef<number | null>(null);
  const bgSummaryRefreshCountRef = useRef(0);
  const bgSummaryFailCountRef = useRef(0);
  const refreshSeqRef = useRef(0);
  const bgSummaryMountedRef = useRef(true);

  const runRefreshDatabases = useCallback(async (silentBgPoll: boolean) => {
    if (bgSummaryRefreshTimerRef.current != null) {
      window.clearTimeout(bgSummaryRefreshTimerRef.current);
      bgSummaryRefreshTimerRef.current = null;
    }
    const seq = ++refreshSeqRef.current;
    if (!silentBgPoll) {
      bgSummaryRefreshCountRef.current = 0;
      bgSummaryFailCountRef.current = 0;
    }
    const maxAttempts = silentBgPoll ? 1 : 4;
    let lastErr: unknown = null;
    for (let attempt = 0; attempt < maxAttempts; attempt += 1) {
      try {
        const res = await api.listDatabases();
        if (!bgSummaryMountedRef.current || seq !== refreshSeqRef.current) return;
        bgSummaryFailCountRef.current = 0;
        setDatabases(res.databases);
        setActiveDbPath(res.active_path);
        setDbLoadError(null);
        setDbLoaded(true);
        if (res.summaries_refreshing && bgSummaryRefreshCountRef.current < 60) {
          bgSummaryRefreshCountRef.current += 1;
          bgSummaryRefreshTimerRef.current = window.setTimeout(() => {
            bgSummaryRefreshTimerRef.current = null;
            if (bgSummaryMountedRef.current) {
              void runRefreshDatabases(true);
            }
          }, 2500);
        } else {
          bgSummaryRefreshCountRef.current = 0;
        }
        return;
      } catch (err: unknown) {
        lastErr = err;
        if (attempt + 1 < maxAttempts) {
          await new Promise((resolve) => window.setTimeout(resolve, 350 * (attempt + 1)));
        }
      }
    }
    if (!bgSummaryMountedRef.current || seq !== refreshSeqRef.current) return;
    if (silentBgPoll) {
      bgSummaryFailCountRef.current += 1;
      if (bgSummaryFailCountRef.current <= 3 && bgSummaryRefreshCountRef.current < 60) {
        bgSummaryRefreshCountRef.current += 1;
        const delayMs = 2500 * bgSummaryFailCountRef.current;
        bgSummaryRefreshTimerRef.current = window.setTimeout(() => {
          bgSummaryRefreshTimerRef.current = null;
          if (bgSummaryMountedRef.current) {
            void runRefreshDatabases(true);
          }
        }, delayMs);
      }
      return;
    }
    setDbLoadError(
      lastErr instanceof Error
        ? lastErr.message
        : trRef.current(
            'Не удалось получить список баз от локального сервера',
            'Failed to reach local server for database list'
          )
    );
    setDbLoaded(true);
  }, []);

  const refreshDatabases = useCallback(async () => {
    await runRefreshDatabases(false);
  }, [runRefreshDatabases]);

  const activateDatabaseFlow = useCallback(
    async (path: string) => {
      const normReq = normalizeDbKeyPath(path);
      if (
        !normReq ||
        (activeDbPathRef.current && normalizeDbKeyPath(activeDbPathRef.current) === normReq) ||
        (openingDbPathRef.current && normalizeDbKeyPath(openingDbPathRef.current) === normReq)
      ) {
        return;
      }
      const seq = ++activateDbSeqRef.current;
      let preserveOpeningPoll = false;
      dbSwitchingRef.current = true;
      setDbSwitching(true);
      setOpeningDb({ path, done: 0, total: 0, error: null });
      try {
        setSubjectReady(false);
        setRoomFilter('');
        setBuyinMinUsd('');
        setBuyinMaxUsd('');
        setOnlyUnknownBuyin(false);
        setStackMinBb('');
        setStackMaxBb('');
        setTableMaxMin('');
        setTableMaxMax('');
        setPlayersMin('');
        setPlayersMax('');
        setBrStages([]);
        setStageMinX('');
        setStageMaxX('');
        setMysteryPhase('');
        const info = await api.activateDatabase(path);
        if (activateDbSeqRef.current !== seq) return;
        activeDbUuidRef.current = info?.db_uuid ?? activeDbUuidRef.current;
        await refreshDatabases();
        if (activateDbSeqRef.current !== seq) return;
        const dbName = info?.name || fileBasename(path).replace(/\.pddb$/i, '');
        notify('good', trRef.current(`Активна база «${dbName}»`, `Active database: "${dbName}"`));
      } catch (err: unknown) {
        if (activateDbSeqRef.current !== seq) return;
        if (err instanceof ApiError && err.status === 409) {
          try {
            const h = await api.health();
            if (activateDbSeqRef.current !== seq) return;
            if (h.opening_db_path && !h.opening_db_error) {
              preserveOpeningPoll = true;
              setOpeningDb({
                path: h.opening_db_path,
                done: h.opening_segments_done ?? 0,
                total: h.opening_segments_total ?? 0,
                error: null,
              });
            }
          } catch {
            // ignore secondary health check failure
          }
        }
        if (!preserveOpeningPoll) {
          setSubjectReady(true);
        }
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Ошибка переключения базы', 'Failed to switch database')
        );
      } finally {
        if (activateDbSeqRef.current === seq) {
          dbSwitchingRef.current = false;
          setDbSwitching(false);
          if (!preserveOpeningPoll) {
            setOpeningDb(null);
          }
        }
      }
    },
    [notify, refreshDatabases]
  );

  const lastSubjectsSigRef = useRef<string>('');

  const refreshSubjects = useCallback(async () => {
    const seq = ++refreshSubjectsSeqRef.current;
    const curDb = activeDbPathRef.current;
    try {
      const aRes = await api.listAliases();
      const cRes = curDb
        ? await api.listCohorts().catch(() => ({ cohorts: [] as CohortDto[], folders: [] as string[] }))
        : { cohorts: [] as CohortDto[], folders: [] as string[] };
      if (refreshSubjectsSeqRef.current !== seq) return;
      const nextAliasFolders = aRes.folders ?? [];
      const nextCohortFolders = cRes.folders ?? [];
      setAliases(aRes.aliases);
      setAliasFolders(nextAliasFolders);
      setCohorts(cRes.cohorts);
      setCohortFolders(nextCohortFolders);

      // Keep active subject valid & fresh if an alias/cohort was edited, renamed, or deleted
      const cur = subjectInfoRef.current;
      let subjectChanged = false;
      if (subjectDeferredRef.current && curDb) {
        let topConflict = false;
        const topRes = await api
          .listPlayers({ limit: 1, sort: 'hands' })
          .catch((err: unknown) => {
            if (err instanceof ApiError && err.status === 409) topConflict = true;
            return { players: [], total: 0 };
          });
        if (refreshSubjectsSeqRef.current !== seq || activeDbPathRef.current !== curDb) return;
        if (!topConflict && subjectDeferredRef.current) {
          const top = topRes.players[0];
          const resolved: ActiveSubjectInfo = top
            ? {
                spec: { kind: 'player', player_id: top.player_id },
                label: `${top.name} (${roomLabel(top.room)})`,
                kindLabel: trRef.current('Игрок', 'Player'),
                hands: top.hands,
              }
            : {
                spec: { kind: 'all' },
                label: trRef.current('Вся база', 'All Hands'),
                kindLabel: trRef.current('Пул', 'Pool'),
              };
          subjectDeferredRef.current = false;
          setSubjectDeferred(false);
          setSubjectInfoState(resolved);
          persistSubjectForDb(curDb, resolved);
          setSubjectReady(true);
          subjectChanged = true;
        }
      } else if (cur.spec.kind === 'alias') {
        const aid = cur.spec.alias_id;
        const found = aRes.aliases.find((a) => a.alias_id === aid);
        if (!found) {
          const fallback: ActiveSubjectInfo = {
            spec: { kind: 'all' },
            label: trRef.current('Вся база', 'All Hands'),
            kindLabel: trRef.current('Пул', 'Pool'),
          };
          setSubjectInfoState(fallback);
          if (curDb) persistSubjectForDb(curDb, fallback);
          subjectChanged = true;
        } else if (found.name !== cur.label || found.total_hands !== cur.hands) {
          const updated: ActiveSubjectInfo = {
            ...cur,
            label: found.name,
            hands: found.total_hands,
          };
          setSubjectInfoState(updated);
          if (curDb) persistSubjectForDb(curDb, updated);
          subjectChanged = true;
        }
      } else if (cur.spec.kind === 'cohort') {
        const cid = cur.spec.cohort_id;
        const found = cRes.cohorts.find((c) => c.cohort_id === cid);
        if (!found) {
          const fallback: ActiveSubjectInfo = {
            spec: { kind: 'all' },
            label: trRef.current('Вся база', 'All Hands'),
            kindLabel: trRef.current('Пул', 'Pool'),
          };
          setSubjectInfoState(fallback);
          if (curDb) persistSubjectForDb(curDb, fallback);
          subjectChanged = true;
        } else if (found.name !== cur.label) {
          const updated: ActiveSubjectInfo = { ...cur, label: found.name };
          setSubjectInfoState(updated);
          if (curDb) persistSubjectForDb(curDb, updated);
          subjectChanged = true;
        }
      } else if (cur.spec.kind === 'player') {
        const pid = cur.spec.player_id;
        if (Number.isFinite(pid)) {
          const qRes = await api.listPlayers({ player_id: pid, limit: 1 }).catch(() => ({ players: [], total: 0 }));
          if (refreshSubjectsSeqRef.current !== seq) return;
          const pl = qRes.players.find((p) => p.player_id === pid);
          if (pl) {
            const nextLabel = `${pl.name} (${roomLabel(pl.room)})`;
            if (nextLabel !== cur.label || pl.hands !== cur.hands) {
              const refreshed: ActiveSubjectInfo = {
                spec: { kind: 'player', player_id: pl.player_id },
                label: nextLabel,
                kindLabel: trRef.current('Игрок', 'Player'),
                hands: pl.hands,
              };
              setSubjectInfoState(refreshed);
              if (curDb) persistSubjectForDb(curDb, refreshed);
              subjectChanged = true;
            }
          }
        }
      }
      if (refreshSubjectsSeqRef.current !== seq) return;
      const nextSig = JSON.stringify({
        db: curDb ?? '',
        aliases: aRes.aliases.map((a) => [a.alias_id, a.name, a.folder ?? '', a.total_hands ?? null]),
        aliasFolders: nextAliasFolders,
        cohorts: cRes.cohorts.map((c) => [c.cohort_id, c.name, c.folder ?? '', c.member_count]),
        cohortFolders: nextCohortFolders,
      });
      if (subjectChanged || nextSig !== lastSubjectsSigRef.current) {
        lastSubjectsSigRef.current = nextSig;
        setSubjectsRev((r) => r + 1);
      }
    } catch {
      // Preserve existing aliases/cohorts on transient fetch failure
    }
  }, [persistSubjectForDb]);

  const stopImportPolling = useCallback(() => {
    if (importPollTimerRef.current != null) {
      window.clearTimeout(importPollTimerRef.current);
      importPollTimerRef.current = null;
    }
    importPollAbortRef.current?.abort();
    importPollAbortRef.current = null;
  }, []);

  const beginImportPolling = useCallback(
    (jobId: string) => {
      stopImportPolling();
      let consecutiveErrors = 0;

      const tick = async () => {
        const ac = new AbortController();
        importPollAbortRef.current = ac;
        try {
          const st = await api.getImportJob(jobId, ac.signal);
          if (ac.signal.aborted) return;
          consecutiveErrors = 0;
          setActiveImportJob(st);
          if (st.status !== 'running') {
            stopImportPolling();
            setCancellingImport(false);
            if (st.status === 'done') {
              notify(
                'good',
                trRef.current(
                  `Импорт завершён: +${fmtInt(st.hands_inserted)} рук (${fmtInt(Math.round(st.hands_per_sec))} рук/с)`,
                  `Import finished: +${fmtInt(st.hands_inserted)} hands (${fmtInt(Math.round(st.hands_per_sec))} hands/s)`
                )
              );
            } else if (st.status === 'cancelled') {
              notify(
                'info',
                trRef.current(
                  `Импорт остановлен: сохранено ${fmtInt(st.hands_inserted)} рук`,
                  `Import stopped: saved ${fmtInt(st.hands_inserted)} hands`
                )
              );
            } else if (st.status === 'error') {
              notify('bad', st.error || trRef.current('Ошибка потокового импорта', 'Streaming import failed'));
            }
            await refreshDatabases();
            await refreshSubjects();
            return;
          }
          importPollTimerRef.current = window.setTimeout(() => {
            void tick();
          }, 450);
        } catch {
          if (ac.signal.aborted) return;
          consecutiveErrors += 1;
          if (consecutiveErrors < 5) {
            importPollTimerRef.current = window.setTimeout(() => {
              void tick();
            }, 900);
          } else {
            stopImportPolling();
            setCancellingImport(false);
            const lostMsg = trRef.current(
              'Потеряна связь с сервером при опросе статуса импорта',
              'Lost connection to server while polling import status'
            );
            setActiveImportJob((prev) =>
              prev && prev.status === 'running'
                ? { ...prev, status: 'error', error: lostMsg }
                : prev
            );
            notify('bad', lostMsg);
          }
        }
      };

      void tick();
    },
    [stopImportPolling, notify, refreshDatabases, refreshSubjects]
  );

  const handleStartImportJob = useCallback(
    async (paths: string[], storeRawText: boolean, renameHeroTo?: string | null) => {
      if (paths.length === 0 || !activeDbPathRef.current) return;
      setStartingImport(true);
      try {
        const started = await api.startImportJob(
          paths[0],
          storeRawText,
          paths.length > 1 ? paths : undefined,
          renameHeroTo
        );
        beginImportPolling(started.job_id);
      } catch (err: unknown) {
        notify('bad', err instanceof Error ? err.message : trRef.current('Не удалось запустить импорт', 'Failed to start import'));
      } finally {
        setStartingImport(false);
      }
    },
    [beginImportPolling, notify]
  );

  const handleCancelImportJob = useCallback(async () => {
    if (!activeImportJob || activeImportJob.status !== 'running') return;
    setCancellingImport(true);
    try {
      await api.cancelImportJob(activeImportJob.job_id);
    } catch (err: unknown) {
      setCancellingImport(false);
      notify('bad', err instanceof Error ? err.message : trRef.current('Ошибка остановки импорта', 'Failed to stop import'));
    }
  }, [activeImportJob, notify]);

  const stopCompactPolling = useCallback(() => {
    if (compactPollTimerRef.current != null) {
      window.clearTimeout(compactPollTimerRef.current);
      compactPollTimerRef.current = null;
    }
    compactPollAbortRef.current?.abort();
    compactPollAbortRef.current = null;
  }, []);

  const beginCompactPolling = useCallback(
    (jobId: string) => {
      stopCompactPolling();
      let consecutiveErrors = 0;

      const tick = async () => {
        const ac = new AbortController();
        compactPollAbortRef.current = ac;
        try {
          const st = await api.getCompactJob(jobId, ac.signal);
          if (ac.signal.aborted) return;
          consecutiveErrors = 0;
          setActiveCompactJob(st);
          if (st.status !== 'running') {
            stopCompactPolling();
            setCancellingCompact(false);
            if (st.status === 'done') {
              notify(
                'good',
                trRef.current(
                  `Компакция завершена: ${st.segments_total} → ${st.segments_after} сегм., очищено ${fmtInt(st.hands_purged)} рук`,
                  `Compaction finished: ${st.segments_total} → ${st.segments_after} segs, purged ${fmtInt(st.hands_purged)} hands`
                )
              );
            } else if (st.status === 'cancelled') {
              notify('info', trRef.current('Компакция остановлена, временные файлы удалены', 'Compaction stopped, temporary files removed'));
            } else if (st.status === 'error') {
              notify('bad', st.error || trRef.current('Ошибка компакции', 'Compaction failed'));
            }
            await refreshDatabases();
            return;
          }
          compactPollTimerRef.current = window.setTimeout(() => {
            void tick();
          }, 350);
        } catch {
          if (ac.signal.aborted) return;
          consecutiveErrors += 1;
          if (consecutiveErrors < 5) {
            compactPollTimerRef.current = window.setTimeout(() => {
              void tick();
            }, 800);
          } else {
            stopCompactPolling();
            setCancellingCompact(false);
            const lostMsg = trRef.current(
              'Потеряна связь с сервером при опросе статуса компакции',
              'Lost connection to server while polling compaction status'
            );
            setActiveCompactJob((prev) =>
              prev && prev.status === 'running'
                ? { ...prev, status: 'error', error: lostMsg }
                : prev
            );
            notify('bad', lostMsg);
          }
        }
      };

      void tick();
    },
    [stopCompactPolling, notify, refreshDatabases]
  );

  const answerUpdateCheckQuestion = useCallback(
    async (check: boolean) => {
      if (IS_OFFLINE_BUILD || isOfflineEdition()) return;
      setUpdatePromptBusy(true);
      try {
        setUpdateInfo(await api.setUpdatePreferences(check));
        if (check) setUpdateInfo(await api.checkForUpdates());
      } catch (err: unknown) {
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось сохранить настройку', 'Failed to save update setting')
        );
      } finally {
        setUpdatePromptBusy(false);
      }
    },
    [notify]
  );

  const handleStartCompactJob = useCallback(async () => {
    if (!activeDbPathRef.current) return;
    setStartingCompact(true);
    try {
      const started = await api.startCompactJob();
      beginCompactPolling(started.job_id);
    } catch (err: unknown) {
      notify('bad', err instanceof Error ? err.message : trRef.current('Не удалось запустить компакцию', 'Failed to start compaction'));
    } finally {
      setStartingCompact(false);
    }
  }, [beginCompactPolling, notify]);

  const handleCancelCompactJob = useCallback(async () => {
    if (!activeCompactJob || activeCompactJob.status !== 'running') return;
    setCancellingCompact(true);
    try {
      await api.cancelCompactJob(activeCompactJob.job_id);
    } catch (err: unknown) {
      setCancellingCompact(false);
      notify('bad', err instanceof Error ? err.message : trRef.current('Ошибка остановки компакции', 'Failed to stop compaction'));
    }
  }, [activeCompactJob, notify]);

  useEffect(() => {
    bgSummaryMountedRef.current = true;
    void refreshDatabases();
    void refreshCatalog();
    api
      .health()
      .then((h) => {
        const offline = IS_OFFLINE_BUILD || Boolean(h.offline_edition);
        setRuntimeOfflineEdition(offline);
        if (h.version) {
          setAppVersion(h.version);
          document.title = `${getAppBrandName()} · v${h.version}`;
        }
        setAgentGuidePath(h.agent_guide_path ?? null);
        if (!offline && !IS_OFFLINE_BUILD) {
          void refreshBulochkaStatus(false);
          api
            .getUpdateStatus()
            .then((st) => {
              setUpdateInfo(st);
              if (st.key_configured && st.auto_check_updates) {
                api
                  .checkForUpdates()
                  .then((checked) => setUpdateInfo(checked))
                  .catch(() => {});
              }
            })
            .catch(() => {});
        }
        if (h.opening_db_error) {
          setOpeningDb({
            path: null,
            done: 0,
            total: 0,
            error: h.opening_db_error,
          });
          notify('bad', h.opening_db_error);
        } else if (h.opening_db_path) {
          setOpeningDb({
            path: h.opening_db_path,
            done: h.opening_segments_done ?? 0,
            total: h.opening_segments_total ?? 0,
            error: null,
          });
        }
      })
      .catch(() => {});
    api
      .getSettings()
      .then((s) => {
        hydrateUiPrefsFromServer(s.ui_prefs);
        const dir = (s.h2n_config_dir ?? '').trim();
        setH2nConfigPathState(dir);
        try {
          window.localStorage.setItem(H2N_CONFIG_KEY, dir);
        } catch {
          // ignore
        }
      })
      .catch(() => {});
    // Resume any active background import or compaction job on app mount/reload
    api
      .listImportJobs()
      .then((res) => {
        const running = res.jobs.find((j) => j.status === 'running');
        if (running) {
          setActiveImportJob(running);
          beginImportPolling(running.job_id);
        }
      })
      .catch(() => {});
    api
      .listCompactJobs()
      .then((res) => {
        const running = res.jobs.find((j) => j.status === 'running');
        if (running) {
          setActiveCompactJob(running);
          beginCompactPolling(running.job_id);
        }
      })
      .catch(() => {});
    return () => {
      bgSummaryMountedRef.current = false;
      if (bgSummaryRefreshTimerRef.current != null) {
        window.clearTimeout(bgSummaryRefreshTimerRef.current);
        bgSummaryRefreshTimerRef.current = null;
      }
      stopImportPolling();
      stopCompactPolling();
    };
  }, [
    refreshDatabases,
    refreshCatalog,
    refreshBulochkaStatus,
    beginImportPolling,
    stopImportPolling,
    beginCompactPolling,
    stopCompactPolling,
  ]);

  useEffect(() => initAppZoom(), []);

  // Live progress poll while the backend is opening a large DB in the background or switching active DB
  const openingDbPathActive = Boolean(openingDb?.path && !openingDb?.error);
  useEffect(() => {
    if (!openingDbPathActive) {
      setOpeningElapsedSec(0);
      return;
    }
    const startedAt = Date.now();
    setOpeningElapsedSec(0);
    const tick = window.setInterval(() => {
      setOpeningElapsedSec(Math.floor((Date.now() - startedAt) / 1000));
    }, 1000);
    return () => window.clearInterval(tick);
  }, [openingDbPathActive, openingDb?.path]);

  useEffect(() => {
    if (!openingDbPathActive) return;
    let cancelled = false;
    let consecutiveErrors = 0;
    const pollHealth = async () => {
      try {
        const h = await api.health();
        if (cancelled) return;
        consecutiveErrors = 0;
        setServerOffline(false);
        if (h.opening_db_error) {
          setOpeningDb({
            path: null,
            done: 0,
            total: 0,
            error: h.opening_db_error,
          });
          notify('bad', h.opening_db_error);
          await refreshDatabases();
        } else if (h.opening_db_path) {
          setOpeningDb({
            path: h.opening_db_path,
            done: h.opening_segments_done ?? 0,
            total: h.opening_segments_total ?? 0,
            error: null,
          });
        } else if (!dbSwitchingRef.current) {
          setOpeningDb(null);
          await refreshDatabases();
        }
      } catch (err: unknown) {
        if (cancelled) return;
        if (err instanceof ApiError && err.status === 401) {
          cancelled = true;
          window.clearInterval(id);
          return;
        }
        consecutiveErrors += 1;
        if (consecutiveErrors >= 5) {
          setServerOffline(true);
        }
      }
    };
    const initId = window.setTimeout(() => void pollHealth(), 80);
    const id = window.setInterval(() => void pollHealth(), 400);
    return () => {
      cancelled = true;
      window.clearTimeout(initId);
      window.clearInterval(id);
    };
  }, [openingDbPathActive, notify, refreshDatabases]);

  // Passive 15s server heartbeat when idle
  const serverOfflineRef = useRef(false);
  serverOfflineRef.current = serverOffline;
  useEffect(() => {
    if (openingDbPathActive) return;
    let cancelled = false;
    const ping = async () => {
      try {
        await api.health();
        if (cancelled) return;
        if (serverOfflineRef.current) {
          setServerOffline(false);
          void refreshDatabases();
        }
      } catch (err: unknown) {
        if (err instanceof ApiError && err.status === 401) {
          cancelled = true;
          window.clearInterval(id);
          return;
        }
        if (!cancelled) {
          setServerOffline(true);
        }
      }
    };
    const id = window.setInterval(() => void ping(), 15_000);
    return () => {
      cancelled = true;
      window.clearInterval(id);
    };
  }, [openingDbPathActive, refreshDatabases]);

  useEffect(() => {
    if (!activeDbPath) {
      subjectDeferredRef.current = false;
      setSubjectDeferred(false);
      setSubjectReady(dbLoaded && !openingDbPathActive);
      return;
    }
    let cancelled = false;
    subjectDeferredRef.current = false;
    setSubjectDeferred(false);
    setSubjectReady(false);

    (async () => {
      try {
        let topPlayersConflict = false;
        const [aRes, cRes, topRes, settingsRes] = await Promise.all([
          api.listAliases().catch(() => ({ aliases: [] as AliasDto[], folders: [] as string[] })),
          api.listCohorts().catch(() => ({ cohorts: [] as CohortDto[], folders: [] as string[] })),
          api.listPlayers({ limit: 1, sort: 'hands' }).catch((err: unknown) => {
            if (err instanceof ApiError && err.status === 409) topPlayersConflict = true;
            return { players: [], total: 0 };
          }),
          api.getSettings().catch(() => null),
        ]);
        if (cancelled) return;
        setAliases(aRes.aliases);
        setAliasFolders(aRes.folders ?? []);
        setCohorts(cRes.cohorts);
        setCohortFolders(cRes.folders ?? []);
        if (settingsRes?.last_subject_by_db && typeof settingsRes.last_subject_by_db === 'object') {
          serverLastSubjectsRef.current = {
            ...serverLastSubjectsRef.current,
            ...settingsRes.last_subject_by_db,
          };
        }

        // 1) Restore last selected subject for this database (server config.sqlite first, then localStorage)
        const saved =
          readSavedSubjectFromMap(serverLastSubjectsRef.current, activeDbPath) ??
          readSavedSubjectForDb(activeDbPath);
        if (saved) {
          const savedSpec = saved.spec;
          if (savedSpec.kind === 'all') {
            setSubjectInfoState(saved);
            return;
          }
          if (savedSpec.kind === 'alias') {
            const al =
              aRes.aliases.find((a) => a.alias_id === savedSpec.alias_id) ??
              (saved.label
                ? aRes.aliases.find((a) => a.name.toLowerCase() === saved.label.toLowerCase())
                : undefined);
            if (al) {
              const refreshed: ActiveSubjectInfo = {
                spec: { kind: 'alias', alias_id: al.alias_id },
                label: al.name,
                kindLabel: trRef.current('Алиас', 'Alias'),
                hands: al.total_hands,
              };
              setSubjectInfoState(refreshed);
              writeSavedSubjectForDb(activeDbPath, refreshed);
              return;
            }
          }
          if (savedSpec.kind === 'cohort') {
            const co = cRes.cohorts.find((c) => c.cohort_id === savedSpec.cohort_id);
            if (co) {
              setSubjectInfoState({
                spec: { kind: 'cohort', cohort_id: co.cohort_id },
                label: co.name,
                kindLabel: trRef.current('Когорта', 'Cohort'),
              });
              return;
            }
          }
          if (savedSpec.kind === 'player') {
            const pid = savedSpec.player_id;
            const qRes = Number.isFinite(pid)
              ? await api.listPlayers({ player_id: pid, limit: 1 }).catch(() => ({ players: [], total: 0 }))
              : { players: [], total: 0 };
            if (cancelled) return;
            const pl = qRes.players.find((p) => p.player_id === pid);
            if (pl) {
              const refreshed: ActiveSubjectInfo = {
                spec: { kind: 'player', player_id: pl.player_id },
                label: `${pl.name} (${roomLabel(pl.room)})`,
                kindLabel: trRef.current('Игрок', 'Player'),
                hands: pl.hands,
              };
              setSubjectInfoState(refreshed);
              writeSavedSubjectForDb(activeDbPath, refreshed);
              return;
            }
          }
        }

        // 2) First open on this DB (or saved entity removed): pick the player with the MOST hands!
        const top = topRes.players[0];
        if (top) {
          const topInfo: ActiveSubjectInfo = {
            spec: { kind: 'player', player_id: top.player_id },
            label: `${top.name} (${roomLabel(top.room)})`,
            kindLabel: trRef.current('Игрок', 'Player'),
            hands: top.hands,
          };
          setSubjectInfoState(topInfo);
          persistSubjectForDb(activeDbPath, topInfo);
        } else if (topPlayersConflict) {
          subjectDeferredRef.current = true;
          setSubjectDeferred(true);
          setSubjectInfoState({
            spec: { kind: 'all' },
            label: trRef.current('Ожидание сводки…', 'Waiting for summaries…'),
            kindLabel: trRef.current('Импорт', 'Busy'),
          });
        } else {
          setSubjectInfoState({
            spec: { kind: 'all' },
            label: trRef.current('Вся база', 'All Hands'),
            kindLabel: trRef.current('Пул', 'Pool'),
          });
        }
      } finally {
        if (!cancelled && !subjectDeferredRef.current) setSubjectReady(true);
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [activeDbPath, dbLoaded, openingDbPathActive, persistSubjectForDb]);

  const activeDb = useMemo(
    () => databases.find((d) => d.is_active) ?? null,
    [databases]
  );
  activeDbUuidRef.current = activeDb?.db_uuid ?? activeDbUuidRef.current;

  const prevDbSnapshotSigRef = useRef<string | null>(null);
  useEffect(() => {
    const sig = activeDb?.db_snapshot_sig ?? null;
    if (sig == null) return;
    if (prevDbSnapshotSigRef.current !== null && prevDbSnapshotSigRef.current !== sig) {
      if (dateRangeRef.current.mode === 'rolling') {
        setDateRangeStampMs(Date.now());
      }
    }
    prevDbSnapshotSigRef.current = sig;
  }, [activeDb?.db_snapshot_sig]);

  const dbGameTypes = useMemo(() => activeDb?.game_types ?? [], [activeDb]);
  const dbGameFormats = useMemo(() => activeDb?.game_formats ?? [], [activeDb]);
  const lastScopedDbRef = useRef<string | null>(null);

  // MTT family grouping: MTT is the top-level tournament discipline (Freezeout + PKO + Mystery together),
  // whereas non-KO tournaments are properly named `Freezeout` whenever PKO / Mystery also exist!
  const mttFamilyFormats = useMemo(
    () =>
      dbGameFormats.filter(
        (gf) => gf.game_format === 'mtt' || gf.game_format === 'pko' || gf.game_format === 'mystery_bounty'
      ),
    [dbGameFormats]
  );
  const hasMttSubtypes = mttFamilyFormats.length >= 2;
  const mttFamilyTotalHands = useMemo(
    () => mttFamilyFormats.reduce((sum, gf) => sum + gf.count, 0),
    [mttFamilyFormats]
  );

  // Build clean poker-native format choices (MTT (All) -> Freezeout / PKO / Mystery, then Cash / Spin / SNG)
  const formatScopeOptions = useMemo(() => {
    const nonMtt = dbGameFormats.filter(
      (gf) => gf.game_format !== 'mtt' && gf.game_format !== 'pko' && gf.game_format !== 'mystery_bounty'
    );
    const shortNameOf = (fmt: string, asMttSubtype: boolean): string => {
      switch (fmt) {
        case 'cash':
          return 'Cash';
        case 'mtt':
          return asMttSubtype ? 'Freezeout' : 'MTT';
        case 'pko':
          return 'PKO';
        case 'mystery_bounty':
          return 'Mystery';
        case 'blast_spin':
          return tr('Спины', 'Spins');
        case 'sng':
          return 'SNG';
        case 'snap_zoom':
          return 'Zoom';
        case 'allin_or_fold':
          return 'AoF';
        case 'satellite':
          return tr('Сателлит', 'Sat');
        case 'flipout':
          return 'Flipout';
        case 'battle_royale':
          return 'Battle Royale';
        case 'rocket_dash':
          return 'Rocket Dash';
        default:
          return fmt.toUpperCase();
      }
    };

    const disciplineRank = (fmt: string): number => {
      switch (fmt) {
        case 'cash':
        case 'snap_zoom':
        case 'allin_or_fold':
          return 0;
        case 'mtt':
        case 'pko':
        case 'mystery_bounty':
          return 1;
        case 'blast_spin':
          return 2;
        case 'sng':
          return 3;
        default:
          return 4;
      }
    };
    const sortByDiscipline = <T extends { game_format: string; count: number }>(arr: T[]): T[] =>
      [...arr].sort(
        (a, b) =>
          disciplineRank(a.game_format) - disciplineRank(b.game_format) || b.count - a.count
      );

    const opts: Array<{
      value: GameFormat | 'all_mtt';
      label: string;
      selectedLabel: string;
      count: number;
    }> = [];

    if (hasMttSubtypes) {
      for (const gf of sortByDiscipline(nonMtt.filter((g) => disciplineRank(g.game_format) === 0))) {
        const s = shortNameOf(gf.game_format, false);
        opts.push({
          value: gf.game_format as GameFormat,
          label: `${s} (${fmtInt(gf.count)})`,
          selectedLabel: s,
          count: gf.count,
        });
      }
      const mttAllLbl = tr('MTT (все)', 'MTT (All)');
      opts.push({
        value: 'all_mtt',
        label: `${mttAllLbl} (${fmtInt(mttFamilyTotalHands)})`,
        selectedLabel: 'MTT',
        count: mttFamilyTotalHands,
      });
      // Sort MTT subtypes by count descending (`PKO`, `Freezeout`, `Mystery`)
      const sortedMtt = [...mttFamilyFormats].sort((a, b) => b.count - a.count);
      for (const gf of sortedMtt) {
        const s = shortNameOf(gf.game_format, true);
        opts.push({
          value: gf.game_format as GameFormat,
          label: `↳ ${s} (${fmtInt(gf.count)})`,
          selectedLabel: s,
          count: gf.count,
        });
      }
      for (const gf of sortByDiscipline(nonMtt.filter((g) => disciplineRank(g.game_format) !== 0))) {
        const s = shortNameOf(gf.game_format, false);
        opts.push({
          value: gf.game_format as GameFormat,
          label: `${s} (${fmtInt(gf.count)})`,
          selectedLabel: s,
          count: gf.count,
        });
      }
    } else {
      for (const gf of sortByDiscipline(dbGameFormats)) {
        const s = shortNameOf(gf.game_format, false);
        opts.push({
          value: gf.game_format as GameFormat,
          label: `${s} (${fmtInt(gf.count)})`,
          selectedLabel: s,
          count: gf.count,
        });
      }
    }
    return opts;
  }, [dbGameFormats, mttFamilyFormats, hasMttSubtypes, mttFamilyTotalHands, tr]);

  // Auto-scope to the DOMINANT game type & format (defaulting to `all_mtt` when MTT dominates!)
  // so MTT DBs with Freezeout+PKO+Mystery never hide half the database behind only PKO!
  useEffect(() => {
    const curPath = activeDb?.path ?? null;
    if (!curPath) {
      lastScopedDbRef.current = null;
      if (formatFilter) setFormatFilter('');
      return;
    }
    const isNewDb = lastScopedDbRef.current !== curPath;
    if (dbGameTypes.length === 0 && dbGameFormats.length === 0) {
      if (isNewDb) {
        lastScopedDbRef.current = curPath;
        if (formatFilter) setFormatFilter('');
      }
      return;
    }
    if (isNewDb) {
      lastScopedDbRef.current = curPath;
    }

    if (dbGameTypes.length > 0) {
      const dominantGame = dbGameTypes.reduce((best, cur) =>
        cur.count > best.count ? cur : best
      ).game_type;
      if (isNewDb || !dbGameTypes.some((g) => g.game_type === gameFilter)) {
        setGameFilter(dominantGame);
      }
    }

    if (dbGameFormats.length <= 1) {
      if (isNewDb || (formatFilter && dbGameFormats.length === 1 && dbGameFormats[0].game_format !== formatFilter)) {
        setFormatFilter('');
      }
    } else {
      const validSelection =
        (formatFilter === 'all_mtt' && hasMttSubtypes) ||
        dbGameFormats.some((f) => f.game_format === formatFilter);
      if (isNewDb || !formatFilter || !validSelection) {
        const maxNonMtt = dbGameFormats
          .filter(
            (gf) => gf.game_format !== 'mtt' && gf.game_format !== 'pko' && gf.game_format !== 'mystery_bounty'
          )
          .reduce((best, cur) => (cur.count > best.count ? cur : best), { game_format: '', count: -1 });
        if (hasMttSubtypes && mttFamilyTotalHands >= maxNonMtt.count) {
          setFormatFilter('all_mtt');
        } else {
          const dominantFormat = dbGameFormats.reduce((best, cur) =>
            cur.count > best.count ? cur : best
          ).game_format as GameFormat;
          setFormatFilter(dominantFormat);
        }
      }
    }
  }, [activeDb?.path, dbGameTypes, dbGameFormats, hasMttSubtypes, mttFamilyTotalHands, gameFilter, formatFilter]);

  const isSpinScope = useMemo(
    () =>
      formatFilter === 'blast_spin' ||
      (formatFilter === '' &&
        dbGameFormats.length === 1 &&
        dbGameFormats[0].game_format === 'blast_spin'),
    [formatFilter, dbGameFormats]
  );

  const isCashOnlyScope = useMemo(
    () =>
      isCashFormatKey(formatFilter) ||
      (formatFilter === '' && dbGameFormats.length > 0 && dbGameFormats.every((gf) => isCashFormatKey(gf.game_format))),
    [formatFilter, dbGameFormats]
  );

  const isBattleRoyaleScope = useMemo(
    () =>
      formatFilter === 'battle_royale' ||
      (formatFilter === '' &&
        dbGameFormats.length === 1 &&
        dbGameFormats[0].game_format === 'battle_royale'),
    [formatFilter, dbGameFormats]
  );

  const isMysteryScope = useMemo(
    () =>
      formatFilter === 'mystery_bounty' ||
      (formatFilter === '' &&
        dbGameFormats.length === 1 &&
        dbGameFormats[0].game_format === 'mystery_bounty'),
    [formatFilter, dbGameFormats]
  );

  const isTournamentStageScope = !isCashOnlyScope && !isSpinScope && dbGameFormats.length > 0;

  useEffect(() => {
    if (!isBattleRoyaleScope && brStages.length > 0) {
      setBrStages([]);
    }
  }, [isBattleRoyaleScope, brStages.length]);

  useEffect(() => {
    if (!isMysteryScope && mysteryPhase !== '') {
      setMysteryPhase('');
    }
  }, [isMysteryScope, mysteryPhase]);

  useEffect(() => {
    if (!isTournamentStageScope && (stageMinX !== '' || stageMaxX !== '')) {
      setStageMinX('');
      setStageMaxX('');
    }
  }, [isTournamentStageScope, stageMinX, stageMaxX]);

  const activeFilter: FilterSpec | null = useMemo(() => {
    const f: FilterSpec = {
      game_types: [gameFilter],
    };
    if (roomFilter) {
      f.rooms = [roomFilter];
    }
    if (formatFilter === 'all_mtt') {
      f.game_formats = mttFamilyFormats.map((gf) => gf.game_format as GameFormat);
    } else if (formatFilter) {
      f.game_formats = [formatFilter];
    }
    const { minTs, maxTs } = resolveDateRangeTimestamps(dateRange, dateRangeStampMs);
    if (minTs != null) {
      f.min_timestamp_utc = minTs;
    }
    if (maxTs != null) {
      f.max_timestamp_utc = maxTs;
    }
    if (allinMode !== 'strict') {
      f.allin_mode = allinMode;
    }
    if (!isCashOnlyScope) {
      if (onlyUnknownBuyin) {
        f.only_unknown_buyin = true;
      } else {
        const { minCents, maxCents } = parseBuyinUsdRange(buyinMinUsd, buyinMaxUsd);
        if (minCents != null) f.min_buyin_cents = minCents;
        if (maxCents != null) f.max_buyin_cents = maxCents;
      }
    }
    const loStack = stackMinBb.trim() === '' ? null : Number(stackMinBb);
    const hiStack = stackMaxBb.trim() === '' ? null : Number(stackMaxBb);
    const loOk = loStack != null && Number.isFinite(loStack) && loStack >= 0;
    const hiOk = hiStack != null && Number.isFinite(hiStack) && hiStack >= 0;
    if (loOk || hiOk) {
      const minVal = loOk && hiOk ? Math.min(loStack!, hiStack!) : loOk ? loStack : null;
      const maxVal = loOk && hiOk ? Math.max(loStack!, hiStack!) : hiOk ? hiStack : null;
      f.stack_filters = [
        {
          basis: 'eff_stack_at_decision',
          ...(minVal != null ? { min_bb: minVal } : {}),
          ...(maxVal != null ? { max_bb: maxVal } : {}),
        },
      ];
    }
    const loTm = parseSeatCountBound(tableMaxMin);
    const hiTm = parseSeatCountBound(tableMaxMax);
    if (loTm != null || hiTm != null) {
      f.min_table_max = loTm != null && hiTm != null ? Math.min(loTm, hiTm) : (loTm ?? undefined);
      f.max_table_max = loTm != null && hiTm != null ? Math.max(loTm, hiTm) : (hiTm ?? undefined);
    }
    const loPl = parseSeatCountBound(playersMin);
    const hiPl = parseSeatCountBound(playersMax);
    if (loPl != null || hiPl != null) {
      f.min_players = loPl != null && hiPl != null ? Math.min(loPl, hiPl) : (loPl ?? undefined);
      f.max_players = loPl != null && hiPl != null ? Math.max(loPl, hiPl) : (hiPl ?? undefined);
    }
    if (isBattleRoyaleScope && brStages.length > 0 && brStages.length < 3) {
      f.battle_royale_stages = brStages;
    }
    if (isTournamentStageScope) {
      const parseStageVal = (raw: string): number | null => {
        const t = raw.trim().replace(',', '.');
        if (!t) return null;
        const n = Number(t);
        return Number.isFinite(n) && n >= 0 ? n : null;
      };
      const loSx = parseStageVal(stageMinX);
      const hiSx = parseStageVal(stageMaxX);
      if (loSx != null || hiSx != null) {
        f.min_stage_x = loSx != null && hiSx != null ? Math.min(loSx, hiSx) : (loSx ?? undefined);
        f.max_stage_x = loSx != null && hiSx != null ? Math.max(loSx, hiSx) : (hiSx ?? undefined);
      }
    }
    if (isMysteryScope && mysteryPhase) {
      f.mystery_bounty_phase = mysteryPhase;
    }
    return f;
  }, [
    roomFilter,
    gameFilter,
    formatFilter,
    mttFamilyFormats,
    dateRange,
    dateRangeStampMs,
    allinMode,
    isCashOnlyScope,
    isBattleRoyaleScope,
    isMysteryScope,
    isTournamentStageScope,
    buyinMinUsd,
    buyinMaxUsd,
    onlyUnknownBuyin,
    stackMinBb,
    stackMaxBb,
    tableMaxMin,
    tableMaxMax,
    playersMin,
    playersMax,
    brStages,
    stageMinX,
    stageMaxX,
    mysteryPhase,
  ]);

  const activeFilterChips = useMemo(() => {
    const chips: Array<{ key: string; label: string; clear: () => void }> = [];
    if (roomFilter) {
      chips.push({ key: 'room', label: roomLabel(roomFilter), clear: () => setRoomFilter('') });
    }
    // Never duplicate the format chip below TopBar when the TopBar already displays the format switcher!
    if (formatFilter && dbGameFormats.length <= 1) {
      chips.push({
        key: 'format',
        label: formatLabel(formatFilter, lang),
        clear: () => setFormatFilter(''),
      });
    }
    if (isDateRangeActive(dateRange)) {
      const badge = formatDateRangeBadge(dateRange, lang);
      chips.push({
        key: 'dates',
        label:
          dateRange.mode === 'rolling'
            ? tr(`Последние ${badge}`, `Last ${badge}`)
            : badge,
        clear: () => setDateRange(EMPTY_DATE_RANGE),
      });
    }
    if (allinMode !== 'strict') {
      chips.push({
        key: 'allin',
        label: tr('Олл-ин H2N ≤1.5 bb', 'All-in H2N ≤1.5 bb'),
        clear: () => setAllinMode('strict'),
      });
    }
    if (!isCashOnlyScope) {
      if (onlyUnknownBuyin) {
        chips.push({
          key: 'buyin',
          label: tr('Бай-ин: неизвестен', 'Buy-in: unknown'),
          clear: () => setOnlyUnknownBuyin(false),
        });
      } else {
        const { minUsd, maxUsd } = parseBuyinUsdRange(buyinMinUsd, buyinMaxUsd);
        if (minUsd != null || maxUsd != null) {
          chips.push({
            key: 'buyin',
            label:
              minUsd === 0 && maxUsd === 0
                ? tr('Бай-ин: фрироллы ($0)', 'Buy-in: freerolls ($0)')
                : minUsd != null && maxUsd != null
                  ? tr(`Бай-ин $${minUsd}–$${maxUsd}`, `Buy-in $${minUsd}–$${maxUsd}`)
                  : minUsd != null
                    ? tr(`Бай-ин ≥ $${minUsd}`, `Buy-in ≥ $${minUsd}`)
                    : tr(`Бай-ин ≤ $${maxUsd}`, `Buy-in ≤ $${maxUsd}`),
            clear: () => {
              setBuyinMinUsd('');
              setBuyinMaxUsd('');
            },
          });
        }
      }
    }
    const loStack = stackMinBb.trim() === '' ? null : Number(stackMinBb);
    const hiStack = stackMaxBb.trim() === '' ? null : Number(stackMaxBb);
    const loOk = loStack != null && Number.isFinite(loStack) && loStack >= 0;
    const hiOk = hiStack != null && Number.isFinite(hiStack) && hiStack >= 0;
    if (loOk || hiOk) {
      const minVal = loOk && hiOk ? Math.min(loStack!, hiStack!) : loOk ? loStack : null;
      const maxVal = loOk && hiOk ? Math.max(loStack!, hiStack!) : hiOk ? hiStack : null;
      chips.push({
        key: 'stack',
        label:
          minVal != null && maxVal != null
            ? tr(`Стек ${minVal}–${maxVal} bb`, `Stack ${minVal}–${maxVal} bb`)
            : minVal != null
              ? tr(`Стек ≥ ${minVal} bb`, `Stack ≥ ${minVal} bb`)
              : tr(`Стек ≤ ${maxVal} bb`, `Stack ≤ ${maxVal} bb`),
        clear: () => {
          setStackMinBb('');
          setStackMaxBb('');
        },
      });
    }
    const loTm = parseSeatCountBound(tableMaxMin);
    const hiTm = parseSeatCountBound(tableMaxMax);
    if (loTm != null || hiTm != null) {
      const minVal = loTm != null && hiTm != null ? Math.min(loTm, hiTm) : loTm;
      const maxVal = loTm != null && hiTm != null ? Math.max(loTm, hiTm) : hiTm;
      chips.push({
        key: 'table_max',
        label:
          minVal != null && maxVal != null
            ? minVal === maxVal
              ? tr(`Стол ${minVal}-max`, `Table ${minVal}-max`)
              : tr(`Стол ${minVal}–${maxVal}-max`, `Table ${minVal}–${maxVal}-max`)
            : minVal != null
              ? tr(`Стол ≥ ${minVal}-max`, `Table ≥ ${minVal}-max`)
              : tr(`Стол ≤ ${maxVal}-max`, `Table ≤ ${maxVal}-max`),
        clear: () => {
          setTableMaxMin('');
          setTableMaxMax('');
        },
      });
    }
    const loPl = parseSeatCountBound(playersMin);
    const hiPl = parseSeatCountBound(playersMax);
    if (loPl != null || hiPl != null) {
      const minVal = loPl != null && hiPl != null ? Math.min(loPl, hiPl) : loPl;
      const maxVal = loPl != null && hiPl != null ? Math.max(loPl, hiPl) : hiPl;
      chips.push({
        key: 'players',
        label:
          minVal != null && maxVal != null
            ? minVal === maxVal
              ? tr(`Игроков: ${minVal}`, `Players: ${minVal}`)
              : tr(`Игроков: ${minVal}–${maxVal}`, `Players: ${minVal}–${maxVal}`)
            : minVal != null
              ? tr(`Игроков ≥ ${minVal}`, `Players ≥ ${minVal}`)
              : tr(`Игроков ≤ ${maxVal}`, `Players ≤ ${maxVal}`),
        clear: () => {
          setPlayersMin('');
          setPlayersMax('');
        },
      });
    }
    if (isBattleRoyaleScope && brStages.length > 0 && brStages.length < 3) {
      const hasRush = brStages.includes('rush');
      const hasFt = brStages.includes('mystery_ft');
      const hasFlip = brStages.includes('flipout');
      const stageLbl =
        hasRush && hasFt && !hasFlip
          ? tr('BR: Без Flipout', 'BR: No Flipout')
          : brStages
              .map((s) => (s === 'rush' ? 'Rush' : s === 'mystery_ft' ? 'Mystery FT' : 'Flipout'))
              .join(' + ');
      chips.push({
        key: 'br_stage',
        label: hasRush && hasFt && !hasFlip ? stageLbl : `BR: ${stageLbl}`,
        clear: () => setBrStages([]),
      });
    }
    if (isTournamentStageScope) {
      const parseStageVal = (raw: string): number | null => {
        const t = raw.trim().replace(',', '.');
        if (!t) return null;
        const n = Number(t);
        return Number.isFinite(n) && n >= 0 ? n : null;
      };
      const loSx = parseStageVal(stageMinX);
      const hiSx = parseStageVal(stageMaxX);
      if (loSx != null || hiSx != null) {
        const minVal = loSx != null && hiSx != null ? Math.min(loSx, hiSx) : loSx;
        const maxVal = loSx != null && hiSx != null ? Math.max(loSx, hiSx) : hiSx;
        chips.push({
          key: 'stage_x',
          label:
            minVal != null && maxVal != null
              ? tr(`Стадия ${minVal}–${maxVal}×`, `Stage ${minVal}–${maxVal}×`)
              : minVal != null
                ? tr(`Стадия ≥ ${minVal}×`, `Stage ≥ ${minVal}×`)
                : tr(`Стадия ≤ ${maxVal}×`, `Stage ≤ ${maxVal}×`),
          clear: () => {
            setStageMinX('');
            setStageMaxX('');
          },
        });
      }
    }
    if (isMysteryScope && mysteryPhase) {
      chips.push({
        key: 'mystery_phase',
        label:
          mysteryPhase === 'pre_bounty'
            ? tr('Mystery: До баунти', 'Mystery: Pre-bounty')
            : tr('Mystery: Баунти-стадия', 'Mystery: Bounty active'),
        clear: () => setMysteryPhase(''),
      });
    }
    return chips;
  }, [
    roomFilter,
    formatFilter,
    dbGameFormats.length,
    dateRange,
    allinMode,
    isCashOnlyScope,
    isBattleRoyaleScope,
    isMysteryScope,
    isTournamentStageScope,
    buyinMinUsd,
    buyinMaxUsd,
    onlyUnknownBuyin,
    stackMinBb,
    stackMaxBb,
    tableMaxMin,
    tableMaxMax,
    playersMin,
    playersMax,
    brStages,
    stageMinX,
    stageMaxX,
    mysteryPhase,
    lang,
    tr,
    setDateRange,
    setAllinMode,
  ]);

  const hasStarredItems = starredMap.size > 0;
  const hasFilterChips = activeFilterChips.length > 0;
  const hasOpeningDb = Boolean(openingDb?.path);
  const hasUpdateBadge = updateInfo?.status === 'update_available';

  useLayoutEffect(() => {
    const header = topbarRef.current;
    if (!header) return;
    minWideWidthRef.current = TOPBAR_BASE_MIN_WIDE;
    minCompactWidthRef.current = TOPBAR_BASE_MIN_COMPACT;
    minWrapWidthRef.current = TOPBAR_BASE_MIN_WRAP;
    const evaluateTopbar = () => {
      const el = topbarRef.current;
      if (!el) return;
      const w = el.clientWidth;
      if (w <= 0) return;

      const cur = topbarModeRef.current;
      const leftEl = el.querySelector<HTMLElement>('.pd-topbar-left');
      const navEl = el.querySelector<HTMLElement>('.pd-nav');
      const rightEl = el.querySelector<HTMLElement>('.pd-topbar-right');
      const lr = leftEl?.getBoundingClientRect();
      const nr = navEl?.getBoundingClientRect();
      const rr = rightEl?.getBoundingClientRect();

      const hasHorizontalOverflow = el.scrollWidth > w + 2;
      const singleRowCollision =
        (cur === 'wide' || cur === 'compact') &&
        Boolean(
          lr &&
            nr &&
            rr &&
            (nr.top >= lr.bottom - 2 ||
              (Math.abs(lr.top - nr.top) < 8 && (lr.right + 2 > nr.left || nr.right + 2 > rr.left)))
        );
      const wrapRowCollision =
        cur === 'wrap' &&
        Boolean(lr && rr && lr.height > 0 && rr.height > 0 && Math.abs(lr.top - rr.top) < 8 && lr.right + 2 > rr.left);
      const wrapRowWrapped =
        cur === 'wrap' &&
        Boolean(lr && rr && lr.height > 0 && rr.height > 0 && Math.abs(lr.top - rr.top) >= 8);
      const needsDowngrade =
        (leftEl ? leftEl.scrollWidth > leftEl.clientWidth + 2 : false) ||
        (rightEl ? rightEl.scrollWidth > rightEl.clientWidth + 2 : false) ||
        hasHorizontalOverflow ||
        singleRowCollision ||
        wrapRowCollision ||
        wrapRowWrapped;

      if (cur === 'wide' && needsDowngrade) {
        minWideWidthRef.current = Math.max(minWideWidthRef.current, Math.ceil(w + 18));
        setTopbarMode('compact');
        return;
      }
      if (cur === 'compact' && needsDowngrade) {
        minCompactWidthRef.current = Math.max(minCompactWidthRef.current, Math.ceil(w + 18));
        setTopbarMode('wrap');
        return;
      }
      if (cur === 'wrap' && needsDowngrade) {
        minWrapWidthRef.current = Math.max(minWrapWidthRef.current, Math.ceil(w + 18));
        setTopbarMode('mobile');
        return;
      }

      const desired: 'wide' | 'compact' | 'wrap' | 'mobile' =
        w <= minWrapWidthRef.current
          ? 'mobile'
          : w < minCompactWidthRef.current
            ? 'wrap'
            : w < minWideWidthRef.current
              ? 'compact'
              : 'wide';

      if (desired !== cur) {
        setTopbarMode(desired);
      }
    };

    evaluateTopbar();
    const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(evaluateTopbar) : null;
    ro?.observe(header);
    const onResize = () => requestAnimationFrame(evaluateTopbar);
    window.addEventListener('resize', onResize);
    const unsubZoom = subscribeAppZoom(() => {
      requestAnimationFrame(evaluateTopbar);
      window.setTimeout(evaluateTopbar, 60);
    });
    return () => {
      ro?.disconnect();
      window.removeEventListener('resize', onResize);
      unsubZoom();
    };
  }, [nav, lang, dbLoaded, activeDbPath, databases.length, formatScopeOptions.length, dbGameTypes.length, hasStarredItems, hasFilterChips, hasOpeningDb, hasUpdateBadge, isCompactRunning, isImportRunning]);

  const resetAllFilters = () => {
    setRoomFilter('');
    // Preserve mandatory format isolation when DB contains multiple formats (no pointless bounce-back!)
    if (dbGameFormats.length <= 1) {
      setFormatFilter('');
    }
    setDateRange(EMPTY_DATE_RANGE);
    setAllinMode('strict');
    setBuyinMinUsd('');
    setBuyinMaxUsd('');
    setOnlyUnknownBuyin(false);
    setStackMinBb('');
    setStackMaxBb('');
    setTableMaxMin('');
    setTableMaxMax('');
    setPlayersMin('');
    setPlayersMax('');
    setBrStages([]);
    setStageMinX('');
    setStageMaxX('');
    setMysteryPhase('');
  };

  const targetPlayerId =
    subjectInfo.spec.kind === 'player' ? subjectInfo.spec.player_id : null;

  const openHand: OpenHandFn = useCallback(
    (
      handUid,
      handList,
      previews,
      overrideTargetPlayerId,
      pager,
      overrideAliasId
    ) => {
      viewerSessionRef.current += 1;
      viewerLoadLockRef.current = false;
      setLoadingMoreViewerHands(false);
      setViewerHand({
        uid: handUid,
        list: handList.length ? handList : [handUid],
        previews,
        targetPlayerId: overrideTargetPlayerId,
        aliasId: overrideAliasId,
        pager: pager ?? null,
      });
    },
    []
  );

  const handleLoadMoreViewerHands = useCallback(
    async (navigateToFirstNew = false): Promise<number | null> => {
      const initial = viewerHandRef.current;
      if (!initial?.pager || !initial.pager.hasMore || viewerLoadLockRef.current) return null;
      const session = viewerSessionRef.current;
      viewerLoadLockRef.current = true;
      setLoadingMoreViewerHands(true);
      try {
        let nextOffset = initial.pager.nextOffset;
        let firstNewUid: number | null = null;
        const maxSteps = navigateToFirstNew ? 3 : 1;
        const seen = new Set(initial.list);
        const allAddedUids: number[] = [];
        const allAddedPreviews: HandPreviewItemDto[] = [];
        let lastPage: Awaited<ReturnType<HandListPager['loadMore']>> | null = null;

        for (let step = 0; step < maxSteps; step += 1) {
          const page = await initial.pager.loadMore(nextOffset);
          if (viewerSessionRef.current !== session) return null;
          lastPage = page;
          nextOffset += page.fetchedRawCount;

          const stepAdded: number[] = [];
          for (const uid of page.uids) {
            if (!seen.has(uid)) {
              seen.add(uid);
              stepAdded.push(uid);
              allAddedUids.push(uid);
            }
          }
          if (page.previews.length > 0) {
            allAddedPreviews.push(...page.previews);
          }
          if (stepAdded.length > 0 && firstNewUid == null) {
            firstNewUid = stepAdded[0];
          }
          if (!navigateToFirstNew || stepAdded.length > 0 || !page.hasMore || page.fetchedRawCount <= 0) {
            break;
          }
        }

        if (lastPage) {
          const finalPage = lastPage;
          const finalNextOffset = nextOffset;
          setViewerHand((prev) => {
            if (!prev || !prev.pager) return prev;
            const prevSeen = new Set(prev.list);
            const uniqueNewUids = allAddedUids.filter((uid) => !prevSeen.has(uid));
            const mergedPreviews = prev.previews ? [...prev.previews] : [];
            if (allAddedPreviews.length > 0) {
              const prevUidSet = new Set(mergedPreviews.map((p) => p.hand_uid));
              for (const p of allAddedPreviews) {
                if (!prevUidSet.has(p.hand_uid)) {
                  prevUidSet.add(p.hand_uid);
                  mergedPreviews.push(p);
                }
              }
            }
            const nextTotal = prev.pager.totalIsLowerBound
              ? Math.max(prev.pager.totalCount, finalPage.totalCount)
              : finalPage.totalIsLowerBound
                ? Math.max(prev.pager.totalCount, finalPage.totalCount)
                : finalPage.totalCount;
            const nextIsLowerBound =
              prev.pager.totalIsLowerBound === false ? false : Boolean(finalPage.totalIsLowerBound);
            const nextUid =
              navigateToFirstNew && uniqueNewUids.length > 0 ? uniqueNewUids[0] : prev.uid;
            const nextPreview =
              navigateToFirstNew && uniqueNewUids.length > 0
                ? mergedPreviews.find((p) => p.hand_uid === nextUid)
                : undefined;
            return {
              ...prev,
              uid: nextUid,
              ...(nextPreview && nextPreview.target_player_id !== undefined
                ? { targetPlayerId: nextPreview.target_player_id ?? null }
                : {}),
              ...(nextPreview && nextPreview.alias_id !== undefined
                ? { aliasId: nextPreview.alias_id ?? null }
                : {}),
              list: uniqueNewUids.length > 0 ? [...prev.list, ...uniqueNewUids] : prev.list,
              previews: mergedPreviews.length > 0 ? mergedPreviews : prev.previews,
              pager: {
                ...prev.pager,
                nextOffset: finalNextOffset,
                totalCount: Math.max(
                  nextTotal,
                  prev.pager.baseOffset + prev.list.length + uniqueNewUids.length
                ),
                totalIsLowerBound: nextIsLowerBound,
                hasMore: finalPage.hasMore && finalPage.fetchedRawCount > 0,
              },
            };
          });
        }
        return firstNewUid;
      } catch (err: unknown) {
        if (viewerSessionRef.current === session) {
          notify(
            'bad',
            err instanceof Error
              ? err.message
              : tr('Не удалось догрузить раздачи', 'Failed to load more hands')
          );
        }
        return null;
      } finally {
        if (viewerSessionRef.current === session) {
          viewerLoadLockRef.current = false;
          setLoadingMoreViewerHands(false);
        }
      }
    },
    [notify, tr]
  );

  const autoImportRevRef = useRef<number | null>(null);
  const autoImportHandsRef = useRef<number>(0);

  // Single initial auto-import check on DB load to discover if background watch folders are enabled
  useEffect(() => {
    if (!activeDbPath) return;
    let cancelled = false;
    api
      .getAutoImportStatus()
      .then((res) => {
        if (cancelled) return;
        autoImportRevRef.current = res.status.revision;
        autoImportHandsRef.current = res.status.session_hands_inserted;
        setAutoImportEnabled(Boolean(res.config.enabled));
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [activeDbPath]);

  // Only poll auto-import every 15s while auto-import is actually enabled (paused on Database tab where AutoImportCard polls every 8s)
  useEffect(() => {
    if (!activeDbPath || !autoImportEnabled || nav === 'database') {
      autoImportRevRef.current = null;
      return;
    }
    let cancelled = false;
    const poll = async () => {
      try {
        const res = await api.getAutoImportStatus();
        if (cancelled) return;
        if (!res.config.enabled) {
          setAutoImportEnabled(false);
          return;
        }
        const rev = res.status.revision;
        const total = res.status.session_hands_inserted;
        if (autoImportRevRef.current == null) {
          autoImportRevRef.current = rev;
          autoImportHandsRef.current = total;
          return;
        }
        if (rev > autoImportRevRef.current) {
          const delta = Math.max(0, total - autoImportHandsRef.current);
          autoImportRevRef.current = rev;
          autoImportHandsRef.current = total;
          await refreshDatabases();
          await refreshSubjects();
          if (delta > 0) {
            const wordRu = ruPlural(delta, 'новая рука', 'новые руки', 'новых рук');
            const wordEn = delta === 1 ? 'new hand' : 'new hands';
            notify(
              'good',
              tr(
                `Автоимпорт: +${fmtInt(delta)} ${wordRu}`,
                `Auto-import: +${fmtInt(delta)} ${wordEn}`
              )
            );
          }
        }
      } catch (err: unknown) {
        if (err instanceof ApiError && err.status === 401) {
          cancelled = true;
          window.clearInterval(id);
        }
        // ignore transient poll error
      }
    };
    const id = window.setInterval(() => void poll(), 15_000);
    return () => {
      cancelled = true;
      window.clearInterval(id);
    };
  }, [activeDbPath, autoImportEnabled, nav, refreshDatabases, refreshSubjects, notify, tr]);

  const dbIdentity = activeDbPath ? normalizeDbKeyPath(activeDbPath) : '';
  const dbKey = activeDbPath ? `${activeDbPath}:${activeDb?.db_snapshot_sig ?? '0'}` : '';

  // Persist Starred Hands per active `.pddb` in `meta.sqlite::hand_bookmarks` & folders
  const starredSeqRef = useRef(0);
  const refreshStarredIds = useCallback(async () => {
    const seq = ++starredSeqRef.current;
    if (!activeDbPath) {
      setStarredMap(new Map());
      setStarredFolders([]);
      return;
    }
    try {
      const res = await api.listStarredHandIds();
      if (starredSeqRef.current !== seq) return;
      const m = new Map<number, HandBookmarkDto>();
      for (const item of res.items) m.set(item.hand_uid, item);
      setStarredMap(m);
      setStarredFolders(res.folders ?? []);
    } catch {
      // Keep prior state on transient network hiccup
    }
  }, [activeDbPath]);

  useEffect(() => {
    starredSeqRef.current += 1;
    setStarredMap(new Map());
    setStarredFolders([]);
    setViewerHand(null);
    void refreshStarredIds();
  }, [refreshStarredIds, dbIdentity]);

  useEffect(
    () =>
      subscribeBookmarksChanged(() => {
        setStarredRev((r) => r + 1);
        void refreshStarredIds();
      }),
    [refreshStarredIds]
  );

  const starredMapRef = useRef(starredMap);
  starredMapRef.current = starredMap;
  const starredFoldersRef = useRef(starredFolders);
  starredFoldersRef.current = starredFolders;

  const handleUnstarHand = useCallback(
    async (handUid: number) => {
      if (!activeDbPath) return;
      const existing = starredMapRef.current.get(handUid);
      setStarredMap((prev) => {
        if (!prev.has(handUid)) return prev;
        const next = new Map(prev);
        next.delete(handUid);
        return next;
      });
      try {
        const res = await api.deleteStarredHand(handUid, activeDbUuidRef.current);
        setStarredRev((r) => r + 1);
        notifyBookmarksChanged(activeDbPath);
        void refreshStarredIds();
        notify(
          'info',
          trRef.current(
            `Раздача #${handUid} снята с избранного (осталось ${fmtInt(res.total_starred)})`,
            `Removed hand #${handUid} from starred (${fmtInt(res.total_starred)} left)`
          )
        );
      } catch (err: unknown) {
        if (existing) {
          setStarredMap((prev) => {
            const next = new Map(prev);
            next.set(handUid, existing);
            return next;
          });
        }
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось снять отметку с раздачи', 'Failed to remove star')
        );
      }
    },
    [activeDbPath, notify, refreshStarredIds]
  );

  const handleToggleStar = useCallback(
    async (handUid: number, targetPid?: number | null, overrideDbUuid?: string | null) => {
      if (!activeDbPath) return;
      if (overrideDbUuid && activeDbUuidRef.current && overrideDbUuid !== activeDbUuidRef.current) {
        notify(
          'bad',
          trRef.current(
            'Активная база данных была переключена — закройте и откройте раздачу заново',
            'Active database changed — reopen hand before bookmarking'
          )
        );
        return;
      }
      const expectedDbUuid = overrideDbUuid ?? activeDbUuidRef.current;
      const existing = starredMapRef.current.get(handUid);
      const wasStarred = Boolean(existing);
      if (wasStarred) {
        setStarredMap((prev) => {
          const next = new Map(prev);
          next.delete(handUid);
          return next;
        });
        try {
          const res = await api.deleteStarredHand(handUid, expectedDbUuid);
          setStarredRev((r) => r + 1);
          notifyBookmarksChanged(activeDbPath);
          void refreshStarredIds();
          notify(
            'info',
            trRef.current(
              `Раздача #${handUid} снята с избранного (осталось ${fmtInt(res.total_starred)})`,
              `Removed hand #${handUid} from starred (${fmtInt(res.total_starred)} left)`
            )
          );
        } catch (err: unknown) {
          if (existing) {
            setStarredMap((prev) => {
              const next = new Map(prev);
              next.set(handUid, existing);
              return next;
            });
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
        target_player_id: targetPid ?? null,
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
          target_player_id: targetPid ?? null,
          expected_db_uuid: expectedDbUuid,
        });
        setStarredMap((prev) => {
          const next = new Map(prev);
          next.set(handUid, res.bookmark);
          return next;
        });
        setStarredRev((r) => r + 1);
        notifyBookmarksChanged(activeDbPath);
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
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось сохранить раздачу в избранное', 'Failed to save starred hand')
        );
      }
    },
    [activeDbPath, notify, refreshStarredIds]
  );

  const handleUpdateStarNote = useCallback(
    async (handUid: number, note: string, overrideDbUuid?: string | null) => {
      if (!activeDbPath) return;
      if (overrideDbUuid && activeDbUuidRef.current && overrideDbUuid !== activeDbUuidRef.current) {
        return;
      }
      const existing = starredMapRef.current.get(handUid);
      try {
        const res = await api.upsertStarredHand(handUid, {
          target_player_id: existing?.target_player_id ?? null,
          note,
          expected_db_uuid: overrideDbUuid ?? activeDbUuidRef.current,
        });
        setStarredMap((prev) => {
          const next = new Map(prev);
          next.set(handUid, res.bookmark);
          return next;
        });
        setStarredRev((r) => r + 1);
        notifyBookmarksChanged(activeDbPath);
        notify(
          'good',
          trRef.current(
            `Заметка к раздаче #${handUid} сохранена`,
            `Saved note for hand #${handUid}`
          )
        );
      } catch (err: unknown) {
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось сохранить заметку', 'Failed to save star note')
        );
      }
    },
    [activeDbPath, notify]
  );

  const handleAssignStarFolder = useCallback(
    async (
      handUid: number,
      folderId: number | null,
      targetPid?: number | null,
      overrideDbUuid?: string | null
    ) => {
      if (!activeDbPath) return;
      if (overrideDbUuid && activeDbUuidRef.current && overrideDbUuid !== activeDbUuidRef.current) {
        return;
      }
      const existing = starredMapRef.current.get(handUid);
      try {
        const res = await api.upsertStarredHand(handUid, {
          target_player_id: existing?.target_player_id ?? targetPid ?? null,
          folder_id: folderId,
          expected_db_uuid: overrideDbUuid ?? activeDbUuidRef.current,
        });
        setStarredMap((prev) => {
          const next = new Map(prev);
          next.set(handUid, res.bookmark);
          return next;
        });
        setStarredRev((r) => r + 1);
        notifyBookmarksChanged(activeDbPath);
        void refreshStarredIds();
        const folderLabel =
          folderId == null
            ? trRef.current('Без папки', 'Unfiled')
            : res.bookmark.folder_name ??
              starredFoldersRef.current.find((f) => f.folder_id === folderId)?.name ??
              trRef.current('Папка', 'Folder');
        notify(
          'good',
          trRef.current(
            `Раздача #${handUid} → «${folderLabel}»`,
            `Hand #${handUid} → "${folderLabel}"`
          )
        );
      } catch (err: unknown) {
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось сменить папку', 'Failed to assign folder')
        );
      }
    },
    [activeDbPath, notify, refreshStarredIds]
  );

  const handleCreateStarFolder = useCallback(
    async (
      name: string,
      assignHandUid?: number | null,
      overrideDbUuid?: string | null
    ): Promise<HandBookmarkFolderDto | null> => {
      if (!activeDbPath) return null;
      if (overrideDbUuid && activeDbUuidRef.current && overrideDbUuid !== activeDbUuidRef.current) {
        return null;
      }
      const expectedDbUuid = overrideDbUuid ?? activeDbUuidRef.current;
      const trimmed = name.trim();
      if (!trimmed) return null;
      try {
        const createdRes = await api.createStarredFolder(trimmed, undefined, expectedDbUuid);
        setStarredFolders(createdRes.folders);
        if (assignHandUid != null) {
          const existing = starredMapRef.current.get(assignHandUid);
          const up = await api.upsertStarredHand(assignHandUid, {
            target_player_id: existing?.target_player_id ?? null,
            folder_id: createdRes.folder.folder_id,
            expected_db_uuid: expectedDbUuid,
          });
          setStarredMap((prev) => {
            const next = new Map(prev);
            next.set(assignHandUid, up.bookmark);
            return next;
          });
        }
        setStarredRev((r) => r + 1);
        notifyBookmarksChanged(activeDbPath);
        void refreshStarredIds();
        notify(
          'good',
          assignHandUid != null
            ? trRef.current(
                `Создана папка «${createdRes.folder.name}» и добавлена #${assignHandUid}`,
                `Created "${createdRes.folder.name}" & added #${assignHandUid}`
              )
            : trRef.current(
                `Создана папка «${createdRes.folder.name}»`,
                `Created folder "${createdRes.folder.name}"`
              )
        );
        return createdRes.folder;
      } catch (err: unknown) {
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось создать папку', 'Failed to create folder')
        );
        return null;
      }
    },
    [activeDbPath, notify, refreshStarredIds]
  );

  const handleClearAllStars = useCallback(async () => {
    if (!activeDbPath) return;
    try {
      const res = await api.clearStarredHands();
      setStarredMap(new Map());
      setStarredRev((r) => r + 1);
      notifyBookmarksChanged(activeDbPath);
      void refreshStarredIds();
      notify(
        'info',
        trRef.current(
          `Очищено избранных раздач: ${fmtInt(res.removed)}`,
          `Cleared ${fmtInt(res.removed)} starred hands`
        )
      );
    } catch (err: unknown) {
      notify(
        'bad',
        err instanceof Error
          ? err.message
          : trRef.current('Не удалось очистить избранные раздачи', 'Failed to clear starred hands')
      );
    }
  }, [activeDbPath, notify, refreshStarredIds]);

  const handleDetachSubject = useCallback(
    async (info: ActiveSubjectInfo) => {
      try {
        let cachedId: number | null = null;
        try {
          const raw = Number(window.localStorage.getItem('h2n5:last-popup-id') ?? '');
          if (Number.isFinite(raw) && raw > 0) cachedId = Math.floor(raw);
        } catch {
          // ignore storage read error
        }
        const res = await api.listPopups();
        let popupId: number | null =
          cachedId != null && res.popups.some((p) => p.popup_id === cachedId)
            ? cachedId
            : null;
        if (cachedId != null && popupId == null) {
          try {
            window.localStorage.removeItem('h2n5:last-popup-id');
          } catch {
            // ignore storage remove error
          }
        }
        if (popupId == null) {
          popupId = res.popups[0]?.popup_id ?? null;
        }
        if (popupId == null) {
          notify(
            'info',
            trRef.current(
              'Нет попапов для открытия в отдельном окне — создайте или импортируйте попап',
              'No popups installed yet — create or import a popup first'
            )
          );
          return;
        }
        await detachPopupToWindow({
          popupId,
          subject: info.spec,
          subjectLabel:
            info.spec.kind === 'all' ? trRef.current('Вся база', 'All Hands') : info.label,
          filter: activeFilter,
          dbPath: activeDbPathRef.current,
          onNotify: notify,
        });
      } catch (err: unknown) {
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось открыть отдельное окно попапа', 'Failed to open detached popup window')
        );
      }
    },
    [activeFilter, notify]
  );

  return (
    <div className="pd-shell">
      {/* Single Minimalist Top Bar (zoom-aware layout, ZERO overlaps!) */}
      <header ref={topbarRef} className="pd-topbar" data-topbar-mode={topbarMode}>
        <div className="pd-topbar-left">
          <div className="pd-brand" title={appVersion ? `${getAppBrandName()} · v${appVersion}` : getAppBrandName()}>
            <span className="pd-brand-mark" aria-hidden="true">
              B5
            </span>
            <span className="pd-brand-text">{getAppBrandName()}</span>
          </div>

          <div className="pd-db-picker">
            {(() => {
              const openingName = openingDb?.path
                ? fileBasename(openingDb.path).replace(/\.pddb$/i, '')
                : '';
              const openingProgressText =
                openingDb?.path
                  ? tr(
                      `Открываем ${openingName}${openingDb.total > 0 ? ` (${openingDb.done} / ${openingDb.total})` : ''}…`,
                      `Opening ${openingName}${openingDb.total > 0 ? ` (${openingDb.done} / ${openingDb.total})` : ''}…`
                    )
                  : '';
              const dbOptions = openingDb?.path
                ? [
                    { value: '__opening__', label: openingProgressText },
                    ...databases.map((db) => ({
                      value: db.path,
                      label: db.summary_loading
                        ? `${db.name} (…)`
                        : `${db.name} (${fmtInt(db.total_hands)})`,
                    })),
                  ]
                : !dbLoaded
                  ? [{ value: '', label: tr('Загрузка…', 'Loading…') }]
                  : dbLoadError && databases.length === 0
                    ? [{ value: '', label: tr('Ошибка связи с БД', 'DB load error') }]
                    : databases.length === 0
                      ? [{ value: '', label: tr('Нет базы', 'No database') }]
                      : [
                          ...(!activeDbPath
                            ? [{ value: '', label: tr('Выберите базу…', 'Select database…') }]
                            : []),
                          ...databases.map((db) => ({
                            value: db.path,
                            label: db.summary_loading
                              ? `${db.name} (…)`
                              : `${db.name} (${fmtInt(db.total_hands)})`,
                          })),
                        ];
              return (
                <PdSelect
                  fullWidth
                  size="sm"
                  disabled={isDbBusy}
                  style={{ height: 28, fontWeight: 600 }}
                  ariaLabel={tr('Активная база', 'Active database')}
                  value={openingDb?.path ? '__opening__' : (activeDbPath ?? '')}
                  options={dbOptions}
                  onChange={async (p) => {
                    if (!p || p === '__opening__' || p === activeDbPath) return;
                    await activateDatabaseFlow(p);
                  }}
                />
              );
            })()}
          </div>

          {/* Primary Cash / MTT (Freezeout / PKO / Mystery) format isolation */}
          {formatScopeOptions.length === 2 ? (
            <div className="pd-seg pd-topbar-seg" role="group" aria-label={tr('Формат игры', 'Game format')}>
              {formatScopeOptions.map((opt) => (
                <button
                  key={opt.value}
                  type="button"
                  aria-pressed={formatFilter === opt.value}
                  onClick={() => setFormatFilter(opt.value)}
                  title={opt.label}
                >
                  {opt.selectedLabel}
                </button>
              ))}
            </div>
          ) : formatScopeOptions.length > 2 ? (
            <div className="pd-topbar-scope-select">
              <PdSelect
                size="sm"
                fullWidth
                style={{ height: 28, fontWeight: 650, borderColor: 'var(--accent-border)', color: 'var(--accent)' }}
                ariaLabel={tr('Формат игры', 'Game format')}
                value={formatFilter || formatScopeOptions[0].value}
                options={formatScopeOptions.map((opt) => ({
                  value: opt.value,
                  label: opt.label,
                  selectedLabel: opt.selectedLabel,
                }))}
                onChange={(val) => setFormatFilter(val as GameFormat | 'all_mtt')}
              />
            </div>
          ) : null}

          {/* Secondary NLH / PLO isolation (2 items -> non-shrinking pill, 3+ -> compact dropdown so buttons NEVER clip!) */}
          {dbGameTypes.length === 2 ? (
            <div className="pd-seg pd-topbar-seg" role="group" aria-label={tr('Тип игры', 'Game type')}>
              {dbGameTypes.map((gt) => (
                <button
                  key={gt.game_type}
                  type="button"
                  aria-pressed={gameFilter === gt.game_type}
                  onClick={() => setGameFilter(gt.game_type)}
                  title={`${gameTypeLabel(gt.game_type)}: ${fmtInt(gt.count)} ${tr('рук', 'hands')}`}
                >
                  {gt.game_type === 'nlh'
                    ? 'NLH'
                    : gt.game_type === 'short_deck'
                      ? 'SD'
                      : gt.game_type.toUpperCase()}
                </button>
              ))}
            </div>
          ) : dbGameTypes.length > 2 ? (
            <div className="pd-topbar-scope-select">
              <PdSelect
                size="sm"
                fullWidth
                style={{ height: 28, fontWeight: 650 }}
                ariaLabel={tr('Тип игры', 'Game type')}
                value={gameFilter}
                options={dbGameTypes.map((gt) => {
                  const shortLbl =
                    gt.game_type === 'nlh'
                      ? 'NLH'
                      : gt.game_type === 'short_deck'
                        ? 'SD'
                        : gt.game_type.toUpperCase();
                  return {
                    value: gt.game_type,
                    label: `${shortLbl} (${fmtInt(gt.count)})`,
                    selectedLabel: shortLbl,
                  };
                })}
                onChange={(val) => setGameFilter(val as GameType)}
              />
            </div>
          ) : null}
        </div>

        {/* ONLY 3 CLEAN TABS */}
        <nav className="pd-nav" aria-label={tr(`Разделы ${getAppBrandName()}`, `${getAppBrandName()} sections`)}>
          <button
            type="button"
            className="pd-nav-tab"
            aria-current={nav === 'popups' ? 'page' : undefined}
            onClick={() => setNav('popups')}
          >
            <LayoutGrid size={15} />
            {tr('Попапы', 'Popups')}
          </button>
          <button
            type="button"
            className="pd-nav-tab"
            aria-current={nav === 'research' ? 'page' : undefined}
            onClick={() => setNav('research')}
          >
            <FlaskConical size={15} />
            {tr('Ресерчи', 'Research')}
          </button>
          <button
            type="button"
            className="pd-nav-tab"
            aria-current={nav === 'database' ? 'page' : undefined}
            onClick={() => setNav('database')}
            title={
              isCompactRunning && activeCompactJob
                ? tr(
                    `Идёт компакция: ${activeCompactJob.hands_total > 0 ? Math.min(99, Math.round((activeCompactJob.hands_done / activeCompactJob.hands_total) * 95)) : 0}%`,
                    `Compacting: ${activeCompactJob.hands_total > 0 ? Math.min(99, Math.round((activeCompactJob.hands_done / activeCompactJob.hands_total) * 95)) : 0}%`
                  )
                : isImportRunning && activeImportJob
                  ? tr('Идёт импорт раздач', 'Hand import in progress')
                  : undefined
            }
          >
            <Database size={15} />
            {tr('Базы', 'Databases')}
            {isCompactRunning && activeCompactJob ? (
              <span className="pd-badge gold num" style={{ fontSize: 10, padding: '0 5px', height: 17 }}>
                {activeCompactJob.hands_total > 0
                  ? `${Math.min(99, Math.round((activeCompactJob.hands_done / activeCompactJob.hands_total) * 95))}%`
                  : '…'}
              </span>
            ) : isImportRunning && activeImportJob ? (
              <span className="pd-badge gold num" style={{ fontSize: 10, padding: '0 5px', height: 17 }}>
                {activeImportJob.bytes_total > 0
                  ? `${Math.min(99, Math.round((activeImportJob.bytes_read / activeImportJob.bytes_total) * 100))}%`
                  : activeImportJob.files_total > 0
                    ? `${Math.min(99, Math.round((activeImportJob.files_done / activeImportJob.files_total) * 100))}%`
                    : '…'}
              </span>
            ) : null}
          </button>
        </nav>

        {/* Right: Subject picker pill + Filters popover + RU/EN + Settings */}
        <div className="pd-topbar-right">
          {(() => {
            const subjectLoading = !dbLoaded || (!subjectReady && !subjectDeferred) || Boolean(openingDb?.path);
            return (
              <button
                type="button"
                className={`pd-subject-pill ${
                  subjectLoading
                    ? ''
                    : subjectInfo.spec.kind === 'alias'
                      ? 'alias'
                      : subjectInfo.spec.kind !== 'all'
                        ? 'active'
                        : ''
                }`}
                disabled={subjectLoading}
                onClick={() => setSubjectPickerOpen(true)}
                title={tr('Выбрать игрока, алиас, когорту или всю базу', 'Select player, alias, cohort, or pool')}
              >
                <UserCheck
                  size={14}
                  style={{
                    color: subjectLoading
                      ? 'var(--faint)'
                      : subjectInfo.spec.kind === 'alias'
                        ? 'var(--accent)'
                        : 'var(--hero)',
                    flex: 'none',
                  }}
                />
                {subjectLoading ? (
                  <span className="pd-subject-name dim">{tr('Загрузка…', 'Loading…')}</span>
                ) : (
                  <>
                    <span
                      className={`pd-subject-kind ${
                        subjectInfo.spec.kind === 'player' ? 'player' : ''
                      }`}
                    >
                      {subjectInfo.spec.kind === 'all'
                        ? tr('Пул', 'Pool')
                        : subjectInfo.spec.kind === 'player'
                          ? tr('Игрок', 'Player')
                          : subjectInfo.spec.kind === 'alias'
                            ? tr('Алиас', 'Alias')
                            : subjectInfo.spec.kind === 'cohort'
                              ? tr('Когорта', 'Cohort')
                              : subjectInfo.kindLabel}
                    </span>
                    <span className="pd-subject-name">
                      {subjectInfo.spec.kind === 'all' ? tr('Вся база', 'All Hands') : subjectInfo.label}
                    </span>
                    {subjectInfo.hands != null ? (
                      <span className="pd-subject-hands">{fmtInt(subjectInfo.hands)}</span>
                    ) : null}
                  </>
                )}
              </button>
            );
          })()}

          <button
            type="button"
            className={`pd-btn sm ${starredModalOpen ? 'active' : ''}`}
            data-testid="topbar-starred-btn"
            disabled={!activeDbPath}
            onClick={() => setStarredModalOpen(true)}
            aria-label={tr('Избранные раздачи (★)', 'Starred hands (★)')}
            title={tr(
              'Открыть все отмеченные звёздочкой раздачи в этой базе',
              'Open all starred hands in this database'
            )}
          >
            <Star
              size={13}
              style={{ color: starredMap.size > 0 ? 'var(--accent)' : undefined }}
              fill={starredMap.size > 0 ? 'currentColor' : 'none'}
            />
            <span className="pd-topbar-btn-label">{tr('Избранные', 'Starred')}</span>
            {starredMap.size > 0 ? (
              <span
                className="pd-badge gold num"
                data-testid="topbar-starred-count"
                style={{ fontSize: 10.5, padding: '0 5px', height: 16 }}
              >
                {fmtInt(starredMap.size)}
              </span>
            ) : null}
          </button>

          <button
            type="button"
            className={`pd-btn sm ${graphOpen ? 'active' : ''}`}
            disabled={!activeDbPath}
            onClick={() => setGraphOpen(true)}
            aria-label={tr('График результатов', 'Results graph')}
            title={tr('Открыть график результатов выбранного игрока (Net / All-in EV / SD / Non-SD)', 'Open player results graph (Net / All-in EV / SD / Non-SD)')}
          >
            <TrendingUp size={13} style={{ color: 'var(--hero)' }} />
            <span className="pd-topbar-btn-label">{tr('График', 'Graph')}</span>
          </button>

          <button
            type="button"
            className="pd-btn sm"
            data-testid="topbar-export-btn"
            disabled={!activeDbPath}
            onClick={() => setExportModalPreset({ mode: 'db' })}
            aria-label={tr('Экспорт раздач', 'Export hands')}
            title={tr(
              'Экспорт отфильтрованных раздач (.txt / .zip) для выбранного игрока или алиаса',
              'Export filtered hand histories (.txt / .zip) for selected player or alias'
            )}
          >
            <Download size={13} />
            <span className="pd-topbar-btn-label">{tr('Экспорт', 'Export')}</span>
          </button>

          <div className="pd-popover-anchor" ref={filterPopoverRef}>
            <button
              type="button"
              className={`pd-btn sm ${activeFilterChips.length > 0 || filtersOpen ? 'active' : ''}`}
              aria-expanded={filtersOpen}
              aria-label={tr('Фильтры выборки', 'Sample filters')}
              onClick={() => setFiltersOpen((v) => !v)}
            >
              <Filter size={13} />
              <span className="pd-topbar-btn-label">{tr('Фильтры', 'Filters')}</span>
              {activeFilterChips.length > 0 ? ` (${activeFilterChips.length})` : ''}
            </button>

            {filtersOpen ? (
              <div className="pd-filter-popover" role="dialog" aria-label={tr('Фильтры выборки', 'Sample filters')}>
                <div className="pd-filter-popover-head">
                  <b>{tr('Фильтры выборки', 'Sample Filters')}</b>
                  {activeFilterChips.length > 0 ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      style={{ color: 'var(--accent)' }}
                      onClick={resetAllFilters}
                    >
                      <RotateCcw size={12} />
                      {tr('Сбросить', 'Reset')}
                    </button>
                  ) : null}
                </div>

                <div className="pd-filter-grid">
                  <div className="form-row">
                    <label>{tr('Рум', 'Room')}</label>
                    <PdSelect
                      fullWidth
                      size="sm"
                      ariaLabel={tr('Фильтр по руму', 'Room filter')}
                      value={roomFilter}
                      options={[
                        { value: '', label: tr('Все румы', 'All rooms') },
                        ...ROOM_OPTIONS.map((r) => ({ value: r.id, label: r.label })),
                      ]}
                      onChange={(val) => setRoomFilter(val as Room | '')}
                    />
                  </div>
                  <div className="form-row">
                    <label>{tr('Игра', 'Game')}</label>
                    <PdSelect
                      fullWidth
                      size="sm"
                      ariaLabel={tr('Тип игры', 'Game type')}
                      value={gameFilter}
                      options={(dbGameTypes.length > 0
                        ? dbGameTypes.map((g) => ({
                            value: g.game_type,
                            label: `${gameTypeLabel(g.game_type)} (${fmtInt(g.count)})`,
                          }))
                        : GAME_OPTIONS.map((g) => ({ value: g.id, label: g.label })))}
                      onChange={(val) => {
                        if (val) setGameFilter(val as GameType);
                      }}
                    />
                  </div>
                </div>

                <div className="pd-filter-grid">
                  <div className="form-row">
                    <label>{tr('Формат', 'Format')}</label>
                    <PdSelect
                      fullWidth
                      size="sm"
                      ariaLabel={tr('Фильтр по формату', 'Format filter')}
                      value={formatFilter}
                      options={
                        formatScopeOptions.length > 1
                          ? formatScopeOptions.map((opt) => ({
                              value: opt.value,
                              label: opt.label,
                            }))
                          : [
                              { value: '', label: tr('Все форматы', 'All formats') },
                              ...(dbGameFormats.length === 1
                                ? dbGameFormats.map((gf) => ({
                                    value: gf.game_format,
                                    label: `${gf.game_format === 'mtt' ? 'MTT' : formatLabel(gf.game_format, lang)} (${fmtInt(gf.count)})`,
                                  }))
                                : FORMAT_OPTIONS.map((f) => ({
                                    value: f.id,
                                    label: formatLabel(f.id, lang),
                                  }))),
                            ]
                      }
                      onChange={(val) => setFormatFilter(val as GameFormat | 'all_mtt' | '')}
                    />
                  </div>
                  <div className="form-row">
                    <label>{tr('Режим олл-ина', 'All-in mode')}</label>
                    <PdSelect
                      fullWidth
                      size="sm"
                      ariaLabel={tr('Режим олл-ина', 'All-in mode')}
                      value={allinMode}
                      options={[
                        { value: 'strict', label: tr('Строгий (0 bb)', 'Strict (0 bb)') },
                        { value: 'h2n_15bb', label: 'H2N (≤1.5 bb)' },
                      ]}
                      onChange={(val) => setAllinMode(val as AllInMode)}
                    />
                  </div>
                </div>

                <div className="form-row">
                  <DateRangeControl
                    label={tr('Период дат', 'Date range')}
                    value={dateRange}
                    onChange={setDateRange}
                  />
                </div>

                <div className="form-row">
                  <label>{tr('Глубина стека (bb)', 'Stack depth (bb)')}</label>
                  <div style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1fr) auto minmax(0, 1fr)', alignItems: 'center', gap: '8px' }}>
                    <input
                      type="number"
                      min={0}
                      step="1"
                      className="pd-input sm"
                      aria-label={tr('Мин. стек (bb)', 'Min stack (bb)')}
                      placeholder={tr('от, bb', 'min bb')}
                      value={stackMinBb}
                      onChange={(e) => setStackMinBb(e.target.value)}
                      style={{ width: '100%', minWidth: 0 }}
                    />
                    <span style={{ color: 'var(--text-muted)' }}>–</span>
                    <input
                      type="number"
                      min={0}
                      step="1"
                      className="pd-input sm"
                      aria-label={tr('Макс. стек (bb)', 'Max stack (bb)')}
                      placeholder={tr('до, bb', 'max bb')}
                      value={stackMaxBb}
                      onChange={(e) => setStackMaxBb(e.target.value)}
                      style={{ width: '100%', minWidth: 0 }}
                    />
                  </div>
                </div>

                {!isCashOnlyScope ? (
                  <div className="form-row" data-testid="global-buyin-filter">
                    <label>{tr('Бай-ин (USD)', 'Buy-in (USD)')}</label>
                    <div style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1fr) auto minmax(0, 1fr)', alignItems: 'center', gap: '8px' }}>
                      <input
                        type="number"
                        min={0}
                        step="any"
                        className="pd-input sm"
                        data-testid="global-buyin-min"
                        aria-label={tr('Мин. бай-ин (USD)', 'Min buy-in (USD)')}
                        placeholder={tr('от, $', 'min $')}
                        value={buyinMinUsd}
                        onChange={(e) => {
                          setBuyinMinUsd(e.target.value);
                          setOnlyUnknownBuyin(false);
                        }}
                        style={{ width: '100%', minWidth: 0 }}
                      />
                      <span style={{ color: 'var(--text-muted)' }}>–</span>
                      <input
                        type="number"
                        min={0}
                        step="any"
                        className="pd-input sm"
                        data-testid="global-buyin-max"
                        aria-label={tr('Макс. бай-ин (USD)', 'Max buy-in (USD)')}
                        placeholder={tr('до, $', 'max $')}
                        value={buyinMaxUsd}
                        onChange={(e) => {
                          setBuyinMaxUsd(e.target.value);
                          setOnlyUnknownBuyin(false);
                        }}
                        style={{ width: '100%', minWidth: 0 }}
                      />
                    </div>
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 6 }}>
                      {BUYIN_QUICK_PRESETS.map((p) => {
                        const isActive = p.unknown
                          ? onlyUnknownBuyin
                          : !onlyUnknownBuyin && buyinMinUsd === p.minUsd && buyinMaxUsd === p.maxUsd;
                        return (
                          <button
                            key={p.key}
                            type="button"
                            className={`pd-btn xs ${isActive ? 'active' : ''}`}
                            data-testid={`global-buyin-chip-${p.key}`}
                            aria-pressed={isActive}
                            onClick={() => {
                              if (isActive) {
                                setBuyinMinUsd('');
                                setBuyinMaxUsd('');
                                setOnlyUnknownBuyin(false);
                              } else {
                                setBuyinMinUsd(p.minUsd);
                                setBuyinMaxUsd(p.maxUsd);
                                setOnlyUnknownBuyin(p.unknown);
                              }
                            }}
                          >
                            {tr(p.ru, p.en)}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                ) : null}

                <div className="form-row" data-testid="global-table-max-filter">
                  <label>{tr('Размер стола (max мест)', 'Table size (max seats)')}</label>
                  <div style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1fr) auto minmax(0, 1fr)', alignItems: 'center', gap: '8px' }}>
                    <input
                      type="number"
                      min={2}
                      max={10}
                      step="1"
                      className="pd-input sm"
                      data-testid="global-table-max-min"
                      aria-label={tr('Мин. размер стола', 'Min table size')}
                      placeholder={tr('от (2)', 'min (2)')}
                      value={tableMaxMin}
                      onChange={(e) => setTableMaxMin(e.target.value)}
                      style={{ width: '100%', minWidth: 0 }}
                    />
                    <span style={{ color: 'var(--text-muted)' }}>–</span>
                    <input
                      type="number"
                      min={2}
                      max={10}
                      step="1"
                      className="pd-input sm"
                      data-testid="global-table-max-max"
                      aria-label={tr('Макс. размер стола', 'Max table size')}
                      placeholder={tr('до (10)', 'max (10)')}
                      value={tableMaxMax}
                      onChange={(e) => setTableMaxMax(e.target.value)}
                      style={{ width: '100%', minWidth: 0 }}
                    />
                  </div>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 6 }}>
                    {[2, 3, 4, 5, 6, 8, 9].map((sz) => {
                      const sVal = String(sz);
                      const isActive = tableMaxMin === sVal && tableMaxMax === sVal;
                      return (
                        <button
                          key={sz}
                          type="button"
                          className={`pd-btn xs ${isActive ? 'active' : ''}`}
                          data-testid={`global-table-max-chip-${sz}`}
                          aria-pressed={isActive}
                          onClick={() => {
                            if (isActive) {
                              setTableMaxMin('');
                              setTableMaxMax('');
                            } else {
                              setTableMaxMin(sVal);
                              setTableMaxMax(sVal);
                            }
                          }}
                        >
                          {sz}-max
                        </button>
                      );
                    })}
                  </div>
                </div>

                <div className="form-row" data-testid="global-players-filter">
                  <label>{tr('Игроков в раздаче', 'Players dealt')}</label>
                  <div style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1fr) auto minmax(0, 1fr)', alignItems: 'center', gap: '8px' }}>
                    <input
                      type="number"
                      min={2}
                      max={10}
                      step="1"
                      className="pd-input sm"
                      data-testid="global-players-min"
                      aria-label={tr('Мин. игроков в раздаче', 'Min players dealt')}
                      placeholder={tr('от (2)', 'min (2)')}
                      value={playersMin}
                      onChange={(e) => setPlayersMin(e.target.value)}
                      style={{ width: '100%', minWidth: 0 }}
                    />
                    <span style={{ color: 'var(--text-muted)' }}>–</span>
                    <input
                      type="number"
                      min={2}
                      max={10}
                      step="1"
                      className="pd-input sm"
                      data-testid="global-players-max"
                      aria-label={tr('Макс. игроков в раздаче', 'Max players dealt')}
                      placeholder={tr('до (10)', 'max (10)')}
                      value={playersMax}
                      onChange={(e) => setPlayersMax(e.target.value)}
                      style={{ width: '100%', minWidth: 0 }}
                    />
                  </div>
                </div>

                {isTournamentStageScope ? (
                  <div className="form-row" data-testid="global-stage-x-filter">
                    <label>{tr('Стадия турнира (× старт)', 'Tournament stage (× start)')}</label>
                    <div style={{ display: 'grid', gridTemplateColumns: 'minmax(0, 1fr) auto minmax(0, 1fr)', alignItems: 'center', gap: '8px' }}>
                      <input
                        type="number"
                        min={0}
                        step="0.5"
                        className="pd-input sm"
                        data-testid="global-stage-x-min"
                        aria-label={tr('Мин. стадия (× старт)', 'Min stage (× start)')}
                        placeholder={tr('от, ×', 'min ×')}
                        value={stageMinX}
                        onChange={(e) => setStageMinX(e.target.value)}
                        style={{ width: '100%', minWidth: 0 }}
                      />
                      <span style={{ color: 'var(--text-muted)' }}>–</span>
                      <input
                        type="number"
                        min={0}
                        step="0.5"
                        className="pd-input sm"
                        data-testid="global-stage-x-max"
                        aria-label={tr('Макс. стадия (× старт)', 'Max stage (× start)')}
                        placeholder={tr('до, ×', 'max ×')}
                        value={stageMaxX}
                        onChange={(e) => setStageMaxX(e.target.value)}
                        style={{ width: '100%', minWidth: 0 }}
                      />
                    </div>
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 6 }}>
                      {(
                        [
                          { key: 'early', label: '≤2×', lo: '', hi: '2' },
                          { key: 'mid', label: '2–5×', lo: '2', hi: '5' },
                          { key: 'deep', label: '5–15×', lo: '5', hi: '15' },
                          { key: 'late', label: '15×+', lo: '15', hi: '' },
                        ] as const
                      ).map((p) => {
                        const isActive = stageMinX === p.lo && stageMaxX === p.hi;
                        return (
                          <button
                            key={p.key}
                            type="button"
                            className={`pd-btn xs ${isActive ? 'active' : ''}`}
                            data-testid={`global-stage-x-chip-${p.key}`}
                            aria-pressed={isActive}
                            onClick={() => {
                              if (isActive) {
                                setStageMinX('');
                                setStageMaxX('');
                              } else {
                                setStageMinX(p.lo);
                                setStageMaxX(p.hi);
                              }
                            }}
                          >
                            {p.label}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                ) : null}

                {isMysteryScope ? (
                  <div className="form-row" data-testid="global-mystery-phase-filter">
                    <label>{tr('Фаза Mystery', 'Mystery phase')}</label>
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                      {(
                        [
                          { key: 'all', val: '' as const, ru: 'Все', en: 'All' },
                          { key: 'pre_bounty', val: 'pre_bounty' as const, ru: 'До баунти', en: 'Pre-bounty' },
                          { key: 'active', val: 'active' as const, ru: 'Баунти-стадия', en: 'Bounty active' },
                        ] as const
                      ).map((opt) => {
                        const isActive = mysteryPhase === opt.val;
                        return (
                          <button
                            key={opt.key}
                            type="button"
                            className={`pd-btn xs ${isActive ? 'active' : ''}`}
                            data-testid={`global-mystery-phase-chip-${opt.key}`}
                            aria-pressed={isActive}
                            onClick={() => setMysteryPhase(opt.val)}
                          >
                            {tr(opt.ru, opt.en)}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                ) : null}

                {isBattleRoyaleScope ? (
                  <div className="form-row" data-testid="global-br-stage-filter">
                    <label>{tr('Стадия Battle Royale', 'Battle Royale stage')}</label>
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                      {(
                        [
                          {
                            key: 'all',
                            ru: 'Все',
                            en: 'All',
                            titleRu: 'Все стадии',
                            titleEn: 'All stages',
                            stages: [] as BattleRoyaleStage[],
                          },
                          {
                            key: 'no-flipout',
                            ru: 'Без Flipout',
                            en: 'No Flipout',
                            titleRu: 'Rush + Mystery FT без авто-олл-ин Flipout',
                            titleEn: 'Rush + Mystery FT excluding auto-allin Flipout',
                            stages: ['rush', 'mystery_ft'] as BattleRoyaleStage[],
                          },
                          {
                            key: 'rush',
                            ru: 'Rush',
                            en: 'Rush',
                            titleRu: '5-max · без баунти',
                            titleEn: '5-max · no bounty',
                            stages: ['rush'] as BattleRoyaleStage[],
                          },
                          {
                            key: 'mystery_ft',
                            ru: 'Mystery FT',
                            en: 'Mystery FT',
                            titleRu: '9-max финал · баунти',
                            titleEn: '9-max final table · bounty',
                            stages: ['mystery_ft'] as BattleRoyaleStage[],
                          },
                          {
                            key: 'flipout',
                            ru: 'Flipout',
                            en: 'Flipout',
                            titleRu: '2–4-max · авто-олл-ин без баунти',
                            titleEn: '2–4-max · auto all-in without bounty',
                            stages: ['flipout'] as BattleRoyaleStage[],
                          },
                        ] as const
                      ).map((opt) => {
                        const isActive =
                          opt.stages.length === brStages.length &&
                          opt.stages.every((s) => brStages.includes(s));
                        return (
                          <button
                            key={opt.key}
                            type="button"
                            className={`pd-btn xs ${isActive ? 'active' : ''}`}
                            data-testid={`global-br-stage-chip-${opt.key}`}
                            aria-pressed={isActive}
                            title={tr(opt.titleRu, opt.titleEn)}
                            onClick={() => setBrStages([...opt.stages])}
                          >
                            {tr(opt.ru, opt.en)}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                ) : null}

                <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                  <button
                    type="button"
                    className="pd-btn sm gold"
                    onClick={() => setFiltersOpen(false)}
                  >
                    {tr('Готово', 'Done')}
                  </button>
                </div>
              </div>
            ) : null}
          </div>

          <div className="pd-seg" role="group" aria-label={tr('Язык интерфейса', 'Interface language')}>
            <button
              type="button"
              aria-pressed={lang === 'ru'}
              onClick={() => setLang('ru')}
            >
              RU
            </button>
            <button
              type="button"
              aria-pressed={lang === 'en'}
              onClick={() => setLang('en')}
            >
              EN
            </button>
          </div>

          {!IS_OFFLINE_BUILD && !isOfflineEdition() && updateInfo?.status === 'update_available' && updateInfo.latest_version ? (
            <button
              type="button"
              className="pd-btn xs gold"
              onClick={() => setSettingsOpen(true)}
              title={tr(
                `Доступна проверенная версия v${updateInfo.latest_version} (Ed25519 ✓)`,
                `Verified update v${updateInfo.latest_version} available (Ed25519 ✓)`
              )}
            >
              ↑ v{updateInfo.latest_version}
            </button>
          ) : null}

          <button
            type="button"
            className="pd-btn sm ghost icon-only"
            onClick={() => setSettingsOpen(true)}
            title={tr('Настройки, экспорт/импорт конфигов и сайзинги', 'Settings, config packs & bet sizing')}
            aria-label={tr('Настройки', 'Settings')}
          >
            <Settings size={15} />
          </button>
        </div>
      </header>

      {/* Live thin progress bar when opening a large database in the background or switching active DB */}
      {openingDb?.path ? (
        <div
          className="pd-active-filters"
          data-testid="db-opening-bar"
          role="status"
          style={{
            justifyContent: 'space-between',
            borderBottomColor: 'var(--accent-border)',
            background: 'var(--accent-soft)',
          }}
        >
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 10, minWidth: 0, flex: '1 1 260px' }}>
            <span className="pop-eval-dot" />
            <span style={{ fontSize: 12, fontWeight: 600, color: 'var(--text)', whiteSpace: 'nowrap' }}>
              {tr(
                `Открываем ${fileBasename(openingDb.path).replace(/\.pddb$/i, '')}${
                  openingDb.total > 0 ? ` (${openingDb.done} / ${openingDb.total} сегм.)` : ''
                }${openingElapsedSec > 0 ? ` · ${openingElapsedSec} с` : ''}…`,
                `Opening ${fileBasename(openingDb.path).replace(/\.pddb$/i, '')}${
                  openingDb.total > 0 ? ` (${openingDb.done} / ${openingDb.total} segs)` : ''
                }${openingElapsedSec > 0 ? ` · ${openingElapsedSec}s` : ''}…`
              )}
            </span>
            <div className="imp-progress-bar" style={{ maxWidth: 220, height: 5 }}>
              <div
                className={`imp-progress-fill ${openingDb.total <= 0 ? 'indeterminate' : ''}`}
                style={
                  openingDb.total > 0
                    ? { width: `${Math.min(100, Math.round((openingDb.done / openingDb.total) * 100))}%` }
                    : undefined
                }
              />
            </div>
          </div>
          {!dbSwitching ? (
            <button
              type="button"
              className="pd-btn xs"
              onClick={() => setNav('database')}
            >
              {tr('Выбрать другую базу', 'Choose another DB')}
            </button>
          ) : null}
        </div>
      ) : openingDb?.error ? (
        <div
          className="pd-active-filters"
          role="alert"
          style={{
            justifyContent: 'space-between',
            borderBottomColor: 'var(--danger-border)',
            background: 'var(--danger-bg)',
          }}
        >
          <span style={{ fontSize: 12, color: 'var(--a-allin)' }}>{openingDb.error}</span>
          <div style={{ display: 'inline-flex', gap: 6 }}>
            <button type="button" className="pd-btn xs" onClick={() => setNav('database')}>
              {tr('Выбрать базу', 'Choose DB')}
            </button>
            <button type="button" className="pd-btn xs ghost" onClick={() => setOpeningDb(null)}>
              <X size={12} />
            </button>
          </div>
        </div>
      ) : null}

      {/* No update request leaves the machine until the user has answered this once */}
      {!IS_OFFLINE_BUILD && !isOfflineEdition() && updateInfo?.key_configured && updateInfo.auto_check_updates == null ? (
        <div
          className="pd-active-filters"
          role="status"
          data-testid="update-opt-in-banner"
          style={{ justifyContent: 'space-between', flexWrap: 'wrap', gap: 8 }}
        >
          <span style={{ fontSize: 12, minWidth: 0, flex: '1 1 260px' }}>
            {tr(
              'Проверять обновления при запуске? Запрос уйдёт на bulochka.gg, а если он не отвечает — на github.com. Ответ можно поменять в настройках.',
              'Check for updates on startup? The request goes to bulochka.gg, or to github.com if that does not respond. You can change the answer in Settings.'
            )}
          </span>
          <div style={{ display: 'inline-flex', gap: 6, flexShrink: 0 }}>
            <button
              type="button"
              className="pd-btn xs"
              disabled={updatePromptBusy}
              onClick={() => void answerUpdateCheckQuestion(true)}
            >
              {tr('Проверять', 'Check')}
            </button>
            <button
              type="button"
              className="pd-btn xs ghost"
              disabled={updatePromptBusy}
              onClick={() => void answerUpdateCheckQuestion(false)}
            >
              {tr('Не проверять', "Don't check")}
            </button>
          </div>
        </div>
      ) : null}

      {serverOffline ? (
        <div className="dh-warn-banner" role="alert">
          {tr(
            'Локальный сервер временно недоступен — повторяем подключение…',
            'Local server temporarily unreachable — retrying connection…'
          )}
        </div>
      ) : null}

      {/* Explicit DB connection / timeout error banner (NEVER mask under empty DB!) */}
      {dbLoadError ? (
        <div
          className="pd-active-filters"
          role="alert"
          style={{
            justifyContent: 'space-between',
            borderBottomColor: 'var(--danger-border)',
            background: 'var(--danger-bg)',
          }}
        >
          <span style={{ fontSize: 12, color: 'var(--a-allin)' }}>
            {tr('Не удалось загрузить базы данных:', 'Failed to load databases:')} {dbLoadError}
          </span>
          <button
            type="button"
            className="pd-btn xs gold"
            onClick={() => {
              setDbLoadError(null);
              setDbLoaded(false);
              void refreshDatabases();
            }}
          >
            {tr('Повторить', 'Retry')}
          </button>
        </div>
      ) : null}

      {/* Removable pills ONLY when 1+ filters are active (0px height otherwise!) */}
      {activeFilterChips.length > 0 ? (
        <div className="pd-active-filters" aria-label={tr('Активные фильтры', 'Active filters')}>
          {activeFilterChips.map((chip) => (
            <button
              key={chip.key}
              type="button"
              className="pd-filter-chip"
              onClick={chip.clear}
              title={tr('Нажмите, чтобы снять фильтр', 'Click to remove filter')}
            >
              <span>{chip.label}</span>
              <X size={11} />
            </button>
          ))}
          {activeFilterChips.length > 1 ? (
            <button
              type="button"
              className="pd-btn xs ghost"
              style={{ color: 'var(--dim)', height: 23, fontSize: 11.5 }}
              onClick={resetAllFilters}
            >
              {tr('Сбросить все', 'Clear all')}
            </button>
          ) : null}
        </div>
      ) : null}

      {/* Main Active Screen — PopupsView stays mounted across tab switches for instant 0ms return */}
      <main className="pd-main">
        <div
          className="pd-view-slot"
          style={{
            display: nav === 'popups' ? 'flex' : 'none',
            flex: 1,
            minWidth: 0,
            minHeight: 0,
            width: '100%',
            height: '100%',
          }}
        >
          <ErrorBoundary scopeLabel={tr('Попапы', 'Popups')} resetKey={activeDbPath ?? 'none'}>
            <PopupsView
              visible={nav === 'popups'}
              activeDbPath={activeDbPath}
              dbLoaded={dbLoaded}
              subjectReady={subjectReady}
              dbKey={dbKey}
              subjectsRev={subjectsRev}
              totalHands={activeDb?.total_hands ?? 0}
              popupsRev={popupsRev}
              sizingRev={sizingRev}
              pendingSelectPopupId={pendingPopupSelectId}
              onConsumedSelectPopupId={handleConsumedSelectPopupId}
              subject={subjectInfo.spec}
              filter={activeFilter}
              catalog={catalog}
              numericFields={numericFields}
              h2nConfigPath={h2nConfigPath}
              onChangeH2nConfigPath={setH2nConfigPath}
              bulochkaStatus={IS_OFFLINE_BUILD || isOfflineEdition() ? null : bulochkaStatus}
              subjectLabel={subjectInfo.spec.kind === 'all' ? tr('Вся база', 'All Hands') : subjectInfo.label}
              onSendHandsToVychitka={
                IS_OFFLINE_BUILD || isOfflineEdition()
                  ? undefined
                  : (uids, spotLbl) => openVychitkaTab(uids, spotLbl)
              }
              onOpenExport={setExportModalPreset}
              onOpenStudySet={IS_OFFLINE_BUILD || isOfflineEdition() ? undefined : openVychitkaStudySet}
              onCatalogChanged={() => {
                void refreshCatalog();
              }}
              onSizingChanged={() => setSizingRev((r) => r + 1)}
              onOpenSettings={() => setSettingsOpen(true)}
              onOpenDatabase={() => setNav('database')}
              onOpenHand={openHand}
              starredMap={starredMap}
              starredFolders={starredFolders}
              onToggleStar={handleToggleStar}
              onAssignStarFolder={handleAssignStarFolder}
              onNotify={notify}
            />
          </ErrorBoundary>
        </div>

        <div
          className="pd-view-slot"
          style={{
            display: nav === 'research' ? 'flex' : 'none',
            flex: 1,
            minWidth: 0,
            minHeight: 0,
            width: '100%',
            height: '100%',
          }}
        >
          <ErrorBoundary scopeLabel={tr('Ресерчи', 'Research')} resetKey={activeDbPath ?? 'none'}>
            <ResearchView
              visible={nav === 'research'}
              subjectReady={subjectReady}
              hasActiveDb={Boolean(activeDbPath)}
              dbKey={dbKey}
              dbIdentity={dbIdentity}
              totalHands={activeDb?.total_hands ?? 0}
              agentGuidePath={agentGuidePath}
              subjectsRev={subjectsRev}
              presetsRev={presetsRev}
              sizingRev={sizingRev}
              catalog={catalog}
              subject={subjectInfo.spec}
              subjectLabel={subjectInfo.spec.kind === 'all' ? tr('Вся база', 'All Hands') : subjectInfo.label}
              filter={activeFilter}
              isSpinScope={isSpinScope}
              bulochkaStatus={IS_OFFLINE_BUILD || isOfflineEdition() ? null : bulochkaStatus}
              pendingInnerTab={pendingResearchTab}
              onConsumedPendingInnerTab={() => setPendingResearchTab(null)}
              pendingVychitkaHands={IS_OFFLINE_BUILD || isOfflineEdition() ? null : (pendingVychitkaSpot?.handUids ?? null)}
              pendingVychitkaLabel={IS_OFFLINE_BUILD || isOfflineEdition() ? null : (pendingVychitkaSpot?.label ?? null)}
              onClearPendingVychitka={() => setPendingVychitkaSpot(null)}
              pendingStudySetId={IS_OFFLINE_BUILD || isOfflineEdition() ? null : pendingStudySetId}
              pendingVychitkaMode={IS_OFFLINE_BUILD || isOfflineEdition() ? null : pendingVychitkaMode}
              onConsumedPendingStudySet={() => {
                setPendingStudySetId(null);
                setPendingVychitkaMode(null);
              }}
              onSendHandsToVychitka={
                IS_OFFLINE_BUILD || isOfflineEdition()
                  ? undefined
                  : (uids, spotLbl) => openVychitkaTab(uids, spotLbl)
              }
              onOpenExport={setExportModalPreset}
              onOpenStudySet={IS_OFFLINE_BUILD || isOfflineEdition() ? undefined : openVychitkaStudySet}
              onBulochkaChanged={() => void refreshBulochkaStatus(true)}
              onOpenSettings={() => setSettingsOpen(true)}
              onOpenGraph={() => setGraphOpen(true)}
              onOpenStarterSpinPopup={handleOpenStarterSpinPopup}
              onOpenHand={openHand}
              starredMap={starredMap}
              starredFolders={starredFolders}
              onToggleStar={handleToggleStar}
              onAssignStarFolder={handleAssignStarFolder}
              onPresetsChanged={() => setPresetsRev((r) => r + 1)}
              onSubjectsChanged={refreshSubjects}
              onNotify={notify}
            />
          </ErrorBoundary>
        </div>

        <div
          className="pd-view-slot"
          style={{
            display: nav === 'database' ? 'flex' : 'none',
            flex: 1,
            minWidth: 0,
            minHeight: 0,
            width: '100%',
            height: '100%',
          }}
        >
          <ErrorBoundary scopeLabel={tr('Базы', 'Databases')} resetKey={activeDbPath ?? 'none'}>
            <DatabaseView
              visible={nav === 'database'}
              databases={databases}
              activeDbPath={activeDbPath}
              h2nConfigPath={h2nConfigPath}
              activeImportJob={activeImportJob}
              startingImport={startingImport}
              cancellingImport={cancellingImport}
              onStartImport={handleStartImportJob}
              onCancelImport={handleCancelImportJob}
              activeCompactJob={activeCompactJob}
              startingCompact={startingCompact}
              cancellingCompact={cancellingCompact}
              onStartCompact={handleStartCompactJob}
              onCancelCompact={handleCancelCompactJob}
              onDismissCompactJob={() => setActiveCompactJob(null)}
              onChangeH2nConfigPath={setH2nConfigPath}
              onActivateDatabase={activateDatabaseFlow}
              onAutoImportEnabledChanged={setAutoImportEnabled}
              onOpenSettings={() => setSettingsOpen(true)}
              onDatabasesChanged={refreshDatabases}
              onSubjectsChanged={refreshSubjects}
              subjectsRev={subjectsRev}
              catalog={catalog}
              aliases={aliases}
              aliasFolders={aliasFolders}
              cohortFolders={cohortFolders}
              onDetachSubject={handleDetachSubject}
              onNotify={notify}
            />
          </ErrorBoundary>
        </div>
      </main>

      {/* Player / Alias / Cohort Results Graph Modal (Net / All-in EV / SD / Non-SD) */}
      <PlayerGraphModal
        open={graphOpen}
        onClose={() => setGraphOpen(false)}
        dbKey={dbKey}
        dbIdentity={dbIdentity}
        subjectsRev={subjectsRev}
        subject={subjectInfo.spec}
        subjectLabel={subjectInfo.spec.kind === 'all' ? tr('Вся база', 'All Hands') : subjectInfo.label}
        filter={activeFilter}
        isSpinScope={isSpinScope}
        onPickSubject={() => setSubjectPickerOpen(true)}
      />

      {/* Global Settings, Portable Packs & Bet-Sizing Modal */}
      <SettingsModal
        open={settingsOpen}
        onClose={() => setSettingsOpen(false)}
        appVersion={appVersion}
        h2nConfigPath={h2nConfigPath}
        onChangeH2nConfigPath={setH2nConfigPath}
        bulochkaStatus={bulochkaStatus}
        onBulochkaChanged={() => void refreshBulochkaStatus(true)}
        updateStatus={updateInfo}
        onUpdateStatusChanged={setUpdateInfo}
        onPopupsChanged={(pid) => {
          if (pid != null) setPendingPopupSelectId(pid);
          setPopupsRev((r) => r + 1);
        }}
        onSizingChanged={() => setSizingRev((r) => r + 1)}
        onPresetsChanged={() => setPresetsRev((r) => r + 1)}
        onSubjectsChanged={refreshSubjects}
        onCatalogChanged={() => {
          void refreshCatalog();
        }}
        onNotify={notify}
      />

      {/* Subject Picker Modal */}
      <SubjectPickerModal
        open={subjectPickerOpen}
        onClose={() => setSubjectPickerOpen(false)}
        dbKey={dbIdentity}
        hasActiveDb={Boolean(activeDbPath)}
        activeSubject={subjectInfo}
        h2nConfigPath={h2nConfigPath}
        onChangeH2nConfigPath={setH2nConfigPath}
        aliases={aliases}
        aliasFolders={aliasFolders}
        cohorts={cohorts}
        cohortFolders={cohortFolders}
        onSelect={setSubjectInfo}
        onDetachSubject={handleDetachSubject}
        onGoToDatabases={() => {
          setSubjectPickerOpen(false);
          setNav('database');
        }}
        onSubjectsChanged={refreshSubjects}
        onNotify={notify}
      />

      {/* Global Persistent Starred Hands Modal */}
      <StarredHandsModal
        open={starredModalOpen}
        onClose={() => setStarredModalOpen(false)}
        dbKey={dbKey}
        dbIdentity={dbIdentity}
        starredRev={starredRev}
        currentSubject={subjectInfo}
        aliases={aliases}
        bulochkaConnected={Boolean(bulochkaStatus?.connected)}
        onOpenHand={(handUid, handList, previews, overrideTargetPlayerId, pager, overrideAliasId) => {
          setStarredModalOpen(false);
          openHand(handUid, handList, previews, overrideTargetPlayerId, pager, overrideAliasId);
        }}
        onUpdateStarNote={handleUpdateStarNote}
        onAssignStarFolder={handleAssignStarFolder}
        onFoldersChanged={() => {
          setStarredRev((r) => r + 1);
          notifyBookmarksChanged(activeDbPath);
          void refreshStarredIds();
        }}
        onUnstar={handleUnstarHand}
        onClearAll={handleClearAllStars}
        onSendToVychitka={(uids, spotLbl) => {
          setStarredModalOpen(false);
          openVychitkaTab(uids, spotLbl);
        }}
        onNotify={notify}
      />

      {/* Lean Filtered Hand Export Modal */}
      <ExportHandsModal
        open={exportModalPreset != null}
        onClose={() => setExportModalPreset(null)}
        preset={exportModalPreset}
        subject={
          (exportModalPreset?.mode === 'spot' || exportModalPreset?.mode === 'pot_report') &&
          exportModalPreset.subject
            ? exportModalPreset.subject
            : subjectInfo.spec
        }
        subjectLabel={
          (exportModalPreset?.mode === 'spot' || exportModalPreset?.mode === 'pot_report') &&
          exportModalPreset.subjectLabel
            ? exportModalPreset.subjectLabel
            : subjectInfo.spec.kind === 'all'
              ? tr('Вся база', 'All Hands')
              : subjectInfo.label
        }
        initialDateRange={dateRange}
        initialRoomFilter={roomFilter}
        initialGameFilter={gameFilter}
        initialFormatFilter={formatFilter}
        initialBuyinMinUsd={buyinMinUsd}
        initialBuyinMaxUsd={buyinMaxUsd}
        initialOnlyUnknownBuyin={onlyUnknownBuyin}
        initialExtraFilter={activeFilter}
        mttFamilyFormats={mttFamilyFormats.map((gf) => gf.game_format as GameFormat)}
        onNotify={notify}
      />

      {/* Global Dual Hand Viewer Modal (Список раздач + Текст + Стол) */}
      <HandViewerModal
        handUid={viewerHand?.uid ?? null}
        activeDbPath={activeDbPath}
        expectedDbUuid={activeDb?.db_uuid ?? null}
        targetPlayerId={viewerHand?.targetPlayerId !== undefined ? viewerHand.targetPlayerId : targetPlayerId}
        aliasId={
          viewerHand?.aliasId !== undefined
            ? viewerHand.aliasId
            : viewerHand?.targetPlayerId !== undefined
              ? null
              : subjectInfo.spec.kind === 'alias'
                ? subjectInfo.spec.alias_id
                : null
        }
        handList={viewerHand?.list ?? []}
        handPreviews={viewerHand?.previews}
        baseOffset={viewerHand?.pager?.baseOffset ?? 0}
        totalCount={viewerHand?.pager?.totalCount}
        totalIsLowerBound={viewerHand?.pager?.totalIsLowerBound ?? false}
        hasMoreHands={viewerHand?.pager?.hasMore ?? false}
        loadMoreBatchSize={viewerHand?.pager?.pageSize ?? 50}
        loadingMoreHands={loadingMoreViewerHands}
        onLoadMoreHands={viewerHand?.pager ? handleLoadMoreViewerHands : undefined}
        bulochkaStatus={bulochkaStatus}
        onBulochkaChanged={() => void refreshBulochkaStatus(true)}
        onOpenVychitka={() => openVychitkaTab()}
        starredMap={starredMap}
        starredFolders={starredFolders}
        starredCount={starredMap.size}
        onToggleStar={handleToggleStar}
        onUpdateStarNote={handleUpdateStarNote}
        onAssignStarFolder={handleAssignStarFolder}
        onCreateStarFolder={handleCreateStarFolder}
        onOpenStarredModal={() => setStarredModalOpen(true)}
        onNavigateHand={(uid) =>
          setViewerHand((prev) => {
            if (!prev) return { uid, list: [uid] };
            const hit = prev.previews?.find((p) => p.hand_uid === uid);
            return {
              ...prev,
              uid,
              ...(hit && hit.target_player_id !== undefined
                ? { targetPlayerId: hit.target_player_id }
                : {}),
              ...(hit && hit.alias_id !== undefined ? { aliasId: hit.alias_id } : {}),
            };
          })
        }
        onClose={() => {
          viewerSessionRef.current += 1;
          viewerLoadLockRef.current = false;
          setLoadingMoreViewerHands(false);
          setViewerHand(null);
        }}
        onNotify={notify}
      />

      <ToastStack
        toasts={toasts}
        onDismiss={(id) => setToasts((prev) => prev.filter((t) => t.id !== id))}
      />
    </div>
  );
};

export default App;
