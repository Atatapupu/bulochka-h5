import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ArrowDown, ArrowUp, ExternalLink, Eye, EyeOff, Maximize2, Minimize2, PanelLeftClose, PanelLeftOpen, Sparkles, Star } from 'lucide-react';
import { api } from '../../api/client';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../../config/edition';
import type {
  BulochkaBadgeRecord,
  BulochkaHandStateResponse,
  BulochkaStatusDto,
  HandBookmarkDto,
  HandBookmarkFolderDto,
  HandDetailResponse,
  HandPreviewItemDto,
} from '../../api/types';
import { useI18n } from '../../i18n';
import {
  actionColor,
  actionLabelRu,
  feltVariantForFormat,
  fmtBuyin,
  fmtInt,
  fmtSignedBb,
  formatPositionLabel,
  isTournamentFormatKey,
} from '../../utils/format';
import { feltLegendHint, formatBadgeShort } from '../../utils/handText';
import {
  BulochkaHandPanel,
  buildHeroDecisionStepMap,
  findExactEvalSeat,
  zoneCssClass,
} from '../bulochka/BulochkaHandPanel';
import { BulochkaBadgeGroup, badgeFromHandState } from '../bulochka/BulochkaBadgeGroup';
import { CardRow } from '../CardTile';
import { Modal } from '../Modal';
import { registerEscapeHandler } from '../../utils/escapeStack';
import { detachHandToWindow } from './DetachedHandWindow';
import { PlainHandCard } from './PlainHandCard';
import { PdSelect } from '../PdSelect';
import { getReplayStartStepIdx, stepReplayNav } from './replayerSteps';
import { VisualTableReplayer } from './VisualTableReplayer';
import { getUiPref, setUiPref, subscribeUiPrefs } from '../../utils/uiPrefs';

export type HandViewerMode = 'plain' | 'table' | 'both';

