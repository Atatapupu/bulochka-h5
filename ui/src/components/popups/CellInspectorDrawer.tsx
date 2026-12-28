import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Check, ChevronDown, ChevronLeft, ChevronRight, Download, ExternalLink, GitCompare, Maximize2, MessageSquare, Minimize2, Sparkles, Star, X } from 'lucide-react';
import { api } from '../../api/client';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../../config/edition';
import type {
  BulochkaBadgeRecord,
  BulochkaStatusDto,
  BxDto,
  ExportModalPreset,
  FcrDto,
  FilterSpec,
  HandBookmarkDto,
  HandBookmarkFolderDto,
  HandListPager,
  HandPreviewItemDto,
  HandSet,
  OpenHandFn,
  SizingBasis,
  StatCatalogItem,
  StatsInspectResponse,
  StrengthBarSegmentDto,
  StudySetMode,
  SubjectSpec,
} from '../../api/types';
import { SpotAnalysisModal } from '../bulochka/SpotAnalysisModal';
import {
  actionColor,
  actionLabelRu,
  cleanText,
  fmtDateCompact,
  fmtInt,
  fmtNum,
  fmtRatioBp,
  fmtSigned,
  fmtSignedBb,
  formatPositionLabel,
} from '../../utils/format';
import { strengthLabelForLang, useI18n } from '../../i18n';
import { registerEscapeHandler } from '../../utils/escapeStack';
import { CardRow } from '../CardTile';
import { detachHandToWindow } from '../hand/DetachedHandWindow';
import { HandRowContextMenu, type HandRowContextMenuState } from '../hand/HandRowContextMenu';
import { PdSelect } from '../PdSelect';
import { RangeMatrix13x13, summarizeComboSelection } from '../RangeMatrix13x13';

interface CellInspectorDrawerProps {
  visible?: boolean;
  dbPath?: string | null;
  dbKey: string;
  subjectsRev?: number;
  popupId?: number | null;
  sizingRev?: number;
  statId: string;
  statTitle?: string;
  rawStatId?: string;
  initialHandSet?: HandSet;
  subject: SubjectSpec;
  subjectLabel?: string;
  filter: FilterSpec | null;
  catalog: StatCatalogItem[];
  bulochkaStatus?: BulochkaStatusDto | null;
  wide?: boolean;
  onToggleWide?: () => void;
  onSendHandsToVychitka?: (handUids: number[], spotLabel: string) => void;
  onOpenExport?: (preset: ExportModalPreset) => void;
  onOpenStudySet?: (setId: string, mode: StudySetMode) => void;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
  onClose: () => void;
  onOpenHand: OpenHandFn;
  starredMap?: Map<number, HandBookmarkDto>;
  starredFolders?: HandBookmarkFolderDto[];
  onToggleStar?: (handUid: number, targetPlayerId?: number | null) => Promise<void> | void;
  onAssignStarFolder?: (
    handUid: number,
    folderId: number | null,
    targetPlayerId?: number | null
  ) => Promise<void> | void;
}

function inferDefaultSizingBasis(statId: string, statTitle?: string): SizingBasis {
  const hay = `${statId} ${statTitle ?? ''}`.toLowerCase();
  if (
    /\b(preflop|pre|rfi|vpip|pfr|3bet|threebet|4bet|fourbet|5bet|steal|limp|squeeze|sqz|cold_call|iso|open)\b/.test(
      hay
    ) &&
    !/\b(flop|turn|river|cbet|donk|probe|postflop|wwsf|wtsd|wsd)\b/.test(hay)
  ) {
    return 'in_bb';
  }
  return 'amount_to_pot';
}

const PAGE_LIMIT_OPTIONS = [50, 100, 250] as const;
type PageLimitOption = (typeof PAGE_LIMIT_OPTIONS)[number];
const DEFAULT_PAGE_LIMIT: PageLimitOption = 50;
const PAGE_LIMIT_STORAGE_KEY = 'h2n5:inspector-page-limit';
const KNOWN_CARDS_STORAGE_KEY = 'h2n5:inspector-known-cards';

function readStoredPageLimit(): PageLimitOption {
  try {
    const raw = Number(window.localStorage.getItem(PAGE_LIMIT_STORAGE_KEY));
    if (raw === 50 || raw === 100 || raw === 250) return raw;
  } catch {
    // ignore storage errors
  }
  return DEFAULT_PAGE_LIMIT;
}

function mapDrilldownItemsToPreviews(
  items: StatsInspectResponse['hands']['items'],
  fallbackTargetPlayerId?: number | null,
  aliasId?: number | null
): HandPreviewItemDto[] {
  const byUid = new Map<number, HandPreviewItemDto>();
  for (const h of items) {
    const prev = byUid.get(h.hand_uid);
    // If multiple seats matched the same hand under Pool, keep the first or prefer one with revealed hole cards
    if (!prev || (prev.hole_cards.length === 0 && h.hole_cards.length > 0)) {
      const resolvedPid =
        h.player_id && h.player_id > 0 ? h.player_id : fallbackTargetPlayerId ?? null;
      byUid.set(h.hand_uid, {
        hand_uid: h.hand_uid,
        room: h.room,
        position: h.position,
        player_name: h.player_name,
        hole_cards: h.hole_cards,
        board_cards: h.board_cards,
        net_bb: h.net_bb,
        action: h.action,
        sizing_bp: h.sizing_bp,
        timestamp_utc: h.timestamp_utc,
        target_player_id: resolvedPid,
        alias_id: aliasId ?? null,
      });
    }
  }
  return Array.from(byUid.values());
}

function stripPct(raw?: string | null): string {
  if (!raw) return '--';
  return raw.trim().replace(/%$/, '');
}

/** Shared single / Ctrl+toggle / Shift+range selector for ordered numeric bucket/slot lists. */
function applyOrderedMultiSelect(
  prev: number[],
  clicked: number,
  visibleOrdered: number[],
  anchorRef: { current: number | null },
  e: { ctrlKey: boolean; metaKey: boolean; shiftKey: boolean }
): number[] {
  if (e.shiftKey && anchorRef.current != null) {
    const i1 = visibleOrdered.indexOf(anchorRef.current);
    const i2 = visibleOrdered.indexOf(clicked);
    if (i1 >= 0 && i2 >= 0) {
      const lo = Math.min(i1, i2);
      const hi = Math.max(i1, i2);
      const range = visibleOrdered.slice(lo, hi + 1);
      if (e.ctrlKey || e.metaKey) {
        const merged = new Set([...prev, ...range]);
        return Array.from(merged).sort((a, b) => a - b);
      }
      return Array.from(new Set(range)).sort((a, b) => a - b);
    }
  }
  if (e.ctrlKey || e.metaKey) {
    anchorRef.current = clicked;
    if (prev.includes(clicked)) {
      return prev.filter((x) => x !== clicked);
    }
    return [...prev, clicked].sort((a, b) => a - b);
  }
  if (prev.length === 1 && prev[0] === clicked) {
    anchorRef.current = null;
    return [];
  }
  anchorRef.current = clicked;
  return [clicked];
}

function fmtFcrInline(fcr?: FcrDto | null): string | null {
  if (!fcr || fcr.total === 0) return null;
  const f = fcr.fold_pct != null ? Math.round(fcr.fold_pct) : 0;
  const c = fcr.call_pct != null ? Math.round(fcr.call_pct) : 0;
  const r = fcr.raise_pct != null ? Math.round(fcr.raise_pct) : 0;
  return `${f}/${c}/${r}`;
}

function fmtBxInline(bx?: BxDto | null): string | null {
  if (!bx || bx.total === 0) return null;
  const b = bx.bet_pct != null ? Math.round(bx.bet_pct) : 0;
  const x = bx.check_pct != null ? Math.round(bx.check_pct) : 0;
  return `${b}/${x}`;
}

/** Stacked colored 19-class hand-strength bar (H2N Extended Popup style, cleaner & sharper). */
const StackedStrengthBar: React.FC<{
  segments: StrengthBarSegmentDto[];
  weakPct: number | null;
  knownCount: number;
  tall?: boolean;
}> = ({ segments, weakPct, knownCount, tall = false }) => {
  const { lang, tr } = useI18n();
  if (knownCount === 0 || segments.length === 0) {
    return (
      <div className={`h2n-sbar empty ${tall ? 'tall' : ''}`} title={tr('Нет открытых карт', 'No revealed hole cards')}>
        <span>{tr('нет карт', 'no cards')}</span>
      </div>
    );
  }
  const tooltip = segments
    .slice()
    .sort((a, b) => b.count - a.count)
    .slice(0, 6)
    .map((s) => `${strengthLabelForLang(s.key, s.label, lang)}: ${s.pct.toFixed(0)}% (${s.count})`)
    .join(' · ');

  return (
    <div className={`h2n-sbar ${tall ? 'tall' : ''}`} title={tooltip}>
      {segments.map((seg) => (
        <div
          key={seg.slot}
          className="h2n-sbar-seg"
          style={{ width: `${Math.max(seg.pct, 0.8)}%`, background: seg.color }}
        />
      ))}
      {weakPct != null ? (
        <span className="h2n-sbar-weak-tag">
          {Math.round(weakPct)} {tr('сл.', 'weak')}
        </span>
      ) : null}
    </div>
  );
};

