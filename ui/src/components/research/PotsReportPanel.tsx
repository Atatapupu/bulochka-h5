import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  BookmarkPlus,
  Calendar,
  ChevronDown,
  ChevronUp,
  Columns3,
  Layers,
  Play,
  RotateCcw,
  Save,
  SlidersHorizontal,
  Sparkles,
  X,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  BulochkaStatusDto,
  FilterSpec,
  FlopPlayersFilter,
  HandListPager,
  HandPreviewItemDto,
  MttEntrySlice,
  NetThresholdScope,
  OpenHandFn,
  Position,
  PotBucketDrill,
  PotBucketRow,
  PotHandsSort,
  PotReportResult,
  PotReportSections,
  PotReportStackBasis,
  PotsReportRequest,
  PotTopHand,
  PotTypeFilter,
  StasFilterTag,
  StudySetMode,
  SubjectSpec,
  TriFilter,
} from '../../api/types';
import { SpotAnalysisModal } from '../bulochka/SpotAnalysisModal';
import { AnchoredPopover } from '../AnchoredPopover';
import { CardRow } from '../CardTile';
import { DateRangeControl } from '../DateRangeControl';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';
import { useI18n } from '../../i18n';
import { fmtDateCompact, fmtInt, fmtMoney } from '../../utils/format';
import {
  type DateRangeSpec,
  EMPTY_DATE_RANGE,
  formatDateRangeBadge,
  getUiPref,
  isDateRangeActive,
  normalizeDateRangeSpec,
  resolveDateRangeTimestamps,
  setUiPref,
  subscribeUiPrefs,
} from '../../utils/uiPrefs';

type HandColId =
  | 'date'
  | 'pos'
  | 'cards'
  | 'board'
  | 'blinds'
  | 'pot'
  | 'net_bb'
  | 'net_chips'
  | 'ev_bb'
  | 'ev_diff'
  | 'invested'
  | 'stack'
  | 'spot';

interface HandColDef {
  id: HandColId;
  ru: string;
  en: string;
  defaultWidth: number;
  minWidth: number;
  align?: 'left' | 'right';
  sortPair?: [PotHandsSort, PotHandsSort];
}

const HAND_COL_DEFS: HandColDef[] = [
  { id: 'date', ru: 'Дата', en: 'Date', defaultWidth: 108, minWidth: 90, sortPair: ['date_desc', 'date_asc'] },
  { id: 'pos', ru: 'Поз.', en: 'Pos', defaultWidth: 54, minWidth: 46 },
  { id: 'cards', ru: 'Карты', en: 'Cards', defaultWidth: 64, minWidth: 52 },
  { id: 'board', ru: 'Борд', en: 'Board', defaultWidth: 132, minWidth: 108 },
  { id: 'blinds', ru: 'Блайнды', en: 'Blinds', defaultWidth: 96, minWidth: 72 },
  { id: 'pot', ru: 'Банк', en: 'Pot', defaultWidth: 64, minWidth: 52, align: 'right', sortPair: ['pot_desc', 'pot_asc'] },
  { id: 'net_bb', ru: 'Net bb', en: 'Net bb', defaultWidth: 76, minWidth: 60, align: 'right', sortPair: ['won_desc', 'lost_asc'] },
  { id: 'net_chips', ru: 'Фишки / $', en: 'Chips / $', defaultWidth: 88, minWidth: 70, align: 'right', sortPair: ['chips_desc', 'chips_asc'] },
  { id: 'ev_bb', ru: 'EV bb', en: 'EV bb', defaultWidth: 72, minWidth: 58, align: 'right', sortPair: ['ev_bb_desc', 'ev_bb_asc'] },
  { id: 'ev_diff', ru: 'EV Δ', en: 'EV Δ', defaultWidth: 70, minWidth: 56, align: 'right', sortPair: ['ev_diff_desc', 'ev_diff_asc'] },
  { id: 'invested', ru: 'Влож.', en: 'Inv', defaultWidth: 62, minWidth: 50, align: 'right', sortPair: ['invested_desc', 'invested_asc'] },
  { id: 'stack', ru: 'Стек', en: 'Stack', defaultWidth: 62, minWidth: 50, align: 'right', sortPair: ['stack_desc', 'stack_asc'] },
  { id: 'spot', ru: 'Спот', en: 'Spot', defaultWidth: 132, minWidth: 92 },
];

const DEFAULT_HAND_COLS: HandColId[] = HAND_COL_DEFS.filter((c) => c.id !== 'ev_diff').map((c) => c.id);

const VALID_POT_SORTS = new Set<PotHandsSort>([
  'won_desc',
  'lost_asc',
  'chips_desc',
  'chips_asc',
  'pot_desc',
  'pot_asc',
  'ev_bb_desc',
  'ev_bb_asc',
  'ev_diff_desc',
  'ev_diff_asc',
  'date_desc',
  'date_asc',
  'stack_desc',
  'stack_asc',
  'invested_desc',
  'invested_asc',
]);

const UNIT_SCALE = 10_000;
const isCashFormat = (f: number) => f === 0 || f === 6 || f === 7;
const potHandKey = (h: PotTopHand) =>
  `${h.hand_uid}:${h.player_id ?? h.position}:${h.seat_idx ?? h.hole_cards.join('')}`;

function fmtHandBlinds(h: PotTopHand): string {
  const isCash = isCashFormat(h.game_format);
  const bb = h.bb_units / UNIT_SCALE;
  const sb = (h.sb_units ?? 0) > 0 ? (h.sb_units ?? 0) / UNIT_SCALE : bb / 2;
  const ante = (h.ante_units ?? 0) / UNIT_SCALE;
  if (!Number.isFinite(bb) || bb <= 0) return '--';
  const fmtOne = (v: number) =>
    isCash ? fmtMoney(v, h.currency || 'USD') : Number.isInteger(v) ? fmtInt(v) : v.toFixed(1);
  const core = `${fmtOne(sb)}/${fmtOne(bb)}`;
  return ante > 0 ? `${core} (${fmtOne(ante)})` : core;
}

function fmtHandNetChips(h: PotTopHand): string {
  const units = h.net_units;
  if (units == null || !Number.isFinite(units)) return '--';
  const val = units / UNIT_SCALE;
  const isCash = isCashFormat(h.game_format);
  const sign = val > 0 ? '+' : val < 0 ? '−' : '';
  return `${sign}${fmtMoney(Math.abs(val), isCash ? h.currency || 'USD' : 'chips')}`;
}

const ALL_POSITIONS: Position[] = ['UTG', 'UTG+1', 'UTG+2', 'LJ', 'HJ', 'CO', 'BTN', 'SB', 'BB'];
const DEFAULT_STACK_EDGES = '15, 30, 50, 80, 120';
const DEFAULT_POT_EDGES = '10, 25, 50, 100';
const HANDS_PAGE_SIZE = 100;

const ALL_SECTIONS: PotReportSections = {
  summary: true,
  by_position: true,
  by_stack: true,
  by_pot_size: true,
  by_pot_type: true,
  by_stas_filters: true,
  top_hands: false, // live view uses uncapped /pots-report/hands pagination
};

type BreakdownTab = 'position' | 'stack' | 'pot' | 'stas' | 'spot' | 'mtt_entries';

interface ActiveDrill {
  label: string;
  key: string;
  drill: PotBucketDrill;
}