interface HandViewerModalProps {
  handUid: number | null;
  targetPlayerId?: number | null;
  aliasId?: number | null;
  activeDbPath?: string | null;
  expectedDbUuid?: string | null;
  handList?: number[];
  handPreviews?: HandPreviewItemDto[];
  baseOffset?: number;
  totalCount?: number;
  totalIsLowerBound?: boolean;
  hasMoreHands?: boolean;
  loadMoreBatchSize?: number;
  loadingMoreHands?: boolean;
  onLoadMoreHands?: (navigateToFirstNew?: boolean) => Promise<number | null>;
  bulochkaStatus?: BulochkaStatusDto | null;
  onBulochkaChanged?: () => void;
  onOpenVychitka?: () => void;
  starredMap?: Map<number, HandBookmarkDto>;
  starredFolders?: HandBookmarkFolderDto[];
  starredCount?: number;
  onToggleStar?: (
    handUid: number,
    targetPlayerId?: number | null,
    expectedDbUuid?: string | null
  ) => Promise<void> | void;
  onUpdateStarNote?: (
    handUid: number,
    note: string,
    expectedDbUuid?: string | null
  ) => Promise<void> | void;
  onAssignStarFolder?: (
    handUid: number,
    folderId: number | null,
    targetPlayerId?: number | null,
    expectedDbUuid?: string | null
  ) => Promise<void> | void;
  onCreateStarFolder?: (
    name: string,
    assignHandUid?: number | null,
    expectedDbUuid?: string | null
  ) => Promise<HandBookmarkFolderDto | null>;
  onOpenStarredModal?: () => void;
  onNavigateHand?: (uid: number) => void;
  onClose: () => void;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const HandViewerModal: React.FC<HandViewerModalProps> = ({
  handUid,
  targetPlayerId,
  aliasId,
  activeDbPath = null,
  expectedDbUuid = null,
  handList = [],
  handPreviews,
  baseOffset = 0,
  totalCount,
  totalIsLowerBound = false,
  hasMoreHands = false,
  loadMoreBatchSize = 50,
  loadingMoreHands = false,
  onLoadMoreHands,
  bulochkaStatus,
  onBulochkaChanged,
  onOpenVychitka,
  starredMap,
  starredFolders = [],
  starredCount = 0,
  onToggleStar,
  onUpdateStarNote,
  onAssignStarFolder,
  onCreateStarFolder,
  onOpenStarredModal,
  onNavigateHand,
  onClose,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const [mode, setModeState] = useState<HandViewerMode>(() => {
    const saved = getUiPref<string>('hand_viewer_mode', 'both');
    return saved === 'plain' || saved === 'table' || saved === 'both' ? saved : 'both';
  });
  const [unitMode, setUnitModeState] = useState<'bb' | 'cash'>(() => {
    const saved = getUiPref<string>('hand_viewer_unit', 'bb');
    return saved === 'cash' ? 'cash' : 'bb';
  });
  const [maskNames, setMaskNamesState] = useState<boolean>(() =>
    Boolean(getUiPref<boolean>('hand_viewer_mask', false))
  );
  const [railOpen, setRailOpenState] = useState<boolean>(() => {
    const saved = getUiPref<boolean | null>('hand_viewer_rail', null);
    if (typeof saved === 'boolean') return saved;
    return typeof window !== 'undefined' ? window.innerWidth > 820 : true;
  });
  const [expanded, setExpandedState] = useState<boolean>(() =>
    Boolean(getUiPref<boolean>('hand_viewer_expanded', false))
  );
  const [customSize, setCustomSizeState] = useState<{ w: number; h: number } | null>(() => {
    const saved = getUiPref<{ w?: unknown; h?: unknown } | null>('hand_viewer_size', null);
    if (
      saved &&
      typeof saved === 'object' &&
      Number.isFinite(Number(saved.w)) &&
      Number.isFinite(Number(saved.h))
    ) {
      return {
        w: Math.max(760, Math.round(Number(saved.w))),
        h: Math.max(520, Math.round(Number(saved.h))),
      };
    }
    return null;
  });
  const modalRef = useRef<HTMLDivElement | null>(null);
  const expandedRef = useRef<boolean>(expanded);
  expandedRef.current = expanded;
  const customSizeRef = useRef<{ w: number; h: number } | null>(customSize);
  customSizeRef.current = customSize;
  const wheelResizeLockRef = useRef<number>(0);

  const setExpanded = useCallback((updater: boolean | ((v: boolean) => boolean)) => {
    setExpandedState((prev) => {
      const next = typeof updater === 'function' ? updater(prev) : updater;
      setUiPref('hand_viewer_expanded', next);
      return next;
    });
  }, []);

  const setMode = useCallback((updater: HandViewerMode | ((m: HandViewerMode) => HandViewerMode)) => {
    setModeState((prev) => {
      const next = typeof updater === 'function' ? updater(prev) : updater;
      setUiPref('hand_viewer_mode', next);
      return next;
    });
  }, []);

  const setUnitMode = useCallback((next: 'bb' | 'cash') => {
    setUnitModeState(next);
    setUiPref('hand_viewer_unit', next);
  }, []);

  const setMaskNames = useCallback((updater: boolean | ((v: boolean) => boolean)) => {
    setMaskNamesState((prev) => {
      const next = typeof updater === 'function' ? updater(prev) : updater;
      setUiPref('hand_viewer_mask', next);
      return next;
    });
  }, []);

  const setRailOpen = useCallback((updater: boolean | ((v: boolean) => boolean)) => {
    setRailOpenState((prev) => {
      const next = typeof updater === 'function' ? updater(prev) : updater;
      setUiPref('hand_viewer_rail', next);
      return next;
    });
  }, []);

  useEffect(() => {
    return subscribeUiPrefs(() => {
      const m = getUiPref<string>('hand_viewer_mode', 'both');
      if (m === 'plain' || m === 'table' || m === 'both') setModeState(m);
      const u = getUiPref<string>('hand_viewer_unit', 'bb');
      if (u === 'bb' || u === 'cash') setUnitModeState(u);
      const mk = getUiPref<boolean | null>('hand_viewer_mask', null);
      if (typeof mk === 'boolean') setMaskNamesState(mk);
      const r = getUiPref<boolean | null>('hand_viewer_rail', null);
      if (typeof r === 'boolean') setRailOpenState(r);
      const ex = getUiPref<boolean | null>('hand_viewer_expanded', null);
      if (typeof ex === 'boolean') setExpandedState(ex);
      const sz = getUiPref<{ w?: unknown; h?: unknown } | null>('hand_viewer_size', null);
      if (
        sz &&
        typeof sz === 'object' &&
        Number.isFinite(Number(sz.w)) &&
        Number.isFinite(Number(sz.h))
      ) {
        setCustomSizeState({
          w: Math.max(760, Math.round(Number(sz.w))),
          h: Math.max(520, Math.round(Number(sz.h))),
        });
      } else if (sz === null) {
        setCustomSizeState(null);
      }
    });
  }, []);
  const [hand, setHand] = useState<HandDetailResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [dbMismatchError, setDbMismatchError] = useState(false);
  const [stepIdx, setStepIdx] = useState(0);
  const [rightTab, setRightTab] = useState<'hand' | 'bulochka'>('hand');
  const [bulHandState, setBulHandState] = useState<BulochkaHandStateResponse | null>(null);
  const [railBulBadges, setRailBulBadges] = useState<Record<string, BulochkaBadgeRecord>>({});
  const [starNoteDraft, setStarNoteDraft] = useState('');
  const [fetchedPreviews, setFetchedPreviews] = useState<Map<number, HandPreviewItemDto>>(() => new Map());
  const activeRowRef = useRef<HTMLButtonElement | null>(null);

  const uniqueHandList = useMemo(() => {
    const seen = new Set<number>();
    const out: number[] = [];
    for (const uid of handList) {
      if (!seen.has(uid)) {
        seen.add(uid);
        out.push(uid);
      }
    }
    return out;
  }, [handList]);

  const isOpen = handUid != null;
  const hasList = uniqueHandList.length > 1 || Boolean(hasMoreHands);

  const inlinePreviewMap = useMemo(() => {
    const m = new Map<number, HandPreviewItemDto>();
    for (const p of handPreviews ?? []) {
      if (!m.has(p.hand_uid)) m.set(p.hand_uid, p);
    }
    return m;
  }, [handPreviews]);

  const fetchedUidsRef = useRef<Set<number>>(new Set());
  const fetchedBadgeUidsRef = useRef<Set<number>>(new Set());

  // Reset fetched preview cache when modal closes or target player / alias changes
  useEffect(() => {
    fetchedUidsRef.current.clear();
    if (!isOpen) {
      setFetchedPreviews(new Map());
      return;
    }
    setFetchedPreviews(new Map());
  }, [isOpen, targetPlayerId, aliasId]);

  useEffect(() => {
    fetchedBadgeUidsRef.current.clear();
    if (!isOpen) {
      setRailBulBadges({});
      return;
    }
    setRailBulBadges({});
  }, [isOpen, targetPlayerId, aliasId, bulochkaStatus?.connected]);

  const previewMap = useMemo(() => {
    const m = new Map<number, HandPreviewItemDto>(fetchedPreviews);
    for (const [uid, p] of inlinePreviewMap) m.set(uid, p);
    return m;
  }, [fetchedPreviews, inlinePreviewMap]);

  const detachedHandTargets = useMemo(
    () =>
      uniqueHandList.map((uid) => {
        const p = previewMap.get(uid);
        if (p && p.target_player_id !== undefined) return p.target_player_id ?? null;
        return targetPlayerId ?? null;
      }),
    [previewMap, targetPlayerId, uniqueHandList]
  );

  const detachedHandAliases = useMemo(
    () =>
      uniqueHandList.map((uid) => {
        const p = previewMap.get(uid);
        if (p && p.alias_id !== undefined) return p.alias_id ?? null;
        return aliasId ?? null;
      }),
    [aliasId, previewMap, uniqueHandList]
  );

  const uniqueHandListKey = useMemo(() => uniqueHandList.join(','), [uniqueHandList]);

  // Incrementally hydrate ALL missing hand previews in 200-hand batches without self-aborting on each chunk
  useEffect(() => {
    if (!isOpen || !hasList) return;
    const uidsToFetch = uniqueHandList.filter(
      (uid) => !inlinePreviewMap.has(uid) && !fetchedUidsRef.current.has(uid)
    );
    if (uidsToFetch.length === 0) return;
    const ac = new AbortController();
    const CHUNK = 200;
    (async () => {
      for (let i = 0; i < uidsToFetch.length; i += CHUNK) {
        if (ac.signal.aborted) return;
        const chunk = uidsToFetch.slice(i, i + CHUNK);
        try {
          const res = await api.getHandSummaries(
            chunk,
            targetPlayerId,
            ac.signal,
            aliasId ?? null
          );
          if (ac.signal.aborted) return;
          for (const uid of chunk) fetchedUidsRef.current.add(uid);
          setFetchedPreviews((prev) => {
            const next = new Map(prev);
            for (const item of res.items) {
              next.set(item.hand_uid, item);
            }
            // Mark any missing uids that the DB didn't return so we never spin in a retry loop
            for (const uid of chunk) {
              if (!next.has(uid)) {
                next.set(uid, {
                  hand_uid: uid,
                  position: '',
                  player_name: '',
                  hole_cards: [],
                  board_cards: [],
                  net_bb: null,
                });
              }
            }
            return next;
          });
        } catch {
          if (ac.signal.aborted) return;
          break;
        }
      }
    })();
    return () => ac.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, hasList, uniqueHandListKey, targetPlayerId, aliasId]);

  // Hydrate Bulochka Vychitka/eval badges for hands in the left browser rail (even offline / cross-DB!)
  useEffect(() => {
    if (IS_OFFLINE_BUILD || isOfflineEdition() || !isOpen || !hasList) return;
    const uidsToFetch = uniqueHandList.filter((uid) => !fetchedBadgeUidsRef.current.has(uid));
    if (uidsToFetch.length === 0) return;
    const ac = new AbortController();
    const CHUNK = 500;
    (async () => {
      for (let i = 0; i < uidsToFetch.length; i += CHUNK) {
        if (ac.signal.aborted) return;
        const chunk = uidsToFetch.slice(i, i + CHUNK);
        try {
          const res = await api.bulochkaBadges(chunk, targetPlayerId ?? null, ac.signal, aliasId ?? null);
          if (ac.signal.aborted) return;
          for (const uid of chunk) fetchedBadgeUidsRef.current.add(uid);
          if (res.badges && Object.keys(res.badges).length > 0) {
            setRailBulBadges((prev) => ({ ...prev, ...res.badges }));
          }
        } catch {
          if (ac.signal.aborted) return;
          break;
        }
      }
    })();
    return () => ac.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, hasList, uniqueHandListKey, targetPlayerId, aliasId, bulochkaStatus?.connected]);

  const syncHandStateAndBadge = useCallback((st: BulochkaHandStateResponse | null) => {
    setBulHandState(st);
    if (!st) return;
    const key = String(st.hand_uid);
    const nextBadge = badgeFromHandState(st);
    setRailBulBadges((prev) => {
      const cur = prev[key];
      if (!nextBadge) {
        if (!cur) return prev;
        const copy = { ...prev };
        delete copy[key];
        return copy;
      }
      if (
        cur &&
        cur.worst_zone === nextBadge.worst_zone &&
        cur.reviewed === nextBadge.reviewed &&
        cur.has_ask === nextBadge.has_ask &&
        cur.primary_topic === nextBadge.primary_topic &&
        cur.starred === nextBadge.starred
      ) {
        return prev;
      }
      return { ...prev, [key]: nextBadge };
    });
  }, []);

  useEffect(() => {
    if (!expectedDbUuid || !hand?.db_uuid) return;
    if (hand.db_uuid !== expectedDbUuid) {
      setHand(null);
      setBulHandState(null);
      setDbMismatchError(true);
      setError(
        tr(
          'Активная база данных была переключена — закройте и откройте окно раздачи заново.',
          'Active database changed — reopen this hand window from the current database.'
        )
      );
    }
  }, [expectedDbUuid, hand?.db_uuid, tr]);

  useEffect(() => {
    if (handUid == null) {
      setHand(null);
      setBulHandState(null);
      setRightTab('hand');
      setDbMismatchError(false);
      return;
    }
    setBulHandState(null);
    const ac = new AbortController();
    setLoading(true);
    setError(null);
    api
      .getHand(handUid, targetPlayerId, ac.signal, aliasId)
      .then((data) => {
        if (ac.signal.aborted) return;
        if (expectedDbUuid && data.db_uuid && data.db_uuid !== expectedDbUuid) {
          setHand(null);
          setDbMismatchError(true);
          setError(
            tr(
              'Активная база данных была переключена — раздача относится к другой базе.',
              'Active database switched — loaded hand belongs to a different database.'
            )
          );
          return;
        }
        setDbMismatchError(false);
        setHand(data);
        setStepIdx(getReplayStartStepIdx(data.steps));
        if (!IS_OFFLINE_BUILD && !isOfflineEdition()) {
          // Lightweight local SQLite + cross-DB cabinet check for cached Bulochka eval/asks bound to this DB UUID
          api
            .bulochkaHandState(handUid, targetPlayerId, ac.signal, aliasId, data.db_uuid ?? null)
            .then((st) => {
              if (!ac.signal.aborted) syncHandStateAndBadge(st);
            })
            .catch(() => {
              // ignore
            });
        }
      })
      .catch((err: unknown) => {
        if (ac.signal.aborted) return;
        setError(err instanceof Error ? err.message : tr('Не удалось загрузить раздачу', 'Failed to load hand'));
      })
      .finally(() => {
        if (!ac.signal.aborted) setLoading(false);
      });
    return () => ac.abort();
  }, [handUid, targetPlayerId, aliasId, expectedDbUuid, syncHandStateAndBadge]);

  const viewerFocusSeat = useMemo(() => {
    if (!hand) return null;
    return (
      hand.seats.find((s) => s.is_target) ??
      hand.seats.find((s) => s.is_hero) ??
      hand.seats.find((s) => s.hole_cards.length >= 2) ??
      null
    );
  }, [hand]);

  const heroDecisionZones = useMemo(() => {
    const map = new Map<number, string>();
    if (!hand || !bulHandState?.eval?.decisions?.length) return map;
    const exactSeat = findExactEvalSeat(hand, bulHandState.eval.hero);
    if (
      exactSeat &&
      viewerFocusSeat &&
      exactSeat.seat_idx !== viewerFocusSeat.seat_idx
    ) {
      return map;
    }
    const evalSeat = exactSeat ?? viewerFocusSeat;
    const stepMap = buildHeroDecisionStepMap(hand, evalSeat);
    for (const d of bulHandState.eval.decisions) {
      if (d.hero_dec_index != null && d.hero_dec_index < stepMap.length) {
        map.set(stepMap[d.hero_dec_index], d.zone);
      }
    }
    return map;
  }, [hand, bulHandState?.eval, viewerFocusSeat]);

  const isBulochkaNlhWithCards = Boolean(
    hand &&
      hand.game_type === 'nlh' &&
      !hand.flags.is_rit &&
      !hand.flags.is_two_boards &&
      !hand.flags.is_straddle &&
      !hand.flags.is_bomb_pot &&
      (hand.format === 'mtt' ||
        hand.format === 'pko' ||
        hand.format === 'mystery_bounty' ||
        hand.format === 'sng' ||
        hand.format === 'blast_spin' ||
        ((hand.format === 'cash' || hand.format === 'cash_hu' || hand.format === 'snap_zoom') &&
          hand.ante <= 0 &&
          hand.straddle <= 0 &&
          (hand.n_players || hand.seats.length) >= 2 &&
          (hand.n_players || hand.seats.length) <= 6)) &&
      (viewerFocusSeat
        ? viewerFocusSeat.hole_cards.length >= 2
        : hand.seats.some((s) => s.hole_cards.length >= 2))
  );
  const bulConnected = !IS_OFFLINE_BUILD && !isOfflineEdition() && Boolean(bulochkaStatus?.connected);
  const hasBulCache = !IS_OFFLINE_BUILD && !isOfflineEdition() && Boolean(bulHandState?.eval || (bulHandState?.asks?.length ?? 0) > 0);
  const showRightTabs = !IS_OFFLINE_BUILD && !isOfflineEdition() && (bulConnected || hasBulCache || rightTab === 'bulochka');
  const showPromoFooterBtn =
    !IS_OFFLINE_BUILD &&
    !isOfflineEdition() &&
    !bulConnected &&
    !hasBulCache &&
    isBulochkaNlhWithCards &&
    (bulochkaStatus?.show_promo_without_key ?? true);
  const worstZoneDot = bulHandState?.eval_meta?.worst_zone
    ? zoneCssClass(bulHandState.eval_meta.worst_zone)
    : bulHandState?.eval?.decisions?.some((d) => d.zone === '<10%')
      ? 'zone-red'
      : bulHandState?.eval?.decisions?.some((d) => d.zone === '10-20%')
        ? 'zone-warn'
        : null;

  useEffect(() => {
    activeRowRef.current?.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
  }, [handUid, railOpen]);

  const currentListIndex = handUid != null ? uniqueHandList.indexOf(handUid) : -1;
  const effectiveTotal = Math.max(
    baseOffset + uniqueHandList.length,
    totalCount ?? uniqueHandList.length
  );
  const displayIndex = currentListIndex >= 0 ? baseOffset + currentListIndex + 1 : 0;
  const hasPrev = currentListIndex > 0;
  const hasNext =
    currentListIndex >= 0 &&
    (currentListIndex < uniqueHandList.length - 1 || Boolean(hasMoreHands && onLoadMoreHands));

  const goPrevHand = useCallback(() => {
    if (hasPrev && onNavigateHand) {
      onNavigateHand(uniqueHandList[currentListIndex - 1]);
    }
  }, [hasPrev, uniqueHandList, currentListIndex, onNavigateHand]);

  const goNextHand = useCallback(() => {
    if (currentListIndex >= 0 && currentListIndex < uniqueHandList.length - 1 && onNavigateHand) {
      onNavigateHand(uniqueHandList[currentListIndex + 1]);
      return;
    }
    if (hasMoreHands && onLoadMoreHands && !loadingMoreHands) {
      void onLoadMoreHands(true);
    }
  }, [
    currentListIndex,
    uniqueHandList,
    onNavigateHand,
    hasMoreHands,
    onLoadMoreHands,
    loadingMoreHands,
  ]);

  const savedBookmark = handUid != null ? starredMap?.get(handUid) : undefined;
  const isStarred = Boolean(savedBookmark);
  const lastSavedNoteRef = useRef('');
  const escapeRevertRef = useRef(false);
  const noteInputRef = useRef<HTMLInputElement | null>(null);
  const noteEscapeUnregRef = useRef<(() => void) | null>(null);
  const [creatingFolder, setCreatingFolder] = useState(false);
  const [newFolderName, setNewFolderName] = useState('');
  const [creatingFolderBusy, setCreatingFolderBusy] = useState(false);
  const newFolderInputRef = useRef<HTMLInputElement | null>(null);
  const newFolderEscapeUnregRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    setCreatingFolder(false);
    setNewFolderName('');
    newFolderEscapeUnregRef.current?.();
    newFolderEscapeUnregRef.current = null;
    if (!isStarred || handUid == null) {
      noteEscapeUnregRef.current?.();
      noteEscapeUnregRef.current = null;
    }
    return () => {
      noteEscapeUnregRef.current?.();
      noteEscapeUnregRef.current = null;
      newFolderEscapeUnregRef.current?.();
      newFolderEscapeUnregRef.current = null;
    };
  }, [handUid, isStarred]);

