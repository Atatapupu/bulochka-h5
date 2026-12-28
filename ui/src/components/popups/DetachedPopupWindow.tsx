import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Filter,
  Layers,
  Pin,
  PinOff,
  User,
  Users,
  X,
} from 'lucide-react';
import { ApiError, api } from '../../api/client';
import { IS_OFFLINE_BUILD, getAppBrandName, isOfflineEdition, setRuntimeOfflineEdition } from '../../config/edition';
import type {
  AliasDto,
  BulochkaStatusDto,
  CohortDto,
  FilterSpec,
  HandBookmarkDto,
  HandBookmarkFolderDto,
  HandListPager,
  HandPreviewItemDto,
  OpenHandFn,
  StatCatalogItem,
  SubjectSpec,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { cleanPath, fileBasename, fmtInt } from '../../utils/format';
import { initAppZoom } from '../../utils/appZoom';
import { notifyBookmarksChanged, subscribeBookmarksChanged } from '../../utils/bookmarkSync';
import { hydrateUiPrefsFromServer } from '../../utils/uiPrefs';
import { ToastStack, type ToastMessage } from '../Modal';
import { SubjectPickerModal, type ActiveSubjectInfo } from '../SubjectPickerModal';
import { HandViewerModal } from '../hand/HandViewerModal';
import { PopupsView, type ZoomMode } from '../../views/PopupsView';

const H2N_CONFIG_KEY = 'h2n5:config-path';

function normalizeDbPath(p: string | null | undefined): string {
  return cleanPath(p).trim().replace(/[\\/]+$/, '').replace(/\//g, '\\').toLowerCase();
}

function hasUserFilterCriteria(f: FilterSpec | null): boolean {
  if (!f) return false;
  return Boolean(
    (f.rooms && f.rooms.length > 0) ||
    f.min_bb != null ||
    f.max_bb != null ||
    f.min_level != null ||
    f.max_level != null ||
    f.min_buyin_cents != null ||
    f.max_buyin_cents != null ||
    f.only_unknown_buyin ||
    f.min_timestamp_utc != null ||
    f.max_timestamp_utc != null ||
    f.min_table_max != null ||
    f.max_table_max != null ||
    f.min_players != null ||
    f.max_players != null ||
    (f.battle_royale_stages && f.battle_royale_stages.length > 0) ||
    f.min_stage_x != null ||
    f.max_stage_x != null ||
    f.mystery_bounty_phase != null ||
    (f.positions && f.positions.length > 0) ||
    (f.stack_filters && f.stack_filters.length > 0) ||
    (f.allin_mode && f.allin_mode !== 'strict') ||
    f.exclude_walks ||
    f.only_with_hole_cards
  );
}

function clearUserFilterCriteria(f: FilterSpec | null): FilterSpec | null {
  if (!f) return null;
  const next: FilterSpec = {};
  if (f.game_types && f.game_types.length > 0) next.game_types = f.game_types;
  if (f.game_formats && f.game_formats.length > 0) next.game_formats = f.game_formats;
  return Object.keys(next).length > 0 ? next : null;
}

export async function detachPopupToWindow(opts: {
  popupId: number;
  pageId?: string | null;
  subject: SubjectSpec;
  subjectLabel?: string | null;
  filter?: FilterSpec | null;
  dbPath?: string | null;
  zoom?: ZoomMode;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}): Promise<void> {
  const subjectLabel = (opts.subjectLabel ?? '').trim();
  const titleLabel = subjectLabel || `Popup #${opts.popupId}`;
  try {
    const res = await api.openPopupWindow({
      popup_id: opts.popupId,
      page_id: opts.pageId ?? null,
      subject_kind: opts.subject.kind,
      player_id: opts.subject.kind === 'player' ? opts.subject.player_id : null,
      alias_id: opts.subject.kind === 'alias' ? opts.subject.alias_id : null,
      cohort_id: opts.subject.kind === 'cohort' ? opts.subject.cohort_id : null,
      subject_label: subjectLabel || null,
      filter_json: opts.filter ? JSON.stringify(opts.filter) : null,
      db_path: opts.dbPath ?? null,
      zoom: typeof opts.zoom === 'number' ? opts.zoom : null,
      zoom_mode: opts.zoom === 'fit' || opts.zoom === 'fit-width' ? opts.zoom : null,
      title: `${getAppBrandName()} · ${titleLabel}`,
    });
    if (!res.native) {
      const url = `${window.location.origin}/?${res.query}`;
      const left = Math.max(40, Math.round(window.screenX + 48 + ((opts.popupId % 4) * 32)));
      const top = Math.max(40, Math.round(window.screenY + 42 + ((opts.popupId % 4) * 26)));
      window.open(
        url,
        `h2n5_popup_${opts.popupId}_${Date.now()}`,
        `popup=yes,width=${res.width},height=${res.height},left=${left},top=${top},resizable=yes`
      );
    }
  } catch (err: unknown) {
    opts.onNotify?.(
      'bad',
      err instanceof Error ? err.message : 'Failed to open detached popup window'
    );
  }
}

interface ParsedPopupParams {
  popupId: number | null;
  pageId: string | null;
  subjectKind: SubjectSpec['kind'];
  playerId: number | null;
  aliasId: number | null;
  cohortId: number | null;
  subjectLabel: string;
  initialFilter: FilterSpec | null;
  dbPath: string | null;
  initialZoom: ZoomMode | null;
  windowId: number | null;
}

function parsePositiveInt(raw: string | null): number | null {
  if (!raw || !raw.trim()) return null;
  const n = Number(raw.trim());
  return Number.isFinite(n) && n > 0 ? Math.trunc(n) : null;
}

function parseInitialParams(): ParsedPopupParams {
  const sp = new URLSearchParams(window.location.search);
  const popupId = parsePositiveInt(sp.get('popup_id'));
  const pageId = sp.get('page_id')?.trim() || null;
  const rawKind = (sp.get('subject_kind') || 'all').trim();
  const subjectKind: SubjectSpec['kind'] =
    rawKind === 'player' || rawKind === 'alias' || rawKind === 'cohort' || rawKind === 'all'
      ? rawKind
      : 'all';
  const playerId = parsePositiveInt(sp.get('player_id'));
  const aliasId = parsePositiveInt(sp.get('alias_id'));
  const cohortId = parsePositiveInt(sp.get('cohort_id'));
  const subjectLabel = sp.get('subject_label')?.trim() || '';
  const windowId = parsePositiveInt(sp.get('win_id'));
  const dbPath = sp.get('db_path')?.trim() || null;

  let initialFilter: FilterSpec | null = null;
  const filterRaw = sp.get('filter_json');
  if (filterRaw && filterRaw.trim()) {
    try {
      const parsed = JSON.parse(filterRaw) as unknown;
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
        initialFilter = parsed as FilterSpec;
      }
    } catch {
      initialFilter = null;
    }
  }

  let initialZoom: ZoomMode | null = null;
  const zoomRaw = sp.get('zoom')?.trim();
  if (zoomRaw) {
    if (zoomRaw === 'fit' || zoomRaw === 'fit-width') {
      initialZoom = zoomRaw;
    } else {
      const z = Number(zoomRaw);
      if (Number.isFinite(z) && z >= 0.5 && z <= 1.4) {
        initialZoom = Math.round(z * 100) / 100;
      }
    }
  }

  return {
    popupId,
    pageId,
    subjectKind,
    playerId,
    aliasId,
    cohortId,
    subjectLabel,
    initialFilter,
    dbPath,
    initialZoom,
    windowId,
  };
}

function buildInitialSubject(p: ParsedPopupParams): ActiveSubjectInfo {
  if (p.subjectKind === 'player' && p.playerId != null) {
    return {
      spec: { kind: 'player', player_id: p.playerId },
      label: p.subjectLabel || `#${p.playerId}`,
      kindLabel: 'Player',
    };
  }
  if (p.subjectKind === 'alias' && p.aliasId != null) {
    return {
      spec: { kind: 'alias', alias_id: p.aliasId },
      label: p.subjectLabel || `Alias #${p.aliasId}`,
      kindLabel: 'Alias',
    };
  }
  if (p.subjectKind === 'cohort' && p.cohortId != null) {
    return {
      spec: { kind: 'cohort', cohort_id: p.cohortId },
      label: p.subjectLabel || `Cohort #${p.cohortId}`,
      kindLabel: 'Cohort',
    };
  }
  return {
    spec: { kind: 'all' },
    label: p.subjectLabel || 'All Hands',
    kindLabel: 'Base',
  };
}

interface ViewerHandState {
  uid: number;
  list: number[];
  previews?: HandPreviewItemDto[];
  targetPlayerId: number | null;
  aliasId?: number | null;
  pager?: HandListPager | null;
}

export const DetachedPopupWindow: React.FC = () => {
  const { tr } = useI18n();
  const trRef = useRef(tr);
  trRef.current = tr;
  const initial = useMemo(() => parseInitialParams(), []);
  useEffect(() => initAppZoom(), []);
  const [activePopupId, setActivePopupId] = useState<number | null>(initial.popupId);
  const [activePageId, setActivePageId] = useState<string | null>(initial.pageId);
  const [subjectInfo, setSubjectInfo] = useState<ActiveSubjectInfo>(() =>
    buildInitialSubject(initial)
  );
  const [filter, setFilter] = useState<FilterSpec | null>(() => initial.initialFilter);
  const [pinned, setPinned] = useState<boolean>(false);
  const [pickerOpen, setPickerOpen] = useState<boolean>(false);

  const [healthDbPath, setHealthDbPath] = useState<string | null>(initial.dbPath);
  const [healthDbUuid, setHealthDbUuid] = useState<string | null>(null);
  const [anchorDbUuid, setAnchorDbUuid] = useState<string | null>(null);
  const anchorDbUuidRef = useRef<string | null>(null);
  const [healthHands, setHealthHands] = useState<number>(0);
  const [healthSig, setHealthSig] = useState<string>('0');
  const [bootstrapDone, setBootstrapDone] = useState<boolean>(false);
  const [serverOffline, setServerOffline] = useState<boolean>(false);

  const [aliases, setAliases] = useState<AliasDto[]>([]);
  const [aliasFolders, setAliasFolders] = useState<string[]>([]);
  const [cohorts, setCohorts] = useState<CohortDto[]>([]);
  const [cohortFolders, setCohortFolders] = useState<string[]>([]);
  const [subjectsRev, setSubjectsRev] = useState<number>(0);
  const [catalog, setCatalog] = useState<StatCatalogItem[]>([]);
  const [numericFields, setNumericFields] = useState<string[]>([]);
  const [bulochkaStatus, setBulochkaStatus] = useState<BulochkaStatusDto | null>(null);
  const [h2nConfigPath, setH2nConfigPathState] = useState<string>(() => {
    try {
      return window.localStorage.getItem(H2N_CONFIG_KEY) ?? '';
    } catch {
      return '';
    }
  });

  const [toasts, setToasts] = useState<ToastMessage[]>([]);
  const toastIdRef = useRef<number>(1);
  const notify = useCallback((tone: 'info' | 'good' | 'bad', text: string) => {
    const id = toastIdRef.current++;
    setToasts((prev) => [...prev.slice(-3), { id, tone, text }]);
    window.setTimeout(() => {
      setToasts((prev) => prev.filter((t) => t.id !== id));
    }, 3600);
  }, []);

  const [viewerHand, setViewerHand] = useState<ViewerHandState | null>(null);
  const viewerHandRef = useRef<ViewerHandState | null>(viewerHand);
  viewerHandRef.current = viewerHand;
  const viewerSessionRef = useRef<number>(0);
  const viewerLoadLockRef = useRef<boolean>(false);
  const [loadingMoreViewerHands, setLoadingMoreViewerHands] = useState<boolean>(false);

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

  const refreshSubjects = useCallback(async () => {
    try {
      const [aRes, cRes] = await Promise.all([api.listAliases(), api.listCohorts()]);
      setAliases(aRes.aliases);
      setAliasFolders(aRes.folders ?? []);
      setCohorts(cRes.cohorts);
      setCohortFolders(cRes.folders ?? []);
      setSubjectsRev((r) => r + 1);
    } catch {
      // keep existing aliases/cohorts on transient error
    }
  }, []);

  const refreshBulochka = useCallback(async (force = false) => {
    if (IS_OFFLINE_BUILD || isOfflineEdition()) return;
    try {
      const st = await api.bulochkaStatus(force);
      setBulochkaStatus(st);
    } catch {
      // ignore
    }
  }, []);

  useEffect(() => {
    const subjectLabelText =
      subjectInfo.spec.kind === 'all' ? tr('Вся база', 'All Hands') : subjectInfo.label;
    document.title = `${getAppBrandName()} · ${subjectLabelText}`;
  }, [subjectInfo, tr]);

  useEffect(() => {
    try {
      const sp = new URLSearchParams(window.location.search);
      sp.set('popout', 'popup');
      if (activePopupId != null) {
        sp.set('popup_id', String(activePopupId));
      } else {
        sp.delete('popup_id');
      }
      if (activePageId) {
        sp.set('page_id', activePageId);
      } else {
        sp.delete('page_id');
      }
      sp.set('subject_kind', subjectInfo.spec.kind);
      if (subjectInfo.spec.kind === 'player') {
        sp.set('player_id', String(subjectInfo.spec.player_id));
        sp.delete('alias_id');
        sp.delete('cohort_id');
      } else if (subjectInfo.spec.kind === 'alias') {
        sp.set('alias_id', String(subjectInfo.spec.alias_id));
        sp.delete('player_id');
        sp.delete('cohort_id');
      } else if (subjectInfo.spec.kind === 'cohort') {
        sp.set('cohort_id', String(subjectInfo.spec.cohort_id));
        sp.delete('player_id');
        sp.delete('alias_id');
      } else {
        sp.delete('player_id');
        sp.delete('alias_id');
        sp.delete('cohort_id');
      }
      if (subjectInfo.label) {
        sp.set('subject_label', subjectInfo.label);
      } else {
        sp.delete('subject_label');
      }
      if (filter) {
        sp.set('filter_json', JSON.stringify(filter));
      } else {
        sp.delete('filter_json');
      }
      const nextUrl = `${window.location.pathname}?${sp.toString()}${window.location.hash}`;
      window.history.replaceState(null, '', nextUrl);
    } catch {
      // ignore URL update issues
    }
  }, [activePopupId, activePageId, subjectInfo, filter]);

  // Initial load + periodic server health check (detects DB switch in main window)
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const pollHealth = useCallback(async () => {
    try {
      const h = await api.health();
      if (!mountedRef.current) return null;
      setRuntimeOfflineEdition(IS_OFFLINE_BUILD || Boolean(h.offline_edition));
      setServerOffline(false);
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
      setHealthHands(h.active_db_hands ?? 0);
      setHealthSig(h.active_db_snapshot_sig ?? '0');
      return h;
    } catch {
      if (!mountedRef.current) return null;
      setServerOffline(true);
      return null;
    }
  }, [initial.dbPath]);

  useEffect(() => {
    let alive = true;
    void Promise.allSettled([pollHealth(), refreshSubjects()]).finally(() => {
      if (alive) setBootstrapDone(true);
      if (!IS_OFFLINE_BUILD && !isOfflineEdition()) {
        void refreshBulochka(false);
      }
    });
    void api
      .getStatsCatalog()
      .then((res) => {
        if (!alive) return;
        setCatalog(res.stats);
        setNumericFields(res.numeric_fields);
      })
      .catch(() => {});
    void api
      .getSettings()
      .then((s) => {
        if (!alive) return;
        hydrateUiPrefsFromServer(s.ui_prefs);
        if (s.h2n_config_dir) {
          setH2nConfigPathState(s.h2n_config_dir);
        }
      })
      .catch(() => {});

    const timer = window.setInterval(() => {
      void pollHealth();
    }, 15_000);

    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [pollHealth, refreshSubjects, refreshBulochka]);

  const dbMismatch = useMemo(() => {
    const orig = normalizeDbPath(initial.dbPath);
    const cur = normalizeDbPath(healthDbPath);
    if (orig && cur && orig !== cur) return true;
    if (anchorDbUuidRef.current && healthDbUuid && anchorDbUuidRef.current !== healthDbUuid) {
      return true;
    }
    return false;
  }, [initial.dbPath, healthDbPath, healthDbUuid]);
  const dbMismatchRef = useRef(dbMismatch);
  dbMismatchRef.current = dbMismatch;

  useEffect(() => {
    if (!dbMismatch) return;
    viewerSessionRef.current += 1;
    viewerLoadLockRef.current = false;
    setLoadingMoreViewerHands(false);
    setViewerHand(null);
  }, [dbMismatch]);

  const togglePin = useCallback(() => {
    if (initial.windowId == null) return;
    const next = !pinned;
    setPinned(next);
    void api.pinDetachedWindow(initial.windowId, next).catch((err: unknown) => {
      setPinned(!next);
      notify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось изменить закрепление окна', 'Failed to update always-on-top state')
      );
    });
  }, [pinned, initial.windowId, notify, tr]);

  const openHand: OpenHandFn = useCallback(
    (handUid, handList, previews, overrideTargetPlayerId, pager, overrideAliasId) => {
      if (dbMismatchRef.current) {
        notify(
          'bad',
          trRef.current(
            'Основное окно переключилось на другую базу — откройте раздачу заново из активной базы',
            'Main window switched databases — open this hand from the active database'
          )
        );
        return;
      }
      viewerSessionRef.current += 1;
      viewerLoadLockRef.current = false;
      setLoadingMoreViewerHands(false);
      setViewerHand({
        uid: handUid,
        list: handList.length ? handList : [handUid],
        previews,
        targetPlayerId: overrideTargetPlayerId ?? null,
        aliasId: overrideAliasId,
        pager: pager ?? null,
      });
    },
    []
  );

  const handleLoadMoreViewerHands = useCallback(
    async (navigateToFirstNew = false): Promise<number | null> => {
      const cur = viewerHandRef.current;
      if (!cur?.pager || !cur.pager.hasMore || viewerLoadLockRef.current) return null;
      const session = viewerSessionRef.current;
      viewerLoadLockRef.current = true;
      setLoadingMoreViewerHands(true);
      try {
        let nextOffset = cur.pager.nextOffset;
        let firstNewUid: number | null = null;
        const maxSteps = navigateToFirstNew ? 3 : 1;
        const seen = new Set(cur.list);
        const allAddedUids: number[] = [];
        const allAddedPreviews: HandPreviewItemDto[] = [];
        let lastPage: Awaited<ReturnType<HandListPager['loadMore']>> | null = null;

        for (let step = 0; step < maxSteps; step += 1) {
          const page = await cur.pager.loadMore(nextOffset);
          if (viewerSessionRef.current !== session) return null;
          lastPage = page;
          nextOffset += page.fetchedRawCount;
          for (const uid of page.uids) {
            if (!seen.has(uid)) {
              seen.add(uid);
              allAddedUids.push(uid);
              if (firstNewUid == null) firstNewUid = uid;
            }
          }
          allAddedPreviews.push(...page.previews);
          if (!navigateToFirstNew || firstNewUid != null || !page.hasMore || page.fetchedRawCount === 0) {
            break;
          }
        }

        if (viewerSessionRef.current !== session) return null;
        if (lastPage) {
          const finalPage = lastPage;
          const finalNextOffset = nextOffset;
          setViewerHand((prev) => {
            if (!prev || !prev.pager) return prev;
            const prevSeen = new Set(prev.list);
            const uniqueNew = allAddedUids.filter((u) => !prevSeen.has(u));
            const mergedPreviews = prev.previews ? [...prev.previews] : [];
            const prevPreSeen = new Set(mergedPreviews.map((p) => p.hand_uid));
            for (const p of allAddedPreviews) {
              if (!prevPreSeen.has(p.hand_uid)) {
                prevPreSeen.add(p.hand_uid);
                mergedPreviews.push(p);
              }
            }
            const nextTotal =
              prev.pager.totalIsLowerBound || finalPage.totalIsLowerBound
                ? Math.max(prev.pager.totalCount, finalPage.totalCount)
                : finalPage.totalCount;
            const nextIsLowerBound =
              prev.pager.totalIsLowerBound === false ? false : Boolean(finalPage.totalIsLowerBound);
            const nextUid = navigateToFirstNew && firstNewUid != null ? firstNewUid : prev.uid;
            const nextPreview =
              navigateToFirstNew && firstNewUid != null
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
              list: [...prev.list, ...uniqueNew],
              previews: mergedPreviews.length > 0 ? mergedPreviews : prev.previews,
              pager: {
                ...prev.pager,
                nextOffset: finalNextOffset,
                totalCount: nextTotal,
                totalIsLowerBound: nextIsLowerBound,
                hasMore: finalPage.hasMore,
              },
            };
          });
        }
        return firstNewUid;
      } catch (err: unknown) {
        notify(
          'bad',
          err instanceof Error ? err.message : tr('Не удалось догрузить раздачи', 'Failed to load more hands')
        );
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

  const dbKey = healthDbPath ? `${healthDbPath}:${healthSig}` : '';
  const dbIdentity = cleanPath(healthDbPath).trim();
  const [starredMap, setStarredMap] = useState<Map<number, HandBookmarkDto>>(() => new Map());
  const [starredFolders, setStarredFolders] = useState<HandBookmarkFolderDto[]>([]);
  const starredMapRef = useRef(starredMap);
  starredMapRef.current = starredMap;
  const starredFoldersRef = useRef(starredFolders);
  starredFoldersRef.current = starredFolders;
  const starredSeqRef = useRef(0);

  const refreshStarredIds = useCallback(async () => {
    const seq = ++starredSeqRef.current;
    if (!healthDbPath) {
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
      // ignore transient error
    }
  }, [healthDbPath]);

  useEffect(() => {
    starredSeqRef.current += 1;
    setStarredMap(new Map());
    setStarredFolders([]);
    void refreshStarredIds();
  }, [refreshStarredIds, dbIdentity]);

  useEffect(
    () =>
      subscribeBookmarksChanged(() => {
        void pollHealth().then((h) => {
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
    [initial.dbPath, pollHealth, refreshStarredIds]
  );

  const rejectCrossDbBookmark = useCallback(
    (overrideDbUuid?: string | null) => {
      if (dbMismatchRef.current) {
        notify(
          'bad',
          trRef.current(
            'Основное окно переключилось на другую базу — обновите окно перед изменением избранного',
            'Main window switched databases — reopen window before bookmarking'
          )
        );
        return true;
      }
      if (
        overrideDbUuid &&
        anchorDbUuidRef.current &&
        overrideDbUuid !== anchorDbUuidRef.current
      ) {
        notify(
          'bad',
          trRef.current(
            'Раздача загружена из другой базы — закройте окно и откройте раздачу заново',
            'Hand belongs to another database — reopen window before bookmarking'
          )
        );
        void pollHealth();
        return true;
      }
      return false;
    },
    [notify, pollHealth]
  );

  const handleToggleStar = useCallback(
    async (handUid: number, targetPid?: number | null, overrideDbUuid?: string | null) => {
      if (!healthDbPath || rejectCrossDbBookmark(overrideDbUuid)) return;
      const expectedDbUuid = overrideDbUuid ?? anchorDbUuidRef.current ?? healthDbUuid ?? null;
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
            void pollHealth();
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
          void pollHealth();
        }
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось сохранить раздачу в избранное', 'Failed to save starred hand')
        );
      }
    },
    [healthDbPath, healthDbUuid, notify, pollHealth, refreshStarredIds, rejectCrossDbBookmark]
  );

  const handleUpdateStarNote = useCallback(
    async (handUid: number, note: string, overrideDbUuid?: string | null) => {
      if (!healthDbPath || rejectCrossDbBookmark(overrideDbUuid)) return;
      const expectedDbUuid = overrideDbUuid ?? anchorDbUuidRef.current ?? healthDbUuid ?? null;
      const existing = starredMapRef.current.get(handUid);
      try {
        const res = await api.upsertStarredHand(handUid, {
          target_player_id: existing?.target_player_id ?? null,
          note,
          expected_db_uuid: expectedDbUuid,
        });
        setStarredMap((prev) => {
          const next = new Map(prev);
          next.set(handUid, res.bookmark);
          return next;
        });
        notifyBookmarksChanged(healthDbPath);
        notify(
          'good',
          trRef.current(
            `Заметка к раздаче #${handUid} сохранена`,
            `Saved note for hand #${handUid}`
          )
        );
      } catch (err: unknown) {
        if (err instanceof ApiError && err.status === 409) {
          void pollHealth();
        }
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось сохранить заметку', 'Failed to save star note')
        );
      }
    },
    [healthDbPath, healthDbUuid, notify, pollHealth, rejectCrossDbBookmark]
  );

  const handleAssignStarFolder = useCallback(
    async (
      handUid: number,
      folderId: number | null,
      targetPid?: number | null,
      overrideDbUuid?: string | null
    ) => {
      if (!healthDbPath || rejectCrossDbBookmark(overrideDbUuid)) return;
      const expectedDbUuid = overrideDbUuid ?? anchorDbUuidRef.current ?? healthDbUuid ?? null;
      const existing = starredMapRef.current.get(handUid);
      try {
        const res = await api.upsertStarredHand(handUid, {
          target_player_id: existing?.target_player_id ?? targetPid ?? null,
          folder_id: folderId,
          expected_db_uuid: expectedDbUuid,
        });
        setStarredMap((prev) => {
          const next = new Map(prev);
          next.set(handUid, res.bookmark);
          return next;
        });
        notifyBookmarksChanged(healthDbPath);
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
        if (err instanceof ApiError && err.status === 409) {
          void pollHealth();
        }
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось сменить папку', 'Failed to assign folder')
        );
      }
    },
    [healthDbPath, healthDbUuid, notify, pollHealth, refreshStarredIds, rejectCrossDbBookmark]
  );

  const handleCreateStarFolder = useCallback(
    async (
      name: string,
      assignHandUid?: number | null,
      overrideDbUuid?: string | null
    ): Promise<HandBookmarkFolderDto | null> => {
      if (!healthDbPath || rejectCrossDbBookmark(overrideDbUuid)) return null;
      const expectedDbUuid = overrideDbUuid ?? anchorDbUuidRef.current ?? healthDbUuid ?? null;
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
        notifyBookmarksChanged(healthDbPath);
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
        if (err instanceof ApiError && err.status === 409) {
          void pollHealth();
        }
        notify(
          'bad',
          err instanceof Error
            ? err.message
            : trRef.current('Не удалось создать папку', 'Failed to create folder')
        );
        return null;
      }
    },
    [healthDbPath, healthDbUuid, notify, pollHealth, refreshStarredIds, rejectCrossDbBookmark]
  );
  const subjectLabelDisplay =
    subjectInfo.spec.kind === 'all' ? tr('Вся база', 'All Hands') : subjectInfo.label;

  const targetPlayerId =
    subjectInfo.spec.kind === 'player' ? subjectInfo.spec.player_id : null;

  const SubjectIcon =
    subjectInfo.spec.kind === 'alias'
      ? Users
      : subjectInfo.spec.kind === 'cohort'
        ? Layers
        : User;

  return (
    <div className="dh-root">
      <header className="dh-bar">
        <div className="dh-bar-left" style={{ minWidth: 0, flexShrink: 1 }}>
          <button
            type="button"
            className="pd-btn xs"
            onClick={() => setPickerOpen(true)}
            title={tr('Сменить игрока / алиас в этом окне', 'Switch player / alias in this window')}
          >
            <SubjectIcon size={12} />
            <span
              style={{
                maxWidth: 220,
                overflow: 'hidden',
                textOverflow: 'ellipsis',
                whiteSpace: 'nowrap',
              }}
            >
              {subjectLabelDisplay}
            </span>
          </button>

          {hasUserFilterCriteria(filter) ? (
            <span
              className="pd-badge gold"
              style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}
              title={tr('Активный фильтр из основного окна', 'Active filter inherited from main window')}
            >
              <Filter size={10} />
              <span>{tr('Фильтр', 'Filter')}</span>
              <button
                type="button"
                className="pd-btn xs ghost icon-only"
                style={{ width: 14, height: 14, padding: 0 }}
                onClick={() => setFilter((prev) => clearUserFilterCriteria(prev))}
                aria-label={tr('Сбросить фильтр', 'Clear filter')}
                title={tr('Сбросить фильтр', 'Clear filter')}
              >
                <X size={10} />
              </button>
            </span>
          ) : null}
        </div>

        <div className="dh-bar-right">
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
              `Основное окно переключилось на другую базу (${fileBasename(healthDbPath)}). Это окно показывает данные активной базы сервера.`,
              `Main window switched to a different database (${fileBasename(healthDbPath)}). This window displays data from the active server database.`
            )}
          </span>
        </div>
      ) : serverOffline ? (
        <div className="dh-warn-banner" role="alert">
          <AlertTriangle size={14} style={{ flex: 'none' }} />
          <span>
            {tr(
              'Нет связи с локальным сервером Bulochka-h5 — повторная попытка каждые 15 сек.',
              'Lost connection to local Bulochka-h5 server — retrying every 15s.'
            )}
          </span>
        </div>
      ) : null}

      <main className="dh-body dpw-body">
        <PopupsView
          visible
          detachedMode
          initialPopupId={initial.popupId}
          initialPageId={initial.pageId}
          initialZoom={initial.initialZoom}
          activeDbPath={healthDbPath}
          dbLoaded={bootstrapDone && Boolean(healthDbPath)}
          subjectReady={bootstrapDone}
          dbKey={dbKey}
          subjectsRev={subjectsRev}
          totalHands={healthHands}
          subject={subjectInfo.spec}
          filter={filter}
          catalog={catalog}
          numericFields={numericFields}
          h2nConfigPath={h2nConfigPath}
          bulochkaStatus={bulochkaStatus}
          subjectLabel={subjectLabelDisplay}
          onCatalogChanged={() => {
            void api
              .getStatsCatalog()
              .then((res) => {
                setCatalog(res.stats);
                setNumericFields(res.numeric_fields);
              })
              .catch(() => {});
          }}
          onOpenHand={openHand}
          starredMap={starredMap}
          starredFolders={starredFolders}
          onToggleStar={handleToggleStar}
          onAssignStarFolder={handleAssignStarFolder}
          onActivePopupChanged={setActivePopupId}
          onActivePageChanged={setActivePageId}
          onNotify={notify}
        />
      </main>

      <SubjectPickerModal
        open={pickerOpen}
        onClose={() => setPickerOpen(false)}
        dbKey={dbIdentity}
        activeSubject={subjectInfo}
        h2nConfigPath={h2nConfigPath}
        onChangeH2nConfigPath={setH2nConfigPath}
        aliases={aliases}
        aliasFolders={aliasFolders}
        cohorts={cohorts}
        cohortFolders={cohortFolders}
        onSelect={setSubjectInfo}
        onSubjectsChanged={refreshSubjects}
        onNotify={notify}
      />

      <HandViewerModal
        handUid={viewerHand?.uid ?? null}
        targetPlayerId={viewerHand?.targetPlayerId ?? targetPlayerId}
        aliasId={
          viewerHand?.aliasId !== undefined
            ? viewerHand.aliasId
            : viewerHand?.targetPlayerId != null
              ? null
              : subjectInfo.spec.kind === 'alias'
                ? subjectInfo.spec.alias_id
                : null
        }
        activeDbPath={healthDbPath}
        expectedDbUuid={anchorDbUuid}
        starredMap={starredMap}
        starredFolders={starredFolders}
        starredCount={starredMap.size}
        onToggleStar={handleToggleStar}
        onUpdateStarNote={handleUpdateStarNote}
        onAssignStarFolder={handleAssignStarFolder}
        onCreateStarFolder={handleCreateStarFolder}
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
        onBulochkaChanged={() => void refreshBulochka(true)}
        onNavigateHand={(uid) =>
          setViewerHand((prev) => {
            if (!prev) return { uid, list: [uid], targetPlayerId: null };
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