interface PotsReportPanelProps {
  dbKey: string;
  subjectReady?: boolean;
  totalHands?: number;
  subject: SubjectSpec;
  subjectLabel: string;
  filter: FilterSpec | null;
  runFolders: string[];
  presetFolders: string[];
  loadedPreset?: { id: number; name: string; params: Record<string, unknown> } | null;
  onConsumedLoadedPreset?: () => void;
  bulochkaStatus?: BulochkaStatusDto | null;
  onSendHandsToVychitka?: (handUids: number[], spotLabel: string) => void;
  onOpenStudySet?: (setId: string, mode: StudySetMode) => void;
  onOpenHand: OpenHandFn;
  onSavedRun?: (runId: number) => void;
  onSavedPreset?: () => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

function stripGlobalFilterKeys(f?: FilterSpec | null): FilterSpec | null {
  if (!f) return null;
  const {
    game_types: _gt,
    game_formats: _gf,
    rooms: _rm,
    allin_mode: _am,
    ...localOnly
  } = f;
  return Object.keys(localOnly).length > 0 ? localOnly : null;
}

function normalizeStasTag(raw: string): StasFilterTag | null {
  switch (raw) {
    case 'net_2_13':
    case 'inv_2_13':
      return 'net_2_13';
    case 'net_13_30':
    case 'inv_13_24':
      return 'net_13_30';
    case 'net_gt_30':
    case 'inv_gt_30':
      return 'net_gt_30';
    case 'way3_flop':
    case 'allin_pf':
    case 'bust':
      return raw;
    default:
      return null;
  }
}

function parseEdgesInput(raw: string): number[] | undefined {
  const nums = raw
    .split(/[,\s;]+/)
    .map((s) => Number(s.trim().replace(',', '.')))
    .filter((n) => Number.isFinite(n) && n > 0 && n < 1_000_000);
  if (nums.length === 0) return undefined;
  return Array.from(new Set(nums)).sort((a, b) => a - b).slice(0, 12);
}

function parseOptNum(raw: string): number | null {
  const t = raw.trim().replace(',', '.');
  if (!t) return null;
  const n = Number(t);
  return Number.isFinite(n) ? n : null;
}

function utcSecToDateStr(ts?: number | null): string {
  if (ts == null || !Number.isFinite(ts) || ts <= 0) return '';
  return new Date(ts * 1000).toISOString().slice(0, 10);
}

function fmtSigned(v: number | null | undefined, digits = 1, suffix = ''): string {
  if (v == null || !Number.isFinite(v)) return '--';
  const sign = v > 0 ? '+' : '';
  return `${sign}${v.toFixed(digits)}${suffix}`;
}

function fmtNum(v: number | null | undefined, digits = 1, suffix = ''): string {
  if (v == null || !Number.isFinite(v)) return '--';
  return `${v.toFixed(digits)}${suffix}`;
}

function toneColor(v: number | null | undefined): string | undefined {
  if (v == null || !Number.isFinite(v) || Math.abs(v) < 0.005) return undefined;
  return v > 0 ? 'var(--good)' : 'var(--bad)';
}

function fmtBucketNetMoney(row: PotBucketRow): string {
  if (!row.is_cash || row.net_money == null || !Number.isFinite(row.net_money)) return '--';
  const sign = row.net_money > 0 ? '+' : row.net_money < 0 ? '−' : '';
  return `${sign}${fmtMoney(Math.abs(row.net_money), row.currency || 'USD')}`;
}

function nsdBb100(row: PotBucketRow): number | null {
  if (row.nsd_bb_per_100 != null && Number.isFinite(row.nsd_bb_per_100)) {
    return row.nsd_bb_per_100;
  }
  return row.hands > 0 ? (row.nsd_bb * 100) / row.hands : null;
}

function topHandToPreview(h: PotTopHand, subjectLabel: string): HandPreviewItemDto {
  return {
    hand_uid: h.hand_uid,
    position: h.position,
    player_name: subjectLabel,
    hole_cards: h.hole_cards,
    board_cards: h.board,
    pot_bb: h.pot_bb,
    net_bb: h.net_bb,
    timestamp_utc: h.timestamp_utc,
  };
}

function edgeBoundsForIndex(edges: number[], idx: number): { min_bb: number | null; max_bb: number | null } {
  if (edges.length === 0) return { min_bb: null, max_bb: null };
  if (idx === 0) return { min_bb: null, max_bb: edges[0] };
  if (idx >= edges.length) return { min_bb: edges[edges.length - 1], max_bb: null };
  return { min_bb: edges[idx - 1], max_bb: edges[idx] };
}

export const PotsReportPanel: React.FC<PotsReportPanelProps> = ({
  dbKey,
  subjectReady = true,
  totalHands = 0,
  subject,
  subjectLabel,
  filter,
  runFolders,
  presetFolders,
  loadedPreset = null,
  onConsumedLoadedPreset,
  bulochkaStatus = null,
  onSendHandsToVychitka,
  onOpenStudySet,
  onOpenHand,
  onSavedRun,
  onSavedPreset,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const [configOpen, setConfigOpen] = useState(false);
  const [breakdownTab, setBreakdownTab] = useState<BreakdownTab>('position');

  // Filter & customization controls (date range persisted in ui_prefs so rolling X h/d survives restarts!)
  const [localDateRange, setLocalDateRangeState] = useState<DateRangeSpec>(() =>
    normalizeDateRangeSpec(getUiPref('pots_date_range', EMPTY_DATE_RANGE))
  );
  const [datePopoverOpen, setDatePopoverOpen] = useState(false);
  const datePopoverRef = useRef<HTMLDivElement | null>(null);
  const [positions, setPositions] = useState<Position[]>([]);
  const [stackBasis, setStackBasis] = useState<PotReportStackBasis>('effective');
  const [minStack, setMinStack] = useState('');
  const [maxStack, setMaxStack] = useState('');
  const [stackEdgesText, setStackEdgesText] = useState(DEFAULT_STACK_EDGES);
  const [minPot, setMinPot] = useState('');
  const [maxPot, setMaxPot] = useState('');
  const [potEdgesText, setPotEdgesText] = useState(DEFAULT_POT_EDGES);
  const [netScope, setNetScope] = useState<NetThresholdScope>('whole_hand');
  const [minWon, setMinWon] = useState('');
  const [minLost, setMinLost] = useState('');
  const [minAbsNet, setMinAbsNet] = useState('');
  const [minInv, setMinInv] = useState('');
  const [maxInv, setMaxInv] = useState('');
  const [potTypes, setPotTypes] = useState<PotTypeFilter[]>([]);
  const [flopPlayers, setFlopPlayers] = useState<FlopPlayersFilter>('any');
  const [allinPreflop, setAllinPreflop] = useState<TriFilter>('any');
  const [sawFlop, setSawFlop] = useState<TriFilter>('any');
  const [wentToSd, setWentToSd] = useState<TriFilter>('any');
  const [vpipOnly, setVpipOnly] = useState(false);
  const [bustedOnly, setBustedOnly] = useState(false);
  const [onlyHoleCards, setOnlyHoleCards] = useState(false);
  const [stasTags, setStasTags] = useState<StasFilterTag[]>([]);
  const [activeQuick, setActiveQuick] = useState<string>('default');

  // Report aggregate state
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<PotReportResult | null>(null);
  const lastAppliedReqRef = useRef<PotsReportRequest | null>(null);
  const handsCardRef = useRef<HTMLDivElement | null>(null);
  const reportAbortRef = useRef<AbortController | null>(null);
  const saveAbortRef = useRef<AbortController | null>(null);
  const reportSeqRef = useRef(0);
  const handsSeqRef = useRef(0);
  const loadingRef = useRef(false);
  loadingRef.current = loading;

  // Uncapped paginated hands list state (zero 50-hand truncation!)
  const [activeDrill, setActiveDrill] = useState<ActiveDrill | null>(null);
  const activeDrillRef = useRef<ActiveDrill | null>(null);
  activeDrillRef.current = activeDrill;
  const [handsSort, setHandsSortState] = useState<PotHandsSort>(() => {
    const saved = getUiPref<string>('pots_hands_sort', 'won_desc') as PotHandsSort;
    return VALID_POT_SORTS.has(saved) ? saved : 'won_desc';
  });
  const setHandsSort = useCallback((next: PotHandsSort) => {
    setHandsSortState(next);
    setUiPref('pots_hands_sort', next);
  }, []);
  const [visibleCols, setVisibleColsState] = useState<HandColId[]>(() => {
    const saved = getUiPref<unknown>('pots_hands_cols', null);
    if (Array.isArray(saved)) {
      const valid = saved.filter((c): c is HandColId =>
        HAND_COL_DEFS.some((d) => d.id === c)
      );
      if (valid.length > 0) return valid;
    }
    return DEFAULT_HAND_COLS;
  });
  const [colWidths, setColWidthsState] = useState<Partial<Record<HandColId, number>>>(() => {
    const saved = getUiPref<unknown>('pots_hands_widths', null);
    if (saved && typeof saved === 'object' && !Array.isArray(saved)) {
      return saved as Partial<Record<HandColId, number>>;
    }
    return {};
  });
  const [colsMenuOpen, setColsMenuOpen] = useState(false);
  const colsMenuRef = useRef<HTMLDivElement | null>(null);
  const colWidthsRef = useRef(colWidths);
  colWidthsRef.current = colWidths;

  const setVisibleCols = useCallback((updater: HandColId[] | ((prev: HandColId[]) => HandColId[])) => {
    setVisibleColsState((prev) => {
      const next = typeof updater === 'function' ? updater(prev) : updater;
      const safe = next.length > 0 ? next : ['date' as HandColId];
      setUiPref('pots_hands_cols', safe);
      return safe;
    });
  }, []);

  const persistColWidths = useCallback((next: Partial<Record<HandColId, number>>) => {
    setColWidthsState(next);
    setUiPref('pots_hands_widths', Object.keys(next).length > 0 ? next : null);
  }, []);

  useEffect(() => {
    return subscribeUiPrefs(() => {
      const srvDate = normalizeDateRangeSpec(getUiPref('pots_date_range', EMPTY_DATE_RANGE));
      setLocalDateRangeState(srvDate);
      const srvSort = getUiPref<string>('pots_hands_sort', 'won_desc') as PotHandsSort;
      if (VALID_POT_SORTS.has(srvSort)) setHandsSortState(srvSort);
      const srvCols = getUiPref<unknown>('pots_hands_cols', null);
      if (Array.isArray(srvCols)) {
        const valid = srvCols.filter((c): c is HandColId =>
          HAND_COL_DEFS.some((d) => d.id === c)
        );
        if (valid.length > 0) setVisibleColsState(valid);
      }
      const srvW = getUiPref<unknown>('pots_hands_widths', null);
      if (srvW && typeof srvW === 'object' && !Array.isArray(srvW)) {
        setColWidthsState(srvW as Partial<Record<HandColId, number>>);
      }
    });
  }, []);

  const closeColsMenu = useCallback(() => setColsMenuOpen(false), []);
  const closeDatePopover = useCallback(() => setDatePopoverOpen(false), []);

  const resizeCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => {
    return () => {
      resizeCleanupRef.current?.();
      resizeCleanupRef.current = null;
    };
  }, []);

  const startColResize = (col: HandColDef, e: React.PointerEvent<HTMLSpanElement>) => {
    e.preventDefault();
    e.stopPropagation();
    resizeCleanupRef.current?.();
    const startX = e.clientX;
    const startW = colWidthsRef.current[col.id] ?? col.defaultWidth;
    let latestW = startW;
    const onMove = (ev: PointerEvent) => {
      latestW = Math.max(col.minWidth, Math.min(420, Math.round(startW + (ev.clientX - startX))));
      setColWidthsState((prev) => ({ ...prev, [col.id]: latestW }));
    };
    const cleanup = () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
      if (resizeCleanupRef.current === cleanup) {
        resizeCleanupRef.current = null;
      }
    };
    const onUp = () => {
      cleanup();
      persistColWidths({ ...colWidthsRef.current, [col.id]: latestW });
    };
    resizeCleanupRef.current = cleanup;
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);
  };
  const [handsItems, setHandsItems] = useState<PotTopHand[]>([]);
  const [handsRawOffset, setHandsRawOffset] = useState<number>(0);
  const [handsTotal, setHandsTotal] = useState<number>(0);
  const [handsHasMore, setHandsHasMore] = useState<boolean>(false);
  const [handsLoading, setHandsLoading] = useState<boolean>(false);
  const [handsLoadingMore, setHandsLoadingMore] = useState<boolean>(false);
  const [backfillingTournaments, setBackfillingTournaments] = useState<boolean>(false);
  const handsAbortRef = useRef<AbortController | null>(null);
  const appendAbortRef = useRef<AbortController | null>(null);

  // Save report / Save template modal
  const [saveModalMode, setSaveModalMode] = useState<'run' | 'preset' | null>(null);
  const [saveName, setSaveName] = useState('');
  const [saveFolder, setSaveFolder] = useState('');
  const [saveDesc, setSaveDesc] = useState('');
  const [saving, setSaving] = useState(false);

  const targetPlayerId = subject.kind === 'player' ? subject.player_id : null;
  const targetAliasId = subject.kind === 'alias' ? subject.alias_id : null;
  const isHugeAllPlayers = subject.kind === 'all' && totalHands > 5_000_000;

  const buildRequestPayload = useCallback(
    (overrides?: Partial<PotsReportRequest>, dateOverride?: DateRangeSpec): PotsReportRequest => {
      const mergedFilter: FilterSpec = { ...(filter ?? {}) };
      const { minTs, maxTs } = resolveDateRangeTimestamps(dateOverride ?? localDateRange);
      if (minTs != null) mergedFilter.min_timestamp_utc = minTs;
      if (maxTs != null) mergedFilter.max_timestamp_utc = maxTs;
      if (positions.length > 0) mergedFilter.positions = positions;
      if (onlyHoleCards) mergedFilter.only_with_hole_cards = true;

      return {
        subject,
        filter: Object.keys(mergedFilter).length > 0 ? mergedFilter : null,
        stack_basis: stackBasis,
        min_stack_bb: parseOptNum(minStack),
        max_stack_bb: parseOptNum(maxStack),
        stack_edges_bb: parseEdgesInput(stackEdgesText),
        min_pot_bb: parseOptNum(minPot),
        max_pot_bb: parseOptNum(maxPot),
        pot_edges_bb: parseEdgesInput(potEdgesText),
        net_scope: netScope,
        min_won_bb: parseOptNum(minWon),
        min_lost_bb: parseOptNum(minLost),
        min_abs_net_bb: parseOptNum(minAbsNet),
        min_invested_bb: parseOptNum(minInv),
        max_invested_bb: parseOptNum(maxInv),
        pot_types: potTypes,
        flop_players: flopPlayers,
        allin_preflop: allinPreflop,
        saw_flop: sawFlop,
        went_to_sd: wentToSd,
        vpip_only: vpipOnly,
        busted_only: bustedOnly,
        stas_tags: stasTags,
        sections: ALL_SECTIONS,
        top_hands_limit: 0,
        max_bucket_sample_hands: 0,
        ...overrides,
      };
    },
    [
      subject,
      filter,
      localDateRange,
      positions,
      onlyHoleCards,
      stackBasis,
      minStack,
      maxStack,
      stackEdgesText,
      minPot,
      maxPot,
      potEdgesText,
      netScope,
      minWon,
      minLost,
      minAbsNet,
      minInv,
      maxInv,
      potTypes,
      flopPlayers,
      allinPreflop,
      sawFlop,
      wentToSd,
      vpipOnly,
      bustedOnly,
      stasTags,
    ]
  );

  const abortAllRequests = useCallback(() => {
    reportSeqRef.current += 1;
    handsSeqRef.current += 1;
    reportAbortRef.current?.abort();
    reportAbortRef.current = null;
    saveAbortRef.current?.abort();
    saveAbortRef.current = null;
    handsAbortRef.current?.abort();
    handsAbortRef.current = null;
    appendAbortRef.current?.abort();
    appendAbortRef.current = null;
    setSaving(false);
    setHandsLoading(false);
    setHandsLoadingMore(false);
  }, []);

  const fetchHandsPage = useCallback(
    async (
      reqBase: PotsReportRequest,
      drill: ActiveDrill | null,
      sort: PotHandsSort,
      offset: number,
      append: boolean
    ) => {
      if (!append) {
        handsAbortRef.current?.abort();
        appendAbortRef.current?.abort();
        appendAbortRef.current = null;
      } else {
        appendAbortRef.current?.abort();
      }
      const seq = ++handsSeqRef.current;
      const ac = new AbortController();
      if (!append) {
        handsAbortRef.current = ac;
        setHandsLoading(true);
        setHandsLoadingMore(false);
      } else {
        appendAbortRef.current = ac;
        setHandsLoadingMore(true);
      }
      try {
        const page = await api.queryPotsReportHands(
          {
            ...reqBase,
            drill: drill?.drill ?? null,
            sort,
            offset,
            limit: HANDS_PAGE_SIZE,
          },
          ac.signal
        );
        if (ac.signal.aborted || seq !== handsSeqRef.current) return;
        setHandsTotal(page.total_count);
        setHandsHasMore(page.has_more);
        setHandsRawOffset(offset + page.items.length);
        if (append) {
          setHandsItems((prev) => {
            const seen = new Set(prev.map(potHandKey));
            const next = [...prev];
            for (const item of page.items) {
              const k = potHandKey(item);
              if (!seen.has(k)) {
                seen.add(k);
                next.push(item);
              }
            }
            return next;
          });
        } else {
          setHandsItems(page.items);
        }
      } catch (err: unknown) {
        if (!ac.signal.aborted && seq === handsSeqRef.current) {
          onNotify(
            'bad',
            err instanceof Error ? err.message : tr('Ошибка загрузки раздач', 'Failed to load hands')
          );
        }
      } finally {
        if (seq === handsSeqRef.current) {
          if (!append) {
            handsAbortRef.current = null;
            setHandsLoading(false);
          } else {
            appendAbortRef.current = null;
            setHandsLoadingMore(false);
          }
        }
      }
    },
    [onNotify, tr]
  );

  const [spotModalOpen, setSpotModalOpen] = useState(false);
  const potsInitialHandUids = useMemo(() => {
    const out: number[] = [];
    const seen = new Set<number>();
    for (const h of handsItems) {
      if (h.hole_cards.length >= 2 && !seen.has(h.hand_uid)) {
        seen.add(h.hand_uid);
        out.push(h.hand_uid);
      }
    }
    if (out.length > 0) return out;
    for (const h of handsItems) {
      if (!seen.has(h.hand_uid)) {
        seen.add(h.hand_uid);
        out.push(h.hand_uid);
      }
    }
    return out;
  }, [handsItems]);

  const fetchKnownPotHandUids = useCallback(
    async (limit: number, signal?: AbortSignal): Promise<number[]> => {
      const reqBase = lastAppliedReqRef.current ?? buildRequestPayload();
      const targetReq = Math.min(500, Math.max(limit * 3, 200));
      const page = await api.queryPotsReportHands(
        {
          ...reqBase,
          drill: activeDrill?.drill ?? null,
          sort: handsSort,
          offset: 0,
          limit: targetReq,
        },
        signal
      );
      const out: number[] = [];
      const seen = new Set<number>();
      for (const h of page.items) {
        if (h.hole_cards.length >= 2 && !seen.has(h.hand_uid)) {
          seen.add(h.hand_uid);
          out.push(h.hand_uid);
          if (out.length >= limit) break;
        }
      }
      return out.length > 0 ? out : page.items.slice(0, limit).map((h) => h.hand_uid);
    },
    [buildRequestPayload, activeDrill, handsSort]
  );

  const runReport = useCallback(
    async (explicitPayload?: PotsReportRequest, nextSort?: PotHandsSort, preserveDrill = false) => {
      if (!dbKey) return;
      const keepDrill = preserveDrill ? activeDrillRef.current : null;
      abortAllRequests();
      const seq = ++reportSeqRef.current;
      const ac = new AbortController();
      reportAbortRef.current = ac;
      setLoading(true);
      setError(null);
      if (!preserveDrill) {
        setActiveDrill(null);
        setHandsItems([]);
        setHandsRawOffset(0);
        setHandsTotal(0);
        setHandsHasMore(false);
      }
      const req = explicitPayload ?? buildRequestPayload();
      lastAppliedReqRef.current = req;
      const effSort = nextSort ?? handsSort;
      try {
        const res = await api.computePotsReport(
          {
            ...req,
            initial_hands_sort: effSort,
            initial_hands_limit: HANDS_PAGE_SIZE,
            initial_hands_drill: keepDrill?.drill ?? null,
          },
          ac.signal
        );
        if (ac.signal.aborted || seq !== reportSeqRef.current) return;
        setResult(res.report);
        if (res.initial_hands) {
          setHandsItems(res.initial_hands.items);
          setHandsTotal(res.initial_hands.total_count);
          setHandsHasMore(res.initial_hands.has_more);
          setHandsRawOffset(res.initial_hands.items.length);
          setHandsLoading(false);
        } else {
          await fetchHandsPage(req, keepDrill, effSort, 0, false);
        }
      } catch (err: unknown) {
        if (ac.signal.aborted || seq !== reportSeqRef.current) return;
        setError(
          err instanceof Error
            ? err.message
            : tr('Ошибка расчёта отчёта', 'Failed to compute report')
        );
      } finally {
        if (seq === reportSeqRef.current) {
          reportAbortRef.current = null;
          setLoading(false);
        }
      }
    },
    [dbKey, abortAllRequests, buildRequestPayload, fetchHandsPage, handsSort, tr]
  );

  // Keep latest runReport in ref so filter-state changes NEVER trigger spurious effect cleanup aborts!
  const runReportRef = useRef(runReport);
  runReportRef.current = runReport;

  const autoKey = `${dbKey}|${JSON.stringify(subject)}|${JSON.stringify(filter ?? null)}`;
  const lastAutoKeyRef = useRef<string>('');
  useEffect(() => {
    if (!dbKey || !subjectReady) return;
    if (lastAutoKeyRef.current === autoKey) return;
    lastAutoKeyRef.current = autoKey;
    abortAllRequests();
    if (isHugeAllPlayers) {
      setLoading(false);
      setHandsLoading(false);
      setHandsLoadingMore(false);
      setResult(null);
      setHandsItems([]);
      setHandsRawOffset(0);
      setHandsTotal(0);
      setHandsHasMore(false);
      return;
    }
    void runReportRef.current();
  }, [autoKey, dbKey, subjectReady, isHugeAllPlayers, abortAllRequests]);

  // Abort in-flight requests strictly on unmount
  useEffect(() => {
    return () => {
      abortAllRequests();
    };
  }, [abortAllRequests]);

  // Reset breakdownTab if mtt_entries is absent
  useEffect(() => {
    if (breakdownTab === 'mtt_entries' && !result?.mtt_entries) {
      setBreakdownTab('position');
    }
  }, [breakdownTab, result?.mtt_entries]);

  // Load saved `pots_report` template from sidebar
  useEffect(() => {
    if (!loadedPreset) return;
    const p = loadedPreset.params ?? {};
    const rawF = (p.filter as FilterSpec | null | undefined) ?? null;
    const f = stripGlobalFilterKeys(rawF);
    const parsedStasTags = Array.isArray(p.stas_tags)
      ? (p.stas_tags as string[])
          .map(normalizeStasTag)
          .filter((x): x is StasFilterTag => x !== null)
      : [];
    const presetFrom = utcSecToDateStr(f?.min_timestamp_utc);
    const presetTo = utcSecToDateStr(f?.max_timestamp_utc);
    const nextRange: DateRangeSpec =
      presetFrom || presetTo ? { mode: 'range', from: presetFrom, to: presetTo } : EMPTY_DATE_RANGE;
    setLocalDateRangeState(nextRange);
    setUiPref('pots_date_range', nextRange.mode === 'all' ? null : nextRange);
    setPositions(Array.isArray(f?.positions) ? (f.positions as Position[]) : []);
    setOnlyHoleCards(Boolean(f?.only_with_hole_cards));
    setStackBasis((p.stack_basis as PotReportStackBasis) || 'effective');
    setMinStack(p.min_stack_bb != null ? String(p.min_stack_bb) : '');
    setMaxStack(p.max_stack_bb != null ? String(p.max_stack_bb) : '');
    setStackEdgesText(
      Array.isArray(p.stack_edges_bb) && p.stack_edges_bb.length > 0
        ? (p.stack_edges_bb as number[]).join(', ')
        : DEFAULT_STACK_EDGES
    );
    setMinPot(p.min_pot_bb != null ? String(p.min_pot_bb) : '');
    setMaxPot(p.max_pot_bb != null ? String(p.max_pot_bb) : '');
    setPotEdgesText(
      Array.isArray(p.pot_edges_bb) && p.pot_edges_bb.length > 0
        ? (p.pot_edges_bb as number[]).join(', ')
        : DEFAULT_POT_EDGES
    );
    setNetScope((p.net_scope as NetThresholdScope) || 'whole_hand');
    setMinWon(p.min_won_bb != null ? String(p.min_won_bb) : '');
    setMinLost(p.min_lost_bb != null ? String(p.min_lost_bb) : '');
    setMinAbsNet(p.min_abs_net_bb != null ? String(p.min_abs_net_bb) : '');
    setMinInv(p.min_invested_bb != null ? String(p.min_invested_bb) : '');
    setMaxInv(p.max_invested_bb != null ? String(p.max_invested_bb) : '');
    setPotTypes(Array.isArray(p.pot_types) ? (p.pot_types as PotTypeFilter[]) : []);
    setFlopPlayers((p.flop_players as FlopPlayersFilter) || 'any');
    setAllinPreflop((p.allin_preflop as TriFilter) || 'any');
    setSawFlop((p.saw_flop as TriFilter) || 'any');
    setWentToSd((p.went_to_sd as TriFilter) || 'any');
    setVpipOnly(Boolean(p.vpip_only));
    setBustedOnly(Boolean(p.busted_only));
    setStasTags(parsedStasTags);
    setActiveQuick('custom');

    const reqPayload: PotsReportRequest = {
      subject,
      filter: f ? { ...(filter ?? {}), ...f } : filter,
      stack_basis: (p.stack_basis as PotReportStackBasis) || 'effective',
      min_stack_bb: (p.min_stack_bb as number | null) ?? null,
      max_stack_bb: (p.max_stack_bb as number | null) ?? null,
      stack_edges_bb: Array.isArray(p.stack_edges_bb) ? (p.stack_edges_bb as number[]) : undefined,
      min_pot_bb: (p.min_pot_bb as number | null) ?? null,
      max_pot_bb: (p.max_pot_bb as number | null) ?? null,
      pot_edges_bb: Array.isArray(p.pot_edges_bb) ? (p.pot_edges_bb as number[]) : undefined,
      net_scope: (p.net_scope as NetThresholdScope) || 'whole_hand',
      min_won_bb: (p.min_won_bb as number | null) ?? null,
      min_lost_bb: (p.min_lost_bb as number | null) ?? null,
      min_abs_net_bb: (p.min_abs_net_bb as number | null) ?? null,
      min_invested_bb: (p.min_invested_bb as number | null) ?? null,
      max_invested_bb: (p.max_invested_bb as number | null) ?? null,
      pot_types: Array.isArray(p.pot_types) ? (p.pot_types as PotTypeFilter[]) : [],
      flop_players: (p.flop_players as FlopPlayersFilter) || 'any',
      allin_preflop: (p.allin_preflop as TriFilter) || 'any',
      saw_flop: (p.saw_flop as TriFilter) || 'any',
      went_to_sd: (p.went_to_sd as TriFilter) || 'any',
      vpip_only: Boolean(p.vpip_only),
      busted_only: Boolean(p.busted_only),
      stas_tags: parsedStasTags,
      sections: ALL_SECTIONS,
      top_hands_limit: 0,
      max_bucket_sample_hands: 0,
    };
    onConsumedLoadedPreset?.();
    void runReportRef.current(reqPayload);
    onNotify('info', tr(`Применён шаблон «${loadedPreset.name}»`, `Loaded template "${loadedPreset.name}"`));
  }, [loadedPreset, onConsumedLoadedPreset, subject, filter, onNotify, tr]);

  const handleLocalDateChange = useCallback(
    (next: DateRangeSpec, runImmediately = true) => {
      const norm = normalizeDateRangeSpec(next);
      setLocalDateRangeState(norm);
      setUiPref('pots_date_range', norm.mode === 'all' ? null : norm);
      if (runImmediately) {
        const req = buildRequestPayload(undefined, norm);
        void runReportRef.current(req);
      }
    },
    [buildRequestPayload]
  );

  const resetAllFilters = () => {
    setLocalDateRangeState(EMPTY_DATE_RANGE);
    setUiPref('pots_date_range', null);
    setPositions([]);
    setStackBasis('effective');
    setMinStack('');
    setMaxStack('');
    setStackEdgesText(DEFAULT_STACK_EDGES);
    setMinPot('');
    setMaxPot('');
    setPotEdgesText(DEFAULT_POT_EDGES);
    setNetScope('whole_hand');
    setMinWon('');
    setMinLost('');
    setMinAbsNet('');
    setMinInv('');
    setMaxInv('');
    setPotTypes([]);
    setFlopPlayers('any');
    setAllinPreflop('any');
    setSawFlop('any');
    setWentToSd('any');
    setVpipOnly(false);
    setBustedOnly(false);
    setOnlyHoleCards(false);
    setStasTags([]);
    setActiveQuick('default');
    setHandsSort('won_desc');
    void runReport(
      {
        subject,
        filter,
        stack_edges_bb: parseEdgesInput(DEFAULT_STACK_EDGES),
        pot_edges_bb: parseEdgesInput(DEFAULT_POT_EDGES),
        sections: ALL_SECTIONS,
        top_hands_limit: 0,
        max_bucket_sample_hands: 0,
      },
      'won_desc'
    );
  };

  const applyQuickPreset = (id: string) => {
    if (id === 'default') {
      resetAllFilters();
      return;
    }
    setMinWon('');
    setMinLost('');
    setMinAbsNet('');
    setMinInv('');
    setMaxInv('');
    setPotTypes([]);
    setFlopPlayers('any');
    setAllinPreflop('any');
    setSawFlop('any');
    setWentToSd('any');
    setVpipOnly(false);
    setBustedOnly(false);
    setStasTags([]);
    setNetScope('whole_hand');
    setActiveQuick(id);

    const base = buildRequestPayload({
      min_won_bb: null,
      min_lost_bb: null,
      min_abs_net_bb: null,
      min_invested_bb: null,
      max_invested_bb: null,
      pot_types: [],
      flop_players: 'any',
      allin_preflop: 'any',
      saw_flop: 'any',
      went_to_sd: 'any',
      vpip_only: false,
      busted_only: false,
      stas_tags: [],
      net_scope: 'whole_hand',
    });

    switch (id) {
      case 'hm2_won20':
        setSawFlop('only');
        setAllinPreflop('exclude');
        setMinWon('20');
        setHandsSort('won_desc');
        void runReport({ ...base, saw_flop: 'only', allin_preflop: 'exclude', min_won_bb: 20 }, 'won_desc');
        return;
      case 'hm2_lost20':
        setSawFlop('only');
        setAllinPreflop('exclude');
        setMinLost('20');
        setHandsSort('lost_asc');
        void runReport({ ...base, saw_flop: 'only', allin_preflop: 'exclude', min_lost_bb: 20 }, 'lost_asc');
        return;
      case 'mw_flop':
        setSawFlop('only');
        setAllinPreflop('exclude');
        setFlopPlayers('multiway');
        void runReport({ ...base, saw_flop: 'only', allin_preflop: 'exclude', flop_players: 'multiway' });
        return;
      case '3bp':
        setPotTypes(['three_bet', 'four_bet_plus']);
        void runReport({ ...base, pot_types: ['three_bet', 'four_bet_plus'] });
        return;
      case 'allin_pf':
        setAllinPreflop('only');
        void runReport({ ...base, allin_preflop: 'only' });
        return;
      case 'net_2_13':
      case 'net_13_30':
      case 'net_gt_30':
      case 'way3_flop':
      case 'allin_pf_stas':
      case 'bust': {
        const tag: StasFilterTag = id === 'allin_pf_stas' ? 'allin_pf' : (id as StasFilterTag);
        setStasTags([tag]);
        void runReport({ ...base, stas_tags: [tag] });
        return;
      }
      default:
        void runReport(base);
    }
  };

  const handleBackfillTournaments = async () => {
    setBackfillingTournaments(true);
    try {
      const res = await api.backfillTournaments();
      onNotify(
        'good',
        tr(
          `Проиндексировано турниров: ${fmtInt(res.hands_tagged)} рук (${fmtInt(res.segments_written)} сегм.)`,
          `Backfilled tournament IDs: ${fmtInt(res.hands_tagged)} hands (${fmtInt(res.segments_written)} segs)`
        )
      );
      await runReport();
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось проиндексировать турниры', 'Failed to backfill tournament IDs')
      );
    } finally {
      setBackfillingTournaments(false);
    }
  };

  const handleOpenMttEntrySlice = (slice: MttEntrySlice) => {
    if (slice.sample_hand_uids.length === 0) return;
    onOpenHand(
      slice.sample_hand_uids[0],
      slice.sample_hand_uids,
      undefined,
      targetPlayerId,
      null,
      targetAliasId
    );
  };

  const handleSelectBucketRow = (tab: BreakdownTab, row: PotBucketRow, idx: number) => {
    if (loadingRef.current || tab === 'mtt_entries' || row.hands === 0 || !result) return;
    const key = `${tab}:${row.key}`;
    if (activeDrill?.key === key) {
      // Toggle off drill -> back to all matched hands
      setActiveDrill(null);
      const req = lastAppliedReqRef.current ?? buildRequestPayload();
      void fetchHandsPage(req, null, handsSort, 0, false);
      return;
    }

    let drill: PotBucketDrill;
    switch (tab) {
      case 'position':
        drill = { kind: 'position', position: row.label };
        break;
      case 'stack': {
        const b = edgeBoundsForIndex(result.stack_edges_bb, idx);
        drill = { kind: 'stack_bucket', min_bb: b.min_bb, max_bb: b.max_bb };
        break;
      }
      case 'pot': {
        const b = edgeBoundsForIndex(result.pot_edges_bb, idx);
        drill = { kind: 'pot_bucket', min_bb: b.min_bb, max_bb: b.max_bb };
        break;
      }
      case 'stas':
        drill = { kind: 'stas_tag', tag: normalizeStasTag(row.key) ?? (row.key as StasFilterTag) };
        break;
      case 'spot':
        drill = { kind: 'pot_type_row', key: row.key };
        break;
    }
    const nextDrill: ActiveDrill = { key, label: row.label, drill };
    setActiveDrill(nextDrill);
    const req = lastAppliedReqRef.current ?? buildRequestPayload();
    void fetchHandsPage(req, nextDrill, handsSort, 0, false);
  };

  const handleSelectTotalRow = () => {
    if (!result || result.summary.hands === 0 || loadingRef.current) return;
    const wasDrilled = activeDrill !== null;
    if (wasDrilled) {
      setActiveDrill(null);
    }
    if (wasDrilled || (handsItems.length === 0 && !handsLoading)) {
      const req = lastAppliedReqRef.current ?? buildRequestPayload();
      void fetchHandsPage(req, null, handsSort, 0, false);
    }
    handsCardRef.current?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
  };

  const handleToggleSortPair = (primary: PotHandsSort, reverse: PotHandsSort) => {
    if (loadingRef.current) return;
    const nextSort: PotHandsSort = handsSort === primary ? reverse : primary;
    setHandsSort(nextSort);
    const req = lastAppliedReqRef.current ?? buildRequestPayload();
    void fetchHandsPage(req, activeDrill, nextSort, 0, false);
  };

  const handleOpenHandWithPager = (clickedHand: PotTopHand) => {
    const reqBase = lastAppliedReqRef.current ?? buildRequestPayload();
    const subjLbl = result?.subject_label ?? subjectLabel;
    const allUids = handsItems.map((h) => h.hand_uid);
    const previews = handsItems.map((h) => topHandToPreview(h, subjLbl));
    const pager: HandListPager = {
      baseOffset: 0,
      nextOffset: handsRawOffset,
      totalCount: handsTotal,
      totalIsLowerBound: false,
      hasMore: handsHasMore,
      pageSize: HANDS_PAGE_SIZE,
      loadMore: async (nextOffset: number) => {
        const page = await api.queryPotsReportHands({
          ...reqBase,
          drill: activeDrill?.drill ?? null,
          sort: handsSort,
          offset: nextOffset,
          limit: HANDS_PAGE_SIZE,
        });
        return {
          uids: page.items.map((x) => x.hand_uid),
          previews: page.items.map((x) => topHandToPreview(x, subjLbl)),
          fetchedRawCount: page.items.length,
          totalCount: page.total_count,
          totalIsLowerBound: false,
          hasMore: page.has_more,
        };
      },
    };
    onOpenHand(clickedHand.hand_uid, allUids, previews, targetPlayerId, pager, targetAliasId);
  };

  const openSaveModal = (mode: 'run' | 'preset') => {
    setSaveModalMode(mode);
    setSaveName(
      mode === 'run'
        ? tr(`Банки и позиции · ${subjectLabel}`, `Pots & Positions · ${subjectLabel}`)
        : tr('Мой отчёт по банкам', 'My Pots Report')
    );
    setSaveFolder('');
    setSaveDesc('');
  };

  const handleConfirmSave = async (e: React.FormEvent) => {
    e.preventDefault();
    const nm = saveName.trim();
    if (!nm) return;
    saveAbortRef.current?.abort();
    const ac = new AbortController();
    saveAbortRef.current = ac;
    setSaving(true);
    try {
      if (saveModalMode === 'run') {
        const req = buildRequestPayload({
          sections: { ...ALL_SECTIONS, top_hands: true },
          top_hands_limit: 200,
          max_bucket_sample_hands: 60,
          save: true,
          title: nm,
          folder: saveFolder.trim(),
        });
        const res = await api.computePotsReport(req, ac.signal);
        if (ac.signal.aborted) return;
        if (res.saved_run_id != null) {
          onSavedRun?.(res.saved_run_id);
        }
        onNotify('good', tr(`Отчёт «${nm}» сохранён`, `Report "${nm}" saved`));
      } else if (saveModalMode === 'preset') {
        const req = buildRequestPayload();
        const { subject: _subj, filter: fullFilter, ...restParams } = req;
        const templateParams = {
          ...restParams,
          filter: stripGlobalFilterKeys(fullFilter),
        };
        await api.saveResearchPreset({
          name: nm,
          kind: 'pots_report',
          script_path: '',
          params: templateParams as unknown as Record<string, unknown>,
          description: saveDesc.trim(),
          folder: saveFolder.trim(),
        });
        if (ac.signal.aborted) return;
        onSavedPreset?.();
        onNotify(
          'good',
          tr(
            `Шаблон «${nm}» сохранён (доступен во всех базах)`,
            `Template "${nm}" saved (shared across all DBs)`
          )
        );
      }
      setSaveModalMode(null);
    } catch (err: unknown) {
      if (ac.signal.aborted) return;
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Ошибка сохранения', 'Save failed')
      );
    } finally {
      if (saveAbortRef.current === ac) {
        saveAbortRef.current = null;
        setSaving(false);
      }
    }
  };

  const activeFilterCount = useMemo(() => {
    let n = 0;
    if (isDateRangeActive(localDateRange)) n++;
    if (positions.length > 0) n++;
    if (minStack || maxStack) n++;
    if (minPot || maxPot) n++;
    if (minWon || minLost || minAbsNet) n++;
    if (minInv || maxInv) n++;
    if (potTypes.length > 0) n++;
    if (flopPlayers !== 'any') n++;
    if (allinPreflop !== 'any') n++;
    if (sawFlop !== 'any') n++;
    if (wentToSd !== 'any') n++;
    if (vpipOnly) n++;
    if (bustedOnly) n++;
    if (onlyHoleCards) n++;
    if (stasTags.length > 0) n++;
    return n;
  }, [
    localDateRange,
    positions,
    minStack,
    maxStack,
    minPot,
    maxPot,
    minWon,
    minLost,
    minAbsNet,
    minInv,
    maxInv,
    potTypes,
    flopPlayers,
    allinPreflop,
    sawFlop,
    wentToSd,
    vpipOnly,
    bustedOnly,
    onlyHoleCards,
    stasTags,
  ]);

  const activeRows: PotBucketRow[] = useMemo(() => {
    if (!result) return [];
    switch (breakdownTab) {
      case 'position':
        return result.by_position;
      case 'stack':
        return result.by_stack;
      case 'pot':
        return result.by_pot_size;
      case 'stas':
        return result.by_stas_filters;
      case 'spot':
        return result.by_pot_type;
      case 'mtt_entries':
        return [];
    }
  }, [result, breakdownTab]);

  const maxAbsBb100 = useMemo(
    () => Math.max(1, ...activeRows.map((r) => Math.abs(r.bb_per_100 ?? 0))),
    [activeRows]
  );

  const folderChoices = saveModalMode === 'preset' ? presetFolders : runFolders;

  return (
    <div className="pots-scroll-root">
      <div className="pots-stack">
        {/* 1. Compact Header & Quick Filters Card */}
        <div className="pd-panel pots-header-card">
          <div className="pots-top-bar">
            <div className="pots-title-group">
              <Layers size={15} style={{ color: 'var(--accent)', flex: 'none' }} />
              <span className="pots-title">{tr('Банки, позиции и стеки', 'Pots, Positions & Stacks')}</span>
              <span className="pd-badge" style={{ fontSize: 11 }}>{subjectLabel}</span>
              {result ? (
                <span className="faint" style={{ fontSize: 11.5, whiteSpace: 'nowrap' }}>
                  {fmtInt(result.matched_hands)} {tr('рук', 'hands')} · {result.eval_ms.toFixed(0)} {tr('мс', 'ms')}
                </span>
              ) : null}
            </div>

            <div className="pots-actions-group">
              <button
                type="button"
                className={`pd-btn xs ${configOpen ? 'active' : ''}`}
                onClick={() => setConfigOpen((v) => !v)}
              >
                <SlidersHorizontal size={12} />
                {tr('Фильтры', 'Filters')}
                {activeFilterCount > 0 ? (
                  <span className="pd-badge" style={{ marginLeft: 3, fontSize: 10 }}>{activeFilterCount}</span>
                ) : null}
                {configOpen ? <ChevronUp size={12} /> : <ChevronDown size={12} />}
              </button>
              <button
                type="button"
                className="pd-btn xs gold"
                disabled={loading}
                onClick={() => void runReport(undefined, undefined, true)}
              >
                <Play size={12} />
                {loading ? tr('Считаю…', 'Running…') : tr('Обновить', 'Run')}
              </button>
              {loading ? (
                <button
                  type="button"
                  className="pd-btn xs"
                  onClick={() => {
                    abortAllRequests();
                    setLoading(false);
                  }}
                  title={tr('Отменить расчёт отчёта', 'Cancel report calculation')}
                >
                  <X size={12} />
                  {tr('Отмена', 'Cancel')}
                </button>
              ) : null}
              <button
                type="button"
                className="pd-btn xs"
                disabled={loading || !result}
                onClick={() => openSaveModal('run')}
                title={tr('Сохранить отчёт в папку текущей базы', 'Save report to a folder in this DB')}
              >
                <Save size={12} />
                {tr('Сохранить', 'Save')}
              </button>
              <button
                type="button"
                className="pd-btn xs"
                disabled={loading}
                onClick={() => openSaveModal('preset')}
                title={tr('Сохранить настройки как общий шаблон для всех баз', 'Save settings as a shared template across all DBs')}
              >
                <BookmarkPlus size={12} />
                {tr('Шаблон', 'Template')}
              </button>
              {activeFilterCount > 0 || activeQuick !== 'default' ? (
                <button
                  type="button"
                  className="pd-btn xs ghost"
                  disabled={loading}
                  onClick={() => resetAllFilters()}
                  title={tr('Сбросить фильтры отчёта', 'Reset filters')}
                  aria-label={tr('Сбросить фильтры', 'Reset filters')}
                >
                  <RotateCcw size={12} />
                </button>
              ) : null}
            </div>
          </div>

          {/* Compact Quick Filters Row 1: HM2 Classics */}
          <div className="pots-quick-row">
            <span className="pots-quick-label">{tr('Быстрые:', 'Quick:')}</span>
            {[
              { id: 'default', label: tr('Все раздачи', 'All Hands') },
              { id: 'hm2_won20', label: tr('Выиграл ≥20 bb', 'Won ≥20 bb') },
              { id: 'hm2_lost20', label: tr('Проиграл ≥20 bb', 'Lost ≥20 bb') },
              { id: '3bp', label: tr('3-Bet+ банки', '3-Bet+ Pots') },
              { id: 'mw_flop', label: tr('Мультивей 3+', 'Multiway 3+') },
            ].map((p) => (
              <button
                key={p.id}
                type="button"
                className={`pd-btn xs ${activeQuick === p.id ? 'active' : ''}`}
                disabled={loading}
                onClick={() => applyQuickPreset(p.id)}
              >
                {p.label}
              </button>
            ))}
          </div>

          {/* Compact Quick Filters Row 2: Canonical «Фильтры банков» */}
          <div className="pots-quick-row">
            <span className="pots-quick-label">{tr('Фильтры банков:', 'Pot filters:')}</span>
            {[
              {
                id: 'net_2_13',
                label: tr('2–13 bb (флоп)', '2–13 bb (Flop)'),
                title: tr(
                  'Выиграл или проиграл 2–13 bb на постфлопе (Preflop All-in = False)',
                  'Won or lost 2–13 bb postflop (Preflop All-in = False)'
                ),
              },
              {
                id: 'net_13_30',
                label: tr('13–30 bb (флоп)', '13–30 bb (Flop)'),
                title: tr(
                  'Выиграл или проиграл 13–30 bb на постфлопе (Preflop All-in = False)',
                  'Won or lost 13–30 bb postflop (Preflop All-in = False)'
                ),
              },
              {
                id: 'net_gt_30',
                label: tr('> 30 bb', '> 30 bb'),
                title: tr(
                  'Выиграл или проиграл > 30 bb (Preflop All-in = False)',
                  'Won or lost > 30 bb (Preflop All-in = False)'
                ),
              },
              {
                id: 'way3_flop',
                label: tr('3-way флоп', '3-way Flop'),
                title: tr(
                  '3 игрока на флопе (Preflop All-in = False)',
                  '3 players on flop (Preflop All-in = False)'
                ),
              },
              {
                id: 'allin_pf_stas',
                label: tr('Олл-ин префлоп', 'All-in Preflop'),
                title: tr(
                  'Префлоп олл-ин без постфлоп-игры',
                  'Preflop all-in without postflop play'
                ),
              },
              {
                id: 'bust',
                label: tr('Вылет (MTT)', 'Bust (MTT)'),
                title: tr('Раздачи с вылетом из турнира (стек стал 0)', 'Tournament bust-out hands (stack hit 0)'),
              },
            ]
              .filter(
                (s) =>
                  !(
                    (Boolean(result?.summary.is_cash) ||
                      (filter?.game_formats?.length === 1 && filter.game_formats[0] === 'cash')) &&
                    s.id === 'bust'
                  ),
              )
              .map((s) => (
              <button
                key={s.id}
                type="button"
                className={`pd-btn xs ${activeQuick === s.id ? 'active' : ''}`}
                disabled={loading}
                title={s.title}
                onClick={() => applyQuickPreset(s.id)}
              >
                {s.label}
              </button>
            ))}
          </div>

          {/* Expandable Deep Customization Panel (clean 3-column CSS Grid, zero overlap!) */}
          {configOpen ? (
            <div className="pots-config-grid">
              <div className="pots-cfg-card">
                <div className="pots-cfg-title">{tr('Даты и позиции', 'Dates & Positions')}</div>
                <DateRangeControl
                  compact
                  value={localDateRange}
                  onChange={(next) => {
                    handleLocalDateChange(next, false);
                    setActiveQuick('custom');
                  }}
                />
                <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap', marginTop: 6 }}>
                  {ALL_POSITIONS.map((pos) => (
                    <button
                      key={pos}
                      type="button"
                      className={`pd-btn xs ${positions.includes(pos) ? 'active' : ''}`}
                      onClick={() => {
                        setPositions((prev) =>
                          prev.includes(pos) ? prev.filter((p) => p !== pos) : [...prev, pos]
                        );
                        setActiveQuick('custom');
                      }}
                    >
                      {pos}
                    </button>
                  ))}
                </div>
              </div>

              <div className="pots-cfg-card">
                <div className="pots-cfg-title">{tr('Стек и банк (bb)', 'Stack & Pot Size (bb)')}</div>
                <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', alignItems: 'center' }}>
                  <PdSelect
                    size="sm"
                    ariaLabel={tr('Базис стека', 'Stack basis')}
                    value={stackBasis}
                    options={[
                      { value: 'effective', label: tr('Эфф. стек', 'Eff Stack') },
                      { value: 'own', label: tr('Свой стек', 'Own Stack') },
                    ]}
                    onChange={(v) => {
                      setStackBasis(v as PotReportStackBasis);
                      setActiveQuick('custom');
                    }}
                  />
                  <input
                    className="pd-input xs"
                    style={{ width: 62 }}
                    placeholder={tr('от', 'min')}
                    value={minStack}
                    onChange={(e) => {
                      setMinStack(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                  <span className="faint">–</span>
                  <input
                    className="pd-input xs"
                    style={{ width: 62 }}
                    placeholder={tr('до', 'max')}
                    value={maxStack}
                    onChange={(e) => {
                      setMaxStack(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                </div>
                <label className="pots-field-col" style={{ marginTop: 4 }}>
                  <span>{tr('Границы бакетов стека (bb)', 'Stack bucket edges (bb)')}</span>
                  <input
                    className="pd-input xs"
                    value={stackEdgesText}
                    onChange={(e) => {
                      setStackEdgesText(e.target.value);
                      setActiveQuick('custom');
                    }}
                    placeholder="15, 30, 50, 80, 120"
                  />
                </label>
                <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', alignItems: 'center', marginTop: 4 }}>
                  <span className="faint" style={{ fontSize: 11 }}>{tr('Банк:', 'Pot:')}</span>
                  <input
                    className="pd-input xs"
                    style={{ width: 58 }}
                    placeholder={tr('от', 'min')}
                    value={minPot}
                    onChange={(e) => {
                      setMinPot(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                  <span className="faint">–</span>
                  <input
                    className="pd-input xs"
                    style={{ width: 58 }}
                    placeholder={tr('до', 'max')}
                    value={maxPot}
                    onChange={(e) => {
                      setMaxPot(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                  <span className="faint" style={{ fontSize: 11 }}>{tr('Влож.:', 'Inv:')}</span>
                  <input
                    className="pd-input xs"
                    style={{ width: 54 }}
                    placeholder={tr('от', 'min')}
                    value={minInv}
                    onChange={(e) => {
                      setMinInv(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                  <span className="faint">–</span>
                  <input
                    className="pd-input xs"
                    style={{ width: 54 }}
                    placeholder={tr('до', 'max')}
                    value={maxInv}
                    onChange={(e) => {
                      setMaxInv(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                </div>
                <label className="pots-field-col" style={{ marginTop: 4 }}>
                  <span>{tr('Границы бакетов банка (bb)', 'Pot bucket edges (bb)')}</span>
                  <input
                    className="pd-input xs"
                    value={potEdgesText}
                    onChange={(e) => {
                      setPotEdgesText(e.target.value);
                      setActiveQuick('custom');
                    }}
                    placeholder="10, 25, 50, 100"
                  />
                </label>
              </div>

              <div className="pots-cfg-card">
                <div className="pots-cfg-title">{tr('Порог ±bb и споты', '±bb Threshold & Spots')}</div>
                <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', alignItems: 'center' }}>
                  <input
                    className="pd-input xs"
                    style={{ width: 82 }}
                    placeholder={tr('Выигр ≥bb', 'Won ≥bb')}
                    value={minWon}
                    onChange={(e) => {
                      setMinWon(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                  <input
                    className="pd-input xs"
                    style={{ width: 84 }}
                    placeholder={tr('Проигр ≥bb', 'Lost ≥bb')}
                    value={minLost}
                    onChange={(e) => {
                      setMinLost(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                  <input
                    className="pd-input xs"
                    style={{ width: 78 }}
                    placeholder="|Net| ≥bb"
                    value={minAbsNet}
                    onChange={(e) => {
                      setMinAbsNet(e.target.value);
                      setActiveQuick('custom');
                    }}
                  />
                  <PdSelect
                    size="sm"
                    ariaLabel={tr('Базис порога', 'Threshold scope')}
                    value={netScope}
                    options={[
                      { value: 'whole_hand', label: tr('Вся раздача', 'Whole Hand') },
                      { value: 'postflop', label: tr('С флопа', 'From Flop') },
                    ]}
                    onChange={(v) => {
                      setNetScope(v as NetThresholdScope);
                      setActiveQuick('custom');
                    }}
                  />
                </div>
                <div style={{ display: 'flex', gap: 5, flexWrap: 'wrap', marginTop: 5 }}>
                  <PdSelect
                    size="sm"
                    ariaLabel={tr('Игроки на флопе', 'Players on flop')}
                    value={flopPlayers}
                    options={[
                      { value: 'any', label: tr('Флоп: любые', 'Flop: Any') },
                      { value: 'hu', label: 'HU (2)' },
                      { value: 'three_way', label: '3-way (3)' },
                      { value: 'multiway', label: 'Multiway (3+)' },
                    ]}
                    onChange={(v) => {
                      setFlopPlayers(v as FlopPlayersFilter);
                      setActiveQuick('custom');
                    }}
                  />
                  <PdSelect
                    size="sm"
                    ariaLabel={tr('Флоп', 'Saw flop')}
                    value={sawFlop}
                    options={[
                      { value: 'any', label: tr('Флоп: все', 'Flop: All') },
                      { value: 'only', label: tr('С флопом', 'Saw Flop') },
                      { value: 'exclude', label: tr('Без флопа', 'No Flop') },
                    ]}
                    onChange={(v) => {
                      setSawFlop(v as TriFilter);
                      setActiveQuick('custom');
                    }}
                  />
                  <PdSelect
                    size="sm"
                    ariaLabel={tr('All-in PF', 'All-in PF')}
                    value={allinPreflop}
                    options={[
                      { value: 'any', label: tr('AI PF: все', 'AI PF: All') },
                      { value: 'only', label: tr('Только AI PF', 'AI PF Only') },
                      { value: 'exclude', label: tr('Без AI PF', 'No AI PF') },
                    ]}
                    onChange={(v) => {
                      setAllinPreflop(v as TriFilter);
                      setActiveQuick('custom');
                    }}
                  />
                  <PdSelect
                    size="sm"
                    ariaLabel={tr('Шоудаун', 'Showdown')}
                    value={wentToSd}
                    options={[
                      { value: 'any', label: tr('SD: все', 'SD: All') },
                      { value: 'only', label: tr('Только SD', 'SD Only') },
                      { value: 'exclude', label: tr('Без SD', 'No SD') },
                    ]}
                    onChange={(v) => {
                      setWentToSd(v as TriFilter);
                      setActiveQuick('custom');
                    }}
                  />
                </div>
                <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap', marginTop: 5 }}>
                  {(
                    [
                      ['srp', 'SRP'],
                      ['three_bet', '3-Bet'],
                      ['four_bet_plus', '4-Bet+'],
                      ['bvb', 'BvB'],
                      ['limped', tr('Лимп', 'Limped')],
                    ] as const
                  ).map(([k, lbl]) => (
                    <button
                      key={k}
                      type="button"
                      className={`pd-btn xs ${potTypes.includes(k) ? 'active' : ''}`}
                      onClick={() => {
                        setPotTypes((prev) =>
                          prev.includes(k) ? prev.filter((x) => x !== k) : [...prev, k]
                        );
                        setActiveQuick('custom');
                      }}
                    >
                      {lbl}
                    </button>
                  ))}
                  <label className="pots-chk" style={{ marginLeft: 4 }}>
                    <input
                      type="checkbox"
                      checked={vpipOnly}
                      onChange={(e) => {
                        setVpipOnly(e.target.checked);
                        setActiveQuick('custom');
                      }}
                    />
                    VPIP
                  </label>
                  {Boolean(result?.summary.is_cash) ||
                  (filter?.game_formats?.length === 1 && filter.game_formats[0] === 'cash') ? null : (
                    <label className="pots-chk">
                      <input
                        type="checkbox"
                        checked={bustedOnly}
                        onChange={(e) => {
                          setBustedOnly(e.target.checked);
                          setActiveQuick('custom');
                        }}
                      />
                      {tr('Вылет', 'Bust')}
                    </label>
                  )}
                  <label className="pots-chk">
                    <input
                      type="checkbox"
                      checked={onlyHoleCards}
                      onChange={(e) => {
                        setOnlyHoleCards(e.target.checked);
                        setActiveQuick('custom');
                      }}
                    />
                    {tr('С картами', 'Cards')}
                  </label>
                </div>
              </div>
            </div>
          ) : null}
        </div>

        {/* Compact loading state before first result arrives */}
        {loading && !result ? (
          <div
            className="pd-panel"
            role="status"
            style={{
              padding: 18,
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'center',
              gap: 10,
            }}
          >
            <span className="pop-eval-dot" />
            <span className="dim" style={{ fontSize: 12.5 }}>
              {tr('Считаем отчёт по банкам, позициям и стекам…', 'Computing pots, positions & stacks report…')}
            </span>
          </div>
        ) : null}

        {/* Guard banner on huge All-Players DB before first manual run */}
        {!result && !loading && isHugeAllPlayers ? (
          <div className="pd-panel" style={{ padding: 20, textAlign: 'center', display: 'grid', gap: 10, justifyItems: 'center' }}>
            <div style={{ fontWeight: 600 }}>
              {tr(
                `В базе ${fmtInt(totalHands)} раздач и выбрано «Вся база»`,
                `Database has ${fmtInt(totalHands)} hands and "All Hands" is selected`
              )}
            </div>
            <div className="dim" style={{ fontSize: 12.5, maxWidth: 520 }}>
              {tr(
                'Выберите игрока/алиас или задайте фильтры и нажмите «Обновить», чтобы построить отчёт.',
                'Select a player/alias or set filters and click Run to build the report.'
              )}
            </div>
            <button type="button" className="pd-btn gold" onClick={() => void runReport()}>
              <Play size={13} />
              {tr('Построить отчёт по всей базе', 'Run Full-Field Report')}
            </button>
          </div>
        ) : null}

        {error ? (
          <div className="pd-panel" style={{ padding: 12, color: 'var(--bad)', fontSize: 12.5 }}>
            {error}
          </div>
        ) : null}

        {/* 2. Single Clean Tabbed Breakdown Table (switch dimension cleanly, click row to filter hands below!) */}
        {result ? (
          <div className="pd-panel pots-section-card">
            <div className="pots-section-head">
              <div className="pd-seg" role="tablist" aria-label={tr('Срез отчёта', 'Report breakdown')}>
                {(
                  [
                    ['position', tr('Позиции', 'Positions')],
                    ['stack', tr('Стеки', 'Stacks')],
                    ['pot', tr('Размер банка', 'Pot Size')],
                    ['stas', tr('Фильтры банков', 'Pot Filters')],
                    ['spot', tr('Типы банков', 'Pot Types')],
                    ...(result.mtt_entries
                      ? ([['mtt_entries', tr('MTT входы', 'MTT Entries')]] as const)
                      : []),
                  ] as ReadonlyArray<readonly [BreakdownTab, string]>
                ).map(([id, lbl]) => (
                  <button
                    key={id}
                    type="button"
                    role="tab"
                    aria-selected={breakdownTab === id}
                    aria-pressed={breakdownTab === id}
                    onClick={() => setBreakdownTab(id)}
                  >
                    {lbl}
                  </button>
                ))}
              </div>
              {result.mtt_entries && !result.mtt_entries.needs_backfill && breakdownTab !== 'mtt_entries' ? (
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 10, fontSize: 11.5 }}>
                  <span className="dim">
                    {tr('Реентри:', 'Re-entry:')}{' '}
                    <b style={{ color: 'var(--text)' }}>
                      {result.mtt_entries.unique_tournaments === 0 && result.mtt_entries.total_entries > 0
                        ? `${fmtInt(result.mtt_entries.total_reentries)}/${fmtInt(result.mtt_entries.total_entries)}`
                        : fmtNum(result.mtt_entries.reentry_tourney_pct, 1, '%')}
                    </b>
                  </span>
                  <span className="dim">
                    {tr('Лейтрег:', 'Late reg:')}{' '}
                    <b style={{ color: 'var(--text)' }}>
                      {fmtNum(result.mtt_entries.all_entries.late_reg_pct, 1, '%')}
                    </b>
                  </span>
                </div>
              ) : (
                <span className="faint" style={{ fontSize: 11.5 }}>
                  {breakdownTab === 'mtt_entries'
                    ? tr('Клик по строке откроет раздачи входа в реплеере', 'Click a row to inspect entry hands in Replayer')
                    : tr('Клик по строке отфильтрует список раздач ниже', 'Click any row to filter hands below')}
                </span>
              )}
            </div>

            {breakdownTab === 'mtt_entries' && result.mtt_entries ? (
              (() => {
                const mtt = result.mtt_entries;
                if (mtt.needs_backfill) {
                  return (
                    <div
                      style={{
                        padding: '14px 16px',
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: 12,
                        flexWrap: 'wrap',
                      }}
                    >
                      <div style={{ display: 'grid', gap: 3 }}>
                        <b style={{ fontSize: 13 }}>
                          {tr('Требуется индексация ID турниров', 'Tournament ID indexing required')}
                        </b>
                        <span className="dim" style={{ fontSize: 12 }}>
                          {tr(
                            `В ${fmtInt(mtt.missing_tournament_id_hands)} MTT-раздачах этой базы ещё не проставлен tournament_id — проиндексируйте сегменты один раз, чтобы считать реентри и лейтрег.`,
                            `${fmtInt(mtt.missing_tournament_id_hands)} MTT hands are missing tournament_id — index segments once to unlock re-entry & late-reg analytics.`
                          )}
                        </span>
                      </div>
                      <button
                        type="button"
                        className="pd-btn sm gold"
                        disabled={backfillingTournaments}
                        onClick={() => void handleBackfillTournaments()}
                      >
                        {backfillingTournaments
                          ? tr('Индексирую…', 'Indexing…')
                          : tr('Индексировать турниры', 'Index Tournaments')}
                      </button>
                    </div>
                  );
                }

                const entryRows: Array<{ key: string; label: string; slice: MttEntrySlice }> = [
                  {
                    key: 'initial',
                    label: tr('Первый вход', 'Initial Entry'),
                    slice: mtt.initial_entries,
                  },
                  {
                    key: 'reentries',
                    label: tr('Реентри', 'Re-entries'),
                    slice: mtt.reentries,
                  },
                ];

                const renderMttEntryCells = (slice: MttEntrySlice) => {
                  const handsCnt = slice.hands ?? 0;
                  return (
                    <>
                      <td className="num">{fmtInt(slice.n)}</td>
                      <td className="num">{fmtInt(handsCnt)}</td>
                      <td className="num" style={{ color: toneColor(handsCnt > 0 ? slice.bb_per_100 : null), fontWeight: 600 }}>
                        {handsCnt > 0 ? fmtSigned(slice.bb_per_100, 1) : '--'}
                      </td>
                      <td className="num" style={{ color: toneColor(handsCnt > 0 ? slice.ev_bb_per_100 : null) }}>
                        {handsCnt > 0 ? fmtSigned(slice.ev_bb_per_100, 1) : '--'}
                      </td>
                      <td className="num" style={{ color: toneColor(handsCnt > 0 ? slice.nsd_bb_per_100 : null) }}>
                        {handsCnt > 0 ? fmtSigned(slice.nsd_bb_per_100, 1) : '--'}
                      </td>
                      <td className="num" style={{ fontWeight: 600 }}>
                        {fmtNum(slice.mean_start_stack_bb, 1)}
                      </td>
                      <td className="num">
                        {slice.late_reg_pct != null
                          ? `${slice.late_reg_pct.toFixed(1)}% (${fmtInt(slice.late_reg_count)})`
                          : '--'}
                      </td>
                    </>
                  );
                };

                return (
                  <>
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        flexWrap: 'wrap',
                        gap: '8px 16px',
                        padding: '8px 12px',
                        borderBottom: '1px solid var(--line)',
                        fontSize: 12,
                      }}
                    >
                      <span className="dim">
                        {tr('Турниров с реентри:', 'Tourneys w/ re-entry:')}{' '}
                        <b style={{ color: 'var(--text)' }}>{fmtNum(mtt.reentry_tourney_pct, 1, '%')}</b>{' '}
                        <span className="faint">
                          ({fmtInt(mtt.tournaments_with_reentry)} / {fmtInt(mtt.unique_tournaments)})
                        </span>
                      </span>
                      <span className="dim">
                        {tr('Реентри / 100 турн.:', 'Re-entries / 100 tourneys:')}{' '}
                        <b style={{ color: 'var(--text)' }}>{fmtNum(mtt.reentry_rate_pct, 1)}</b>{' '}
                        <span className="faint">({fmtInt(mtt.total_reentries)})</span>
                      </span>
                      <span className="dim">
                        {tr('Ср. входов:', 'Avg bullets:')}{' '}
                        <b style={{ color: 'var(--text)' }}>{fmtNum(mtt.avg_bullets, 2)}</b>{' '}
                        <span className="faint">({fmtInt(mtt.total_entries)})</span>
                      </span>
                      <span className="dim">
                        {tr('Continuity:', 'Continuity:')}{' '}
                        <b style={{ color: 'var(--text)' }}>{fmtNum(mtt.continuity_pct, 1, '%')}</b>
                      </span>
                    </div>
                    <div className="pots-table-wrap">
                      <table className={`pots-table ${loading ? 'pots-table-loading' : ''}`}>
                        <thead>
                          <tr>
                            <th>{tr('Тип входа', 'Entry Type')}</th>
                            <th className="num">{tr('Входы', 'Entries')}</th>
                            <th className="num">{tr('Руки', 'Hands')}</th>
                            <th className="num">bb/100</th>
                            <th className="num">EV bb/100</th>
                            <th className="num">Non-SD bb/100</th>
                            <th className="num">{tr('Ср. стек (bb)', 'Avg Stack (bb)')}</th>
                            <th className="num">
                              {tr(
                                `Лейтрег <${mtt.late_reg_threshold_bb}bb`,
                                `Late Reg <${mtt.late_reg_threshold_bb}bb`
                              )}
                            </th>
                          </tr>
                        </thead>
                        <tbody>
                          {entryRows.map(({ key, label, slice }) => {
                            const clickable = slice.sample_hand_uids.length > 0;
                            return (
                              <tr
                                key={key}
                                className={clickable ? 'pots-row-click' : 'pots-row-empty'}
                                onClick={() => clickable && handleOpenMttEntrySlice(slice)}
                              >
                                <td style={{ fontWeight: 600, whiteSpace: 'nowrap' }}>{label}</td>
                                {renderMttEntryCells(slice)}
                              </tr>
                            );
                          })}
                        </tbody>
                        <tfoot>
                          <tr
                            className={`pots-total-row ${mtt.all_entries.sample_hand_uids.length > 0 ? 'pots-row-click' : ''}`}
                            onClick={() => mtt.all_entries.sample_hand_uids.length > 0 && handleOpenMttEntrySlice(mtt.all_entries)}
                          >
                            <td style={{ whiteSpace: 'nowrap' }}>{tr('Итого', 'Total')}</td>
                            {renderMttEntryCells(mtt.all_entries)}
                          </tr>
                        </tfoot>
                      </table>
                    </div>
                  </>
                );
              })()
            ) : (
            (() => {
              const showCashCol = Boolean(result.summary.is_cash);
              const emptyColSpan = showCashCol ? 9 : 8;
              const renderBucketCells = (r: PotBucketRow, isTotal = false) => {
                const nsd100 = nsdBb100(r);
                return (
                  <>
                    <td className="num">{fmtInt(r.hands)}</td>
                    {showCashCol ? (
                      <td className="num" style={{ color: toneColor(r.hands > 0 ? r.net_money : null), fontWeight: 600 }}>
                        {r.hands > 0 ? fmtBucketNetMoney(r) : '--'}
                      </td>
                    ) : null}
                    <td className="num" style={{ color: toneColor(r.bb_per_100), fontWeight: isTotal ? 700 : 600 }}>
                      {fmtSigned(r.bb_per_100, 1)}
                    </td>
                    <td className="num" style={{ color: toneColor(r.ev_bb_per_100) }}>
                      {fmtSigned(r.ev_bb_per_100, 1)}
                    </td>
                    <td className="num" style={{ color: toneColor(nsd100) }}>
                      {fmtSigned(nsd100, 1)}
                    </td>
                    <td className="num">{fmtNum(r.mean_pot_bb, 1)}</td>
                    <td className="num">{fmtNum(r.mean_invested_bb, 1)}</td>
                    <td className="num">{fmtNum(r.win_pct, 1, '%')}</td>
                  </>
                );
              };
              return (
              <div className="pots-table-wrap">
                <table className={`pots-table ${loading ? 'pots-table-loading' : ''}`}>
                  <thead>
                    <tr>
                      <th>{tr('Группа', 'Group')}</th>
                      <th className="num">{tr('Руки', 'Hands')}</th>
                      {showCashCol ? <th className="num">Net $</th> : null}
                      <th className="num">bb/100</th>
                      <th className="num">EV bb/100</th>
                      <th className="num">Non-SD bb/100</th>
                      <th className="num">{tr('Ср. банк', 'Avg Pot')}</th>
                      <th className="num">{tr('Ср. влож.', 'Avg Inv')}</th>
                      <th className="num">Win %</th>
                    </tr>
                  </thead>
                  <tbody>
                    {activeRows.length === 0 ? (
                      <tr>
                        <td colSpan={emptyColSpan} className="faint" style={{ textAlign: 'center', padding: 14 }}>
                          {tr('Нет данных под выбранные фильтры', 'No hands matching filters')}
                        </td>
                      </tr>
                    ) : (
                      activeRows.map((r, idx) => {
                        const rowKey = `${breakdownTab}:${r.key}`;
                        const isSelected = activeDrill?.key === rowKey;
                        const wr = r.bb_per_100 ?? 0;
                        const barW = r.hands > 0 ? Math.min(44, (Math.abs(wr) / maxAbsBb100) * 44) : 0;
                        return (
                          <tr
                            key={r.key}
                            className={`${r.hands > 0 ? 'pots-row-click' : 'pots-row-empty'} ${isSelected ? 'pots-row-active' : ''}`}
                            onClick={() => handleSelectBucketRow(breakdownTab, r, idx)}
                          >
                            <td style={{ fontWeight: 600, whiteSpace: 'nowrap' }}>
                              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                                <span>{r.label}</span>
                                {r.hands > 0 ? (
                                  <span
                                    className="pots-mini-bar"
                                    style={{
                                      width: `${Math.max(4, barW)}px`,
                                      background: wr >= 0 ? 'var(--good)' : 'var(--bad)',
                                    }}
                                  />
                                ) : null}
                              </div>
                            </td>
                            {renderBucketCells(r, false)}
                          </tr>
                        );
                      })
                    )}
                  </tbody>
                  {activeRows.length > 0 ? (
                    <tfoot>
                      <tr
                        className={`pots-total-row ${result.summary.hands > 0 ? 'pots-row-click' : 'pots-row-empty'} ${
                          activeDrill === null && result.summary.hands > 0 ? 'pots-row-active' : ''
                        }`}
                        onClick={handleSelectTotalRow}
                        title={
                          result.summary.hands > 0
                            ? tr('Показать все раздачи (Итого по всем группам)', 'Show all matched hands (Total across all groups)')
                            : undefined
                        }
                      >
                        <td style={{ whiteSpace: 'nowrap' }}>{tr('Итого', 'Total')}</td>
                        {renderBucketCells(result.summary, true)}
                      </tr>
                    </tfoot>
                  ) : null}
                </table>
              </div>
              );
            })()
            )}
          </div>
        ) : null}

        {/* 3. Full Uncapped Paginated Hands Table (ALL matching hands, zero 50-hand truncation!) */}
        {result ? (
          <div ref={handsCardRef} className="pd-panel pots-section-card">
            <div className="pots-section-head">
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <b style={{ fontSize: 13 }}>{tr('Раздачи', 'Hands')}</b>
                <span className="pd-badge" style={{ fontSize: 11 }}>{loading ? '…' : fmtInt(handsTotal)}</span>
                {activeDrill ? (
                  <button
                    type="button"
                    className="pd-btn xs active"
                    onClick={() => {
                      setActiveDrill(null);
                      const req = lastAppliedReqRef.current ?? buildRequestPayload();
                      void fetchHandsPage(req, null, handsSort, 0, false);
                    }}
                    title={tr('Сбросить выбранный срез', 'Clear selected slice')}
                  >
                    {activeDrill.label}
                    <X size={11} />
                  </button>
                ) : result.summary.hands > 0 ? (
                  <span className="pd-badge" style={{ fontSize: 10.5 }}>
                    {breakdownTab === 'position'
                      ? tr('Итого · все позиции', 'Total · all positions')
                      : tr('Итого', 'Total')}
                  </span>
                ) : null}
              </div>

              <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                {/* Quick Date Range Filter right above the hands table (rolling last X h/d + range, persisted!) */}
                <div className="pd-popover-anchor" ref={datePopoverRef}>
                  <button
                    type="button"
                    className={`pd-btn xs ${isDateRangeActive(localDateRange) || datePopoverOpen ? 'active' : ''}`}
                    aria-expanded={datePopoverOpen}
                    onClick={() => {
                      setDatePopoverOpen((v) => !v);
                      setColsMenuOpen(false);
                    }}
                    title={tr('Фильтр списка и отчёта по дате / последним X часам или дням', 'Filter by date range or last X hours / days')}
                  >
                    <Calendar size={12} />
                    {isDateRangeActive(localDateRange)
                      ? formatDateRangeBadge(localDateRange, lang)
                      : tr('Период', 'Dates')}
                  </button>
                  <AnchoredPopover
                    open={datePopoverOpen}
                    anchorRef={datePopoverRef}
                    onClose={closeDatePopover}
                    align="right"
                    className="pd-filter-popover"
                    ariaLabel={tr('Период дат отчёта', 'Report date range')}
                    style={{ width: 'min(320px, calc(100vw - 24px))' }}
                  >
                    <DateRangeControl
                      label={tr('Период отчёта и списка раздач', 'Report & Hands Date Range')}
                      value={localDateRange}
                      onChange={(next) => handleLocalDateChange(next, true)}
                    />
                  </AnchoredPopover>
                </div>

                {/* Clickable bidirectional toggle sort buttons (click again to reverse ↓ ↔ ↑) */}
                {(() => {
                  const isCashList =
                    handsItems.length > 0 && handsItems.every((h) => h.game_format === 0);
                  const sortButtons: Array<{
                    id: string;
                    primary: PotHandsSort;
                    reverse: PotHandsSort;
                    label: string;
                    title: string;
                  }> = [
                    {
                      id: 'bb',
                      primary: 'won_desc',
                      reverse: 'lost_asc',
                      label:
                        handsSort === 'lost_asc'
                          ? tr('Выигр. bb ↑', 'Net bb ↑')
                          : handsSort === 'won_desc'
                            ? tr('Выигр. bb ↓', 'Net bb ↓')
                            : tr('Выигр. bb', 'Net bb'),
                      title: tr(
                        'Сортировать по Net bb (клик ещё раз: выигрыши ↓ / проигрыши ↑)',
                        'Sort by Net bb (click again to reverse: won ↓ / lost ↑)'
                      ),
                    },
                    {
                      id: 'chips',
                      primary: 'chips_desc',
                      reverse: 'chips_asc',
                      label: isCashList
                        ? handsSort === 'chips_asc'
                          ? tr('В $ ↑', 'Cash ↑')
                          : handsSort === 'chips_desc'
                            ? tr('В $ ↓', 'Cash ↓')
                            : tr('В $', 'Cash')
                        : handsSort === 'chips_asc'
                          ? tr('В фишках ↑', 'Chips ↑')
                          : handsSort === 'chips_desc'
                            ? tr('В фишках ↓', 'Chips ↓')
                            : tr('В фишках', 'Chips'),
                      title: tr(
                        'Сортировать по выигрышу/проигрышу в фишках или валюте (клик ещё раз — обратный порядок)',
                        'Sort by won/lost in chips or currency (click again to reverse)'
                      ),
                    },
                    {
                      id: 'pot',
                      primary: 'pot_desc',
                      reverse: 'pot_asc',
                      label:
                        handsSort === 'pot_asc'
                          ? tr('Банк ↑', 'Pot ↑')
                          : handsSort === 'pot_desc'
                            ? tr('Банк ↓', 'Pot ↓')
                            : tr('Банк', 'Pot'),
                      title: tr(
                        'Сортировать по размеру банка в bb (клик ещё раз — обратный порядок)',
                        'Sort by pot size in bb (click again to reverse)'
                      ),
                    },
                    {
                      id: 'ev',
                      primary: 'ev_diff_desc',
                      reverse: 'ev_diff_asc',
                      label:
                        handsSort === 'ev_diff_asc'
                          ? 'EV Δ ↑'
                          : handsSort === 'ev_diff_desc'
                            ? 'EV Δ ↓'
                            : 'EV Δ',
                      title: tr(
                        'Отклонение от EV (Net − EV): ↓ перебор, ↑ недобор (клик ещё раз — обратный порядок)',
                        'EV delta (Net − EV): ↓ run above EV, ↑ run below EV (click again to reverse)'
                      ),
                    },
                    {
                      id: 'date',
                      primary: 'date_desc',
                      reverse: 'date_asc',
                      label:
                        handsSort === 'date_asc'
                          ? tr('Старые ↑', 'Oldest ↑')
                          : handsSort === 'date_desc'
                            ? tr('Новые ↓', 'Newest ↓')
                            : tr('Новые', 'Date'),
                      title: tr(
                        'Сортировать по дате: клик ещё раз переключает Новые ↓ / Старые ↑',
                        'Sort by date: click again to toggle Newest ↓ / Oldest ↑'
                      ),
                    },
                  ];
                  return (
                    <div className="pd-seg" role="group" aria-label={tr('Сортировка раздач', 'Sort hands')}>
                      {sortButtons.map((btn) => {
                        const active = handsSort === btn.primary || handsSort === btn.reverse;
                        return (
                          <button
                            key={btn.id}
                            type="button"
                            aria-pressed={active}
                            title={btn.title}
                            onClick={() => handleToggleSortPair(btn.primary, btn.reverse)}
                          >
                            {btn.label}
                          </button>
                        );
                      })}
                    </div>
                  );
                })()}

                {/* Column Picker & Width Reset */}
                <div className="pd-popover-anchor" ref={colsMenuRef}>
                  <button
                    type="button"
                    className={`pd-btn xs ${colsMenuOpen ? 'active' : ''}`}
                    aria-expanded={colsMenuOpen}
                    onClick={() => {
                      setColsMenuOpen((v) => !v);
                      setDatePopoverOpen(false);
                    }}
                    title={tr('Выбрать столбцы таблицы раздач и сбросить ширину', 'Choose visible hand columns & reset widths')}
                  >
                    <Columns3 size={12} />
                    {tr('Столбцы', 'Columns')}
                  </button>
                  <AnchoredPopover
                    open={colsMenuOpen}
                    anchorRef={colsMenuRef}
                    onClose={closeColsMenu}
                    align="right"
                    className="pop-menu-popover pots-cols-popover"
                    ariaLabel={tr('Выбор столбцов', 'Choose columns')}
                  >
                    <div className="pots-cols-head">
                      <b>{tr('Столбцы списка', 'Table Columns')}</b>
                      <button
                        type="button"
                        className="pd-btn xs ghost"
                        onClick={() => {
                          setVisibleCols(DEFAULT_HAND_COLS);
                          persistColWidths({});
                        }}
                      >
                        {tr('Сбросить', 'Reset')}
                      </button>
                    </div>
                    <div className="pots-cols-list">
                      {HAND_COL_DEFS.map((col) => {
                        const checked = visibleCols.includes(col.id);
                        return (
                          <label key={col.id} className="pots-cols-item">
                            <input
                              type="checkbox"
                              checked={checked}
                              disabled={checked && visibleCols.length <= 1}
                              onChange={(e) => {
                                const on = e.target.checked;
                                setVisibleCols((prev) => {
                                  if (on) {
                                    const nextSet = new Set([...prev, col.id]);
                                    return HAND_COL_DEFS.map((d) => d.id).filter((id) => nextSet.has(id));
                                  }
                                  return prev.filter((id) => id !== col.id);
                                });
                              }}
                            />
                            <span>{tr(col.ru, col.en)}</span>
                          </label>
                        );
                      })}
                    </div>
                    <div className="faint" style={{ fontSize: 10.5, paddingTop: 4, borderTop: '1px solid var(--line)' }}>
                      {tr('Тяните границу заголовка для ширины, двойной клик — сброс.', 'Drag header edge to resize, double-click to reset.')}
                    </div>
                  </AnchoredPopover>
                </div>

                {bulochkaStatus?.connected && (onOpenStudySet || onSendHandsToVychitka) && handsItems.length > 0 ? (
                  <button
                    type="button"
                    className="pd-btn xs"
                    onClick={() => {
                      if (onOpenStudySet) {
                        setSpotModalOpen(true);
                      } else {
                        onSendHandsToVychitka?.(
                          handsItems.map((h) => h.hand_uid),
                          activeDrill
                            ? `${activeDrill.label} · ${subjectLabel}`
                            : tr(`Банки · ${subjectLabel}`, `Pots · ${subjectLabel}`)
                        );
                      }
                    }}
                  >
                    <Sparkles size={12} />
                    {tr('В Вычитку', 'Vychitka')}
                  </button>
                ) : null}
              </div>
            </div>

            {loading || handsLoading ? (
              <div className="faint" style={{ padding: 16, fontSize: 12.5 }}>
                {tr('Загрузка раздач…', 'Loading hands…')}
              </div>
            ) : handsItems.length === 0 ? (
              <div className="faint" style={{ padding: 16, fontSize: 12.5 }}>
                {tr('Нет раздач для выбранного фильтра и сортировки.', 'No hands matching current filter and sort.')}
              </div>
            ) : (
              (() => {
                const activeCols = HAND_COL_DEFS.filter((c) => visibleCols.includes(c.id));
                const isPloList = handsItems.some((h) => h.hole_cards.length >= 4);
                return (
                  <>
                    <div className="pots-table-wrap">
                      <table className="pots-table pots-hands-table">
                        <colgroup>
                          {activeCols.map((col) => {
                            const baseW =
                              col.id === 'cards' && isPloList && colWidths[col.id] == null
                                ? 104
                                : colWidths[col.id] ?? col.defaultWidth;
                            return <col key={col.id} style={{ width: `${baseW}px` }} />;
                          })}
                        </colgroup>
                        <thead>
                          <tr>
                            {activeCols.map((col) => {
                              const pair = col.sortPair;
                              const isDesc = pair != null && handsSort === pair[0];
                              const isAsc = pair != null && handsSort === pair[1];
                              const isSorted = isDesc || isAsc;
                              return (
                                <th
                                  key={col.id}
                                  className={`${col.align === 'right' ? 'num' : ''} ${pair ? 'pots-th-sortable' : ''} ${isSorted ? 'sorted' : ''}`}
                                  onClick={pair ? () => handleToggleSortPair(pair[0], pair[1]) : undefined}
                                  title={
                                    pair
                                      ? tr('Нажмите для сортировки (повторно — обратный порядок)', 'Click to sort (again to reverse)')
                                      : undefined
                                  }
                                >
                                  <span className="pots-th-inner">
                                    <span>{tr(col.ru, col.en)}</span>
                                    {isSorted ? (
                                      <span className="pots-th-arrow">{isDesc ? '↓' : '↑'}</span>
                                    ) : null}
                                  </span>
                                  <span
                                    className="pd-col-resizer"
                                    onPointerDown={(e) => startColResize(col, e)}
                                    onClick={(e) => e.stopPropagation()}
                                    onDoubleClick={(e) => {
                                      e.stopPropagation();
                                      const next = { ...colWidthsRef.current };
                                      delete next[col.id];
                                      persistColWidths(next);
                                    }}
                                    title={tr('Потяните для изменения ширины (двойной клик — сброс)', 'Drag to resize (double-click to reset)')}
                                  />
                                </th>
                              );
                            })}
                          </tr>
                        </thead>
                        <tbody>
                          {handsItems.map((h) => (
                            <tr
                              key={potHandKey(h)}
                              className="pots-row-click"
                              onClick={() => handleOpenHandWithPager(h)}
                            >
                              {activeCols.map((col) => {
                                switch (col.id) {
                                  case 'date':
                                    return (
                                      <td key={col.id} className="faint pots-cell-clip" style={{ fontSize: 11.5 }}>
                                        {fmtDateCompact(h.timestamp_utc)}
                                      </td>
                                    );
                                  case 'pos':
                                    return (
                                      <td key={col.id}>
                                        <span className="pd-badge" style={{ fontSize: 10 }}>{h.position}</span>
                                      </td>
                                    );
                                  case 'cards':
                                    return (
                                      <td key={col.id}>
                                        {h.hole_cards.length > 0 ? (
                                          <CardRow cards={h.hole_cards} width={19} flat tight />
                                        ) : (
                                          <span className="faint">--</span>
                                        )}
                                      </td>
                                    );
                                  case 'board':
                                    return (
                                      <td key={col.id}>
                                        {h.board.length > 0 ? (
                                          <CardRow cards={h.board} width={19} flat tight />
                                        ) : (
                                          <span className="faint">--</span>
                                        )}
                                      </td>
                                    );
                                  case 'blinds':
                                    return (
                                      <td key={col.id} className="dim num pots-cell-clip" style={{ fontSize: 11.5, textAlign: 'left' }} title={fmtHandBlinds(h)}>
                                        {fmtHandBlinds(h)}
                                      </td>
                                    );
                                  case 'pot':
                                    return (
                                      <td key={col.id} className="num">
                                        {h.pot_bb.toFixed(1)}
                                      </td>
                                    );
                                  case 'net_bb':
                                    return (
                                      <td key={col.id} className="num" style={{ color: toneColor(h.net_bb), fontWeight: 700 }}>
                                        {fmtSigned(h.net_bb, 1)}
                                      </td>
                                    );
                                  case 'net_chips':
                                    return (
                                      <td
                                        key={col.id}
                                        className="num pots-cell-clip"
                                        style={{
                                          color: toneColor(h.net_units != null ? h.net_units : h.net_bb),
                                          fontWeight: 600,
                                          fontSize: 11.8,
                                        }}
                                      >
                                        {fmtHandNetChips(h)}
                                      </td>
                                    );
                                  case 'ev_bb':
                                    return (
                                      <td key={col.id} className="num" style={{ color: toneColor(h.ev_bb) }}>
                                        {fmtSigned(h.ev_bb, 1)}
                                      </td>
                                    );
                                  case 'ev_diff': {
                                    const evDiff = h.net_bb - h.ev_bb;
                                    return (
                                      <td key={col.id} className="num" style={{ color: toneColor(evDiff) }}>
                                        {fmtSigned(evDiff, 1)}
                                      </td>
                                    );
                                  }
                                  case 'invested':
                                    return (
                                      <td key={col.id} className="num">
                                        {h.invested_bb.toFixed(1)}
                                      </td>
                                    );
                                  case 'stack':
                                    return (
                                      <td key={col.id} className="num dim">
                                        {h.stack_bb.toFixed(0)}
                                      </td>
                                    );
                                  case 'spot':
                                    return (
                                      <td key={col.id} className="pots-cell-clip" style={{ fontSize: 11.5 }}>
                                        <span>{h.pot_type}</span>
                                        {h.players_on_flop >= 3 ? (
                                          <span className="pd-badge" style={{ marginLeft: 4, fontSize: 9.5 }}>
                                            {h.players_on_flop}w
                                          </span>
                                        ) : null}
                                        {h.allin_preflop ? (
                                          <span className="pd-badge" style={{ marginLeft: 4, fontSize: 9.5 }}>
                                            AI PF
                                          </span>
                                        ) : null}
                                      </td>
                                    );
                                }
                              })}
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>

                    {/* Uncapped pagination footer */}
                    <div className="pots-pager-bar">
                      <span className="faint" style={{ fontSize: 11.5 }}>
                        {tr(
                          `Показано ${fmtInt(handsItems.length)} из ${fmtInt(handsTotal)} раздач (в реплеере подгружаются автоматически)`,
                          `Showing ${fmtInt(handsItems.length)} of ${fmtInt(handsTotal)} hands (auto-loads inside Replayer)`
                        )}
                      </span>
                      {handsHasMore ? (
                        <button
                          type="button"
                          className="pd-btn xs"
                          disabled={handsLoadingMore}
                          onClick={() => {
                            const req = lastAppliedReqRef.current ?? buildRequestPayload();
                            void fetchHandsPage(req, activeDrill, handsSort, handsRawOffset, true);
                          }}
                        >
                          {handsLoadingMore
                            ? tr('Загружаю…', 'Loading…')
                            : tr(`Загрузить ещё ${HANDS_PAGE_SIZE}`, `Load ${HANDS_PAGE_SIZE} more`)}
                        </button>
                      ) : null}
                    </div>
                  </>
                );
              })()
            )}
          </div>
        ) : null}
      </div>

      {/* Save Report / Save Template Modal */}
      <Modal
        open={saveModalMode != null}
        title={
          saveModalMode === 'preset'
            ? tr('Сохранить настройки как общий шаблон', 'Save Settings as Shared Template')
            : tr('Сохранить отчёт в базу', 'Save Report into Database')
        }
        onClose={() => !saving && setSaveModalMode(null)}
      >
        <form onSubmit={(e) => void handleConfirmSave(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Название', 'Name')}</span>
            <input
              className="pd-input"
              required
              autoFocus
              value={saveName}
              onChange={(e) => setSaveName(e.target.value)}
            />
          </label>
          <label className="pots-field-col">
            <span>
              {tr(
                'Папка (вложенные через /)',
                'Folder (use / for nested)'
              )}
            </span>
            <input
              className="pd-input"
              list="pots-folder-suggestions"
              value={saveFolder}
              onChange={(e) => setSaveFolder(e.target.value)}
              placeholder={tr('Корень (без папки)', 'Root (no folder)')}
            />
            <datalist id="pots-folder-suggestions">
              {folderChoices.map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </label>
          {saveModalMode === 'preset' ? (
            <label className="pots-field-col">
              <span>{tr('Заметка', 'Note')}</span>
              <input
                className="pd-input"
                value={saveDesc}
                onChange={(e) => setSaveDesc(e.target.value)}
                placeholder={tr('Например: Постфлоп выигрыш 20bb+', 'e.g. Postflop won 20bb+')}
              />
            </label>
          ) : null}
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={saving} onClick={() => setSaveModalMode(null)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button type="submit" className="pd-btn gold" disabled={saving || !saveName.trim()}>
              {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>

      <SpotAnalysisModal
        open={spotModalOpen}
        onClose={() => setSpotModalOpen(false)}
        subject={subject}
        subjectLabel={subjectLabel}
        filter={filter}
        spotTitle={
          activeDrill
            ? `${activeDrill.label} · ${subjectLabel}`
            : tr(`Банки · ${subjectLabel}`, `Pots · ${subjectLabel}`)
        }
        initialHandUids={potsInitialHandUids}
        totalAvailableHands={handsTotal}
        fetchKnownHandUids={fetchKnownPotHandUids}
        bulochkaStatus={bulochkaStatus}
        onStarted={(res, chosenMode) => {
          onOpenStudySet?.(res.set.set_id, chosenMode);
        }}
        onNotify={onNotify}
      />
    </div>
  );
};