  useEffect(() => {
    if (creatingFolder) {
      window.setTimeout(() => newFolderInputRef.current?.focus(), 0);
    }
  }, [creatingFolder]);

  const handDbMismatch = Boolean(expectedDbUuid && hand?.db_uuid && hand.db_uuid !== expectedDbUuid);
  const currentHandLoaded = Boolean(handUid != null && hand && hand.hand_uid === handUid && !handDbMismatch && !dbMismatchError);
  const bookmarkBlocked = handDbMismatch || dbMismatchError || !currentHandLoaded;
  const bookmarkDbUuid = hand?.db_uuid ?? expectedDbUuid ?? null;

  const submitNewFolder = useCallback(async () => {
    if (
      handUid == null ||
      !onCreateStarFolder ||
      creatingFolderBusy ||
      bookmarkBlocked
    ) {
      return;
    }
    const trimmed = newFolderName.trim();
    if (!trimmed) return;
    setCreatingFolderBusy(true);
    try {
      const created = await onCreateStarFolder(trimmed, handUid, bookmarkDbUuid);
      if (created) {
        setCreatingFolder(false);
        setNewFolderName('');
      }
    } finally {
      setCreatingFolderBusy(false);
    }
  }, [
    bookmarkBlocked,
    bookmarkDbUuid,
    creatingFolderBusy,
    handUid,
    newFolderName,
    onCreateStarFolder,
  ]);