export const CellInspectorDrawer: React.FC<CellInspectorDrawerProps> = ({
  visible = true,
  dbPath = null,
  dbKey,
  subjectsRev = 0,
  popupId,
  sizingRev = 0,
  statId,
  statTitle,
  rawStatId,
  initialHandSet = 'action',
  subject,
  subjectLabel,
  filter,
  catalog,
  bulochkaStatus,
  wide = false,
  onToggleWide,
  onSendHandsToVychitka,
  onOpenExport,
  onOpenStudySet,
  onNotify,
  onClose,
  onOpenHand,
  starredMap,
  starredFolders = [],
  onToggleStar,
  onAssignStarFolder,
}) => {
  const { lang, tr } = useI18n();
  const [handSet, setHandSet] = useState<HandSet>(initialHandSet);
  const [pageLimit, setPageLimitState] = useState<PageLimitOption>(() => readStoredPageLimit());
  const setPageLimit = (next: PageLimitOption) => {
    setPageLimitState(next);
    setOffset(0);
    try {
      window.localStorage.setItem(PAGE_LIMIT_STORAGE_KEY, String(next));
    } catch {
      // ignore storage errors
    }
  };
  const [compareOpen, setCompareOpen] = useState(false);
  const [ctxMenu, setCtxMenu] = useState<HandRowContextMenuState | null>(null);
  const [minusStatId, setMinusStatId] = useState<string>('');
  const [minusHandSet, setMinusHandSet] = useState<HandSet>('action');
  const [sizingBasis, setSizingBasis] = useState<SizingBasis>(() =>
    inferDefaultSizingBasis(statId, statTitle)
  );
  const basisUserPickedRef = useRef(false);
  const [moreBasesOpen, setMoreBasesOpen] = useState(false);
  const [selectedBuckets, setSelectedBuckets] = useState<number[]>([]);
  const bucketAnchorRef = useRef<number | null>(null);
  const selectedBucketsKey = selectedBuckets.join(',');
  const [selectedCombos, setSelectedCombos] = useState<string[]>([]);
  const [selectedStrengthSlots, setSelectedStrengthSlots] = useState<number[]>([]);
  const strengthAnchorRef = useRef<number | null>(null);
  const selectedStrengthSlotsKey = selectedStrengthSlots.join(',');
  const selectedCombosKey = selectedCombos.join(',');
  const [showEmptyClasses, setShowEmptyClasses] = useState(false);
  const [onlyWithCards, setOnlyWithCards] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem(KNOWN_CARDS_STORAGE_KEY) === '1';
    } catch {
      return false;
    }
  });
  const [offset, setOffset] = useState(0);

  const [data, setData] = useState<StatsInspectResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [handsLoading, setHandsLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const loadedCoreKeyRef = useRef<string>('');

  const dbPathIdentity = useMemo(() => {
    if (dbPath) return dbPath;
    const lastColon = dbKey.lastIndexOf(':');
    return lastColon > 0 ? dbKey.slice(0, lastColon) : dbKey;
  }, [dbPath, dbKey]);

  const selectionScopeKey = useMemo(
    () => JSON.stringify({ dbPathIdentity, subject }),
    [dbPathIdentity, subject]
  );

  const filterScopeKey = useMemo(
    () => JSON.stringify({ dbKey, subjectsRev, subject, filter }),
    [dbKey, subjectsRev, subject, filter]
  );

  const toggleOnlyWithCards = () => {
    setOnlyWithCards((cur) => {
      const next = !cur;
      try {
        window.localStorage.setItem(KNOWN_CARDS_STORAGE_KEY, next ? '1' : '0');
      } catch {
        // ignore storage errors
      }
      return next;
    });
    setOffset(0);
  };

  useEffect(() => {
    setCompareOpen(false);
    setMinusStatId('');
    setMinusHandSet('action');
  }, [selectionScopeKey]);

  useEffect(() => {
    setSelectedBuckets([]);
    bucketAnchorRef.current = null;
    setSelectedCombos([]);
    setSelectedStrengthSlots([]);
    strengthAnchorRef.current = null;
    basisUserPickedRef.current = false;
    setSizingBasis(inferDefaultSizingBasis(statId, statTitle));
    setOffset(0);
  }, [statId, statTitle, selectionScopeKey]);

  useEffect(() => {
    setOffset(0);
  }, [filterScopeKey]);

  useEffect(() => {
    if (!visible || !moreBasesOpen) return;
    const onDown = (e: MouseEvent) => {
      if (moreRef.current && !moreRef.current.contains(e.target as Node)) {
        setMoreBasesOpen(false);
      }
    };
    const unregEsc = registerEscapeHandler(() => setMoreBasesOpen(false));
    window.addEventListener('mousedown', onDown);
    return () => {
      unregEsc();
      window.removeEventListener('mousedown', onDown);
    };
  }, [visible, moreBasesOpen]);

  const activeHist = useMemo(() => {
    if (!data?.histograms.length) return null;
    return data.histograms.find((h) => h.basis === sizingBasis) ?? data.histograms[0];
  }, [data, sizingBasis]);

  const anyHistHasData = useMemo(
    () =>
      Boolean(
        data?.histograms.some(
          (h) => h.total_sized_actions > 0 || (h.is_facing_bet && h.total_opps > 0)
        )
      ),
    [data]
  );

  useEffect(() => {
    if (!visible) return;
    // `dist` (summary, sizing histograms, 13x13 matrix, postflop diagram) does NOT depend on
    // `handSet` (Action/Miss/Opp) — switching tabs only updates the hand list via `hands_only: true`!
    const coreKey = JSON.stringify({
      dbKey,
      subjectsRev,
      popupId: popupId ?? null,
      sizingRev,
      statId,
      subject,
      filter,
    });
    const canFastHandsOnly =
      loadedCoreKeyRef.current === coreKey &&
      data != null &&
      data.stat_scope !== 'expression';

    const ac = new AbortController();
    if (canFastHandsOnly) {
      setHandsLoading(true);
    } else {
      setLoading(true);
      setData(null);
    }
    setError(null);
    api
      .inspectStat(
        {
          popup_id: popupId ?? null,
          stat_id: statId,
          subject,
          filter,
          hand_set: handSet,
          minus_stat_id: compareOpen && minusStatId ? minusStatId : null,
          minus_hand_set: compareOpen && minusStatId ? minusHandSet : null,
          sizing_basis: sizingBasis,
          bucket_index: selectedBuckets.length === 1 ? selectedBuckets[0] : null,
          bucket_indices: selectedBuckets.length > 0 ? selectedBuckets : null,
          combo_label: selectedCombos.length === 1 ? selectedCombos[0] : null,
          combo_labels: selectedCombos.length > 0 ? selectedCombos : null,
          hand_class_slot: selectedStrengthSlots.length === 1 ? selectedStrengthSlots[0] : null,
          hand_class_slots: selectedStrengthSlots.length > 0 ? selectedStrengthSlots : null,
          only_with_hole_cards: onlyWithCards,
          is_facing_bet: canFastHandsOnly ? (activeHist?.is_facing_bet ?? null) : null,
          limit: pageLimit,
          offset,
          hands_only: canFastHandsOnly,
        },
        ac.signal
      )
      .then((res) => {
        if (ac.signal.aborted) return;
        if (canFastHandsOnly) {
          setData((prev) => (prev ? { ...prev, hands: res.hands } : res));
        } else {
          loadedCoreKeyRef.current = coreKey;
          setData(res);
          // Auto-select sensible default sizing basis: BB for preflop, % pot for postflop!
          if (!basisUserPickedRef.current) {
            const wantBasis: SizingBasis =
              res.stat_scope === 'preflop' ? 'in_bb' : 'amount_to_pot';
            if (sizingBasis !== wantBasis) {
              setSizingBasis(wantBasis);
            }
          }
        }
      })
      .catch((err: unknown) => {
        if (ac.signal.aborted) return;
        setError(err instanceof Error ? err.message : tr('Ошибка загрузки инспектора', 'Failed to load stat inspector'));
      })
      .finally(() => {
        if (!ac.signal.aborted) {
          setLoading(false);
          setHandsLoading(false);
        }
      });
    return () => ac.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    visible,
    dbKey,
    subjectsRev,
    popupId,
    sizingRev,
    statId,
    subject,
    filter,
    handSet,
    compareOpen,
    minusStatId,
    minusHandSet,
    selectedBuckets.length > 0 ? sizingBasis : null,
    selectedBucketsKey,
    selectedCombosKey,
    selectedStrengthSlotsKey,
    onlyWithCards,
    pageLimit,
    offset,
  ]);

  const stat = data?.stat;
  const ext = data?.extended;
  const isExpression = data?.stat_scope === 'expression';
  const isPreflop = data?.stat_scope === 'preflop';
  const isPostflop =
    data?.stat_scope === 'flop' ||
    data?.stat_scope === 'turn' ||
    data?.stat_scope === 'river' ||
    data?.stat_scope === 'postflop';
  const hasMatrixData = Boolean(
    data?.matrix?.cells?.some((c) => c.actions > 0 || c.opps > 0)
  );
  const showRangeMatrix = !isPostflop && (isPreflop || hasMatrixData);

  const diagramClasses = useMemo(() => {
    const all = data?.postflop_diagram?.classes ?? [];
    if (showEmptyClasses) return all;
    const nonZero = all.filter((c) => c.count > 0);
    return nonZero.length > 0 ? nonZero : all.slice(0, 6);
  }, [data, showEmptyClasses]);

  const maxClassShare = useMemo(
    () => Math.max(1, ...diagramClasses.map((c) => c.share_pct ?? 0)),
    [diagramClasses]
  );

  const fallbackSubjectPid = subject.kind === 'player' ? subject.player_id : null;
  const fallbackSubjectAliasId = subject.kind === 'alias' ? subject.alias_id : null;

  const handPreviews: HandPreviewItemDto[] = useMemo(
    () =>
      mapDrilldownItemsToPreviews(
        data?.hands.items ?? [],
        fallbackSubjectPid,
        fallbackSubjectAliasId
      ),
    [data, fallbackSubjectAliasId, fallbackSubjectPid]
  );

  const handUids = useMemo(() => handPreviews.map((h) => h.hand_uid), [handPreviews]);
  const detachedHandList = useMemo(
    () => (data?.hands.items ?? []).map((x) => x.hand_uid),
    [data]
  );
  const detachedHandTargets = useMemo(
    () =>
      (data?.hands.items ?? []).map((x) =>
        x.player_id && x.player_id > 0 ? x.player_id : fallbackSubjectPid
      ),
    [data, fallbackSubjectPid]
  );
  const detachedHandAliases = useMemo(
    () =>
      fallbackSubjectAliasId != null
        ? (data?.hands.items ?? []).map(() => fallbackSubjectAliasId)
        : [],
    [data, fallbackSubjectAliasId]
  );
  const [spotModalOpen, setSpotModalOpen] = useState(false);

  const fetchSpotHandUids = useCallback(
    async (limit: number, onlyKnownCards: boolean, signal?: AbortSignal): Promise<number[]> => {
      const res = await api.inspectStat(
        {
          popup_id: popupId ?? null,
          stat_id: statId,
          subject,
          filter,
          hand_set: handSet,
          minus_stat_id: compareOpen && minusStatId ? minusStatId : null,
          minus_hand_set: compareOpen && minusStatId ? minusHandSet : null,
          sizing_basis: sizingBasis,
          bucket_index: selectedBuckets.length === 1 ? selectedBuckets[0] : null,
          bucket_indices: selectedBuckets.length > 0 ? selectedBuckets : null,
          combo_label: selectedCombos.length === 1 ? selectedCombos[0] : null,
          combo_labels: selectedCombos.length > 0 ? selectedCombos : null,
          hand_class_slot: selectedStrengthSlots.length === 1 ? selectedStrengthSlots[0] : null,
          hand_class_slots: selectedStrengthSlots.length > 0 ? selectedStrengthSlots : null,
          only_with_hole_cards: onlyKnownCards,
          is_facing_bet: activeHist?.is_facing_bet ?? null,
          limit: Math.min(Math.max(limit, 1), 20_000),
          offset: 0,
          hands_only: true,
        },
        signal
      );
      const out: number[] = [];
      const seen = new Set<number>();
      for (const item of res.hands.items) {
        if (!seen.has(item.hand_uid)) {
          seen.add(item.hand_uid);
          out.push(item.hand_uid);
          if (out.length >= limit) break;
        }
      }
      return out;
    },
    [
      popupId,
      statId,
      subject,
      filter,
      handSet,
      compareOpen,
      minusStatId,
      minusHandSet,
      sizingBasis,
      selectedBuckets,
      selectedCombos,
      selectedStrengthSlots,
      activeHist?.is_facing_bet,
    ]
  );

  const fetchKnownSpotHandUids = useCallback(
    (limit: number, signal?: AbortSignal) => fetchSpotHandUids(limit, true, signal),
    [fetchSpotHandUids]
  );

  const loadedOffset = data?.hands.offset ?? 0;

  const { effectiveTotalHands, effectiveIsLowerBound, hasMoreHands } = useMemo(() => {
    if (!data) {
      return { effectiveTotalHands: 0, effectiveIsLowerBound: false, hasMoreHands: false };
    }
    const rawCnt = data.hands.total_count;
    const rawLower = Boolean(data.hands.total_is_lower_bound);
    const noSubFilters =
      selectedBuckets.length === 0 &&
      selectedCombos.length === 0 &&
      selectedStrengthSlots.length === 0 &&
      !(compareOpen && minusStatId);
    let exactFromStat: number | null = null;
    if (noSubFilters && !onlyWithCards && stat) {
      const exact =
        handSet === 'action'
          ? stat.actions
          : handSet === 'miss'
            ? Math.max(0, stat.opps - stat.actions)
            : stat.opps;
      if (exact > 0) exactFromStat = exact;
    }
    const total = Math.max(
      loadedOffset + data.hands.items.length,
      exactFromStat ?? rawCnt
    );
    const isLower = exactFromStat != null ? false : rawLower;
    const hasMore = rawLower
      ? data.hands.items.length >= data.hands.limit
      : loadedOffset + data.hands.items.length < rawCnt;
    return {
      effectiveTotalHands: total,
      effectiveIsLowerBound: isLower,
      hasMoreHands: hasMore,
    };
  }, [
    data,
    stat,
    handSet,
    selectedBucketsKey,
    selectedCombosKey,
    selectedStrengthSlotsKey,
    compareOpen,
    minusStatId,
    onlyWithCards,
    loadedOffset,
  ]);

  const openHandFromInspector = (handUid: number, itemPlayerId?: number | null) => {
    const resolvedPlayerId =
      itemPlayerId || (subject.kind === 'player' ? subject.player_id : null);
    const resolvedAliasId = subject.kind === 'alias' ? subject.alias_id : null;
    const snapReq = {
      popup_id: popupId ?? null,
      stat_id: statId,
      subject,
      filter,
      hand_set: handSet,
      minus_stat_id: compareOpen && minusStatId ? minusStatId : null,
      minus_hand_set: compareOpen && minusStatId ? minusHandSet : null,
      sizing_basis: sizingBasis,
      bucket_index: selectedBuckets.length === 1 ? selectedBuckets[0] : null,
      bucket_indices: selectedBuckets.length > 0 ? selectedBuckets : null,
      combo_label: selectedCombos.length === 1 ? selectedCombos[0] : null,
      combo_labels: selectedCombos.length > 0 ? selectedCombos : null,
      hand_class_slot: selectedStrengthSlots.length === 1 ? selectedStrengthSlots[0] : null,
      hand_class_slots: selectedStrengthSlots.length > 0 ? selectedStrengthSlots : null,
      only_with_hole_cards: onlyWithCards,
      is_facing_bet: activeHist?.is_facing_bet ?? null,
    };
    const exactCap = !effectiveIsLowerBound ? effectiveTotalHands : null;
    const pager: HandListPager = {
      baseOffset: loadedOffset,
      nextOffset: loadedOffset + (data?.hands.items.length ?? 0),
      totalCount: effectiveTotalHands,
      totalIsLowerBound: effectiveIsLowerBound,
      hasMore: hasMoreHands,
      pageSize: pageLimit,
      loadMore: async (nextOffset: number) => {
        const res = await api.inspectStat({
          ...snapReq,
          limit: pageLimit,
          offset: nextOffset,
          hands_only: true,
        });
        const previews = mapDrilldownItemsToPreviews(
          res.hands.items,
          fallbackSubjectPid,
          resolvedAliasId
        );
        const uids = previews.map((p) => p.hand_uid);
        const fetchedRawCount = res.hands.items.length;
        const rawLower = Boolean(res.hands.total_is_lower_bound);
        const nextHasMore = rawLower
          ? fetchedRawCount >= pageLimit
          : nextOffset + fetchedRawCount < res.hands.total_count;
        return {
          uids,
          previews,
          fetchedRawCount,
          totalCount: exactCap ?? res.hands.total_count,
          totalIsLowerBound: exactCap != null ? false : rawLower,
          hasMore: nextHasMore,
        };
      },
    };
    onOpenHand(handUid, handUids, handPreviews, resolvedPlayerId, pager, resolvedAliasId);
  };
  const handUidsKey = useMemo(() => handUids.join(','), [handUids]);
  const [bulBadges, setBulBadges] = useState<Record<string, BulochkaBadgeRecord>>({});

  useEffect(() => {
    if (IS_OFFLINE_BUILD || isOfflineEdition() || !visible || !handUidsKey) {
      if (!handUidsKey) setBulBadges({});
      return;
    }
    const ac = new AbortController();
    const pid = subject.kind === 'player' ? subject.player_id : null;
    const aid = subject.kind === 'alias' ? subject.alias_id : null;
    api
      .bulochkaBadges(handUids, pid, ac.signal, aid)
      .then((res) => {
        if (!ac.signal.aborted) setBulBadges(res.badges || {});
      })
      .catch(() => {
        if (!ac.signal.aborted) setBulBadges({});
      });
    return () => ac.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [visible, dbKey, handUidsKey, subject]);

  const isMttNlhFilter = useMemo(() => {
    const gt = filter?.game_types ?? [];
    if (gt.length > 0 && !gt.includes('nlh')) return false;
    const fm = filter?.game_formats ?? [];
    if (fm.length > 0 && fm.every((x) => x === 'allin_or_fold' || x === 'flipout')) {
      return false;
    }
    return true;
  }, [filter]);

  const heading = cleanText(statTitle) || statId;
  const subtitleRaw =
    rawStatId && rawStatId !== heading ? rawStatId : statId !== heading ? statId : null;

  const extraBasesLocalized = useMemo(
    () => [
      { id: 'amount_to_initial_pot' as SizingBasis, label: tr('% нач. банка', '% Init Pot') },
      { id: 'pl_pot_pct' as SizingBasis, label: tr('% пота (PL)', '% Pot (PL)') },
      { id: 'amount_to_prev_action' as SizingBasis, label: tr('× к рейзу', '× Raise') },
    ],
    [tr]
  );

  const extraActive = extraBasesLocalized.find((b) => b.id === sizingBasis);
  const selectedBucketLabels = useMemo(
    () =>
      selectedBuckets.map((idx) => ({
        index: idx,
        label:
          activeHist?.buckets.find((b) => b.index === idx)?.label ??
          `${tr('Интервал', 'Bucket')} #${idx + 1}`,
      })),
    [selectedBuckets, activeHist, tr]
  );
  const selectedClassItems = useMemo(
    () =>
      selectedStrengthSlots.map((slot) => {
        const cls = data?.postflop_diagram?.classes.find((c) => c.slot === slot);
        return {
          slot,
          label: cls
            ? strengthLabelForLang(cls.key, cls.label, lang)
            : `#${slot}`,
        };
      }),
    [selectedStrengthSlots, data, lang]
  );

  const villFcrStr = fmtFcrInline(ext?.next_villain_fcr);
  const heroBxStr = fmtBxInline(ext?.next_hero_bx);
  const heroFcrStr = fmtFcrInline(ext?.next_hero_fcr);

  return (
    <aside
      className="pd-panel ins-drawer"
      style={{ flex: '1 1 0', height: '100%' }}
      aria-label={tr('Расширенный инспектор стата', 'Extended stat inspector')}
    >
      <div className="ins-head">
        <div className="ins-head-top">
          <div style={{ minWidth: 0 }}>
            <h3 className="ins-title" title={subtitleRaw ? `${heading} (${subtitleRaw})` : heading}>
              {heading}
            </h3>
            {subtitleRaw ? (
              <div className="faint mono" style={{ fontSize: 10.5, overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                {subtitleRaw}
              </div>
            ) : null}
          </div>

          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flex: 'none' }}>
            {!isExpression ? (
              <>
                <div className="pd-seg" role="group" aria-label={tr('Выборка рук', 'Hand set')}>
                  {(['action', 'miss', 'opportunity'] as const).map((setKey) => (
                    <button
                      key={setKey}
                      type="button"
                      aria-pressed={handSet === setKey}
                      onClick={() => {
                        setHandSet(setKey);
                        setOffset(0);
                      }}
                    >
                      {setKey === 'action'
                        ? tr('Действие', 'Action')
                        : setKey === 'miss'
                          ? tr('Пропуск', 'Miss')
                          : tr('Все', 'All')}
                    </button>
                  ))}
                </div>
                <button
                  type="button"
                  className={`pd-btn xs ${compareOpen ? 'active' : 'ghost'}`}
                  aria-pressed={compareOpen}
                  onClick={() => {
                    setCompareOpen((v) => !v);
                    setOffset(0);
                  }}
                  title={tr(
                    'Вычесть стат B из списка раздач (A − B): показать только руки текущего стата A, которые НЕ попали в стат B',
                    'Subtract stat B from hand list (A − B): show only hands in stat A that are NOT in stat B'
                  )}
                >
                  <GitCompare size={13} />
                  A − B
                </button>
              </>
            ) : null}
            {onToggleWide ? (
              <button
                type="button"
                className={`pd-btn xs icon-only ins-wide-toggle ${wide ? 'active' : 'ghost'}`}
                onClick={onToggleWide}
                title={
                  wide
                    ? tr('Свернуть в одну колонку', 'Collapse to single column')
                    : tr('Растянуть: аналитика слева, раздачи справа', 'Expand: analytics left, hands right')
                }
                aria-label={wide ? tr('Обычная ширина', 'Normal width') : tr('Шире', 'Wider')}
              >
                {wide ? <Minimize2 size={13} /> : <Maximize2 size={13} />}
              </button>
            ) : null}
            <button
              type="button"
              className="pd-btn xs ghost icon-only"
              onClick={onClose}
              aria-label={tr('Закрыть инспектор', 'Close inspector')}
            >
              <X size={15} />
            </button>
          </div>
        </div>

        {/* H2N5 Extended Summary Header (value + stacked strength bar + outcomes + EV) */}
        <div className="h2n-ext-summary">
          <div className="h2n-ext-main">
            <span className="h2n-ext-val" style={{ color: stat?.no_data ? 'var(--faint)' : 'var(--accent)' }}>
              {stat ? stripPct(stat.display) : '--'}
            </span>
            {isExpression ? (
              <span className="pd-badge gold" style={{ fontSize: 10.5 }}>
                {tr('Формула', 'Formula')}
              </span>
            ) : (
              <span className="h2n-ext-n">
                {stat ? `${fmtInt(stat.actions)} / ${fmtInt(stat.opps)}` : '--'}
              </span>
            )}
          </div>

          {!isExpression && isPostflop && ext ? (
            <div className="h2n-ext-bar-wrap">
              <StackedStrengthBar
                segments={ext.strength_segments}
                weakPct={ext.weak_pct}
                knownCount={ext.known_strength_count}
                tall
              />
            </div>
          ) : null}

          {!isExpression ? (
          <div className="h2n-ext-metrics">
            <div className="h2n-ext-m" title={tr('Выиграно раздач после этого действия (WWSF)', 'Won hand after action (WWSF)')}>
              <small>Won</small>
              <b>{ext?.won_hand_pct != null ? fmtNum(ext.won_hand_pct, 1) : '--'}</b>
            </div>
            <div className="h2n-ext-m" title={tr('Дошло до вскрытия (WTSD)', 'Went to showdown (WTSD)')}>
              <small>WTSD</small>
              <b>{ext?.went_to_sd_pct != null ? fmtNum(ext.went_to_sd_pct, 1) : '--'}</b>
            </div>
            <div className="h2n-ext-m" title={tr('Выиграно на вскрытии (W$SD)', 'Won at showdown (W$SD)')}>
              <small>W$SD</small>
              <b>{ext?.won_at_sd_pct != null ? fmtNum(ext.won_at_sd_pct, 1) : '--'}</b>
            </div>
            <div className="h2n-ext-m" title={tr('Среднее EV действия от точки принятия решения (bb)', 'Mean EV from decision node (bb)')}>
              <small>{tr('EV реш.', 'Node EV')}</small>
              <b
                style={{
                  color:
                    stat?.ev_from_node_bb_per_action == null
                      ? 'var(--faint)'
                      : stat.ev_from_node_bb_per_action >= 0
                        ? 'var(--hero)'
                        : 'var(--a-allin)',
                }}
              >
                {fmtSignedBb(stat?.ev_from_node_bb_per_action, 2)}
              </b>
            </div>
            {isPostflop && ext?.weak_ev_bb_mean != null ? (
              <div className="h2n-ext-m" title={tr('EV слабых рук (воздух + дро) от точки решения', 'Weak hands (air + draws) decision EV')}>
                <small>{tr('EV сл.', 'Weak EV')}</small>
                <b style={{ color: ext.weak_ev_bb_mean >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}>
                  {fmtSigned(ext.weak_ev_bb_mean, 2)}
                </b>
              </div>
            ) : null}
          </div>
          ) : null}
        </div>

        {/* Next Actions strip (immediate Villain F/C/R + next street Hero B/X & F/C/R) */}
        {(villFcrStr || heroBxStr || heroFcrStr) ? (
          <div className="h2n-ext-nextline">
            {villFcrStr && ext ? (
              <span>
                <span className="faint">{tr('Оппонент F/C/R:', 'Villain F/C/R:')}</span>{' '}
                <b>{villFcrStr}</b>{' '}
                <span className="faint">({fmtInt(ext.next_villain_fcr.total)})</span>
              </span>
            ) : null}
            {heroBxStr && ext ? (
              <span>
                <span className="faint">{tr('След. улица B/X:', 'Next street B/X:')}</span>{' '}
                <b>{heroBxStr}</b>{' '}
                <span className="faint">({fmtInt(ext.next_hero_bx.total)})</span>
              </span>
            ) : null}
            {heroFcrStr && ext ? (
              <span>
                <span className="faint">{tr('След. улица F/C/R:', 'Next street F/C/R:')}</span>{' '}
                <b>{heroFcrStr}</b>{' '}
                <span className="faint">({fmtInt(ext.next_hero_fcr.total)})</span>
              </span>
            ) : null}
          </div>
        ) : null}

        {compareOpen && !isExpression ? (
          <div
            style={{
              display: 'grid',
              gap: 5,
              padding: 7,
              borderRadius: 8,
              background: 'var(--panel-2)',
            }}
          >
            <div className="faint" style={{ fontSize: 11 }}>
              {tr('Исключить раздачи, попавшие в стат B', 'Exclude hands matching stat B')}
            </div>
            <div
              style={{
                display: 'grid',
                gridTemplateColumns: 'minmax(0, 1fr) auto',
                gap: 6,
              }}
            >
              <PdSelect
                size="xs"
                fullWidth
                ariaLabel={tr('Вычесть стат B', 'Subtract stat B')}
                value={minusStatId}
                options={[
                  { value: '', label: tr('Выберите стат B (исключить из A)...', 'Select stat B (exclude from A)...') },
                  ...catalog.map((c) => ({ value: c.id, label: `${c.id} — ${c.group}` })),
                ]}
                onChange={(val) => {
                  setMinusStatId(val);
                  setOffset(0);
                }}
              />
              <PdSelect
                size="xs"
                ariaLabel={tr('Набор стата B', 'Stat B hand set')}
                value={minusHandSet}
                options={[
                  { value: 'action', label: tr('Действие', 'Action') },
                  { value: 'miss', label: tr('Пропуск', 'Miss') },
                  { value: 'opportunity', label: tr('Все', 'All') },
                ]}
                onChange={(val) => {
                  setMinusHandSet(val as HandSet);
                  setOffset(0);
                }}
              />
            </div>
          </div>
        ) : null}
      </div>

      <div className={`ins-body ${data && !isExpression && !error ? 'has-split' : ''}`}>
        {error ? (
          <div className="pd-empty" style={{ color: 'var(--a-allin)' }}>
            {error}
          </div>
        ) : !data && loading ? (
          <div className="pd-empty">{tr('Расчёт распределений...', 'Computing distributions...')}</div>
        ) : data && isExpression ? (
          <div style={{ display: 'grid', gap: 12 }}>
            <div
              style={{
                padding: '10px 12px',
                borderRadius: 9,
                background: 'var(--panel-2)',
                border: '1px solid var(--line)',
                display: 'grid',
                gap: 6,
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                <span className="ins-sec-title">
                  {tr('Составной стат (формула)', 'Composite Expression Stat')}
                </span>
                <span className="faint" style={{ fontSize: 11.5 }}>
                  {tr(
                    `${data.hands.resolved_dependency_stats.length} базовых статов`,
                    `${data.hands.resolved_dependency_stats.length} base stats`
                  )}
                </span>
              </div>
              <div style={{ fontSize: 12.5, color: 'var(--dim)', lineHeight: 1.45 }}>
                {tr(
                  'Стат рассчитывается по формуле из базовых статов — ниже значения компонентов.',
                  'Computed by formula from base stats — component values are shown below.'
                )}
              </div>
              {data.expression_formula ? (
                <details style={{ marginTop: 2 }}>
                  <summary style={{ cursor: 'pointer', fontSize: 11.5, color: 'var(--accent)' }}>
                    {tr('Показать формулу', 'Show formula')}
                  </summary>
                  <pre
                    className="mono"
                    style={{
                      margin: '6px 0 0',
                      padding: 8,
                      borderRadius: 6,
                      background: 'var(--bg)',
                      border: '1px solid var(--line)',
                      fontSize: 11,
                      color: 'var(--dim)',
                      whiteSpace: 'pre-wrap',
                      wordBreak: 'break-word',
                      maxHeight: 160,
                      overflowY: 'auto',
                    }}
                  >
                    {data.expression_formula}
                  </pre>
                </details>
              ) : null}
            </div>

            {data.expression_components && data.expression_components.length > 0 ? (
              <div className="ins-section" style={{ borderTop: 0, paddingTop: 0 }}>
                <div className="ins-sec-head">
                  <span className="ins-sec-title">
                    {tr('Компоненты формулы', 'Formula Components')} ({data.expression_components.length})
                  </span>
                </div>
                <div className="pd-table-wrap" style={{ maxHeight: 420, overflowY: 'auto' }}>
                  <table className="pd-table">
                    <thead>
                      <tr>
                        <th>{tr('Компонент', 'Component')}</th>
                        <th className="num">{tr('Значение', 'Value')}</th>
                        <th className="num">{tr('Выборка', 'Sample')}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {data.expression_components.map((comp) => (
                        <tr key={comp.stat_id}>
                          <td>
                            <div style={{ fontWeight: 600, fontSize: 12.5 }}>{comp.label}</div>
                            {comp.label !== comp.stat_id ? (
                              <div className="faint mono" style={{ fontSize: 10.5 }}>{comp.stat_id}</div>
                            ) : null}
                          </td>
                          <td className="num" style={{ fontWeight: 700, color: comp.no_data ? 'var(--faint)' : 'var(--accent)' }}>
                            {stripPct(comp.display)}
                          </td>
                          <td className="num faint">
                            {comp.opps > 0 ? `${fmtInt(comp.actions)} / ${fmtInt(comp.opps)}` : '--'}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              </div>
            ) : null}
          </div>
        ) : data ? (
          <>
            <div className="ins-col-analytics">
            {/* PREFLOP / HAND-SCOPE WITH RANGE DATA: 13x13 Matrix (excluded on postflop stats) */}
            {showRangeMatrix ? (
              <RangeMatrix13x13
                matrix={data.matrix}
                handSet={handSet}
                selectedCombos={selectedCombos}
                onSelectCombos={(combos) => {
                  setSelectedCombos(combos);
                  setOffset(0);
                }}
              />
            ) : null}

            {/* HORIZONTAL H2N5 SIZING TABLE (Hero Bet Sizing OR Opponent Facing Bet Sizing for Fold/Call stats!) */}
            {activeHist && anyHistHasData ? (
              <div className="ins-section">
                <div className="ins-sec-head">
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <span className="ins-sec-title">
                      {activeHist.is_facing_bet
                        ? tr('Сайзинг оппонента', 'Facing Bet Sizing')
                        : tr('Сайзинги', 'Bet Sizing')}
                    </span>
                    <span className="faint" style={{ fontSize: 11.5 }}>
                      {activeHist.is_facing_bet
                        ? `${tr('Ситуаций', 'Spots')}: ${fmtInt(activeHist.total_opps)}`
                        : `${tr('Ставок', 'Bets')}: ${fmtInt(activeHist.total_sized_actions)}`}
                      {activeHist.mean_size_bp != null
                        ? ` · ${tr('ср.', 'avg')} ${fmtRatioBp(activeHist.mean_size_bp, activeHist.basis)}`
                        : ''}
                      {activeHist.allin_count > 0 ? ` · ${tr('олл-ин', 'all-in')} ${fmtInt(activeHist.allin_count)}` : ''}
                    </span>
                  </div>

                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                    <div className="pd-seg">
                      <button
                        type="button"
                        aria-pressed={sizingBasis === 'amount_to_pot'}
                        onClick={() => {
                          basisUserPickedRef.current = true;
                          setSizingBasis('amount_to_pot');
                          setSelectedBuckets([]);
                          bucketAnchorRef.current = null;
                          setOffset(0);
                        }}
                      >
                        {tr('% банка', '% Pot')}
                      </button>
                      <button
                        type="button"
                        aria-pressed={sizingBasis === 'in_bb'}
                        onClick={() => {
                          basisUserPickedRef.current = true;
                          setSizingBasis('in_bb');
                          setSelectedBuckets([]);
                          bucketAnchorRef.current = null;
                          setOffset(0);
                        }}
                      >
                        bb
                      </button>
                    </div>
                    <div style={{ position: 'relative' }} ref={moreRef}>
                      <button
                        type="button"
                        className={`pd-btn xs ${extraActive || moreBasesOpen ? 'active' : 'ghost'}`}
                        aria-expanded={moreBasesOpen}
                        onClick={() => setMoreBasesOpen((v) => !v)}
                      >
                        {extraActive ? extraActive.label : tr('Ещё', 'More')}
                        <ChevronDown size={11} />
                      </button>
                      {moreBasesOpen ? (
                        <div className="pop-menu-popover" style={{ minWidth: 165 }}>
                          {extraBasesLocalized.map((b) => (
                            <button
                              key={b.id}
                              type="button"
                              className="pop-menu-item"
                              onClick={() => {
                                basisUserPickedRef.current = true;
                                setSizingBasis(b.id);
                                setSelectedBuckets([]);
                                bucketAnchorRef.current = null;
                                setMoreBasesOpen(false);
                                setOffset(0);
                              }}
                            >
                              <span>{b.label}</span>
                              {sizingBasis === b.id ? (
                                <Check size={12} style={{ color: 'var(--accent)' }} />
                              ) : null}
                            </button>
                          ))}
                        </div>
                      ) : null}
                    </div>
                  </div>
                </div>

                {activeHist.total_sized_actions === 0 &&
                !(activeHist.is_facing_bet && activeHist.total_opps > 0) ? (
                  <div className="faint" style={{ fontSize: 12, padding: '8px 6px' }}>
                    {tr(
                      'Нет замеров для этого базиса. Выберите «% банка» или «bb».',
                      'No measurements for this basis. Switch to "% Pot" or "bb".'
                    )}
                  </div>
                ) : (
                <div className={`h2n-sz-table ${isPostflop ? 'postflop' : 'preflop'} ${activeHist.is_facing_bet ? 'facing' : ''}`}>
                  <div className="h2n-sz-head">
                    <span>{activeHist.is_facing_bet ? tr('Сайз опп.', 'Opp Size') : tr('Сайзинг', 'Sizing')}</span>
                    <span className="num">{tr('Частота', 'Freq')}</span>
                    <span className="num">{activeHist.is_facing_bet ? 'n / N' : 'n'}</span>
                    {activeHist.is_facing_bet ? (
                      <span>{tr('Реакция / Состав', 'Rate / Breakdown')}</span>
                    ) : isPostflop ? (
                      <span>{tr('Состав рук', 'Hand Breakdown')}</span>
                    ) : (
                      <span>{tr('Доля', 'Share')}</span>
                    )}
                    <span className="num">EV bb</span>
                    <span className="num">{activeHist.is_facing_bet ? 'F/C/R' : '→ F/C/R'}</span>
                  </div>
                  {activeHist.buckets.map((b) => {
                    const isFacing = Boolean(activeHist.is_facing_bet);
                    const visibleBucketIndices = activeHist.buckets
                      .filter((x) => !(isFacing ? (x.opps ?? 0) === 0 : x.count === 0))
                      .map((x) => x.index);
                    const active = selectedBuckets.includes(b.index);
                    const bucketOpps = b.opps ?? 0;
                    const freqVal = isFacing ? b.action_pct : (b.share_of_opps ?? b.share_of_street);
                    const sharePct = b.share_of_street ?? 0;
                    const fcrStr = isFacing
                      ? fmtFcrInline(b.next_hero_fcr)
                      : fmtFcrInline(b.next_villain_fcr);
                    const empty = isFacing ? bucketOpps === 0 : b.count === 0;
                    const showStrengthBar =
                      isPostflop && (!isFacing || b.known_strength_count > 0);
                    const barPct = isFacing ? (b.action_pct ?? 0) : sharePct;
                    const multiHint = tr('Ctrl+клик — несколько, Shift — диапазон', 'Ctrl+click multi-select, Shift range');
                    return (
                      <button
                        key={b.index}
                        type="button"
                        data-testid={`sz-row-${b.index}`}
                        disabled={empty}
                        aria-pressed={active}
                        className={`h2n-sz-row ${active ? 'active' : ''} ${empty ? 'empty' : ''}`}
                        onClick={(e) => {
                          if (empty) return;
                          setSelectedBuckets((prev) =>
                            applyOrderedMultiSelect(prev, b.index, visibleBucketIndices, bucketAnchorRef, e)
                          );
                          setOffset(0);
                        }}
                        title={
                          !empty
                            ? isFacing
                              ? lang === 'en'
                                ? `vs ${b.label}: ${fmtInt(b.count)} / ${fmtInt(bucketOpps)} (${freqVal?.toFixed(1) ?? '--'}%) · Hero F/C/R ${fcrStr ?? '--'} · EV ${fmtSignedBb(b.ev_from_node_bb_mean, 2)} · ${multiHint}`
                                : `против ${b.label}: ${fmtInt(b.count)} / ${fmtInt(bucketOpps)} (${freqVal?.toFixed(1) ?? '--'}%) · Герой F/C/R ${fcrStr ?? '--'} · EV ${fmtSignedBb(b.ev_from_node_bb_mean, 2)} · ${multiHint}`
                              : lang === 'en'
                                ? `${b.label}: ${fmtInt(b.count)} bets (${sharePct.toFixed(1)}% of bets, ${freqVal?.toFixed(1) ?? '--'}% of opps) · EV ${fmtSignedBb(b.ev_from_node_bb_mean, 2)} · ${multiHint}`
                                : `${b.label}: ${fmtInt(b.count)} ставок (${sharePct.toFixed(1)}% от ставок, ${freqVal?.toFixed(1) ?? '--'}% от возможностей) · EV ${fmtSignedBb(b.ev_from_node_bb_mean, 2)} · ${multiHint}`
                            : `${b.label}: ${tr('нет выборки', 'no sample')}`
                        }
                      >
                        <span className="h2n-sz-lbl">{b.label}</span>
                        <span className="h2n-sz-freq num">
                          {freqVal != null && !empty ? fmtNum(freqVal, 1) : '--'}
                        </span>
                        <span className="h2n-sz-n num">
                          {isFacing
                            ? bucketOpps > 0
                              ? `${fmtInt(b.count)}/${fmtInt(bucketOpps)}`
                              : '0'
                            : b.count > 0
                              ? fmtInt(b.count)
                              : '0'}
                        </span>
                        {showStrengthBar ? (
                          <StackedStrengthBar
                            segments={b.strength_segments}
                            weakPct={b.weak_pct}
                            knownCount={b.known_strength_count}
                          />
                        ) : (
                          <div className="h2n-pf-bar">
                            <div
                              className="h2n-pf-bar-fill"
                              style={{ width: `${Math.min(100, Math.max(0, barPct))}%` }}
                            />
                            <span>{!empty && barPct > 0 ? `${Math.round(barPct)}%` : ''}</span>
                          </div>
                        )}
                        <span
                          className="h2n-sz-ev num"
                          style={{
                            color:
                              b.ev_from_node_bb_mean == null
                                ? 'var(--faint)'
                                : b.ev_from_node_bb_mean >= 0
                                  ? 'var(--hero)'
                                  : 'var(--a-allin)',
                          }}
                        >
                          {b.ev_from_node_bb_mean != null
                            ? fmtSigned(b.ev_from_node_bb_mean, 2)
                            : '--'}
                        </span>
                        <span className="h2n-sz-fcr num">
                          {fcrStr ?? '--'}
                        </span>
                      </button>
                    );
                  })}
                </div>
                )}
              </div>
            ) : null}

            {/* POSTFLOP ONLY: 19-Class Postflop Diagram + Action Profit EV per Hand Class */}
            {isPostflop && data.postflop_diagram.classified_count > 0 ? (
              <div className="ins-section">
                <div className="ins-sec-head">
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <span className="ins-sec-title">{tr('Постфлоп-диаграмма и EV', 'Postflop Diagram & EV')}</span>
                    <span className="faint" style={{ fontSize: 11.5 }}>
                      {fmtInt(data.postflop_diagram.classified_count)} {tr('рук с картами', 'hands with cards')}
                    </span>
                  </div>
                  {data.postflop_diagram.classes.length > diagramClasses.length || showEmptyClasses ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      onClick={() => setShowEmptyClasses((v) => !v)}
                    >
                      {showEmptyClasses
                        ? tr('Скрыть пустые', 'Hide empty')
                        : `${tr('Показать пустые', 'Show empty')} (+${data.postflop_diagram.classes.length - diagramClasses.length})`}
                    </button>
                  ) : null}
                </div>

                <div className="h2n-diag-table">
                  <div className="h2n-diag-head">
                    <span>{tr('Рука', 'Hand')}</span>
                    <span className="num">{tr('Доля', 'Share')}</span>
                    <span>{tr('Распределение', 'Distribution')}</span>
                    <span className="num">n</span>
                    <span className="num">EV bb</span>
                  </div>
                  {diagramClasses.map((cls) => {
                    const visibleSlots = diagramClasses.filter((c) => c.count > 0).map((c) => c.slot);
                    const active = selectedStrengthSlots.includes(cls.slot);
                    const barW =
                      cls.share_pct != null && cls.count > 0
                        ? Math.max(3, Math.round((cls.share_pct / maxClassShare) * 100))
                        : 0;
                    const clsLabel = strengthLabelForLang(cls.key, cls.label, lang);
                    const multiHint = tr('Ctrl+клик — несколько, Shift — диапазон', 'Ctrl+click multi-select, Shift range');
                    return (
                      <button
                        key={cls.slot}
                        type="button"
                        data-testid={`diag-row-${cls.slot}`}
                        disabled={cls.count === 0}
                        aria-pressed={active}
                        className={`h2n-diag-row ${active ? 'active' : ''} ${cls.count === 0 ? 'empty' : ''}`}
                        title={
                          cls.count > 0
                            ? `${clsLabel}: ${fmtInt(cls.count)}/${fmtInt(data.postflop_diagram.classified_count)} · EV ${fmtSignedBb(cls.ev_from_node_bb_mean, 2)} · ${multiHint}`
                            : `${clsLabel}: 0`
                        }
                        onClick={(e) => {
                          if (cls.count === 0) return;
                          setSelectedStrengthSlots((prev) =>
                            applyOrderedMultiSelect(prev, cls.slot, visibleSlots, strengthAnchorRef, e)
                          );
                          setOffset(0);
                        }}
                      >
                        <span className="h2n-diag-lbl">
                          <span className="h2n-diag-dot" style={{ background: cls.color }} />
                          <span>{strengthLabelForLang(cls.key, cls.label, lang)}</span>
                        </span>
                        <span className="h2n-diag-pct num">
                          {cls.share_pct != null && cls.count > 0 ? fmtNum(cls.share_pct, 1) : '--'}
                        </span>
                        <div className="h2n-diag-track">
                          <div
                            className="h2n-diag-fill"
                            style={{ width: `${barW}%`, background: cls.color }}
                          />
                        </div>
                        <span className="h2n-diag-n num">
                          {cls.count > 0
                            ? `${fmtInt(cls.count)}/${fmtInt(data.postflop_diagram.classified_count)}`
                            : '0'}
                        </span>
                        <span
                          className="h2n-diag-ev num"
                          style={{
                            color:
                              cls.ev_from_node_bb_mean == null
                                ? 'var(--faint)'
                                : cls.ev_from_node_bb_mean >= 0
                                  ? 'var(--hero)'
                                  : 'var(--a-allin)',
                          }}
                        >
                          {cls.ev_from_node_bb_mean != null
                            ? fmtSigned(cls.ev_from_node_bb_mean, 2)
                            : '--'}
                        </span>
                      </button>
                    );
                  })}
                </div>
              </div>
            ) : null}

            </div>

            <div className="ins-col-hands">
            {/* Clickable Hand List */}
            <div className="ins-section">
              <div className="ins-sec-head" style={{ gap: 8, flexWrap: 'wrap' }}>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                  <span className="ins-sec-title">
                    {tr('Раздачи', 'Hands')}{' '}
                    <span className="dim" style={{ fontWeight: 500 }}>
                      ({effectiveIsLowerBound ? `${fmtInt(effectiveTotalHands)}+` : fmtInt(effectiveTotalHands)})
                    </span>
                  </span>
                  {handsLoading ? (
                    <span className="pop-eval-dot" title={tr('Обновление списка...', 'Updating hands...')} />
                  ) : null}
                </div>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5, flexWrap: 'wrap' }}>
                  <button
                    type="button"
                    className={`pd-btn xs ${onlyWithCards ? 'active' : 'ghost'}`}
                    aria-pressed={onlyWithCards}
                    onClick={toggleOnlyWithCards}
                    title={tr(
                      'Показывать в списке только раздачи с известными картами игрока (шоудауны / герой). На цифры стата не влияет.',
                      'Show only hands with known hero hole cards (showdowns / hero). Does not alter stat numbers.'
                    )}
                    style={{ gap: 5 }}
                  >
                    <span
                      style={{
                        width: 13,
                        height: 13,
                        borderRadius: 3,
                        border: `1px solid ${onlyWithCards ? 'var(--accent)' : 'var(--line-3)'}`,
                        background: onlyWithCards ? 'var(--accent)' : 'transparent',
                        color: 'var(--accent-ink)',
                        display: 'inline-flex',
                        alignItems: 'center',
                        justifyContent: 'center',
                        flex: 'none',
                      }}
                    >
                      {onlyWithCards ? <Check size={10} strokeWidth={3} /> : null}
                    </span>
                    <span>{tr('Только с известными картами', 'Known cards only')}</span>
                  </button>
                  {onOpenExport && handUids.length > 0 ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      data-testid="inspector-export-btn"
                      onClick={() =>
                        onOpenExport({
                          mode: 'spot',
                          label: subjectLabel ? `${heading} · ${subjectLabel}` : heading,
                          handUids:
                            !hasMoreHands && loadedOffset === 0 ? handUids : undefined,
                          fetchHandUids:
                            hasMoreHands || loadedOffset > 0
                              ? () => fetchSpotHandUids(20_000, onlyWithCards)
                              : undefined,
                        })
                      }
                      title={tr(
                        'Экспортировать все раздачи этой выборки (.txt / .zip)',
                        'Export all hands matching this inspector selection (.txt / .zip)'
                      )}
                    >
                      <Download size={11} />
                      <span>{tr('Экспорт', 'Export')}</span>
                    </button>
                  ) : null}
                  {!IS_OFFLINE_BUILD &&
                  !isOfflineEdition() &&
                  bulochkaStatus?.connected &&
                  isMttNlhFilter &&
                  handUids.length > 0 &&
                  (onOpenStudySet || onSendHandsToVychitka) ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      style={{ color: 'var(--accent)', borderColor: 'var(--accent-border)' }}
                      onClick={() => {
                        if (onOpenStudySet) {
                          setSpotModalOpen(true);
                        } else {
                          onSendHandsToVychitka?.(handUids, heading);
                        }
                      }}
                      title={tr(
                        'Открыть разбор этого спота в Вычитке Bulochka.gg',
                        'Analyze this spot in Bulochka.gg Vychitka'
                      )}
                    >
                      <Sparkles size={11} />
                      <span>{tr('Вычитка', 'Vychitka')}</span>
                    </button>
                  ) : null}
                  {selectedBucketLabels.length > 0 && activeHist ? (
                    selectedBucketLabels.length <= 3 ? (
                      selectedBucketLabels.map((item) => (
                        <button
                          key={item.index}
                          type="button"
                          data-testid="inspector-filter-chip"
                          className="pd-badge gold"
                          style={{ cursor: 'pointer', border: 0 }}
                          onClick={() => {
                            setSelectedBuckets((cur) => cur.filter((x) => x !== item.index));
                            setOffset(0);
                          }}
                          title={tr(`Убрать ${item.label} из фильтра`, `Remove ${item.label} from filter`)}
                        >
                          {item.label} ×
                        </button>
                      ))
                    ) : (
                      <button
                        type="button"
                        data-testid="inspector-filter-chip"
                        className="pd-badge gold"
                        style={{ cursor: 'pointer', border: 0 }}
                        onClick={() => {
                          setSelectedBuckets([]);
                          bucketAnchorRef.current = null;
                          setOffset(0);
                        }}
                        title={`${selectedBucketLabels.map((x) => x.label).join(', ')} — ${tr('нажмите, чтобы сбросить все', 'click to clear all')}`}
                      >
                        {tr(`${selectedBucketLabels.length} сайзингов`, `${selectedBucketLabels.length} sizings`)} ×
                      </button>
                    )
                  ) : null}
                  {selectedCombos.length > 0 && selectedCombos.length <= 4 ? (
                    selectedCombos.map((lbl) => (
                      <button
                        key={lbl}
                        type="button"
                        data-testid="inspector-filter-chip"
                        className="pd-badge gold"
                        style={{ cursor: 'pointer', border: 0 }}
                        onClick={() => {
                          setSelectedCombos((cur) => cur.filter((x) => x !== lbl));
                          setOffset(0);
                        }}
                        title={tr(`Убрать ${lbl} из фильтра`, `Remove ${lbl} from filter`)}
                      >
                        {lbl} ×
                      </button>
                    ))
                  ) : selectedCombos.length > 4 ? (
                    <button
                      type="button"
                      data-testid="inspector-filter-chip"
                      className="pd-badge gold"
                      style={{ cursor: 'pointer', border: 0 }}
                      onClick={() => {
                        setSelectedCombos([]);
                        setOffset(0);
                      }}
                      title={`${selectedCombos.join(', ')} — ${tr('нажмите, чтобы сбросить группу', 'click to clear group')}`}
                    >
                      {summarizeComboSelection(selectedCombos)} ×
                    </button>
                  ) : null}
                  {selectedClassItems.length > 0 ? (
                    selectedClassItems.length <= 3 ? (
                      selectedClassItems.map((item) => (
                        <button
                          key={item.slot}
                          type="button"
                          data-testid="inspector-filter-chip"
                          className="pd-badge gold"
                          style={{ cursor: 'pointer', border: 0 }}
                          onClick={() => {
                            setSelectedStrengthSlots((cur) => cur.filter((x) => x !== item.slot));
                            setOffset(0);
                          }}
                          title={tr(`Убрать ${item.label} из фильтра`, `Remove ${item.label} from filter`)}
                        >
                          {item.label} ×
                        </button>
                      ))
                    ) : (
                      <button
                        type="button"
                        data-testid="inspector-filter-chip"
                        className="pd-badge gold"
                        style={{ cursor: 'pointer', border: 0 }}
                        onClick={() => {
                          setSelectedStrengthSlots([]);
                          strengthAnchorRef.current = null;
                          setOffset(0);
                        }}
                        title={`${selectedClassItems.map((x) => x.label).join(', ')} — ${tr('нажмите, чтобы сбросить все', 'click to clear all')}`}
                      >
                        {tr(`${selectedClassItems.length} категорий`, `${selectedClassItems.length} categories`)} ×
                      </button>
                    )
                  ) : null}
                </div>
              </div>

              {data.hands.items.length === 0 ? (
                <div className="pd-empty" style={{ padding: '14px 8px' }}>
                  {tr('Нет раздач под выбранные фильтры.', 'No hands match these filters.')}
                </div>
              ) : (
                <div className="hstrip-list">
                  {data.hands.items.map((h, i) => {
                    const timeline = h.timeline ?? [];
                    const datePrefix = h.timestamp_utc ? `${fmtDateCompact(h.timestamp_utc)} · ` : '';
                    const posLbl = formatPositionLabel(h.position);
                    const tip = `${datePrefix}#${h.hand_uid} · ${h.player_name} (${posLbl}) · ${h.room} · ${fmtSignedBb(h.net_bb, 1)}`;
                    const rowTargetPid =
                      h.player_id || (subject.kind === 'player' ? subject.player_id : null);
                    const isStarred = Boolean(starredMap?.has(h.hand_uid));
                    return (
                      <div
                        key={`${h.hand_uid}-${h.player_id}-${i}`}
                        className="hstrip-row-wrap"
                        onContextMenu={(e) => {
                          e.preventDefault();
                          setCtxMenu({
                            x: e.clientX,
                            y: e.clientY,
                            handUid: h.hand_uid,
                            targetPlayerId: rowTargetPid,
                          });
                        }}
                      >
                        <button
                          type="button"
                          className="hstrip-row"
                          title={tip}
                          onClick={() => openHandFromInspector(h.hand_uid, h.player_id)}
                        >
                          <span className="hstrip-hole">
                            <CardRow cards={h.hole_cards} width={22} flat tight emptyPlaceholder />
                          </span>
                          <span className="hstrip-pos">{posLbl}</span>
                          <span className="hstrip-line">
                            {timeline.length > 0 ? (
                              timeline.map((st, si) => (
                                <span key={`${st.street}-${si}`} className="hstrip-street">
                                  {st.cards && st.cards.length > 0 ? (
                                    <span className="hstrip-board">
                                      <CardRow cards={st.cards} width={19} flat tight />
                                    </span>
                                  ) : null}
                                  {st.pot_bb != null ? (
                                    <span className="hstrip-pot">{st.pot_bb}</span>
                                  ) : null}
                                  {st.actions.map((a, ai) => (
                                    <span key={ai} className="hstrip-act-grp">
                                      <span
                                        className={`hstrip-act kind-${a.kind} ${
                                          a.is_hero ? 'hero' : 'villain'
                                        }`}
                                      >
                                        {a.code}
                                      </span>
                                      {a.eff_bb != null ? (
                                        <span className="hstrip-eff">({a.eff_bb})</span>
                                      ) : null}
                                    </span>
                                  ))}
                                </span>
                              ))
                            ) : (
                              <span className="hstrip-street">
                                <span style={{ color: actionColor(h.action || ''), fontWeight: 650 }}>
                                  {actionLabelRu(h.action || '', lang)}
                                </span>
                                {h.board_cards.length > 0 ? (
                                  <span className="hstrip-board">
                                    <CardRow cards={h.board_cards.slice(0, 5)} width={19} flat tight />
                                  </span>
                                ) : null}
                              </span>
                            )}
                          </span>
                          <span className="hstrip-right-col">
                            {(() => {
                              const b = bulBadges[String(h.hand_uid)];
                              if (!b) return null;
                              const isMistake = b.worst_zone === '<10%' || b.worst_zone === '10-20%';
                              const isOk = b.worst_zone === 'ok';
                              if (!isMistake && !isOk && !b.has_ask) return null;
                              return (
                                <span className="hstrip-bul-group">
                                  {isMistake || isOk ? (
                                    <span
                                      className={`hstrip-bul-badge ${
                                        b.worst_zone === '<10%'
                                          ? 'zone-red'
                                          : b.worst_zone === '10-20%'
                                            ? 'zone-warn'
                                            : 'zone-ok'
                                      }`}
                                      title={
                                        IS_OFFLINE_BUILD || isOfflineEdition()
                                          ? undefined
                                          : `Bulochka.gg Вычитка: ${isOk ? 'OK' : b.worst_zone}${b.primary_topic ? ` · ${b.primary_topic}` : ''}`
                                      }
                                    >
                                      {isOk ? 'OK' : b.worst_zone}
                                    </span>
                                  ) : null}
                                  {b.has_ask ? (
                                    <span
                                      className="hstrip-bul-badge has-ask"
                                      title={tr('Есть разбор Булочки по этой раздаче', 'Has Bulochka AI review')}
                                    >
                                      <MessageSquare size={9} />
                                    </span>
                                  ) : null}
                                </span>
                              );
                            })()}
                            <span
                              className="hstrip-net num"
                              style={{ color: h.net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}
                            >
                              {fmtSigned(h.net_bb, 1)}
                            </span>
                          </span>
                        </button>
                        <div className="hstrip-row-actions">
                          {onToggleStar ? (
                            <button
                              type="button"
                              className={`hstrip-star-btn ${isStarred ? 'is-starred' : ''}`}
                              data-testid={`hstrip-star-btn-${h.hand_uid}`}
                              aria-pressed={isStarred}
                              title={
                                isStarred
                                  ? tr('Убрать из избранного ★', 'Remove bookmark ★')
                                  : tr('Отметить раздачу ★', 'Bookmark hand ★')
                              }
                              onClick={(e) => {
                                e.stopPropagation();
                                void onToggleStar(h.hand_uid, rowTargetPid);
                              }}
                            >
                              <Star size={12} fill={isStarred ? 'currentColor' : 'none'} />
                            </button>
                          ) : null}
                          <button
                            type="button"
                            className="hstrip-popout-btn"
                            title={tr('Отсоединить раздачу в отдельное окно', 'Pop out hand in separate window')}
                            onClick={() =>
                              void detachHandToWindow({
                                handUid: h.hand_uid,
                                targetPlayerId: rowTargetPid,
                                aliasId: subject.kind === 'alias' ? subject.alias_id : null,
                                handList: detachedHandList.length ? detachedHandList : handUids,
                                handTargets: detachedHandTargets,
                                handAliases: detachedHandAliases,
                                mode: 'plain',
                                dbPath,
                                onNotify,
                              })
                            }
                          >
                            <ExternalLink size={12} />
                          </button>
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}

              {hasMoreHands || offset > 0 || effectiveTotalHands > DEFAULT_PAGE_LIMIT || pageLimit !== DEFAULT_PAGE_LIMIT ? (
                <div className="ins-pager-bar">
                  <button
                    type="button"
                    className="pd-btn xs"
                    disabled={offset === 0 || loading || handsLoading}
                    onClick={() => setOffset((o) => Math.max(0, o - pageLimit))}
                  >
                    <ChevronLeft size={13} />
                    {tr('Назад', 'Prev')}
                  </button>
                  <div className="ins-pager-mid">
                    <span className="dim num" style={{ fontSize: 12 }}>
                      {data.hands.items.length > 0 ? loadedOffset + 1 : 0}–
                      {loadedOffset + data.hands.items.length} {tr('из', 'of')}{' '}
                      {effectiveIsLowerBound
                        ? `${fmtInt(effectiveTotalHands)}+`
                        : fmtInt(effectiveTotalHands)}
                    </span>
                    <div
                      className="pd-seg"
                      role="group"
                      aria-label={tr('Раздач на странице', 'Hands per page')}
                    >
                      {PAGE_LIMIT_OPTIONS.map((opt) => (
                        <button
                          key={opt}
                          type="button"
                          aria-pressed={pageLimit === opt}
                          disabled={loading || handsLoading}
                          onClick={() => setPageLimit(opt)}
                          title={tr(`Показывать по ${opt} раздач`, `Show ${opt} hands per page`)}
                        >
                          {opt}
                        </button>
                      ))}
                    </div>
                  </div>
                  <button
                    type="button"
                    className="pd-btn xs"
                    disabled={!hasMoreHands || loading || handsLoading}
                    onClick={() => setOffset((o) => o + pageLimit)}
                  >
                    {tr('Далее', 'Next')}
                    <ChevronRight size={13} />
                  </button>
                </div>
              ) : null}
            </div>
            </div>
          </>
        ) : null}
      </div>

      <SpotAnalysisModal
        open={spotModalOpen}
        onClose={() => setSpotModalOpen(false)}
        subject={subject}
        subjectLabel={
          subjectLabel || (subject.kind === 'all' ? tr('Вся база', 'All Hands') : '')
        }
        filter={filter}
        spotTitle={heading}
        focusStreet={
          data?.stat_scope === 'preflop' ||
          data?.stat_scope === 'flop' ||
          data?.stat_scope === 'turn' ||
          data?.stat_scope === 'river'
            ? data.stat_scope
            : undefined
        }
        statId={statId}
        initialHandUids={handUids}
        totalAvailableHands={effectiveTotalHands}
        fetchKnownHandUids={fetchKnownSpotHandUids}
        bulochkaStatus={bulochkaStatus}
        onStarted={(res, chosenMode) => {
          onOpenStudySet?.(res.set.set_id, chosenMode);
        }}
        onNotify={onNotify}
      />

      <HandRowContextMenu
        menu={ctxMenu}
        onClose={() => setCtxMenu(null)}
        starredMap={starredMap}
        starredFolders={starredFolders}
        onToggleStar={onToggleStar}
        onAssignStarFolder={onAssignStarFolder}
        onPopout={
          ctxMenu
            ? () =>
                void detachHandToWindow({
                  handUid: ctxMenu.handUid,
                  targetPlayerId: ctxMenu.targetPlayerId ?? null,
                  aliasId: subject.kind === 'alias' ? subject.alias_id : null,
                  handList: detachedHandList.length ? detachedHandList : handUids,
                  handTargets: detachedHandTargets,
                  handAliases: detachedHandAliases,
                  mode: 'plain',
                  dbPath,
                  onNotify,
                })
            : undefined
        }
      />
    </aside>
  );
};