  useEffect(() => {
    const serverNote = (savedBookmark?.note ?? '').trim();
    lastSavedNoteRef.current = serverNote;
    setStarNoteDraft(savedBookmark?.note ?? '');
  }, [handUid, savedBookmark?.note]);

  const canBookmark = Boolean(onToggleStar);

  const toggleStar = useCallback(() => {
    if (handUid == null || !onToggleStar) return;
    if (bookmarkBlocked) {
      if (handDbMismatch || dbMismatchError) {
        onNotify?.(
          'bad',
          tr(
            'Активная база данных была переключена — обновите окно перед изменением избранного.',
            'Active database changed — reopen window before bookmarking.'
          )
        );
      }
      return;
    }
    void onToggleStar(handUid, targetPlayerId ?? null, bookmarkDbUuid);
  }, [
    bookmarkBlocked,
    bookmarkDbUuid,
    dbMismatchError,
    handDbMismatch,
    handUid,
    onNotify,
    onToggleStar,
    targetPlayerId,
    tr,
  ]);

  const commitStarNote = useCallback(
    (rawVal?: string) => {
      if (
        handUid == null ||
        !isStarred ||
        !onUpdateStarNote ||
        bookmarkBlocked
      ) {
        return;
      }
      const nextTrimmed = (rawVal ?? starNoteDraft).trim();
      const prevTrimmed = lastSavedNoteRef.current;
      if (nextTrimmed === prevTrimmed) return;
      lastSavedNoteRef.current = nextTrimmed;
      void onUpdateStarNote(handUid, nextTrimmed, bookmarkDbUuid);
    },
    [
      bookmarkBlocked,
      bookmarkDbUuid,
      handUid,
      isStarred,
      onUpdateStarNote,
      starNoteDraft,
    ]
  );

  // Keyboard shortcuts: ←/→ steps, ↑/↓ hands, P switch mode, M star
  useEffect(() => {
    if (handUid == null) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const targetEl = e.target as HTMLElement | null;
      const tag = targetEl?.tagName;
      if (
        tag === 'INPUT' ||
        tag === 'TEXTAREA' ||
        tag === 'SELECT' ||
        Boolean(targetEl?.closest?.('[role="combobox"], [role="listbox"], .pd-select-menu'))
      ) {
        return;
      }
      if (e.key === 'ArrowLeft') {
        e.preventDefault();
        setStepIdx((i) => stepReplayNav(hand, i, -1));
      } else if (e.key === 'ArrowRight') {
        e.preventDefault();
        setStepIdx((i) => stepReplayNav(hand, i, 1));
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        goPrevHand();
      } else if (e.key === 'ArrowDown') {
        e.preventDefault();
        goNextHand();
      } else if (e.key === 'p' || e.key === 'P' || e.key === 'з' || e.key === 'З') {
        e.preventDefault();
        setMode((m) => (m === 'both' ? 'plain' : m === 'plain' ? 'table' : 'both'));
      } else if (e.key === 'm' || e.key === 'M' || e.key === 'ь' || e.key === 'Ь') {
        if (!canBookmark) return;
        e.preventDefault();
        toggleStar();
      } else if (e.key === 'f' || e.key === 'F' || e.key === 'а' || e.key === 'А') {
        e.preventDefault();
        setExpanded((v) => !v);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [handUid, hand, goPrevHand, goNextHand, toggleStar, canBookmark, setExpanded]);

  const stepModalSize = useCallback(
    (dir: 1 | -1 | 0) => {
      const modalEl = modalRef.current;
      if (!modalEl) return;
      if (dir === 0) {
        setExpanded(false);
        customSizeRef.current = null;
        setCustomSizeState(null);
        setUiPref('hand_viewer_size', null);
        return;
      }
      const rect = modalEl.getBoundingClientRect();
      const zoom = modalEl.offsetWidth > 0 ? rect.width / modalEl.offsetWidth : 1;
      const backdrop = modalEl.closest('.pd-modal-backdrop') as HTMLElement | null;
      const backdropStyle = backdrop ? window.getComputedStyle(backdrop) : null;
      const padX = backdropStyle
        ? parseFloat(backdropStyle.paddingLeft || '0') + parseFloat(backdropStyle.paddingRight || '0')
        : 24;
      const padY = backdropStyle
        ? parseFloat(backdropStyle.paddingTop || '0') + parseFloat(backdropStyle.paddingBottom || '0')
        : 24;
      const maxW = Math.max(
        260,
        Math.floor(backdrop ? backdrop.clientWidth - padX : window.innerWidth / zoom - 24)
      );
      const maxH = Math.max(
        240,
        Math.floor(backdrop ? backdrop.clientHeight - padY : window.innerHeight / zoom - 24)
      );
      const minW = Math.min(760, maxW);
      const minH = Math.min(520, maxH);
      const isExpanded = expandedRef.current;

      if (dir === 1) {
        if (isExpanded) return;
        const curW = modalEl.offsetWidth;
        const curH = modalEl.offsetHeight;
        const nextW = curW + 160;
        const nextH = curH + 100;
        if (nextW >= maxW - 12 && nextH >= maxH - 12) {
          setExpanded(true);
          return;
        }
        const clamped = {
          w: Math.round(Math.max(minW, Math.min(maxW, nextW))),
          h: Math.round(Math.max(minH, Math.min(maxH, nextH))),
        };
        customSizeRef.current = clamped;
        setCustomSizeState(clamped);
        setUiPref('hand_viewer_size', clamped);
      } else {
        if (isExpanded) {
          const next = {
            w: Math.round(Math.max(minW, maxW - 160)),
            h: Math.round(Math.max(minH, maxH - 100)),
          };
          setExpanded(false);
          customSizeRef.current = next;
          setCustomSizeState(next);
          setUiPref('hand_viewer_size', next);
          return;
        }
        const curW = modalEl.offsetWidth;
        const curH = modalEl.offsetHeight;
        const next = {
          w: Math.round(Math.max(minW, Math.min(maxW, curW - 160))),
          h: Math.round(Math.max(minH, Math.min(maxH, curH - 100))),
        };
        customSizeRef.current = next;
        setCustomSizeState(next);
        setUiPref('hand_viewer_size', next);
      }
    },
    [setExpanded]
  );

  // Intercept Ctrl +/-/0 (RU/EN/Numpad safe) and Ctrl+Wheel inside HandViewerModal so they grow/shrink the replayer window instead of zooming the whole WebView2 app!
  useEffect(() => {
    if (handUid == null) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
      const target = e.target as HTMLElement | null;
      if (target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.isContentEditable)) {
        return;
      }
      const backs = document.querySelectorAll('.pd-modal-backdrop');
      const myBack = modalRef.current?.closest('.pd-modal-backdrop');
      if (backs.length > 0 && myBack && myBack !== backs[backs.length - 1]) return;

      if (e.key === '+' || e.key === '=' || e.code === 'Equal' || e.code === 'NumpadAdd') {
        e.preventDefault();
        e.stopPropagation();
        stepModalSize(1);
      } else if (e.key === '-' || e.key === '_' || e.code === 'Minus' || e.code === 'NumpadSubtract') {
        e.preventDefault();
        e.stopPropagation();
        stepModalSize(-1);
      } else if (e.key === '0' || e.code === 'Digit0' || e.code === 'Numpad0') {
        e.preventDefault();
        e.stopPropagation();
        stepModalSize(0);
      }
    };
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [handUid, stepModalSize]);

  useEffect(() => {
    if (handUid == null) return;
    const el = modalRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey && !e.metaKey) return;
      if (Math.abs(e.deltaY) < 2) return;
      const target = e.target as HTMLElement | null;
      if (target && (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA' || target.isContentEditable)) {
        return;
      }
      const backs = document.querySelectorAll('.pd-modal-backdrop');
      const myBack = el.closest('.pd-modal-backdrop');
      if (backs.length > 0 && myBack && myBack !== backs[backs.length - 1]) return;
      e.preventDefault();
      e.stopPropagation();
      const now = Date.now();
      if (now - wheelResizeLockRef.current < 80) return;
      wheelResizeLockRef.current = now;
      stepModalSize(e.deltaY < 0 ? 1 : -1);
    };
    el.addEventListener('wheel', onWheel, { passive: false });
    return () => el.removeEventListener('wheel', onWheel);
  }, [handUid, stepModalSize]);

  const handleResizePointerDown = useCallback((e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0 || expanded) return;
    const modalEl = modalRef.current;
    if (!modalEl) return;
    e.preventDefault();
    e.stopPropagation();
    const startX = e.clientX;
    const startY = e.clientY;
    const rect = modalEl.getBoundingClientRect();
    const zoom = modalEl.offsetWidth > 0 ? rect.width / modalEl.offsetWidth : 1;
    const startW = modalEl.offsetWidth;
    const startH = modalEl.offsetHeight;
    let latestSize: { w: number; h: number } | null = null;
    const prevCursor = document.body.style.cursor;
    const prevUserSelect = document.body.style.userSelect;
    document.body.style.cursor = 'nwse-resize';
    document.body.style.userSelect = 'none';

    const onMove = (ev: PointerEvent) => {
      const dx = (ev.clientX - startX) / zoom;
      const dy = (ev.clientY - startY) / zoom;
      const maxW = Math.max(760, Math.floor(window.innerWidth / zoom - 24));
      const maxH = Math.max(520, Math.floor(window.innerHeight / zoom - 24));
      // Centered modal: dragging bottom-right corner grows symmetrically around center.
      const nextW = Math.round(Math.max(760, Math.min(maxW, startW + dx * 2)));
      const nextH = Math.round(Math.max(520, Math.min(maxH, startH + dy * 2)));
      latestSize = { w: nextW, h: nextH };
      setCustomSizeState(latestSize);
    };

    const finish = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', finish);
      window.removeEventListener('pointercancel', finish);
      document.body.style.cursor = prevCursor;
      document.body.style.userSelect = prevUserSelect;
      if (latestSize) {
        customSizeRef.current = latestSize;
        setUiPref('hand_viewer_size', latestSize);
      }
    };

    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', finish);
    window.addEventListener('pointercancel', finish);
  }, [expanded]);

  const handleResizeDoubleClick = useCallback((e: React.MouseEvent<HTMLDivElement>) => {
    e.preventDefault();
    e.stopPropagation();
    customSizeRef.current = null;
    setCustomSizeState(null);
    setUiPref('hand_viewer_size', null);
  }, []);

  const showRail = hasList && railOpen;
  const modalStyle =
    !expanded && customSize
      ? {
          width: `min(${customSize.w}px, 100%)`,
          height: `min(${customSize.h}px, 100%)`,
        }
      : undefined;

  return (
    <Modal
      open={handUid != null}
      onClose={onClose}
      size={expanded ? 'full' : 'xl'}
      modalClassName={expanded ? 'hv-modal' : 'hv-modal is-resizable'}
      modalStyle={modalStyle}
      modalRef={modalRef}
      modalOverlay={
        !expanded ? (
          <div
            className="hv-resize-handle"
            data-testid="hv-resize-handle"
            role="presentation"
            title={tr(
              'Потяните, чтобы изменить размер (двойной клик — сброс)',
              'Drag to resize (double-click to reset)'
            )}
            onPointerDown={handleResizePointerDown}
            onDoubleClick={handleResizeDoubleClick}
          />
        ) : null
      }
      noBodyPadding
      title={
        <div className="hv-title">
          {hasList ? (
            <button
              type="button"
              className={`pd-btn xs ${railOpen ? 'active' : 'ghost'}`}
              onClick={() => setRailOpen((v) => !v)}
              title={railOpen ? tr('Скрыть список раздач', 'Hide hand list') : tr('Показать список раздач', 'Show hand list')}
            >
              {railOpen ? <PanelLeftClose size={14} /> : <PanelLeftOpen size={14} />}
            </button>
          ) : null}
          <span className="hv-title-word">{tr('Просмотр раздачи', 'Hand Viewer')}</span>
          {handUid != null ? <span className="pd-badge gold">#{handUid}</span> : null}
          {mode !== 'table' && hand && isTournamentFormatKey(hand.format) ? (
            <span
              className="tbl-fmt-badge"
              data-felt={feltVariantForFormat(hand.format, hand.table_max)}
              title={feltLegendHint(hand.format, lang, hand.table_max)}
            >
              <i className="tbl-fmt-dot" aria-hidden="true" />
              {formatBadgeShort(hand.format, lang, hand.table_max)}
            </span>
          ) : null}
          {mode !== 'table' && hand?.buyin_known ? (
            <span className="pd-badge" data-testid="hand-viewer-buyin-badge">
              {hand.tournament_buyin_raw?.trim() ||
                fmtBuyin(hand.buyin_cents, hand.buyin_currency, hand.buyin_known, hand.buyin_usd_cents, lang)}
            </span>
          ) : null}
          {loading && hand != null ? <span className="pop-eval-dot" aria-label={tr('Загрузка…', 'Loading…')} /> : null}
          {hasList && currentListIndex >= 0 ? (
            <span className="dim num" style={{ fontSize: 12.5, fontWeight: 500 }}>
              {fmtInt(displayIndex)} / {fmtInt(effectiveTotal)}
              {totalIsLowerBound ? '+' : ''}
            </span>
          ) : null}
        </div>
      }
      headerExtra={
        <>
          {hasList ? (
            <div style={{ display: 'inline-flex', gap: 4 }}>
              <button
                type="button"
                className="pd-btn sm"
                disabled={!hasPrev}
                onClick={goPrevHand}
                title={tr('Предыдущая раздача (↑)', 'Previous hand (↑)')}
              >
                <ArrowUp size={14} />
              </button>
              <button
                type="button"
                className="pd-btn sm"
                disabled={!hasNext}
                onClick={goNextHand}
                title={tr('Следующая раздача (↓)', 'Next hand (↓)')}
              >
                <ArrowDown size={14} />
              </button>
            </div>
          ) : null}

          {canBookmark ? (
            <button
              type="button"
              className={`pd-btn sm ${isStarred ? 'active' : ''}`}
              data-testid="hv-star-btn"
              aria-pressed={isStarred}
              disabled={!currentHandLoaded || handDbMismatch}
              onClick={toggleStar}
              title={
                handDbMismatch
                  ? tr(
                      'Активная база данных была переключена — отметка недоступна',
                      'Active database switched — bookmarking disabled'
                    )
                  : tr('Отметить звёздочкой (M)', 'Star hand (M)')
              }
            >
              <Star size={14} fill={isStarred ? 'currentColor' : 'none'} />
            </button>
          ) : null}

          {mode === 'plain' ? (
            <>
              <div className="pd-seg" role="group" aria-label={tr('Единицы стеков', 'Stack units')}>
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
                className={`pd-btn sm ${maskNames ? 'active' : ''}`}
                aria-pressed={maskNames}
                onClick={() => setMaskNames((v) => !v)}
                title={tr('Скрыть ники игроков', 'Mask player names')}
              >
                {maskNames ? <EyeOff size={13} /> : <Eye size={13} />}
                {tr('Ники', 'Names')}
              </button>
            </>
          ) : null}

          <div className="pd-seg" role="group" aria-label={tr('Режим просмотра раздачи', 'Hand view mode')}>
            <button
              type="button"
              aria-pressed={mode === 'plain'}
              onClick={() => setMode('plain')}
            >
              {tr('Текст', 'Text')}
            </button>
            <button
              type="button"
              aria-pressed={mode === 'table'}
              onClick={() => setMode('table')}
            >
              {tr('Стол', 'Table')}
            </button>
            <button
              type="button"
              aria-pressed={mode === 'both'}
              onClick={() => setMode('both')}
            >
              {tr('Оба рядом', 'Split')}
            </button>
          </div>

          <button
            type="button"
            className={`pd-btn sm icon-only ${expanded ? 'active' : ''}`}
            data-testid="hv-expand-btn"
            aria-pressed={expanded}
            aria-label={expanded ? tr('Обычный размер', 'Restore size') : tr('Развернуть на всё окно', 'Expand replayer')}
            onClick={() => setExpanded((v) => !v)}
            title={
              expanded
                ? tr('Обычный размер (F · Ctrl +/−)', 'Restore size (F · Ctrl +/−)')
                : tr('Развернуть на всё окно (F · Ctrl +/−)', 'Expand to fill window (F · Ctrl +/−)')
            }
          >
            {expanded ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
          </button>

          {handUid != null ? (
            <button
              type="button"
              className="pd-btn sm"
              onClick={() =>
                void detachHandToWindow({
                  handUid,
                  targetPlayerId,
                  aliasId,
                  handList: uniqueHandList,
                  handTargets: detachedHandTargets,
                  handAliases: detachedHandAliases,
                  mode,
                  unitMode,
                  maskNames,
                  dbPath: activeDbPath,
                  onNotify,
                })
              }
              title={tr(
                'Отсоединить в отдельное окно (можно открыть несколько раздач по экрану)',
                'Pop out into a separate floating window (open multiple hands side-by-side)'
              )}
            >
              <ExternalLink size={13} />
              {tr('В окно', 'Pop out')}
            </button>
          ) : null}
        </>
      }
    >
      {isStarred ? (
        <div className="hv-starred-bar" data-testid="hv-starred-bar">
          <span className="hv-starred-badge">
            <Star size={12} fill="currentColor" />
            {tr('В избранном', 'Starred')}
          </span>
          <input
            ref={noteInputRef}
            type="text"
            className="pd-input xs hv-star-note-input"
            data-testid="hv-star-note-input"
            value={starNoteDraft}
            maxLength={500}
            placeholder={tr('Добавить заметку…', 'Add a note…')}
            aria-label={tr('Заметка к отмеченной раздаче', 'Note for starred hand')}
            onFocus={() => {
              escapeRevertRef.current = false;
              noteEscapeUnregRef.current?.();
              const savedNote = savedBookmark?.note ?? '';
              noteEscapeUnregRef.current = registerEscapeHandler(() => {
                escapeRevertRef.current = true;
                setStarNoteDraft(savedNote);
                noteInputRef.current?.blur();
              });
            }}
            onChange={(e) => setStarNoteDraft(e.target.value)}
            onBlur={(e) => {
              noteEscapeUnregRef.current?.();
              noteEscapeUnregRef.current = null;
              if (escapeRevertRef.current) {
                escapeRevertRef.current = false;
                return;
              }
              commitStarNote(e.currentTarget.value);
            }}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                escapeRevertRef.current = false;
                noteEscapeUnregRef.current?.();
                noteEscapeUnregRef.current = null;
                commitStarNote(e.currentTarget.value);
                e.currentTarget.blur();
              } else if (e.key === 'Escape') {
                e.stopPropagation();
                escapeRevertRef.current = true;
                noteEscapeUnregRef.current?.();
                noteEscapeUnregRef.current = null;
                setStarNoteDraft(savedBookmark?.note ?? '');
                e.currentTarget.blur();
              }
            }}
          />
          {handUid != null ? (
            creatingFolder ? (
              <div className="hv-star-new-folder" data-testid="hv-star-new-folder-box">
                <input
                  ref={newFolderInputRef}
                  type="text"
                  className="pd-input xs hv-star-new-folder-input"
                  data-testid="hv-star-new-folder-input"
                  value={newFolderName}
                  maxLength={120}
                  disabled={creatingFolderBusy}
                  placeholder={tr('Имя папки…', 'Folder name…')}
                  aria-label={tr('Имя новой папки', 'New folder name')}
                  onFocus={() => {
                    newFolderEscapeUnregRef.current?.();
                    newFolderEscapeUnregRef.current = registerEscapeHandler(() => {
                      setCreatingFolder(false);
                      setNewFolderName('');
                    });
                  }}
                  onBlur={() => {
                    newFolderEscapeUnregRef.current?.();
                    newFolderEscapeUnregRef.current = null;
                  }}
                  onChange={(e) => setNewFolderName(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') {
                      e.preventDefault();
                      void submitNewFolder();
                    } else if (e.key === 'Escape') {
                      e.stopPropagation();
                      newFolderEscapeUnregRef.current?.();
                      newFolderEscapeUnregRef.current = null;
                      setCreatingFolder(false);
                      setNewFolderName('');
                    }
                  }}
                />
                <button
                  type="button"
                  className="pd-btn xs primary"
                  data-testid="hv-star-new-folder-save"
                  disabled={!newFolderName.trim() || creatingFolderBusy}
                  onClick={() => void submitNewFolder()}
                >
                  {tr('Ок', 'Ok')}
                </button>
                <button
                  type="button"
                  className="pd-btn xs ghost"
                  onClick={() => {
                    setCreatingFolder(false);
                    setNewFolderName('');
                  }}
                >
                  ✕
                </button>
              </div>
            ) : (
              <div className="hv-star-folder-wrap">
                <PdSelect<string>
                  size="xs"
                  testId="hv-star-folder-select"
                  ariaLabel={tr('Папка избранной раздачи', 'Starred hand folder')}
                  value={savedBookmark?.folder_id != null ? String(savedBookmark.folder_id) : '__unfiled__'}
                  onChange={(val) => {
                    if (val === '__new__') {
                      setNewFolderName('');
                      setCreatingFolder(true);
                    } else if (val === '__unfiled__') {
                      if (!handDbMismatch && currentHandLoaded) {
                        void onAssignStarFolder?.(
                          handUid,
                          null,
                          targetPlayerId ?? null,
                          bookmarkDbUuid
                        );
                      }
                    } else {
                      const fid = Number(val);
                      if (Number.isFinite(fid) && !handDbMismatch && currentHandLoaded) {
                        void onAssignStarFolder?.(
                          handUid,
                          fid,
                          targetPlayerId ?? null,
                          bookmarkDbUuid
                        );
                      }
                    }
                  }}
                  options={[
                    { value: '__unfiled__', label: tr('Без папки', 'Unfiled') },
                    ...starredFolders.map((f) => ({
                      value: String(f.folder_id),
                      label: `${f.name} (${fmtInt(f.count)})`,
                      selectedLabel: f.name,
                    })),
                    { value: '__new__', label: tr('+ Новая папка…', '+ New folder…') },
                  ]}
                />
              </div>
            )
          ) : null}
          {onOpenStarredModal ? (
            <button
              type="button"
              className="pd-btn xs"
              data-testid="hv-open-starred-btn"
              onClick={() => {
                onClose();
                onOpenStarredModal();
              }}
            >
              {tr(
                `Все ★ (${fmtInt(Math.max(starredCount, 1))})`,
                `All ★ (${fmtInt(Math.max(starredCount, 1))})`
              )}
            </button>
          ) : null}
        </div>
      ) : null}
      <div className="hv-shell-wrap">
        <div className={`hv-shell ${showRail ? 'with-rail' : ''}`}>
        {/* Visible Clickable Hand Browser Rail (see exact cards, board & EV before clicking!) */}
        {showRail ? (
          <aside className="hv-rail" aria-label={tr('Список раздач', 'Hand list')}>
            <div className="hv-rail-head">
              <b>
                {tr('Раздачи', 'Hands')} (
                {effectiveTotal > uniqueHandList.length || totalIsLowerBound
                  ? `${fmtInt(uniqueHandList.length)} ${tr('из', 'of')} ${fmtInt(effectiveTotal)}${totalIsLowerBound ? '+' : ''}`
                  : fmtInt(uniqueHandList.length)}
                )
              </b>
              <span className="faint">↑ ↓</span>
            </div>
            <div className="hv-rail-list">
              {uniqueHandList.map((uid) => {
                const p = previewMap.get(uid);
                const active = uid === handUid;
                const star = Boolean(starredMap?.has(uid));
                const rowTarget =
                  p && p.target_player_id !== undefined
                    ? (p.target_player_id ?? null)
                    : targetPlayerId;
                return (
                  <div key={uid} className={`hv-rail-row ${active ? 'active' : ''}`}>
                    <button
                      ref={active ? activeRowRef : undefined}
                      type="button"
                      className={`hv-rail-item ${active ? 'active' : ''}`}
                      onClick={() => onNavigateHand?.(uid)}
                    >
                      <div className="hv-rail-top">
                        {p == null ? (
                          <span className="faint mono" style={{ fontSize: 11 }}>
                            …
                          </span>
                        ) : p.hole_cards.length > 0 ? (
                          <CardRow
                            cards={p.hole_cards}
                            width={p.hole_cards.length >= 5 ? 16 : p.hole_cards.length === 4 ? 18 : 20}
                            flat
                            tight
                          />
                        ) : (
                          <span className="hv-rail-hidden" title={tr('Карты скрыты (не дошли до шоудауна)', 'Cards hidden (no showdown)')}>
                            <i />
                            <i />
                          </span>
                        )}
                        <span className="hv-rail-right">
                          <BulochkaBadgeGroup
                            badge={railBulBadges[String(uid)]}
                            lang={lang}
                            testId="hv-rail-bul-badge"
                          />
                          <span
                            className="hv-rail-net num"
                            title={p != null ? fmtSignedBb(p.net_bb, 1) : `#${uid}`}
                            style={{
                              color:
                                p == null || p.net_bb == null
                                  ? 'var(--faint)'
                                  : p.net_bb >= 0
                                    ? 'var(--hero)'
                                    : 'var(--a-allin)',
                            }}
                          >
                            {p != null ? fmtSignedBb(p.net_bb, 1) : `#${uid}`}
                          </span>
                        </span>
                      </div>
                      <div className="hv-rail-bottom">
                        <span className="hv-rail-meta">
                          {star && !onToggleStar ? '★ ' : ''}
                          {p?.position ? <b>{formatPositionLabel(p.position)}</b> : `#${uid}`}
                          {p?.action ? (
                            <>
                              {' '}
                              <span style={{ color: actionColor(p.action) }}>
                                {actionLabelRu(p.action, lang)}
                              </span>
                            </>
                          ) : p?.player_name && !maskNames ? (
                            ` · ${p.player_name}`
                          ) : null}
                        </span>
                        {p && p.board_cards.length > 0 ? (
                          <CardRow cards={p.board_cards.slice(0, 5)} width={15} flat tight />
                        ) : null}
                      </div>
                    </button>
                    <button
                      type="button"
                      className="hv-rail-popout"
                      title={tr('Открыть раздачу в отдельном окне', 'Pop out hand in separate window')}
                      onClick={() => {
                        const rowAlias =
                          p && p.alias_id !== undefined
                            ? (p.alias_id ?? null)
                            : aliasId;
                        void detachHandToWindow({
                          handUid: uid,
                          targetPlayerId: rowTarget,
                          aliasId: rowAlias,
                          handList: uniqueHandList,
                          handTargets: detachedHandTargets,
                          handAliases: detachedHandAliases,
                          mode: 'plain',
                          unitMode,
                          maskNames,
                          dbPath: activeDbPath,
                          onNotify,
                        });
                      }}
                    >
                      <ExternalLink size={12} />
                    </button>
                    {onToggleStar ? (
                      <button
                        type="button"
                        className={`hv-rail-star ${star ? 'is-starred' : ''}`}
                        data-testid={`hv-rail-star-${uid}`}
                        aria-pressed={star}
                        disabled={bookmarkBlocked}
                        title={
                          bookmarkBlocked
                            ? tr(
                                'Активная база данных переключена — отметка недоступна',
                                'Active database switched — bookmarking disabled'
                              )
                            : star
                              ? tr('Убрать раздачу из избранного', 'Remove hand bookmark')
                              : tr('Отметить раздачу ★', 'Bookmark hand ★')
                        }
                        onClick={(e) => {
                          e.stopPropagation();
                          if (bookmarkBlocked) return;
                          void onToggleStar(
                            uid,
                            rowTarget ?? null,
                            bookmarkDbUuid
                          );
                        }}
                      >
                        <Star size={12} fill={star ? 'currentColor' : 'none'} />
                      </button>
                    ) : null}
                  </div>
                );
              })}
              {hasMoreHands && onLoadMoreHands ? (
                <button
                  type="button"
                  className="pd-btn sm hv-rail-loadmore"
                  disabled={loadingMoreHands}
                  onClick={() => void onLoadMoreHands()}
                >
                  {loadingMoreHands
                    ? tr('Загрузка…', 'Loading…')
                    : tr(
                        `Загрузить ещё (+${loadMoreBatchSize})`,
                        `Load more (+${loadMoreBatchSize})`
                      )}
                </button>
              ) : null}
            </div>
          </aside>
        ) : null}

        <div className="hv-stage">
          {loading && hand != null ? (
            <div
              className="imp-progress-bar"
              role="status"
              aria-label={tr('Загрузка раздачи…', 'Loading hand…')}
              style={{
                position: 'absolute',
                top: 0,
                left: 0,
                right: 0,
                height: 2,
                borderRadius: 0,
                zIndex: 15,
              }}
            >
              <div className="imp-progress-fill indeterminate" />
            </div>
          ) : null}
          {loading && !hand ? (
            <div className="pd-empty" style={{ margin: 'auto' }}>
              {tr(`Загрузка раздачи #${handUid}...`, `Loading hand #${handUid}...`)}
            </div>
          ) : error ? (
            <div className="pd-empty" style={{ margin: 'auto', color: 'var(--a-allin)' }}>
              {error}
            </div>
          ) : hand ? (
            <div className={`hv-body mode-${mode}`}>
              {(mode === 'table' || mode === 'both') && (
                <VisualTableReplayer
                  hand={hand}
                  stepIdx={stepIdx}
                  onStepChange={setStepIdx}
                  unitMode={unitMode}
                  onUnitModeChange={setUnitMode}
                  maskNames={maskNames}
                  onMaskNamesChange={setMaskNames}
                  showTableMeta={mode === 'table' || (mode === 'both' && rightTab === 'bulochka')}
                  showHandActions={mode === 'table' || (mode === 'both' && rightTab === 'bulochka')}
                  onNotify={onNotify}
                  canBookmark={canBookmark}
                  canResizeModal
                  handNav={
                    hasList && currentListIndex >= 0
                      ? {
                          index: displayIndex,
                          total: effectiveTotal,
                          totalIsLowerBound,
                          hasPrev,
                          hasNext,
                          onPrev: goPrevHand,
                          onNext: goNextHand,
                        }
                      : null
                  }
                />
              )}
              {(mode === 'plain' || mode === 'both') && (
                <div className="hv-right-col">
                  {showRightTabs ? (
                    <div className="hv-right-tabs">
                      <div className="pd-seg" role="tablist" aria-label={tr('Панель раздачи', 'Hand panel')}>
                        <button
                          type="button"
                          role="tab"
                          aria-selected={rightTab === 'hand'}
                          aria-pressed={rightTab === 'hand'}
                          onClick={() => setRightTab('hand')}
                        >
                          {tr('Раздача', 'Hand')}
                        </button>
                        <button
                          type="button"
                          role="tab"
                          aria-selected={rightTab === 'bulochka'}
                          aria-pressed={rightTab === 'bulochka'}
                          onClick={() => setRightTab('bulochka')}
                        >
                          <Sparkles
                            size={11}
                            style={{
                              marginRight: 4,
                              color: rightTab === 'bulochka' ? 'currentColor' : 'var(--accent)',
                              verticalAlign: -1,
                            }}
                          />
                          {tr('Разбор', 'Review')}
                          {worstZoneDot ? (
                            <span className={`hv-right-tab-dot ${worstZoneDot}`} />
                          ) : null}
                        </button>
                      </div>
                      {!IS_OFFLINE_BUILD && !isOfflineEdition() && bulConnected && bulochkaStatus?.account?.hands_left != null ? (
                        <a
                          href="https://bulochka.gg"
                          target="_blank"
                          rel="noopener noreferrer"
                          className="pd-ext-link mono"
                          style={{ fontSize: 10.5 }}
                          title={tr('Открыть bulochka.gg в браузере', 'Open bulochka.gg in browser')}
                        >
                          Bulochka.gg
                        </a>
                      ) : null}
                    </div>
                  ) : null}

                  {!IS_OFFLINE_BUILD && !isOfflineEdition() && rightTab === 'bulochka' ? (
                    <BulochkaHandPanel
                      hand={hand}
                      dbPath={activeDbPath}
                      targetPlayerId={targetPlayerId}
                      aliasId={aliasId}
                      currentStepIdx={stepIdx}
                      onSelectStep={(idx) => setStepIdx(idx)}
                      bulochkaStatus={bulochkaStatus ?? null}
                      onBulochkaChanged={onBulochkaChanged}
                      onOpenVychitka={
                        onOpenVychitka
                          ? () => {
                              onClose();
                              onOpenVychitka();
                            }
                          : undefined
                      }
                      onHandStateLoaded={syncHandStateAndBadge}
                      onNotify={onNotify}
                    />
                  ) : (
                    <PlainHandCard
                      hand={hand}
                      unitMode={unitMode}
                      maskNames={maskNames}
                      currentStepIdx={stepIdx}
                      onSelectStep={(idx) => setStepIdx(idx)}
                      heroDecisionZones={heroDecisionZones}
                      showBulochkaPromoBtn={showPromoFooterBtn}
                      onOpenBulochka={() => setRightTab('bulochka')}
                      onNotify={onNotify}
                    />
                  )}
                </div>
              )}
            </div>
          ) : null}
        </div>
        </div>
      </div>
    </Modal>
  );
};
