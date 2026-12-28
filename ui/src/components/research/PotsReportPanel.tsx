import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  BookmarkPlus,
  Calendar,
  ChevronDown,
  ChevronRight,
  ChevronUp,
  Columns3,
  Download,
  FolderPlus,
  Layers,
  PanelLeftClose,
  PanelLeftOpen,
  Pencil,
  Play,
  Plus,
  RotateCcw,
  Save,
  Search,
  SlidersHorizontal,
  Sparkles,
  Star,
  Trash2,
  X,
} from 'lucide-react';
import { api, formatSaveResearchError } from '../../api/client';
import { IS_OFFLINE_BUILD, isOfflineEdition } from '../../config/edition';
import { BulochkaBadgeGroup } from '../bulochka/BulochkaBadgeGroup';
import type {
  BulochkaBadgeRecord,
  BulochkaStatusDto,
  CustomStatDto,
  ExportModalPreset,
  FilterSpec,
  FlopPlayersFilter,
  GameFormat,
  HandBookmarkDto,
  HandBookmarkFolderDto,
  HandListPager,
  HandPreviewItemDto,
  HandStrengthStreet,
  MttEntrySlice,
  MttTournamentRow,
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
  ResearchPresetDto,
  ResearchRunDetail,
  StasFilterTag,
  StudySetMode,
  SubjectSpec,
  TriFilter,
} from '../../api/types';
import { SpotAnalysisModal } from '../bulochka/SpotAnalysisModal';
import { AnchoredPopover } from '../AnchoredPopover';
import { CardRow } from '../CardTile';
import { DateRangeControl } from '../DateRangeControl';
import { detachHandToWindow } from '../hand/DetachedHandWindow';
import { HandRowContextMenu, type HandRowContextMenuState } from '../hand/HandRowContextMenu';
import { Modal } from '../Modal';
import { PdSelect } from '../PdSelect';
import { ResearchFolderTree, type FolderTreeItem } from './ResearchFolderTree';
import { useI18n } from '../../i18n';
import {
  BUYIN_QUICK_PRESETS,
  fmtBuyin,
  fmtDateCompact,
  fmtInt,
  fmtMoney,
  formatLabel,
  isCashFormatKey,
  parseBuyinUsdRange,
} from '../../utils/format';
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
  | 'buyin'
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
  { id: 'buyin', ru: 'Бай-ин', en: 'Buy-in', defaultWidth: 102, minWidth: 74 },
  { id: 'pot', ru: 'Банк', en: 'Pot', defaultWidth: 64, minWidth: 52, align: 'right', sortPair: ['pot_desc', 'pot_asc'] },
  { id: 'net_bb', ru: 'Net bb', en: 'Net bb', defaultWidth: 76, minWidth: 60, align: 'right', sortPair: ['won_desc', 'lost_asc'] },
  { id: 'net_chips', ru: 'Фишки / $', en: 'Chips / $', defaultWidth: 88, minWidth: 70, align: 'right', sortPair: ['chips_desc', 'chips_asc'] },
  { id: 'ev_bb', ru: 'EV bb', en: 'EV bb', defaultWidth: 72, minWidth: 58, align: 'right', sortPair: ['ev_bb_desc', 'ev_bb_asc'] },
  { id: 'ev_diff', ru: 'EV Δ', en: 'EV Δ', defaultWidth: 70, minWidth: 56, align: 'right', sortPair: ['ev_diff_desc', 'ev_diff_asc'] },
  { id: 'invested', ru: 'Влож.', en: 'Inv', defaultWidth: 62, minWidth: 50, align: 'right', sortPair: ['invested_desc', 'invested_asc'] },
  { id: 'stack', ru: 'Стек', en: 'Stack', defaultWidth: 62, minWidth: 50, align: 'right', sortPair: ['stack_desc', 'stack_asc'] },
  { id: 'spot', ru: 'Спот', en: 'Spot', defaultWidth: 156, minWidth: 92 },
];

const DEFAULT_HAND_COLS: HandColId[] = HAND_COL_DEFS.filter((c) => c.id !== 'ev_diff').map((c) => c.id);

function withMigratedBuyinCol(valid: HandColId[]): HandColId[] {
  if (valid.includes('buyin') || getUiPref<boolean>('pots_hands_cols_v2_buyin', false)) {
    return valid;
  }
  const idx = valid.indexOf('date');
  const next = [...valid];
  next.splice(idx >= 0 ? idx + 1 : 0, 0, 'buyin');
  setUiPref('pots_hands_cols_v2_buyin', true);
  setUiPref('pots_hands_cols', next);
  return next;
}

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
const FORMAT_CODE_TO_KEY: Record<number, GameFormat> = {
  0: 'cash',
  1: 'mtt',
  2: 'pko',
  3: 'mystery_bounty',
  4: 'blast_spin',
  5: 'sng',
  6: 'snap_zoom',
  7: 'allin_or_fold',
  8: 'satellite',
  9: 'flipout',
  10: 'battle_royale',
  11: 'rocket_dash',
};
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

const ALL_POSITIONS: Position[] = ['EP', 'EP1', 'EP2', 'MP', 'LJ', 'HJ', 'CO', 'BTN', 'SB', 'BB'];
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
  by_hand_strength: true,
  by_br_stage: true,
  top_hands: false, // live view uses uncapped /pots-report/hands pagination
};

const STRENGTH_KEY_TO_SLOT: Record<string, number> = {
  trash: 0,
  air_1_over: 1,
  air_2_over: 2,
  gutshot: 3,
  oesd: 4,
  flush_draw: 5,
  underpair: 6,
  weak_pair: 7,
  third_pair: 8,
  second_pair: 9,
  top_pair_weak: 10,
  top_pair_strong: 11,
  overpair: 12,
  two_pair: 13,
  trips: 14,
  set: 15,
  straight: 16,
  flush: 17,
  full_house_plus: 18,
};

const EXAMPLE_SPOT_LINE_SPEC = {
  id: 'spot_open_call_3b',
  description: 'Опен -> колл 3-бета',
  scope: 'Preflop',
  line_dsl: 'pre:H.r -> pre:O1.r',
  line_anchor: 'Suffix',
  action_kinds: ['call'],
};

interface SpotTreeItem extends FolderTreeItem<number> {
  spot: ResearchPresetDto;
}

function describeSpotSpec(spec: Record<string, unknown> | null, fallbackName?: string): string {
  if (!spec) return fallbackName ?? '';
  const desc = typeof spec.description === 'string' ? spec.description.trim() : '';
  if (desc) return desc;
  const line = typeof spec.line_dsl === 'string' ? spec.line_dsl.trim() : '';
  const scope = typeof spec.scope === 'string' ? spec.scope.trim() : '';
  const acts = Array.isArray(spec.action_kinds) ? spec.action_kinds.join('/') : '';
  const parts = [fallbackName?.trim(), scope, line, acts].filter(Boolean);
  return parts.join(' · ') || 'Условие линии';
}

type BreakdownTab =
  | 'position'
  | 'stack'
  | 'pot'
  | 'stas'
  | 'spot'
  | 'hand_strength'
  | 'br_stage'
  | 'mtt_entries';

function formatBrStageLabel(key: string, fallback: string, lang: 'ru' | 'en'): string {
  if (lang !== 'en') return fallback;
  if (key === 'rush') return 'Rush (5-max · no bounty)';
  if (key === 'mystery_ft') return 'Mystery FT (9-max · bounty)';
  if (key === 'flipout') return 'Flipout (2–4-max · auto all-in)';
  if (key.startsWith('mystery_ft_')) {
    const n = key.slice('mystery_ft_'.length);
    return n === '2' ? 'Mystery FT · 2-handed (HU)' : `Mystery FT · ${n}-handed`;
  }
  return fallback;
}
type BreakdownSortKey =
  | 'hands'
  | 'net_money'
  | 'bb_per_100'
  | 'ev_bb_per_100'
  | 'nsd_bb_per_100'
  | 'mean_pot_bb'
  | 'mean_invested_bb'
  | 'win_pct';
type MttSortCol =
  | 'first_ts'
  | 'player_name'
  | 'game_format'
  | 'buyin_usd_cents'
  | 'hands'
  | 'entries'
  | 'start_stack_bb'
  | 'net_bb'
  | 'ev_bb';

function cmpNullableNum(a: number | null | undefined, b: number | null | undefined, dir: 'desc' | 'asc'): number {
  const aOk = a != null && Number.isFinite(a);
  const bOk = b != null && Number.isFinite(b);
  if (!aOk && !bOk) return 0;
  if (!aOk) return 1;
  if (!bOk) return -1;
  return dir === 'desc' ? (b as number) - (a as number) : (a as number) - (b as number);
}

interface ActiveDrill {
  label: string;
  key: string;
  drill: PotBucketDrill;
}

interface PotsReportPanelProps {
  visible?: boolean;
  dbKey: string;
  dbIdentity?: string;
  subjectReady?: boolean;
  totalHands?: number;
  subject: SubjectSpec;
  subjectLabel: string;
  filter: FilterSpec | null;
  runFolders: string[];
  presetFolders: string[];
  loadedPreset?: { id: number; name: string; params: Record<string, unknown> } | null;
  onConsumedLoadedPreset?: () => void;
  loadedRun?: ResearchRunDetail | null;
  onConsumedLoadedRun?: () => void;
  bulochkaStatus?: BulochkaStatusDto | null;
  onSendHandsToVychitka?: (handUids: number[], spotLabel: string) => void;
  onOpenExport?: (preset: ExportModalPreset) => void;
  onOpenStudySet?: (setId: string, mode: StudySetMode) => void;
  onOpenHand: OpenHandFn;
  starredMap?: Map<number, HandBookmarkDto>;
  starredFolders?: HandBookmarkFolderDto[];
  onToggleStar?: (handUid: number, targetPlayerId?: number | null) => Promise<void> | void;
  onAssignStarFolder?: (
    handUid: number,
    folderId: number | null,
    targetPlayerId?: number | null
  ) => Promise<void> | void;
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
    min_table_max: _minTm,
    max_table_max: _maxTm,
    min_players: _minPl,
    max_players: _maxPl,
    battle_royale_stages: _brSt,
    min_stage_x: _minSx,
    max_stage_x: _maxSx,
    mystery_bounty_phase: _mbPh,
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
  // dateStrToUtcStart/End interpret local calendar days, so format back in local time too.
  const d = new Date(ts * 1000);
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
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

function topHandToPreview(
  h: PotTopHand,
  subjectLabel: string,
  fallbackTargetPlayerId?: number | null,
  aliasId?: number | null
): HandPreviewItemDto {
  const pid = h.player_id && h.player_id > 0 ? h.player_id : fallbackTargetPlayerId ?? null;
  return {
    hand_uid: h.hand_uid,
    position: h.position,
    player_name: subjectLabel,
    hole_cards: h.hole_cards,
    board_cards: h.board,
    pot_bb: h.pot_bb,
    net_bb: h.net_bb,
    timestamp_utc: h.timestamp_utc,
    target_player_id: pid,
    alias_id: aliasId ?? null,
  };
}

function edgeBoundsForIndex(edges: number[], idx: number): { min_bb: number | null; max_bb: number | null } {
  if (edges.length === 0) return { min_bb: null, max_bb: null };
  if (idx === 0) return { min_bb: null, max_bb: edges[0] };
  if (idx >= edges.length) return { min_bb: edges[edges.length - 1], max_bb: null };
  return { min_bb: edges[idx - 1], max_bb: edges[idx] };
}

export const PotsReportPanel: React.FC<PotsReportPanelProps> = ({
  visible = true,
  dbKey,
  dbIdentity,
  subjectReady = true,
  totalHands = 0,
  subject,
  subjectLabel,
  filter,
  runFolders,
  presetFolders,
  loadedPreset = null,
  onConsumedLoadedPreset,
  loadedRun = null,
  onConsumedLoadedRun,
  bulochkaStatus = null,
  onSendHandsToVychitka,
  onOpenExport,
  onOpenStudySet,
  onOpenHand,
  starredMap,
  starredFolders = [],
  onToggleStar,
  onAssignStarFolder,
  onSavedRun,
  onSavedPreset,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const [configOpen, setConfigOpen] = useState(false);
  const [sidebarCollapsed, setSidebarCollapsedState] = useState<boolean>(() =>
    getUiPref<boolean>('pots_sidebar_collapsed', false)
  );
  const toggleSidebar = useCallback(() => {
    setSidebarCollapsedState((prev) => {
      const next = !prev;
      setUiPref('pots_sidebar_collapsed', next);
      return next;
    });
  }, []);
  const [sideSecOpen, setSideSecOpen] = useState<{ spots: boolean; quick: boolean; pots: boolean }>({
    spots: true,
    quick: true,
    pots: true,
  });
  const [breakdownTab, setBreakdownTab] = useState<BreakdownTab>('position');
  const [breakdownSort, setBreakdownSort] = useState<{
    col: BreakdownSortKey;
    dir: 'desc' | 'asc';
  } | null>(null);
  const [mttSort, setMttSort] = useState<{ col: MttSortCol; dir: 'desc' | 'asc' }>({
    col: 'first_ts',
    dir: 'desc',
  });
  const [mttSearch, setMttSearch] = useState('');

  // Filter & customization controls (date range persisted in ui_prefs so rolling X h/d survives restarts!)
  const [localDateRange, setLocalDateRangeState] = useState<DateRangeSpec>(() =>
    normalizeDateRangeSpec(getUiPref('pots_date_range', EMPTY_DATE_RANGE))
  );
  const [datePopoverOpen, setDatePopoverOpen] = useState(false);
  const datePopoverRef = useRef<HTMLDivElement | null>(null);
  const [positions, setPositions] = useState<Position[]>([]);
  const [stageMode, setStageMode] = useState<'stage_x' | 'bb' | 'level'>('stage_x');
  const [minStageX, setMinStageX] = useState('');
  const [maxStageX, setMaxStageX] = useState('');
  const [localMinBb, setLocalMinBb] = useState('');
  const [localMaxBb, setLocalMaxBb] = useState('');
  const [bbKind, setBbKind] = useState<'cash' | 'mtt' | null>(null);
  const [localMinLevel, setLocalMinLevel] = useState('');
  const [localMaxLevel, setLocalMaxLevel] = useState('');
  const [bucketsOpen, setBucketsOpen] = useState(false);
  const [stackBasis, setStackBasis] = useState<PotReportStackBasis>('effective');
  const [minStack, setMinStack] = useState('');
  const [maxStack, setMaxStack] = useState('');
  const [stackEdgesText, setStackEdgesText] = useState(DEFAULT_STACK_EDGES);
  const [localBuyinMin, setLocalBuyinMin] = useState('');
  const [localBuyinMax, setLocalBuyinMax] = useState('');
  const [localUnknownBuyin, setLocalUnknownBuyin] = useState(false);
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
  const [handStrengthStreet, setHandStrengthStreetState] = useState<HandStrengthStreet>(() => {
    const saved = getUiPref<string>('pots_hs_street', 'last');
    return saved === 'flop' || saved === 'turn' || saved === 'river' ? saved : 'last';
  });
  const setHandStrengthStreet = useCallback((st: HandStrengthStreet) => {
    setHandStrengthStreetState(st);
    setUiPref('pots_hs_street', st);
  }, []);
  const [spotStatSpec, setSpotStatSpec] = useState<Record<string, unknown> | null>(null);
  const [spotStatMatch, setSpotStatMatch] = useState<'act' | 'opp'>('act');
  const [spotStatLabel, setSpotStatLabel] = useState('');
  const [activeSpotId, setActiveSpotId] = useState<number | null>(null);
  const [activeQuick, setActiveQuick] = useState<string>('default');

  // Permanent "Мои споты" catalog with nested folders (persisted in global config.sqlite across DBs & updates)
  const [mySpots, setMySpots] = useState<ResearchPresetDto[]>([]);
  const [spotFolders, setSpotFolders] = useState<string[]>([]);
  const [spotSearch, setSpotSearch] = useState('');
  const [spotFolderEditor, setSpotFolderEditor] = useState<
    | { mode: 'create'; parent: string; value: string }
    | { mode: 'rename'; oldPath: string; value: string }
    | null
  >(null);

  // Save/Edit Spot modal state
  const [spotModalOpen, setSpotModalOpen] = useState(false);
  const [editingSpot, setEditingSpot] = useState<ResearchPresetDto | null>(null);
  const [spotNameInput, setSpotNameInput] = useState('');
  const [spotFolderInput, setSpotFolderInput] = useState('');
  const [spotDescInput, setSpotDescInput] = useState('');
  const [spotHasLineInput, setSpotHasLineInput] = useState(false);
  const [spotMatchInput, setSpotMatchInput] = useState<'act' | 'opp'>('act');
  const [spotJsonInput, setSpotJsonInput] = useState('');
  const [spotJsonError, setSpotJsonError] = useState<string | null>(null);
  const [customPlainStats, setCustomPlainStats] = useState<CustomStatDto[]>([]);
  const [spotSaving, setSpotSaving] = useState(false);
  const [pendingDelete, setPendingDelete] = useState<
    | { kind: 'spot'; spot: ResearchPresetDto }
    | { kind: 'folder'; folderPath: string }
    | null
  >(null);
  const [deletingSpotItem, setDeletingSpotItem] = useState(false);

  // Report aggregate state
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [result, setResult] = useState<PotReportResult | null>(null);
  const [resultScopeKey, setResultScopeKey] = useState<string>('');
  const [hydratedSubject, setHydratedSubject] = useState<{ spec: SubjectSpec; label: string; filter: FilterSpec | null } | null>(null);
  const [savedMeta, setSavedMeta] = useState<{
    runId?: number | null;
    title?: string;
    createdAt?: number;
    dbSig?: string | null;
    isStale?: boolean;
  } | null>(null);
  const resultDbSigRef = useRef<string | null>(null);
  const resultDbUuidRef = useRef<string | null>(null);
  const resultSubjectHashRef = useRef<string | null>(null);
  const skipNextAutoRunRef = useRef<boolean>(false);
  const hugeAutoRestoreCheckedRef = useRef<string>('');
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
    const saved = getUiPref<string>('pots_hands_sort', 'date_desc') as PotHandsSort;
    return VALID_POT_SORTS.has(saved) ? saved : 'date_desc';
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
      if (valid.length > 0) return withMigratedBuyinCol(valid);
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
  const [ctxMenu, setCtxMenu] = useState<HandRowContextMenuState | null>(null);
  const colsMenuRef = useRef<HTMLDivElement | null>(null);
  const colWidthsRef = useRef(colWidths);
  colWidthsRef.current = colWidths;

  const setVisibleCols = useCallback((updater: HandColId[] | ((prev: HandColId[]) => HandColId[])) => {
    setVisibleColsState((prev) => {
      const next = typeof updater === 'function' ? updater(prev) : updater;
      const safe = next.length > 0 ? next : ['date' as HandColId];
      setUiPref('pots_hands_cols_v2_buyin', true);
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
      const srvSide = getUiPref<boolean>('pots_sidebar_collapsed', false);
      setSidebarCollapsedState(Boolean(srvSide));
      const srvSort = getUiPref<string>('pots_hands_sort', 'date_desc') as PotHandsSort;
      if (VALID_POT_SORTS.has(srvSort)) setHandsSortState(srvSort);
      const srvCols = getUiPref<unknown>('pots_hands_cols', null);
      if (Array.isArray(srvCols)) {
        const valid = srvCols.filter((c): c is HandColId =>
          HAND_COL_DEFS.some((d) => d.id === c)
        );
        if (valid.length > 0) setVisibleColsState(withMigratedBuyinCol(valid));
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
  const [handsBulBadges, setHandsBulBadges] = useState<Record<string, BulochkaBadgeRecord>>({});
  const [handsRawOffset, setHandsRawOffset] = useState<number>(0);
  const [handsTotal, setHandsTotal] = useState<number>(0);
  const [handsHasMore, setHandsHasMore] = useState<boolean>(false);
  const [handsLoading, setHandsLoading] = useState<boolean>(false);
  const [handsLoadingMore, setHandsLoadingMore] = useState<boolean>(false);
  const [backfillingTournaments, setBackfillingTournaments] = useState<boolean>(false);
  const [loadingTourneyKey, setLoadingTourneyKey] = useState<string | null>(null);
  const handsAbortRef = useRef<AbortController | null>(null);
  const appendAbortRef = useRef<AbortController | null>(null);

  // Save report / Save template modal
  const [saveModalMode, setSaveModalMode] = useState<'run' | 'preset' | null>(null);
  const [saveName, setSaveName] = useState('');
  const [saveFolder, setSaveFolder] = useState('');
  const [saveDesc, setSaveDesc] = useState('');
  const [saving, setSaving] = useState(false);

  const effectiveSubject = hydratedSubject?.spec ?? subject;
  const effectiveSubjectLabel = hydratedSubject?.label || subjectLabel;
  const effectiveFilter = hydratedSubject ? hydratedSubject.filter : filter;
  const targetPlayerId = effectiveSubject.kind === 'player' ? effectiveSubject.player_id : null;
  const targetAliasId = effectiveSubject.kind === 'alias' ? effectiveSubject.alias_id : null;
  const handsBulUids = useMemo(() => {
    const out: number[] = [];
    const seen = new Set<number>();
    for (const h of handsItems) {
      if (!seen.has(h.hand_uid)) {
        seen.add(h.hand_uid);
        out.push(h.hand_uid);
      }
    }
    return out;
  }, [handsItems]);
  const handsBulUidsKey = useMemo(() => handsBulUids.join(','), [handsBulUids]);

  useEffect(() => {
    if (IS_OFFLINE_BUILD || isOfflineEdition() || !dbKey || !handsBulUidsKey) {
      setHandsBulBadges({});
      return;
    }
    const ac = new AbortController();
    const CHUNK = 500;
    (async () => {
      const merged: Record<string, BulochkaBadgeRecord> = {};
      for (let i = 0; i < handsBulUids.length; i += CHUNK) {
        if (ac.signal.aborted) return;
        const chunk = handsBulUids.slice(i, i + CHUNK);
        try {
          const res = await api.bulochkaBadges(chunk, targetPlayerId, ac.signal, targetAliasId);
          if (ac.signal.aborted) return;
          if (res.badges) Object.assign(merged, res.badges);
        } catch {
          if (ac.signal.aborted) return;
          return;
        }
      }
      if (!ac.signal.aborted) setHandsBulBadges(merged);
    })();
    return () => ac.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dbKey, handsBulUidsKey, targetPlayerId, targetAliasId, bulochkaStatus?.connected]);
  const isHugeAllPlayers = subject.kind === 'all' && totalHands > 5_000_000;
  const currentScopeKey = `${dbKey}|${JSON.stringify(effectiveSubject)}`;
  const hasExplicitNonCashFilter =
    effectiveFilter?.game_formats != null &&
    effectiveFilter.game_formats.length > 0 &&
    effectiveFilter.game_formats.some((gf) => !isCashFormatKey(gf));
  const scopeMatchesResult = result != null && resultScopeKey === currentScopeKey;
  const isCashOnlyScope = useMemo(
    () =>
      (scopeMatchesResult && Boolean(result?.summary.is_cash) && !hasExplicitNonCashFilter) ||
      (effectiveFilter?.game_formats != null &&
        effectiveFilter.game_formats.length > 0 &&
        effectiveFilter.game_formats.every((gf) => isCashFormatKey(gf))),
    [scopeMatchesResult, result?.summary.is_cash, hasExplicitNonCashFilter, effectiveFilter?.game_formats]
  );
  const explicitFormatKind: 'cash' | 'mtt' | null = hasExplicitNonCashFilter
    ? 'mtt'
    : effectiveFilter?.game_formats != null &&
      effectiveFilter.game_formats.length > 0 &&
      effectiveFilter.game_formats.every((gf) => isCashFormatKey(gf))
    ? 'cash'
    : null;
  const bbMatchesScope =
    bbKind == null || explicitFormatKind == null || bbKind === explicitFormatKind;

function applyStageBoundsToPayload(
  mergedFilter: FilterSpec,
  localMin: number | null,
  localMax: number | null,
  globalFilter: FilterSpec | null | undefined,
  isCashOnlyScope: boolean
): { min_stage_x: number | null; max_stage_x: number | null } {
  if (isCashOnlyScope) {
    delete mergedFilter.min_stage_x;
    delete mergedFilter.max_stage_x;
    return { min_stage_x: null, max_stage_x: null };
  }
  const normMin = localMin != null && localMax != null ? Math.min(localMin, localMax) : localMin;
  const normMax = localMin != null && localMax != null ? Math.max(localMin, localMax) : localMax;
  const effLocalMin = normMin != null && normMin > 0 ? normMin : null;
  const effLocalMax = normMax != null && normMax > 0 ? normMax : null;
  if (effLocalMin != null || effLocalMax != null) {
    delete mergedFilter.min_stage_x;
    delete mergedFilter.max_stage_x;
    return { min_stage_x: effLocalMin, max_stage_x: effLocalMax };
  }
  const gLo =
    globalFilter?.min_stage_x != null && globalFilter.min_stage_x >= 0
      ? globalFilter.min_stage_x
      : null;
  const gHi =
    globalFilter?.max_stage_x != null && globalFilter.max_stage_x >= 0
      ? globalFilter.max_stage_x
      : null;
  if (gLo != null) mergedFilter.min_stage_x = gLo;
  else delete mergedFilter.min_stage_x;
  if (gHi != null) mergedFilter.max_stage_x = gHi;
  else delete mergedFilter.max_stage_x;
  return { min_stage_x: null, max_stage_x: null };
}

  const buildRequestPayload = useCallback(
    (
      overrides?: Partial<PotsReportRequest>,
      dateOverride?: DateRangeSpec,
      filterPatch?: {
        positions?: Position[];
        onlyHoleCards?: boolean;
        clearBuyin?: boolean;
        clearBb?: boolean;
        clearLevel?: boolean;
        clearStageX?: boolean;
      }
    ): PotsReportRequest => {
      const mergedFilter: FilterSpec = { ...(filter ?? {}) };
      const { minTs, maxTs } = resolveDateRangeTimestamps(dateOverride ?? localDateRange);
      if (minTs != null) mergedFilter.min_timestamp_utc = minTs;
      if (maxTs != null) mergedFilter.max_timestamp_utc = maxTs;
      const effPositions = filterPatch?.positions !== undefined ? filterPatch.positions : positions;
      if (effPositions.length > 0) mergedFilter.positions = effPositions;
      const effHoleCards =
        filterPatch?.onlyHoleCards !== undefined ? filterPatch.onlyHoleCards : onlyHoleCards;
      if (effHoleCards) mergedFilter.only_with_hole_cards = true;
      if (!isCashOnlyScope && !filterPatch?.clearBuyin) {
        if (localUnknownBuyin) {
          mergedFilter.only_unknown_buyin = true;
          delete mergedFilter.min_buyin_cents;
          delete mergedFilter.max_buyin_cents;
        } else if (localBuyinMin.trim() !== '' || localBuyinMax.trim() !== '') {
          const { minCents, maxCents } = parseBuyinUsdRange(localBuyinMin, localBuyinMax);
          if (minCents != null || maxCents != null) {
            delete mergedFilter.only_unknown_buyin;
            if (minCents != null) mergedFilter.min_buyin_cents = minCents;
            else delete mergedFilter.min_buyin_cents;
            if (maxCents != null) mergedFilter.max_buyin_cents = maxCents;
            else delete mergedFilter.max_buyin_cents;
          }
        }
      }
      if (filterPatch?.clearBb) {
        delete mergedFilter.min_bb;
        delete mergedFilter.max_bb;
      } else if (bbMatchesScope && (localMinBb.trim() !== '' || localMaxBb.trim() !== '')) {
        const lo = parseOptNum(localMinBb);
        const hi = parseOptNum(localMaxBb);
        const loOk = lo != null && lo > 0 ? lo : null;
        const hiOk = hi != null && hi > 0 ? hi : null;
        const normMin = loOk != null && hiOk != null ? Math.min(loOk, hiOk) : loOk;
        const normMax = loOk != null && hiOk != null ? Math.max(loOk, hiOk) : hiOk;
        if (normMin != null) mergedFilter.min_bb = normMin;
        else delete mergedFilter.min_bb;
        if (normMax != null) mergedFilter.max_bb = normMax;
        else delete mergedFilter.max_bb;
      }
      if (!isCashOnlyScope && !filterPatch?.clearLevel) {
        if (localMinLevel.trim() !== '' || localMaxLevel.trim() !== '') {
          const lo = parseOptNum(localMinLevel);
          const hi = parseOptNum(localMaxLevel);
          const loInt = lo != null && lo >= 1 ? Math.round(lo) : null;
          const hiInt = hi != null && hi >= 1 ? Math.round(hi) : null;
          const normMin = loInt != null && hiInt != null ? Math.min(loInt, hiInt) : loInt;
          const normMax = loInt != null && hiInt != null ? Math.max(loInt, hiInt) : hiInt;
          if (normMin != null) mergedFilter.min_level = normMin;
          else delete mergedFilter.min_level;
          if (normMax != null) mergedFilter.max_level = normMax;
          else delete mergedFilter.max_level;
        }
      } else if (filterPatch?.clearLevel) {
        delete mergedFilter.min_level;
        delete mergedFilter.max_level;
      }

      const { min_stage_x: effMinSx, max_stage_x: effMaxSx } = applyStageBoundsToPayload(
        mergedFilter,
        filterPatch?.clearStageX ? null : parseOptNum(minStageX),
        filterPatch?.clearStageX ? null : parseOptNum(maxStageX),
        filter,
        isCashOnlyScope
      );

      return {
        subject,
        filter: Object.keys(mergedFilter).length > 0 ? mergedFilter : null,
        stack_basis: stackBasis,
        min_stack_bb: parseOptNum(minStack),
        max_stack_bb: parseOptNum(maxStack),
        min_stage_x: effMinSx,
        max_stage_x: effMaxSx,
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
        hand_strength_street: handStrengthStreet,
        spot_stat_spec: spotStatSpec,
        spot_stat_match: spotStatSpec ? spotStatMatch : null,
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
      isCashOnlyScope,
      bbMatchesScope,
      localBuyinMin,
      localBuyinMax,
      localUnknownBuyin,
      localMinBb,
      localMaxBb,
      localMinLevel,
      localMaxLevel,
      minStageX,
      maxStageX,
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
      handStrengthStreet,
      spotStatSpec,
      spotStatMatch,
    ]
  );

  const reloadMySpots = useCallback(async () => {
    try {
      const res = await api.listResearchPresets('pots_spot');
      setMySpots(res.presets);
      setSpotFolders(res.folders);
    } catch {
      // Non-fatal on initial mount
    }
  }, []);

  useEffect(() => {
    void reloadMySpots();
  }, [reloadMySpots]);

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

  const [aiModalOpen, setAiModalOpen] = useState(false);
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

  const fetchPotHandUids = useCallback(
    async (limit: number, onlyKnownCards: boolean, signal?: AbortSignal): Promise<number[]> => {
      const reqBase = lastAppliedReqRef.current ?? buildRequestPayload();
      const targetReq = Math.min(50_000, Math.max(limit, 1));
      const res = await api.queryPotsReportHandUids(
        {
          ...reqBase,
          drill: activeDrill?.drill ?? null,
          sort: handsSort,
          limit: targetReq,
          only_with_hole_cards: onlyKnownCards,
        },
        signal
      );
      return res.hand_uids;
    },
    [buildRequestPayload, activeDrill, handsSort]
  );

  const fetchKnownPotHandUids = useCallback(
    (limit: number, signal?: AbortSignal) => fetchPotHandUids(limit, true, signal),
    [fetchPotHandUids]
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
        resultDbSigRef.current = res.db_snapshot_sig ?? null;
        resultDbUuidRef.current = res.db_uuid ?? null;
        resultSubjectHashRef.current = res.resolved_subject_hash ?? null;
        setHydratedSubject(null);
        setResult(res.report);
        setResultScopeKey(`${dbKey}|${JSON.stringify(req.subject)}`);
        if (res.saved_run_id != null) {
          setSavedMeta({
            runId: res.saved_run_id,
            title: req.title ?? undefined,
            createdAt: Math.floor(Date.now() / 1000),
            dbSig: res.db_snapshot_sig ?? null,
            isStale: false,
          });
          onSavedRun?.(res.saved_run_id);
        } else {
          setSavedMeta(null);
        }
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
    [dbKey, abortAllRequests, buildRequestPayload, fetchHandsPage, handsSort, onSavedRun, tr]
  );

  // Keep latest runReport in ref so filter-state changes NEVER trigger spurious effect cleanup aborts!
  const runReportRef = useRef(runReport);
  runReportRef.current = runReport;

  const stableDb = dbIdentity ?? dbKey;
  const scopeFilterKey = `${JSON.stringify(subject)}|${JSON.stringify(filter ?? null)}`;
  const hardKey = `${stableDb}|${scopeFilterKey}`;
  const autoKey = `${dbKey}|${scopeFilterKey}`;
  const lastHardKeyRef = useRef<string>('');
  const lastAutoKeyRef = useRef<string>('');
  const hydrateSavedRunRef = useRef<(detail: ResearchRunDetail, suppressNextAutoRun?: boolean) => boolean>(() => false);

  useEffect(() => {
    if (!dbKey) {
      lastAutoKeyRef.current = '';
      lastHardKeyRef.current = '';
      hugeAutoRestoreCheckedRef.current = '';
      resultDbSigRef.current = null;
      resultDbUuidRef.current = null;
      resultSubjectHashRef.current = null;
      setHydratedSubject(null);
      setSavedMeta(null);
      return;
    }
    if (!visible || !subjectReady) return;
    if (loadedPreset || loadedRun?.kind === 'pots_report' || skipNextAutoRunRef.current) {
      lastAutoKeyRef.current = autoKey;
      lastHardKeyRef.current = hardKey;
      skipNextAutoRunRef.current = false;
      return;
    }
    if (lastAutoKeyRef.current === autoKey) return;
    const hardChanged = lastHardKeyRef.current !== hardKey;
    lastAutoKeyRef.current = autoKey;
    lastHardKeyRef.current = hardKey;
    abortAllRequests();
    if (isHugeAllPlayers) {
      setLoading(false);
      setHandsLoading(false);
      setHandsLoadingMore(false);
      setResult(null);
      setResultScopeKey('');
      setHydratedSubject(null);
      setActiveDrill(null);
      setHandsItems([]);
      setHandsRawOffset(0);
      setHandsTotal(0);
      setHandsHasMore(false);
      setSavedMeta(null);
      if (hugeAutoRestoreCheckedRef.current !== stableDb) {
        hugeAutoRestoreCheckedRef.current = stableDb;
        const seqAtCheck = reportSeqRef.current;
        api
          .listResearch({ kind: 'pots_report', limit: 1 })
          .then((listRes) => {
            if (seqAtCheck !== reportSeqRef.current || listRes.runs.length === 0) return;
            return api.getResearchRun(listRes.runs[0].run_id, listRes.current_db_uuid).then((detail) => {
              if (seqAtCheck !== reportSeqRef.current) return;
              hydrateSavedRunRef.current(detail, false);
            });
          })
          .catch(() => {
            // ignore transient restore errors on huge DB
          });
      }
      return;
    }
    if (hardChanged) {
      setActiveDrill(null);
    }
    void runReportRef.current(undefined, undefined, !hardChanged);
  }, [visible, autoKey, hardKey, dbKey, stableDb, subjectReady, isHugeAllPlayers, loadedPreset, loadedRun, abortAllRequests]);

  // Abort in-flight requests strictly on unmount
  useEffect(() => {
    return () => {
      abortAllRequests();
    };
  }, [abortAllRequests]);

  // Reset breakdownTab if mtt_entries or by_br_stage is absent
  useEffect(() => {
    if (breakdownTab === 'mtt_entries' && !result?.mtt_entries) {
      setBreakdownTab('position');
    } else if (breakdownTab === 'br_stage' && !(result?.by_br_stage?.length)) {
      setBreakdownTab('position');
    }
  }, [breakdownTab, result?.mtt_entries, result?.by_br_stage]);

  const applySavedFilterParams = useCallback(
    (
      p: Record<string, unknown>,
      opts?: { spotId?: number | null; spotLabel?: string }
    ): PotsReportRequest => {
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
      const savedUnknownBuyin = Boolean(f?.only_unknown_buyin);
      const fmtCentsUsd = (cents?: number | null) =>
        cents != null && Number.isFinite(cents) ? String(Number((cents / 100).toFixed(2))) : '';
      setLocalUnknownBuyin(savedUnknownBuyin);
      setLocalBuyinMin(savedUnknownBuyin ? '' : fmtCentsUsd(f?.min_buyin_cents));
      setLocalBuyinMax(savedUnknownBuyin ? '' : fmtCentsUsd(f?.max_buyin_cents));
      const savedMinBb = f?.min_bb != null ? String(f.min_bb) : '';
      const savedMaxBb = f?.max_bb != null ? String(f.max_bb) : '';
      const savedMinLvl = f?.min_level != null ? String(f.min_level) : '';
      const savedMaxLvl = f?.max_level != null ? String(f.max_level) : '';
      const savedMinStage = p.min_stage_x != null ? String(p.min_stage_x) : '';
      const savedMaxStage = p.max_stage_x != null ? String(p.max_stage_x) : '';
      setLocalMinBb(savedMinBb);
      setLocalMaxBb(savedMaxBb);
      setBbKind(null);
      setLocalMinLevel(savedMinLvl);
      setLocalMaxLevel(savedMaxLvl);
      setMinStageX(savedMinStage);
      setMaxStageX(savedMaxStage);
      if (savedMinStage || savedMaxStage) setStageMode('stage_x');
      else if (savedMinBb || savedMaxBb) setStageMode('bb');
      else if (savedMinLvl || savedMaxLvl) setStageMode('level');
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
      const hsStreet: HandStrengthStreet =
        p.hand_strength_street === 'flop' ||
        p.hand_strength_street === 'turn' ||
        p.hand_strength_street === 'river'
          ? p.hand_strength_street
          : 'last';
      setHandStrengthStreet(hsStreet);
      const nextSpotSpec =
        p.spot_stat_spec && typeof p.spot_stat_spec === 'object' && !Array.isArray(p.spot_stat_spec)
          ? (p.spot_stat_spec as Record<string, unknown>)
          : null;
      const nextSpotMatch: 'act' | 'opp' = p.spot_stat_match === 'opp' ? 'opp' : 'act';
      setSpotStatSpec(nextSpotSpec);
      setSpotStatMatch(nextSpotMatch);
      setSpotStatLabel(nextSpotSpec ? describeSpotSpec(nextSpotSpec, opts?.spotLabel) : '');
      setActiveSpotId(opts?.spotId ?? null);
      setActiveQuick('custom');

      const nextMergedFilter: FilterSpec = { ...(filter ?? {}), ...(f ?? {}) };
      if (f) {
        if (f.only_unknown_buyin) {
          delete nextMergedFilter.min_buyin_cents;
          delete nextMergedFilter.max_buyin_cents;
        } else if (f.min_buyin_cents != null || f.max_buyin_cents != null) {
          delete nextMergedFilter.only_unknown_buyin;
          if (f.min_buyin_cents == null) delete nextMergedFilter.min_buyin_cents;
          if (f.max_buyin_cents == null) delete nextMergedFilter.max_buyin_cents;
        }
        if (f.min_bb != null || f.max_bb != null) {
          if (f.min_bb == null) delete nextMergedFilter.min_bb;
          if (f.max_bb == null) delete nextMergedFilter.max_bb;
        }
        if (f.min_level != null || f.max_level != null) {
          if (f.min_level == null) delete nextMergedFilter.min_level;
          if (f.max_level == null) delete nextMergedFilter.max_level;
        }
      }
      const { min_stage_x: spotMinSx, max_stage_x: spotMaxSx } = applyStageBoundsToPayload(
        nextMergedFilter,
        (p.min_stage_x as number | null) ?? null,
        (p.max_stage_x as number | null) ?? null,
        filter,
        isCashOnlyScope
      );
      return {
        subject,
        filter: Object.keys(nextMergedFilter).length > 0 ? nextMergedFilter : null,
        stack_basis: (p.stack_basis as PotReportStackBasis) || 'effective',
        min_stack_bb: (p.min_stack_bb as number | null) ?? null,
        max_stack_bb: (p.max_stack_bb as number | null) ?? null,
        min_stage_x: spotMinSx,
        max_stage_x: spotMaxSx,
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
        hand_strength_street: hsStreet,
        spot_stat_spec: nextSpotSpec,
        spot_stat_match: nextSpotSpec ? nextSpotMatch : null,
        sections: ALL_SECTIONS,
        top_hands_limit: 0,
        max_bucket_sample_hands: 0,
      };
    },
    [subject, filter, setHandStrengthStreet]
  );

  // Load saved `pots_report` template from sidebar
  useEffect(() => {
    if (!visible || !loadedPreset) return;
    const reqPayload = applySavedFilterParams(loadedPreset.params ?? {});
    onConsumedLoadedPreset?.();
    void runReportRef.current(reqPayload);
    onNotify('info', tr(`Применён шаблон «${loadedPreset.name}»`, `Loaded template "${loadedPreset.name}"`));
  }, [visible, loadedPreset, applySavedFilterParams, onConsumedLoadedPreset, onNotify, tr]);

  const hydrateSavedPotRun = useCallback(
    (detail: ResearchRunDetail, suppressNextAutoRun = false): boolean => {
      const rawPayload = (detail.payload ?? {}) as Record<string, unknown>;
      const potReport = rawPayload.pot_report as PotReportResult | undefined;
      if (
        !potReport ||
        typeof potReport !== 'object' ||
        !potReport.summary ||
        !Array.isArray(potReport.by_position)
      ) {
        return false;
      }
      reportSeqRef.current += 1;
      abortAllRequests();
      if (suppressNextAutoRun) {
        skipNextAutoRunRef.current = true;
      }
      const params = (detail.params ?? {}) as Record<string, unknown>;
      const reqPayload = applySavedFilterParams(params);
      const savedFilter: FilterSpec | null =
        params.filter && typeof params.filter === 'object' && !Array.isArray(params.filter)
          ? (params.filter as FilterSpec)
          : 'filter' in params
            ? null
            : (reqPayload.filter ?? null);
      const restoredReq: PotsReportRequest = {
        ...reqPayload,
        subject:
          params.subject && typeof params.subject === 'object'
            ? (params.subject as SubjectSpec)
            : reqPayload.subject,
        filter: savedFilter,
        min_stage_x: (params.min_stage_x as number | null) ?? null,
        max_stage_x: (params.max_stage_x as number | null) ?? null,
      };
      lastAppliedReqRef.current = restoredReq;
      const restoredLabel =
        (typeof potReport.subject_label === 'string' && potReport.subject_label.trim()) ||
        (typeof params.subject_label === 'string' && params.subject_label.trim()) ||
        subjectLabel;
      setHydratedSubject({ spec: restoredReq.subject, label: restoredLabel, filter: savedFilter });
      const sig =
        detail.db_snapshot_sig ??
        (typeof params.db_snapshot_sig === 'string' ? params.db_snapshot_sig : null);
      const dbUuid =
        detail.db_uuid ??
        (typeof params.db_uuid === 'string' ? params.db_uuid : null);
      resultDbSigRef.current = sig;
      resultDbUuidRef.current = dbUuid;
      resultSubjectHashRef.current =
        typeof params.resolved_subject_hash === 'string' ? params.resolved_subject_hash : null;
      setError(null);
      setLoading(false);
      setActiveDrill(null);
      setResult(potReport);
      setResultScopeKey(`${dbKey}|${JSON.stringify(restoredReq.subject)}`);
      const initHands = Array.isArray(potReport.top_won) ? potReport.top_won : [];
      setHandsItems(initHands);
      setHandsTotal(
        initHands.length > 0 ? Math.max(initHands.length, potReport.matched_hands ?? initHands.length) : 0
      );
      setHandsHasMore(initHands.length > 0 && (potReport.matched_hands ?? 0) > initHands.length);
      setHandsRawOffset(initHands.length);
      setHandsLoading(false);
      setHandsLoadingMore(false);
      setSavedMeta({
        runId: detail.run_id,
        title: detail.title,
        createdAt: detail.created_at,
        dbSig: sig,
        isStale: detail.is_stale,
      });
      return true;
    },
    [abortAllRequests, applySavedFilterParams, dbKey, subjectLabel]
  );

  hydrateSavedRunRef.current = hydrateSavedPotRun;

  useEffect(() => {
    if (!loadedRun || loadedRun.kind !== 'pots_report') return;
    lastAutoKeyRef.current = autoKey;
    lastHardKeyRef.current = hardKey;
    hugeAutoRestoreCheckedRef.current = stableDb;
    const ok = hydrateSavedPotRun(loadedRun, true);
    onConsumedLoadedRun?.();
    if (!ok) {
      onNotify(
        'info',
        tr(
          'В старом снимке не сохранён интерактивный срез — пересчитайте через «Обновить».',
          'Older snapshot lacks interactive Pots data — click Run to recompute.'
        )
      );
    }
  }, [loadedRun, autoKey, hardKey, stableDb, hydrateSavedPotRun, onConsumedLoadedRun, onNotify, tr]);

  const handleApplySavedSpot = useCallback(
    (spot: ResearchPresetDto) => {
      const reqPayload = applySavedFilterParams(spot.params ?? {}, {
        spotId: spot.preset_id,
        spotLabel: spot.description || spot.name,
      });
      void runReportRef.current(reqPayload);
    },
    [applySavedFilterParams]
  );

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
    setLocalBuyinMin('');
    setLocalBuyinMax('');
    setLocalUnknownBuyin(false);
    setLocalMinBb('');
    setLocalMaxBb('');
    setBbKind(null);
    setLocalMinLevel('');
    setLocalMaxLevel('');
    setMinStageX('');
    setMaxStageX('');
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
    setSpotStatSpec(null);
    setSpotStatMatch('act');
    setSpotStatLabel('');
    setActiveSpotId(null);
    setActiveQuick('default');
    setHandsSort('date_desc');
    void runReport(
      {
        subject,
        filter,
        min_stage_x: null,
        max_stage_x: null,
        stack_edges_bb: parseEdgesInput(DEFAULT_STACK_EDGES),
        pot_edges_bb: parseEdgesInput(DEFAULT_POT_EDGES),
        hand_strength_street: handStrengthStreet,
        spot_stat_spec: null,
        spot_stat_match: null,
        sections: ALL_SECTIONS,
        top_hands_limit: 0,
        max_bucket_sample_hands: 0,
      },
      'date_desc'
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
    setSpotStatSpec(null);
    setSpotStatMatch('act');
    setSpotStatLabel('');
    setActiveSpotId(null);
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
      spot_stat_spec: null,
      spot_stat_match: null,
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

  const handleOpenTournament = async (row: MttTournamentRow, mode: 'start' | 'late') => {
    const pid = row.player_id && row.player_id > 0 ? row.player_id : null;
    const reqKey = `${pid ?? 0}:${row.room_id}:${row.tournament_hash}:${mode}`;
    if (loadingTourneyKey) return;
    setLoadingTourneyKey(reqKey);
    try {
      const res = await api.queryPotsReportTournamentHands({
        subject: effectiveSubject,
        player_id: pid,
        room_id: row.room_id,
        tournament_hash: row.tournament_hash,
        limit: 2000,
        tail: mode === 'late',
      });
      if (!res.hands.length) {
        onNotify('info', tr('В турнире не найдено раздач', 'No hands found in tournament'));
        return;
      }
      const subjLbl = row.player_name?.trim() || result?.subject_label || effectiveSubjectLabel;
      const allUids = res.hands.map((h) => h.hand_uid);
      const previews = res.hands.map((h) =>
        topHandToPreview(h, subjLbl, pid ?? targetPlayerId, targetAliasId)
      );
      const startUid =
        mode === 'late'
          ? allUids.includes(row.late_hand_uid)
            ? row.late_hand_uid
            : allUids[Math.max(Math.floor(allUids.length * 0.75), Math.max(0, allUids.length - 100))]
          : allUids[0];
      onOpenHand(startUid, allUids, previews, pid ?? targetPlayerId, null, targetAliasId);
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось загрузить раздачи турнира', 'Failed to load tournament hands')
      );
    } finally {
      setLoadingTourneyKey((cur) => (cur === reqKey ? null : cur));
    }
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
      case 'hand_strength':
        drill = {
          kind: 'hand_strength',
          slot: rSlotOrNull(row.key),
          street: handStrengthStreet,
        };
        break;
      case 'br_stage':
        drill = {
          kind: 'battle_royale_stage',
          key: row.key,
        };
        break;
    }
    const nextLabel =
      tab === 'br_stage' ? formatBrStageLabel(row.key, row.label, lang) : row.label;
    const nextDrill: ActiveDrill = { key, label: nextLabel, drill };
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

  const resolveRowTargetPid = (h: PotTopHand): number | null =>
    h.player_id && h.player_id > 0 ? h.player_id : targetPlayerId ?? null;

  const handleOpenHandWithPager = (clickedHand: PotTopHand) => {
    const reqBase = lastAppliedReqRef.current ?? buildRequestPayload();
    const subjLbl = result?.subject_label ?? effectiveSubjectLabel;
    const allUids = handsItems.map((h) => h.hand_uid);
    const previews = handsItems.map((h) =>
      topHandToPreview(h, subjLbl, targetPlayerId, targetAliasId)
    );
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
          previews: page.items.map((x) =>
            topHandToPreview(x, subjLbl, targetPlayerId, targetAliasId)
          ),
          fetchedRawCount: page.items.length,
          totalCount: page.total_count,
          totalIsLowerBound: false,
          hasMore: page.has_more,
        };
      },
    };
    onOpenHand(
      clickedHand.hand_uid,
      allUids,
      previews,
      resolveRowTargetPid(clickedHand),
      pager,
      targetAliasId
    );
  };

  const openSaveModal = (mode: 'run' | 'preset') => {
    setSaveModalMode(mode);
    setSaveName(
      mode === 'run'
        ? tr(`Банки и позиции · ${effectiveSubjectLabel}`, `Pots & Positions · ${effectiveSubjectLabel}`)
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
        if (!result) {
          setSaving(false);
          return;
        }
        const reqPayload =
          lastAppliedReqRef.current ??
          buildRequestPayload({
            sections: { ...ALL_SECTIONS, top_hands: true },
            top_hands_limit: 200,
            max_bucket_sample_hands: 60,
          });
        const saved = await api.saveResearchRun({
          title: nm,
          kind: 'pots_report',
          folder: saveFolder.trim(),
          expected_db_uuid: resultDbUuidRef.current ?? undefined,
          params: {
            ...(reqPayload as unknown as Record<string, unknown>),
            subject_label: effectiveSubjectLabel,
            db_uuid: resultDbUuidRef.current ?? undefined,
            db_snapshot_sig: resultDbSigRef.current,
            resolved_subject_hash: resultSubjectHashRef.current || undefined,
          },
          pot_report: result,
          pots_request: reqPayload,
        });
        if (ac.signal.aborted) return;
        setSavedMeta((prev) => ({
          runId: saved.run_id,
          title: saved.title,
          createdAt: saved.created_at,
          dbSig: saved.db_snapshot_sig ?? resultDbSigRef.current,
          isStale: saved.is_stale ?? prev?.isStale ?? false,
        }));
        onSavedRun?.(saved.run_id);
        onNotify(
          'good',
          tr(
            `Отчёт «${saved.title}» сохранён мгновенно без пересчёта`,
            `Report "${saved.title}" saved instantly without recomputation`
          )
        );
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
      onNotify('bad', formatSaveResearchError(err, tr));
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
    if (!isCashOnlyScope && (localBuyinMin || localBuyinMax || localUnknownBuyin)) n++;
    if (!isCashOnlyScope && (minStageX || maxStageX)) n++;
    if (bbMatchesScope && (localMinBb || localMaxBb)) n++;
    if (!isCashOnlyScope && (localMinLevel || localMaxLevel)) n++;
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
    if (spotStatSpec) n++;
    return n;
  }, [
    localDateRange,
    positions,
    minStack,
    maxStack,
    isCashOnlyScope,
    bbMatchesScope,
    localBuyinMin,
    localBuyinMax,
    localUnknownBuyin,
    minStageX,
    maxStageX,
    localMinBb,
    localMaxBb,
    localMinLevel,
    localMaxLevel,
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
    spotStatSpec,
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
      case 'hand_strength':
        return result.by_hand_strength ?? [];
      case 'br_stage':
        return result.by_br_stage ?? [];
      case 'mtt_entries':
        return [];
    }
  }, [result, breakdownTab]);

  const sortedActiveRows: PotBucketRow[] = useMemo(() => {
    if (!breakdownSort) return activeRows;
    const { col, dir } = breakdownSort;
    const valFor = (r: PotBucketRow): number | null => {
      switch (col) {
        case 'hands':
          return r.hands;
        case 'net_money':
          return r.hands > 0 ? (r.net_money ?? null) : null;
        case 'bb_per_100':
          return r.bb_per_100;
        case 'ev_bb_per_100':
          return r.ev_bb_per_100;
        case 'nsd_bb_per_100':
          return nsdBb100(r);
        case 'mean_pot_bb':
          return r.mean_pot_bb;
        case 'mean_invested_bb':
          return r.mean_invested_bb;
        case 'win_pct':
          return r.win_pct;
      }
    };
    return [...activeRows].sort((a, b) => cmpNullableNum(valFor(a), valFor(b), dir));
  }, [activeRows, breakdownSort]);

  const rSlotOrNull = (key: string): number | null =>
    key === 'no_strength_data' ? null : (STRENGTH_KEY_TO_SLOT[key] ?? null);

  const toggleBreakdownSort = (col: BreakdownSortKey) => {
    setBreakdownSort((cur) => {
      if (!cur || cur.col !== col) return { col, dir: 'desc' };
      if (cur.dir === 'desc') return { col, dir: 'asc' };
      return null;
    });
  };

  const quickZonesList = useMemo(
    () => [
      { id: 'default', label: tr('Все раздачи', 'All Hands') },
      { id: 'hm2_won20', label: tr('Выиграл ≥20 bb', 'Won ≥20 bb') },
      { id: 'hm2_lost20', label: tr('Проиграл ≥20 bb', 'Lost ≥20 bb') },
      { id: '3bp', label: tr('3-Bet+ банки', '3-Bet+ Pots') },
      { id: 'mw_flop', label: tr('Мультивей 3+', 'Multiway 3+') },
      { id: 'allin_pf', label: tr('Олл-ин префлоп', 'All-in Preflop') },
    ],
    [tr]
  );

  const potFiltersList = useMemo(() => {
    const isCashOnly =
      Boolean(result?.summary.is_cash) ||
      (filter?.game_formats?.length === 1 && filter.game_formats[0] === 'cash');
    const items = [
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
        title: tr('3 игрока на флопе (Preflop All-in = False)', '3 players on flop (Preflop All-in = False)'),
      },
      {
        id: 'allin_pf_stas',
        label: tr('Олл-ин префлоп', 'All-in Preflop'),
        title: tr('Префлоп олл-ин без постфлоп-игры', 'Preflop all-in without postflop play'),
      },
      {
        id: 'bust',
        label: tr('Вылет (MTT)', 'Bust (MTT)'),
        title: tr('Раздачи с вылетом из турнира (стек стал 0)', 'Tournament bust-out hands (stack hit 0)'),
      },
    ];
    return isCashOnly ? items.filter((s) => s.id !== 'bust') : items;
  }, [result?.summary.is_cash, filter?.game_formats, tr]);

  const spotQueryLower = spotSearch.trim().toLowerCase();
  const filteredQuickZones = useMemo(
    () =>
      spotQueryLower
        ? quickZonesList.filter((z) => z.label.toLowerCase().includes(spotQueryLower))
        : quickZonesList,
    [quickZonesList, spotQueryLower]
  );
  const filteredPotFilters = useMemo(
    () =>
      spotQueryLower
        ? potFiltersList.filter((z) => z.label.toLowerCase().includes(spotQueryLower))
        : potFiltersList,
    [potFiltersList, spotQueryLower]
  );

  const { filteredSpotFolders, filteredSpotTreeItems } = useMemo(() => {
    const q = spotSearch.trim().toLowerCase();
    const matchedSpots = q
      ? mySpots.filter(
          (s) =>
            s.name.toLowerCase().includes(q) ||
            s.description.toLowerCase().includes(q) ||
            s.folder.toLowerCase().includes(q)
        )
      : mySpots;
    const items: SpotTreeItem[] = matchedSpots.map((s) => ({
      id: s.preset_id,
      folder: s.folder,
      spot: s,
    }));
    if (!q) {
      return { filteredSpotFolders: spotFolders, filteredSpotTreeItems: items };
    }
    const keepFolders = new Set<string>();
    for (const it of items) {
      if (!it.folder) continue;
      const parts = it.folder.split('/');
      for (let i = 1; i <= parts.length; i++) {
        keepFolders.add(parts.slice(0, i).join('/'));
      }
    }
    return {
      filteredSpotFolders: spotFolders.filter((f) => keepFolders.has(f)),
      filteredSpotTreeItems: items,
    };
  }, [mySpots, spotFolders, spotSearch]);

  const openSaveSpotModal = useCallback(
    (editSpot?: ResearchPresetDto | null) => {
      setEditingSpot(editSpot ?? null);
      if (editSpot) {
        const p = editSpot.params ?? {};
        const pSpec =
          p.spot_stat_spec && typeof p.spot_stat_spec === 'object' && !Array.isArray(p.spot_stat_spec)
            ? (p.spot_stat_spec as Record<string, unknown>)
            : null;
        setSpotNameInput(editSpot.name);
        setSpotFolderInput(editSpot.folder);
        setSpotDescInput(editSpot.description);
        setSpotHasLineInput(Boolean(pSpec));
        setSpotMatchInput(p.spot_stat_match === 'opp' ? 'opp' : 'act');
        setSpotJsonInput(
          pSpec ? JSON.stringify(pSpec, null, 2) : JSON.stringify(EXAMPLE_SPOT_LINE_SPEC, null, 2)
        );
      } else {
        setSpotNameInput(
          spotStatLabel || tr('Новый спот', 'New Spot')
        );
        setSpotFolderInput('');
        setSpotDescInput('');
        setSpotHasLineInput(Boolean(spotStatSpec));
        setSpotMatchInput(spotStatMatch);
        setSpotJsonInput(
          spotStatSpec
            ? JSON.stringify(spotStatSpec, null, 2)
            : JSON.stringify(EXAMPLE_SPOT_LINE_SPEC, null, 2)
        );
      }
      setSpotJsonError(null);
      setSpotModalOpen(true);
      if (customPlainStats.length === 0) {
        void api
          .listCustomStats()
          .then((res) => setCustomPlainStats(res.stats.filter((st) => st.kind === 'plain')))
          .catch(() => {});
      }
    },
    [spotStatLabel, spotStatSpec, spotStatMatch, customPlainStats.length, tr]
  );

  const handleSaveSpotSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const nm = spotNameInput.trim();
    if (!nm) return;
    let nextLineSpec: Record<string, unknown> | null = null;
    if (spotHasLineInput) {
      try {
        const parsed = JSON.parse(spotJsonInput);
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
          setSpotJsonError(tr('Ожидается JSON-объект PlainBuilderSpec', 'Expected PlainBuilderSpec JSON object'));
          return;
        }
        nextLineSpec = parsed as Record<string, unknown>;
      } catch (err: unknown) {
        setSpotJsonError(
          err instanceof Error ? err.message : tr('Некорректный JSON', 'Invalid JSON')
        );
        return;
      }
    }
    setSpotJsonError(null);
    setSpotSaving(true);
    try {
      const baseReq = editingSpot
        ? ((editingSpot.params ?? {}) as Record<string, unknown>)
        : (() => {
            const req = buildRequestPayload();
            const { subject: _subj, filter: fullFilter, ...restParams } = req;
            return {
              ...restParams,
              filter: stripGlobalFilterKeys(fullFilter),
            };
          })();
      const params: Record<string, unknown> = {
        ...baseReq,
        spot_stat_spec: nextLineSpec,
        spot_stat_match: nextLineSpec ? spotMatchInput : null,
      };
      const saved = await api.saveResearchPreset({
        name: nm,
        kind: 'pots_spot',
        script_path: '',
        params,
        description: spotDescInput.trim(),
        folder: spotFolderInput.trim(),
      });
      if (editingSpot && editingSpot.name !== nm) {
        await api.deleteResearchPreset(editingSpot.preset_id);
      }
      await reloadMySpots();
      if (!editingSpot || activeSpotId === editingSpot.preset_id) {
        handleApplySavedSpot(saved);
      }
      setSpotModalOpen(false);
      onNotify('good', tr(`Спот «${nm}» сохранён`, `Spot "${nm}" saved`));
    } catch (err: unknown) {
      onNotify(
        'bad',
        err instanceof Error ? err.message : tr('Не удалось сохранить спот', 'Failed to save spot')
      );
    } finally {
      setSpotSaving(false);
    }
  };

  const handleDeleteSpot = async (spot: ResearchPresetDto) => {
    try {
      await api.deleteResearchPreset(spot.preset_id);
      if (activeSpotId === spot.preset_id) {
        setActiveSpotId(null);
      }
      await reloadMySpots();
      onNotify('info', tr(`Спот «${spot.name}» удалён`, `Spot "${spot.name}" deleted`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка удаления', 'Delete failed'));
    }
  };

  const handleDropSpotToFolder = async (spotId: number, folder: string) => {
    try {
      await api.moveResearchPresetFolder(spotId, folder);
      await reloadMySpots();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка перемещения', 'Move failed'));
    }
  };

  const handleSubmitFolderEditor = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!spotFolderEditor) return;
    const raw = spotFolderEditor.value.trim();
    if (!raw) return;
    try {
      if (spotFolderEditor.mode === 'create') {
        const target = spotFolderEditor.parent
          ? `${spotFolderEditor.parent}/${raw.replace(/^\/+|\/+$/g, '')}`
          : raw;
        await api.createResearchFolder('spots', target);
      } else {
        await api.renameResearchFolder('spots', spotFolderEditor.oldPath, raw);
      }
      setSpotFolderEditor(null);
      await reloadMySpots();
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка работы с папкой', 'Folder error'));
    }
  };

  const handleDeleteSpotFolder = async (folderPath: string) => {
    try {
      await api.deleteResearchFolder('spots', folderPath);
      await reloadMySpots();
      onNotify('info', tr(`Папка «${folderPath}» удалена (споты подняты выше)`, `Folder "${folderPath}" removed`));
    } catch (err: unknown) {
      onNotify('bad', err instanceof Error ? err.message : tr('Ошибка удаления папки', 'Folder delete failed'));
    }
  };

  const maxAbsBb100 = useMemo(
    () => Math.max(1, ...activeRows.map((r) => Math.abs(r.bb_per_100 ?? 0))),
    [activeRows]
  );

  const folderChoices = saveModalMode === 'preset' ? presetFolders : runFolders;

  return (
    <div className="pots-scroll-root">
      <div className={`pots-workspace ${sidebarCollapsed ? 'sidebar-collapsed' : ''}`}>
        {!sidebarCollapsed ? (
          <aside className="pd-panel pots-sidebar" data-testid="pots-sidebar">
            <div className="pots-sidebar-head">
              <span className="pots-sidebar-title">{tr('Споты и зоны', 'Spots & Zones')}</span>
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                <button
                  type="button"
                  className="pd-btn xs ghost icon-only"
                  data-testid="btn-sidebar-new-spot"
                  disabled={loading}
                  onClick={() => openSaveSpotModal(null)}
                  title={tr('Сохранить текущие фильтры в «Мои споты»', 'Save current filters to My Spots')}
                  aria-label={tr('Новый спот', 'New spot')}
                >
                  <Plus size={13} />
                </button>
                <button
                  type="button"
                  className="pd-btn xs ghost icon-only"
                  onClick={toggleSidebar}
                  title={tr('Свернуть панель спотов', 'Collapse spots sidebar')}
                  aria-label={tr('Свернуть панель спотов', 'Collapse spots sidebar')}
                >
                  <PanelLeftClose size={13} />
                </button>
              </div>
            </div>

            <div className="pots-sidebar-search">
              <Search
                size={12}
                style={{
                  position: 'absolute',
                  left: 7,
                  top: '50%',
                  transform: 'translateY(-50%)',
                  color: 'var(--faint)',
                  pointerEvents: 'none',
                }}
              />
              <input
                className="pd-input xs"
                data-testid="pots-sidebar-search"
                style={{ width: '100%', paddingLeft: 24, paddingRight: spotSearch ? 22 : 8 }}
                placeholder={tr('Найти спот или зону…', 'Search spot or zone…')}
                value={spotSearch}
                onChange={(e) => setSpotSearch(e.target.value)}
              />
              {spotSearch ? (
                <button
                  type="button"
                  className="pd-btn xs ghost icon-only"
                  style={{ position: 'absolute', right: 2, top: '50%', transform: 'translateY(-50%)' }}
                  onClick={() => setSpotSearch('')}
                  aria-label={tr('Очистить поиск', 'Clear search')}
                >
                  <X size={11} />
                </button>
              ) : null}
            </div>

            <div className="pots-sidebar-scroll">
              {/* Section 1: Мои споты */}
              <div className="pots-side-section">
                <div className="pots-side-sec-head">
                  <button
                    type="button"
                    className="pots-side-sec-btn"
                    onClick={() => setSideSecOpen((s) => ({ ...s, spots: !s.spots }))}
                  >
                    {sideSecOpen.spots ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                    <span>{tr('Мои споты', 'My Spots')} ({mySpots.length})</span>
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs ghost icon-only"
                    title={tr('Создать папку для спотов', 'Create spots folder')}
                    aria-label={tr('Создать папку', 'Create folder')}
                    onClick={() => setSpotFolderEditor({ mode: 'create', parent: '', value: '' })}
                  >
                    <FolderPlus size={12} />
                  </button>
                </div>

                {spotFolderEditor ? (
                  <form
                    onSubmit={(e) => void handleSubmitFolderEditor(e)}
                    style={{ display: 'flex', alignItems: 'center', gap: 4 }}
                  >
                    <input
                      className="pd-input xs"
                      style={{ flex: '1 1 auto', minWidth: 0 }}
                      autoFocus
                      placeholder={
                        spotFolderEditor.mode === 'create'
                          ? spotFolderEditor.parent
                            ? tr(`Подпапка в ${spotFolderEditor.parent}`, `Subfolder in ${spotFolderEditor.parent}`)
                            : tr('Путь папки (3-Bet/OOP)', 'Folder path (3-Bet/OOP)')
                          : tr('Новое имя папки', 'New folder path')
                      }
                      value={spotFolderEditor.value}
                      onChange={(e) =>
                        setSpotFolderEditor((prev) =>
                          prev ? { ...prev, value: e.target.value } : null
                        )
                      }
                    />
                    <button type="submit" className="pd-btn xs gold">
                      OK
                    </button>
                    <button
                      type="button"
                      className="pd-btn xs ghost icon-only"
                      onClick={() => setSpotFolderEditor(null)}
                    >
                      <X size={11} />
                    </button>
                  </form>
                ) : null}

                {sideSecOpen.spots ? (
                  <ResearchFolderTree
                    scope="spots"
                    folders={filteredSpotFolders}
                    items={filteredSpotTreeItems}
                    emptyText={tr(
                      'Нажмите «+», чтобы сохранить текущие фильтры в спот.',
                      'Click "+" to save current filters as a spot.'
                    )}
                    onCreateSubfolder={(parent) =>
                      setSpotFolderEditor({ mode: 'create', parent, value: '' })
                    }
                    onRenameFolder={(oldPath) =>
                      setSpotFolderEditor({ mode: 'rename', oldPath, value: oldPath })
                    }
                    onDeleteFolder={(folderPath) => setPendingDelete({ kind: 'folder', folderPath })}
                    onDropItemToFolder={(id, folder) => void handleDropSpotToFolder(id, folder)}
                    renderItem={({ spot }) => {
                      const isActive = activeSpotId === spot.preset_id;
                      const hasLine = Boolean(spot.params?.spot_stat_spec);
                      return (
                        <div className={`pots-spot-tree-row ${isActive ? 'active' : ''}`}>
                          <button
                            type="button"
                            className="pots-spot-tree-btn"
                            title={spot.description || spot.name}
                            onClick={() => handleApplySavedSpot(spot)}
                          >
                            {hasLine ? '⚡ ' : ''}
                            {spot.name}
                          </button>
                          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 2, flex: 'none' }}>
                            <button
                              type="button"
                              className="pd-btn xs ghost icon-only"
                              title={tr('Редактировать спот', 'Edit spot')}
                              aria-label={tr('Редактировать', 'Edit')}
                              onClick={(e) => {
                                e.stopPropagation();
                                openSaveSpotModal(spot);
                              }}
                            >
                              <Pencil size={11} />
                            </button>
                            <button
                              type="button"
                              className="pd-btn xs ghost-danger icon-only"
                              title={tr('Удалить спот', 'Delete spot')}
                              aria-label={tr('Удалить', 'Delete')}
                              onClick={(e) => {
                                e.stopPropagation();
                                setPendingDelete({ kind: 'spot', spot });
                              }}
                            >
                              <Trash2 size={11} />
                            </button>
                          </div>
                        </div>
                      );
                    }}
                  />
                ) : null}
              </div>

              {/* Section 2: Быстрые зоны */}
              {filteredQuickZones.length > 0 ? (
                <div className="pots-side-section">
                  <div className="pots-side-sec-head">
                    <button
                      type="button"
                      className="pots-side-sec-btn"
                      onClick={() => setSideSecOpen((s) => ({ ...s, quick: !s.quick }))}
                    >
                      {sideSecOpen.quick ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                      <span>{tr('Быстрые зоны', 'Quick Zones')}</span>
                    </button>
                  </div>
                  {sideSecOpen.quick ? (
                    <div className="pots-side-list">
                      {filteredQuickZones.map((p) => (
                        <button
                          key={p.id}
                          type="button"
                          data-testid={`pots-quick-${p.id}`}
                          className={`pots-side-item ${activeQuick === p.id ? 'active' : ''}`}
                          disabled={loading}
                          onClick={() => applyQuickPreset(p.id)}
                        >
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {p.label}
                          </span>
                        </button>
                      ))}
                    </div>
                  ) : null}
                </div>
              ) : null}

              {/* Section 3: Фильтры банков */}
              {filteredPotFilters.length > 0 ? (
                <div className="pots-side-section">
                  <div className="pots-side-sec-head">
                    <button
                      type="button"
                      className="pots-side-sec-btn"
                      onClick={() => setSideSecOpen((s) => ({ ...s, pots: !s.pots }))}
                    >
                      {sideSecOpen.pots ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                      <span>{tr('Фильтры банков', 'Pot Filters')}</span>
                    </button>
                  </div>
                  {sideSecOpen.pots ? (
                    <div className="pots-side-list">
                      {filteredPotFilters.map((s) => (
                        <button
                          key={s.id}
                          type="button"
                          data-testid={`pots-quick-${s.id}`}
                          className={`pots-side-item ${activeQuick === s.id ? 'active' : ''}`}
                          disabled={loading}
                          title={s.title}
                          onClick={() => applyQuickPreset(s.id)}
                        >
                          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                            {s.label}
                          </span>
                        </button>
                      ))}
                    </div>
                  ) : null}
                </div>
              ) : null}
            </div>
          </aside>
        ) : null}

        <div className="pots-main">
          {/* 1. Compact Top Bar + Active Filter Chips + Expandable Filter Drawer */}
          <div className="pd-panel pots-header-card">
            <div className="pots-top-bar">
              <div className="pots-title-group">
                <button
                  type="button"
                  className={`pd-btn xs ${!sidebarCollapsed ? 'active' : ''}`}
                  data-testid="pots-sidebar-toggle"
                  onClick={toggleSidebar}
                  title={
                    sidebarCollapsed
                      ? tr('Показать панель спотов и фильтров', 'Show spots & zones sidebar')
                      : tr('Скрыть панель спотов и фильтров', 'Hide spots & zones sidebar')
                  }
                >
                  {sidebarCollapsed ? <PanelLeftOpen size={13} /> : <PanelLeftClose size={13} />}
                  {sidebarCollapsed ? <span>{tr('Споты', 'Spots')}</span> : null}
                </button>
                <Layers size={15} style={{ color: 'var(--accent)', flex: 'none' }} />
                <span className="pots-title">{tr('Банки, позиции и стеки', 'Pots, Positions & Stacks')}</span>
                <span
                  className="pd-badge"
                  title={effectiveSubjectLabel}
                  style={{
                    fontSize: 11,
                    maxWidth: 300,
                    overflow: 'hidden',
                    textOverflow: 'ellipsis',
                    whiteSpace: 'nowrap',
                    display: 'inline-block',
                  }}
                >
                  {effectiveSubjectLabel}
                </span>
                {result ? (
                  <span className="faint" style={{ fontSize: 11.5, whiteSpace: 'nowrap' }}>
                    {fmtInt(result.matched_hands)} {tr('рук', 'hands')} · {result.eval_ms.toFixed(0)} {tr('мс', 'ms')}
                  </span>
                ) : null}
                {savedMeta ? (
                  <span className="pd-badge" data-testid="pots-saved-badge" style={{ fontSize: 10.5 }}>
                    {tr('Сохранено', 'Saved')}
                    {savedMeta.createdAt ? ` · ${fmtDateCompact(savedMeta.createdAt)}` : ''}
                  </span>
                ) : null}
                {savedMeta?.isStale ? (
                  <span
                    className="pd-badge"
                    data-testid="pots-stale-badge"
                    style={{
                      fontSize: 10.5,
                      borderColor: 'rgba(245, 179, 66, 0.55)',
                      color: '#f5b342',
                      background: 'rgba(245, 179, 66, 0.12)',
                    }}
                  >
                    {tr('База обновилась', 'DB updated')}
                  </span>
                ) : null}
              </div>

              <div className="pots-actions-group">
                <div className="pd-popover-anchor" ref={datePopoverRef}>
                  <button
                    type="button"
                    className={`pd-btn xs ${isDateRangeActive(localDateRange) || datePopoverOpen ? 'active' : ''}`}
                    aria-expanded={datePopoverOpen}
                    onClick={() => {
                      setDatePopoverOpen((v) => !v);
                      setColsMenuOpen(false);
                    }}
                    title={tr('Фильтр отчёта и раздач по дате / последним X часам или дням', 'Filter by date range or last X hours / days')}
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
                  data-testid="pots-save-report-btn"
                  disabled={loading || !result}
                  onClick={() => openSaveModal('run')}
                  title={tr('Сохранить отчёт в папку текущей базы', 'Save report to a folder in this DB')}
                >
                  <Save size={12} />
                  {tr('Сохранить', 'Save')}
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

            {spotStatSpec ? (
              <div className="pots-spot-line-banner">
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
                  <Sparkles size={13} style={{ color: 'var(--accent)', flex: 'none' }} />
                  <span style={{ color: 'var(--text)' }}>
                    {spotStatLabel || describeSpotSpec(spotStatSpec)}
                  </span>
                  <span className="pd-badge" style={{ fontSize: 10 }}>
                    {spotStatMatch === 'opp' ? tr('Ситуация (opp)', 'Opp') : tr('Действие (act)', 'Act')}
                  </span>
                </div>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                  <button
                    type="button"
                    className="pd-btn xs"
                    disabled={loading}
                    onClick={() => {
                      const activeObj = activeSpotId != null ? mySpots.find((s) => s.preset_id === activeSpotId) : null;
                      openSaveSpotModal(activeObj ?? null);
                    }}
                  >
                    {tr('Изменить', 'Edit')}
                  </button>
                  <button
                    type="button"
                    className="pd-btn xs"
                    disabled={loading}
                    onClick={() => {
                      setSpotStatSpec(null);
                      setSpotStatMatch('act');
                      setSpotStatLabel('');
                      setActiveSpotId(null);
                      void runReport(
                        buildRequestPayload({ spot_stat_spec: null, spot_stat_match: null }),
                        undefined,
                        true
                      );
                    }}
                  >
                    {tr('Убрать условие линии', 'Remove line condition')}
                  </button>
                </div>
              </div>
            ) : null}

            {/* Active Filter Chips Bar (renders ONLY when filters/date/spot are active) */}
            {(() => {
              const activeSpotObj =
                activeSpotId != null ? mySpots.find((s) => s.preset_id === activeSpotId) ?? null : null;
              const chips: Array<{ key: string; label: string; onRemove: () => void }> = [];
              if (activeSpotObj) {
                chips.push({
                  key: 'spot',
                  label: `${tr('Спот', 'Spot')}: ${activeSpotObj.name}`,
                  onRemove: () => {
                    setActiveSpotId(null);
                    setSpotStatSpec(null);
                    setSpotStatMatch('act');
                    setSpotStatLabel('');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ spot_stat_spec: null, spot_stat_match: null }));
                  },
                });
              }
              if (isDateRangeActive(localDateRange)) {
                chips.push({
                  key: 'date',
                  label: formatDateRangeBadge(localDateRange, lang),
                  onRemove: () => handleLocalDateChange(EMPTY_DATE_RANGE, true),
                });
              }
              if (positions.length > 0) {
                chips.push({
                  key: 'pos',
                  label: `${tr('Поз', 'Pos')}: ${positions.join(', ')}`,
                  onRemove: () => {
                    setPositions([]);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload(undefined, undefined, { positions: [] }));
                  },
                });
              }
              if (localUnknownBuyin || localBuyinMin.trim() !== '' || localBuyinMax.trim() !== '') {
                const lbl = localUnknownBuyin
                  ? tr('Бай-ин: неизвестен', 'Buy-in: unknown')
                  : `${tr('Бай-ин', 'Buy-in')}: $${localBuyinMin || '0'}–$${localBuyinMax || '∞'}`;
                chips.push({
                  key: 'buyin',
                  label: lbl,
                  onRemove: () => {
                    setLocalBuyinMin('');
                    setLocalBuyinMax('');
                    setLocalUnknownBuyin(false);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload(undefined, undefined, { clearBuyin: true }));
                  },
                });
              }
              if (!isCashOnlyScope && (minStageX.trim() !== '' || maxStageX.trim() !== '')) {
                const lbl =
                  minStageX.trim() && maxStageX.trim()
                    ? `${tr('Стадия', 'Stage')}: ${minStageX}–${maxStageX}×`
                    : maxStageX.trim()
                    ? `${tr('Стадия', 'Stage')}: ≤${maxStageX}×`
                    : `${tr('Стадия', 'Stage')}: ${minStageX}×+`;
                chips.push({
                  key: 'stage_x',
                  label: lbl,
                  onRemove: () => {
                    setMinStageX('');
                    setMaxStageX('');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload(undefined, undefined, { clearStageX: true }));
                  },
                });
              }
              if (bbMatchesScope && (localMinBb.trim() !== '' || localMaxBb.trim() !== '')) {
                const pfx = isCashOnlyScope ? '$' : '';
                const lbl =
                  localMinBb.trim() && localMaxBb.trim()
                    ? `BB: ${pfx}${localMinBb}–${pfx}${localMaxBb}`
                    : localMaxBb.trim()
                    ? `BB: ≤${pfx}${localMaxBb}`
                    : `BB: ${pfx}${localMinBb}+`;
                chips.push({
                  key: 'bb',
                  label: lbl,
                  onRemove: () => {
                    setLocalMinBb('');
                    setLocalMaxBb('');
                    setBbKind(null);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload(undefined, undefined, { clearBb: true }));
                  },
                });
              }
              if (!isCashOnlyScope && (localMinLevel.trim() !== '' || localMaxLevel.trim() !== '')) {
                const lbl =
                  localMinLevel.trim() && localMaxLevel.trim()
                    ? `${tr('Ур.', 'Lvl')}: ${localMinLevel}–${localMaxLevel}`
                    : localMaxLevel.trim()
                    ? `${tr('Ур.', 'Lvl')}: ≤${localMaxLevel}`
                    : `${tr('Ур.', 'Lvl')}: ${localMinLevel}+`;
                chips.push({
                  key: 'level',
                  label: lbl,
                  onRemove: () => {
                    setLocalMinLevel('');
                    setLocalMaxLevel('');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload(undefined, undefined, { clearLevel: true }));
                  },
                });
              }
              if (minStack || maxStack) {
                chips.push({
                  key: 'stack',
                  label: `${tr('Стек', 'Stack')}: ${minStack || '0'}–${maxStack || '∞'} bb`,
                  onRemove: () => {
                    setMinStack('');
                    setMaxStack('');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ min_stack_bb: null, max_stack_bb: null }));
                  },
                });
              }
              if (minPot || maxPot) {
                chips.push({
                  key: 'pot',
                  label: `${tr('Банк', 'Pot')}: ${minPot || '0'}–${maxPot || '∞'} bb`,
                  onRemove: () => {
                    setMinPot('');
                    setMaxPot('');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ min_pot_bb: null, max_pot_bb: null }));
                  },
                });
              }
              if (minWon || minLost || minAbsNet) {
                const parts = [
                  minWon ? `≥+${minWon}` : '',
                  minLost ? `≤−${minLost}` : '',
                  minAbsNet ? `|±|≥${minAbsNet}` : '',
                ]
                  .filter(Boolean)
                  .join(' ');
                chips.push({
                  key: 'net',
                  label: `Net ${parts} bb`,
                  onRemove: () => {
                    setMinWon('');
                    setMinLost('');
                    setMinAbsNet('');
                    setActiveQuick('custom');
                    void runReport(
                      buildRequestPayload({ min_won_bb: null, min_lost_bb: null, min_abs_net_bb: null })
                    );
                  },
                });
              }
              if (minInv || maxInv) {
                chips.push({
                  key: 'inv',
                  label: `${tr('Влож', 'Inv')}: ${minInv || '0'}–${maxInv || '∞'} bb`,
                  onRemove: () => {
                    setMinInv('');
                    setMaxInv('');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ min_invested_bb: null, max_invested_bb: null }));
                  },
                });
              }
              if (potTypes.length > 0) {
                chips.push({
                  key: 'potTypes',
                  label: potTypes.join(', ').toUpperCase(),
                  onRemove: () => {
                    setPotTypes([]);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ pot_types: [] }));
                  },
                });
              }
              if (stasTags.length > 0) {
                chips.push({
                  key: 'stas',
                  label: `${tr('Зона', 'Zone')}: ${stasTags.join(', ')}`,
                  onRemove: () => {
                    setStasTags([]);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ stas_tags: [] }));
                  },
                });
              }
              if (flopPlayers !== 'any') {
                chips.push({
                  key: 'flopPl',
                  label: `${tr('Флоп', 'Flop')}: ${flopPlayers}`,
                  onRemove: () => {
                    setFlopPlayers('any');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ flop_players: 'any' }));
                  },
                });
              }
              if (sawFlop !== 'any') {
                chips.push({
                  key: 'sawFlop',
                  label: sawFlop === 'only' ? tr('С флопом', 'Saw Flop') : tr('Без флопа', 'No Flop'),
                  onRemove: () => {
                    setSawFlop('any');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ saw_flop: 'any' }));
                  },
                });
              }
              if (allinPreflop !== 'any') {
                chips.push({
                  key: 'aiphy',
                  label: allinPreflop === 'only' ? tr('Олл-ин PF', 'AI PF') : tr('Без AI PF', 'No AI PF'),
                  onRemove: () => {
                    setAllinPreflop('any');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ allin_preflop: 'any' }));
                  },
                });
              }
              if (wentToSd !== 'any') {
                chips.push({
                  key: 'sd',
                  label: wentToSd === 'only' ? tr('Только SD', 'SD Only') : tr('Без SD', 'No SD'),
                  onRemove: () => {
                    setWentToSd('any');
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ went_to_sd: 'any' }));
                  },
                });
              }
              if (vpipOnly) {
                chips.push({
                  key: 'vpip',
                  label: 'VPIP',
                  onRemove: () => {
                    setVpipOnly(false);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ vpip_only: false }));
                  },
                });
              }
              if (bustedOnly) {
                chips.push({
                  key: 'bust',
                  label: tr('Вылет', 'Bust'),
                  onRemove: () => {
                    setBustedOnly(false);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload({ busted_only: false }));
                  },
                });
              }
              if (onlyHoleCards) {
                chips.push({
                  key: 'cards',
                  label: tr('С картами', 'Known Cards'),
                  onRemove: () => {
                    setOnlyHoleCards(false);
                    setActiveQuick('custom');
                    void runReport(buildRequestPayload(undefined, undefined, { onlyHoleCards: false }));
                  },
                });
              }
              if (chips.length === 0) return null;
              return (
                <div className="pots-active-chips" data-testid="pots-active-chips">
                  {chips.map((c) => (
                    <button
                      key={c.key}
                      type="button"
                      className="pots-chip-rm"
                      disabled={loading}
                      onClick={c.onRemove}
                      title={tr('Снять фильтр', 'Remove filter')}
                    >
                      <span>{c.label}</span>
                      <X size={11} />
                    </button>
                  ))}
                  {chips.length > 1 ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost"
                      disabled={loading}
                      onClick={() => resetAllFilters()}
                    >
                      {tr('Сбросить всё', 'Clear all')}
                    </button>
                  ) : null}
                </div>
              );
            })()}

          {/* Expandable Deep Customization Panel (crisp 3-column layout, compact stage/blinds filters) */}
          {configOpen ? (() => {
            const effectiveStageMode: 'stage_x' | 'bb' | 'level' = isCashOnlyScope ? 'bb' : stageMode;
            const hasStageX = Boolean(minStageX.trim() || maxStageX.trim());
            const hasBbFilter =
              bbMatchesScope && Boolean(localMinBb.trim() || localMaxBb.trim());
            const hasLevelFilter = Boolean(localMinLevel.trim() || localMaxLevel.trim());
            const hasCustomEdges =
              stackEdgesText.trim() !== DEFAULT_STACK_EDGES ||
              potEdgesText.trim() !== DEFAULT_POT_EDGES;

            const stageQuickItems =
              effectiveStageMode === 'stage_x'
                ? ([
                    { key: 'sx_lt2', label: '≤2×', min: '', max: '2' },
                    { key: 'sx_2_5', label: '2–5×', min: '2', max: '5' },
                    { key: 'sx_5_15', label: '5–15×', min: '5', max: '15' },
                    { key: 'sx_15p', label: '15×+', min: '15', max: '' },
                  ] as const)
                : effectiveStageMode === 'bb'
                ? isCashOnlyScope
                  ? ([
                      { key: 'bb_nl25', label: '≤$0.25', min: '', max: '0.25' },
                      { key: 'bb_nl100', label: '$0.5–1', min: '0.5', max: '1' },
                      { key: 'bb_nl500', label: '$2–5', min: '2', max: '5' },
                      { key: 'bb_nl1k', label: '$10+', min: '10', max: '' },
                    ] as const)
                  : ([
                      { key: 'bb_400', label: '≤400', min: '', max: '400' },
                      { key: 'bb_2k', label: '400–2k', min: '400', max: '2000' },
                      { key: 'bb_10k', label: '2k–10k', min: '2000', max: '10000' },
                      { key: 'bb_10kp', label: '10k+', min: '10000', max: '' },
                    ] as const)
                : ([
                    { key: 'lvl_1_10', label: '1–10', min: '1', max: '10' },
                    { key: 'lvl_11_20', label: '11–20', min: '11', max: '20' },
                    { key: 'lvl_21_30', label: '21–30', min: '21', max: '30' },
                    { key: 'lvl_31p', label: '31+', min: '31', max: '' },
                  ] as const);

            const curStageMin =
              effectiveStageMode === 'stage_x'
                ? minStageX
                : effectiveStageMode === 'bb'
                ? bbMatchesScope
                  ? localMinBb
                  : ''
                : localMinLevel;
            const curStageMax =
              effectiveStageMode === 'stage_x'
                ? maxStageX
                : effectiveStageMode === 'bb'
                ? bbMatchesScope
                  ? localMaxBb
                  : ''
                : localMaxLevel;

            const setStageRange = (nextMin: string, nextMax: string) => {
              if (effectiveStageMode === 'stage_x') {
                setMinStageX(nextMin);
                setMaxStageX(nextMax);
              } else if (effectiveStageMode === 'bb') {
                setLocalMinBb(nextMin);
                setLocalMaxBb(nextMax);
                setBbKind(explicitFormatKind);
              } else {
                setLocalMinLevel(nextMin);
                setLocalMaxLevel(nextMax);
              }
              setActiveQuick('custom');
            };

            return (
              <div className="pots-config-shell" data-testid="pots-config-panel">
                <div className="pots-config-grid">
                  {/* Column 1: Positions, Buy-in, Stage & Blinds */}
                  <div className="pots-cfg-card">
                    <div className="pots-cfg-head">
                      <span className="pots-cfg-pip" />
                      <span>
                        {isCashOnlyScope
                          ? tr('Позиции и лимит', 'Positions & Stakes')
                          : tr('Турнир и стол', 'Tournament & Table')}
                      </span>
                    </div>

                    <div className="pots-pos-grid">
                      {ALL_POSITIONS.map((pos) => {
                        const active = positions.includes(pos);
                        return (
                          <button
                            key={pos}
                            type="button"
                            className={`pd-btn xs pots-pos-btn ${active ? 'active' : ''}`}
                            aria-pressed={active}
                            onClick={() => {
                              setPositions((prev) =>
                                prev.includes(pos) ? prev.filter((p) => p !== pos) : [...prev, pos]
                              );
                              setActiveQuick('custom');
                            }}
                          >
                            {pos}
                          </button>
                        );
                      })}
                    </div>

                    {!isCashOnlyScope ? (
                      <>
                        <div className="pots-cfg-divider" />
                        <div className="pots-cfg-section" data-testid="pots-buyin-filter">
                          <div className="pots-cfg-kv-row">
                            <span className="pots-cfg-sublabel">{tr('Бай-ин ($)', 'Buy-in ($)')}</span>
                            <div className="pots-range-pair">
                              <input
                                type="number"
                                min={0}
                                step="any"
                                className="pd-input xs"
                                data-testid="pots-buyin-min"
                                placeholder={tr('от $', 'min $')}
                                value={localBuyinMin}
                                onChange={(e) => {
                                  setLocalBuyinMin(e.target.value);
                                  setLocalUnknownBuyin(false);
                                  setActiveQuick('custom');
                                }}
                              />
                              <span className="pots-range-sep">–</span>
                              <input
                                type="number"
                                min={0}
                                step="any"
                                className="pd-input xs"
                                data-testid="pots-buyin-max"
                                placeholder={tr('до $', 'max $')}
                                value={localBuyinMax}
                                onChange={(e) => {
                                  setLocalBuyinMax(e.target.value);
                                  setLocalUnknownBuyin(false);
                                  setActiveQuick('custom');
                                }}
                              />
                            </div>
                          </div>
                          <div className="pots-buyin-chips">
                            {BUYIN_QUICK_PRESETS.map((p) => {
                              const isActive = p.unknown
                                ? localUnknownBuyin
                                : !localUnknownBuyin && localBuyinMin === p.minUsd && localBuyinMax === p.maxUsd;
                              return (
                                <button
                                  key={p.key}
                                  type="button"
                                  className={`pd-btn xs pots-chip-mini ${isActive ? 'active' : ''}`}
                                  data-testid={`pots-buyin-chip-${p.key}`}
                                  aria-pressed={isActive}
                                  onClick={() => {
                                    if (isActive) {
                                      setLocalBuyinMin('');
                                      setLocalBuyinMax('');
                                      setLocalUnknownBuyin(false);
                                    } else {
                                      setLocalBuyinMin(p.minUsd);
                                      setLocalBuyinMax(p.maxUsd);
                                      setLocalUnknownBuyin(p.unknown);
                                    }
                                    setActiveQuick('custom');
                                  }}
                                >
                                  {tr(p.ru, p.en)}
                                </button>
                              );
                            })}
                          </div>
                        </div>
                      </>
                    ) : null}

                    <div className="pots-cfg-divider" />
                    <div className="pots-cfg-section" data-testid="pots-stage-filter">
                      <div className="pots-cfg-subhead">
                        <span className="pots-cfg-sublabel">
                          {isCashOnlyScope
                            ? tr('Большой блайнд ($)', 'Big Blind ($)')
                            : tr('Стадия / Блайнды', 'Stage / Blinds')}
                        </span>
                        {!isCashOnlyScope ? (
                          <div className="pots-stage-seg" role="tablist" aria-label={tr('Режим стадии', 'Stage mode')}>
                            {(
                              [
                                { id: 'stage_x', label: tr('× Старт', '× Start'), activeDot: hasStageX },
                                { id: 'bb', label: 'BB', activeDot: hasBbFilter },
                                { id: 'level', label: tr('Ур.', 'Lvl'), activeDot: hasLevelFilter },
                              ] as const
                            ).map((m) => {
                              const selected = effectiveStageMode === m.id;
                              return (
                                <button
                                  key={m.id}
                                  type="button"
                                  role="tab"
                                  aria-selected={selected}
                                  data-testid={`stage-mode-${m.id}`}
                                  className={`pots-stage-tab ${selected ? 'active' : ''}`}
                                  onClick={() => setStageMode(m.id)}
                                >
                                  <span>{m.label}</span>
                                  {m.activeDot && !selected ? <span className="pots-seg-dot" /> : null}
                                </button>
                              );
                            })}
                          </div>
                        ) : null}
                      </div>

                      <div className="pots-range-pair">
                        <input
                          type="number"
                          min={effectiveStageMode === 'level' ? 1 : 0}
                          step={effectiveStageMode === 'level' ? 1 : 'any'}
                          className="pd-input xs"
                          data-testid="stage-input-min"
                          placeholder={
                            effectiveStageMode === 'stage_x'
                              ? tr('от ×', 'min ×')
                              : effectiveStageMode === 'level'
                              ? tr('от ур.', 'min lvl')
                              : isCashOnlyScope
                              ? tr('от $', 'min $')
                              : tr('от BB', 'min BB')
                          }
                          value={curStageMin}
                          onChange={(e) => setStageRange(e.target.value, curStageMax)}
                        />
                        <span className="pots-range-sep">–</span>
                        <input
                          type="number"
                          min={effectiveStageMode === 'level' ? 1 : 0}
                          step={effectiveStageMode === 'level' ? 1 : 'any'}
                          className="pd-input xs"
                          data-testid="stage-input-max"
                          placeholder={
                            effectiveStageMode === 'stage_x'
                              ? tr('до ×', 'max ×')
                              : effectiveStageMode === 'level'
                              ? tr('до ур.', 'max lvl')
                              : isCashOnlyScope
                              ? tr('до $', 'max $')
                              : tr('до BB', 'max BB')
                          }
                          value={curStageMax}
                          onChange={(e) => setStageRange(curStageMin, e.target.value)}
                        />
                      </div>

                      <div className="pots-quick-4">
                        {stageQuickItems.map((q) => {
                          const isActive = curStageMin === q.min && curStageMax === q.max;
                          return (
                            <button
                              key={q.key}
                              type="button"
                              className={`pd-btn xs pots-chip-mini ${isActive ? 'active' : ''}`}
                              data-testid={`stage-quick-${q.key}`}
                              aria-pressed={isActive}
                              onClick={() => setStageRange(isActive ? '' : q.min, isActive ? '' : q.max)}
                            >
                              {q.label}
                            </button>
                          );
                        })}
                      </div>

                      {!isCashOnlyScope && effectiveStageMode !== 'bb' ? (
                        <div className="pots-cfg-hint">
                          {effectiveStageMode === 'stage_x'
                            ? tr('Ср. стек стола ÷ старт · все румы', 'Avg table stack ÷ start · all rooms')
                            : tr('Только румы с уровнем в HH (PS, WPN, GG, Winamax)', 'Rooms with level in HH (PS, WPN, GG, Winamax)')}
                        </div>
                      ) : null}
                    </div>
                  </div>

                  {/* Column 2: Stacks, Pot, Invested, ±bb Threshold & Collapsible Bucket Edges */}
                  <div className="pots-cfg-card">
                    <div className="pots-cfg-head">
                      <span className="pots-cfg-pip" />
                      <span>{tr('Стек, банк и порог ±bb', 'Stacks, Pot & ±bb')}</span>
                    </div>

                    <div className="pots-cfg-section">
                      <div className="pots-cfg-kv-row">
                        <PdSelect
                          size="xs"
                          fullWidth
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
                        <div className="pots-range-pair">
                          <input
                            className="pd-input xs"
                            placeholder={tr('от bb', 'min bb')}
                            value={minStack}
                            onChange={(e) => {
                              setMinStack(e.target.value);
                              setActiveQuick('custom');
                            }}
                          />
                          <span className="pots-range-sep">–</span>
                          <input
                            className="pd-input xs"
                            placeholder={tr('до bb', 'max bb')}
                            value={maxStack}
                            onChange={(e) => {
                              setMaxStack(e.target.value);
                              setActiveQuick('custom');
                            }}
                          />
                        </div>
                      </div>

                      <div className="pots-cfg-kv-row">
                        <span className="pots-cfg-sublabel">{tr('Банк (bb)', 'Pot (bb)')}</span>
                        <div className="pots-range-pair">
                          <input
                            className="pd-input xs"
                            placeholder={tr('от', 'min')}
                            value={minPot}
                            onChange={(e) => {
                              setMinPot(e.target.value);
                              setActiveQuick('custom');
                            }}
                          />
                          <span className="pots-range-sep">–</span>
                          <input
                            className="pd-input xs"
                            placeholder={tr('до', 'max')}
                            value={maxPot}
                            onChange={(e) => {
                              setMaxPot(e.target.value);
                              setActiveQuick('custom');
                            }}
                          />
                        </div>
                      </div>

                      <div className="pots-cfg-kv-row">
                        <span className="pots-cfg-sublabel">{tr('Вложено (bb)', 'Invested (bb)')}</span>
                        <div className="pots-range-pair">
                          <input
                            className="pd-input xs"
                            placeholder={tr('от', 'min')}
                            value={minInv}
                            onChange={(e) => {
                              setMinInv(e.target.value);
                              setActiveQuick('custom');
                            }}
                          />
                          <span className="pots-range-sep">–</span>
                          <input
                            className="pd-input xs"
                            placeholder={tr('до', 'max')}
                            value={maxInv}
                            onChange={(e) => {
                              setMaxInv(e.target.value);
                              setActiveQuick('custom');
                            }}
                          />
                        </div>
                      </div>
                    </div>

                    <div className="pots-cfg-divider" />
                    <div className="pots-cfg-section">
                      <div className="pots-cfg-subhead">
                        <span className="pots-cfg-sublabel">{tr('Порог результата (bb)', 'Net Threshold (bb)')}</span>
                        <div style={{ width: 124 }}>
                          <PdSelect
                            size="xs"
                            fullWidth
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
                      </div>
                      <div className="pots-net-3">
                        <input
                          className="pd-input xs"
                          placeholder={tr('Выигр ≥', 'Won ≥')}
                          value={minWon}
                          onChange={(e) => {
                            setMinWon(e.target.value);
                            setActiveQuick('custom');
                          }}
                        />
                        <input
                          className="pd-input xs"
                          placeholder={tr('Проигр ≥', 'Lost ≥')}
                          value={minLost}
                          onChange={(e) => {
                            setMinLost(e.target.value);
                            setActiveQuick('custom');
                          }}
                        />
                        <input
                          className="pd-input xs"
                          placeholder="|Net| ≥"
                          value={minAbsNet}
                          onChange={(e) => {
                            setMinAbsNet(e.target.value);
                            setActiveQuick('custom');
                          }}
                        />
                      </div>
                    </div>

                    <div className="pots-cfg-divider" />
                    <div className="pots-cfg-section">
                      <button
                        type="button"
                        className="pots-buckets-toggle"
                        data-testid="btn-toggle-bucket-edges"
                        aria-expanded={bucketsOpen}
                        onClick={() => setBucketsOpen((v) => !v)}
                      >
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                          {bucketsOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                          <span>{tr('Границы бакетов (таблицы)', 'Table Bucket Edges')}</span>
                        </span>
                        {hasCustomEdges ? (
                          <span className="pd-badge" style={{ fontSize: 10 }}>
                            {tr('изм.', 'custom')}
                          </span>
                        ) : null}
                      </button>
                      {bucketsOpen ? (
                        <div className="pots-buckets-body" data-testid="pots-bucket-edges-body">
                          <label className="pots-field-col">
                            <span>{tr('Бакеты стека (bb)', 'Stack bucket edges (bb)')}</span>
                            <input
                              className="pd-input xs"
                              value={stackEdgesText}
                              onChange={(e) => {
                                setStackEdgesText(e.target.value);
                                setActiveQuick('custom');
                              }}
                              placeholder={DEFAULT_STACK_EDGES}
                            />
                          </label>
                          <label className="pots-field-col">
                            <span>{tr('Бакеты банка (bb)', 'Pot bucket edges (bb)')}</span>
                            <input
                              className="pd-input xs"
                              value={potEdgesText}
                              onChange={(e) => {
                                setPotEdgesText(e.target.value);
                                setActiveQuick('custom');
                              }}
                              placeholder={DEFAULT_POT_EDGES}
                            />
                          </label>
                        </div>
                      ) : null}
                    </div>
                  </div>

                  {/* Column 3: Pot Type, Structured 2x2 Conditions & Toggle Pills */}
                  <div className="pots-cfg-card">
                    <div className="pots-cfg-head">
                      <span className="pots-cfg-pip" />
                      <span>{tr('Спот и структура', 'Spot & Structure')}</span>
                    </div>

                    <div className="pots-cfg-section">
                      <span className="pots-cfg-sublabel">{tr('Тип банка', 'Pot Type')}</span>
                      <div className="pots-pottype-row">
                        {(
                          [
                            ['srp', 'SRP'],
                            ['three_bet', '3-Bet'],
                            ['four_bet_plus', '4-Bet+'],
                            ['bvb', 'BvB'],
                            ['limped', tr('Лимп', 'Limped')],
                          ] as const
                        ).map(([k, lbl]) => {
                          const active = potTypes.includes(k);
                          return (
                            <button
                              key={k}
                              type="button"
                              className={`pd-btn xs pots-chip-mini ${active ? 'active' : ''}`}
                              aria-pressed={active}
                              onClick={() => {
                                setPotTypes((prev) =>
                                  prev.includes(k) ? prev.filter((x) => x !== k) : [...prev, k]
                                );
                                setActiveQuick('custom');
                              }}
                            >
                              {lbl}
                            </button>
                          );
                        })}
                      </div>
                    </div>

                    <div className="pots-cfg-divider" />
                    <div className="pots-cond-grid">
                      <div className="pots-cond-field">
                        <span>{tr('Игроков на флопе', 'Flop Players')}</span>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Игроки на флопе', 'Flop Players')}
                          value={flopPlayers}
                          options={[
                            { value: 'any', label: tr('Любое кол-во', 'Any') },
                            { value: 'hu', label: 'HU (2)' },
                            { value: 'three_way', label: '3-way (3)' },
                            { value: 'multiway', label: tr('Мультивей 3+', 'Multiway 3+') },
                          ]}
                          onChange={(v) => {
                            setFlopPlayers(v as FlopPlayersFilter);
                            setActiveQuick('custom');
                          }}
                        />
                      </div>
                      <div className="pots-cond-field">
                        <span>{tr('Выход на флоп', 'Saw Flop')}</span>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Выход на флоп', 'Saw Flop')}
                          value={sawFlop}
                          options={[
                            { value: 'any', label: tr('Все раздачи', 'All Hands') },
                            { value: 'only', label: tr('С флопом', 'Saw Flop') },
                            { value: 'exclude', label: tr('Без флопа', 'No Flop') },
                          ]}
                          onChange={(v) => {
                            setSawFlop(v as TriFilter);
                            setActiveQuick('custom');
                          }}
                        />
                      </div>
                      <div className="pots-cond-field">
                        <span>{tr('Олл-ин префлоп', 'All-in Preflop')}</span>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Олл-ин префлоп', 'All-in Preflop')}
                          value={allinPreflop}
                          options={[
                            { value: 'any', label: tr('Все раздачи', 'All Hands') },
                            { value: 'only', label: tr('Только AI PF', 'AI PF Only') },
                            { value: 'exclude', label: tr('Без AI PF', 'No AI PF') },
                          ]}
                          onChange={(v) => {
                            setAllinPreflop(v as TriFilter);
                            setActiveQuick('custom');
                          }}
                        />
                      </div>
                      <div className="pots-cond-field">
                        <span>{tr('Шоудаун', 'Showdown')}</span>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Шоудаун', 'Showdown')}
                          value={wentToSd}
                          options={[
                            { value: 'any', label: tr('Все раздачи', 'All Hands') },
                            { value: 'only', label: tr('Только SD', 'SD Only') },
                            { value: 'exclude', label: tr('Без SD', 'No SD') },
                          ]}
                          onChange={(v) => {
                            setWentToSd(v as TriFilter);
                            setActiveQuick('custom');
                          }}
                        />
                      </div>
                    </div>

                    <div className="pots-cfg-divider" />
                    <div className="pots-flags-row">
                      <button
                        type="button"
                        className={`pots-flag-pill ${vpipOnly ? 'active' : ''}`}
                        aria-pressed={vpipOnly}
                        onClick={() => {
                          setVpipOnly((v) => !v);
                          setActiveQuick('custom');
                        }}
                      >
                        VPIP
                      </button>
                      {!isCashOnlyScope ? (
                        <button
                          type="button"
                          className={`pots-flag-pill ${bustedOnly ? 'active' : ''}`}
                          aria-pressed={bustedOnly}
                          onClick={() => {
                            setBustedOnly((v) => !v);
                            setActiveQuick('custom');
                          }}
                        >
                          {tr('Вылет', 'Bust')}
                        </button>
                      ) : null}
                      <button
                        type="button"
                        className={`pots-flag-pill ${onlyHoleCards ? 'active' : ''}`}
                        aria-pressed={onlyHoleCards}
                        onClick={() => {
                          setOnlyHoleCards((v) => !v);
                          setActiveQuick('custom');
                        }}
                      >
                        {tr('С картами', 'Known Cards')}
                      </button>
                    </div>
                  </div>
                </div>

                <div className="pots-cfg-footer">
                  <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                    <button
                      type="button"
                      className="pd-btn xs"
                      disabled={loading}
                      onClick={() => openSaveSpotModal(null)}
                    >
                      <Plus size={12} />
                      {tr('Сохранить как спот', 'Save as Spot')}
                    </button>
                    <button
                      type="button"
                      className="pd-btn xs"
                      disabled={loading}
                      onClick={() => openSaveModal('preset')}
                    >
                      <BookmarkPlus size={12} />
                      {tr('Сохранить как шаблон', 'Save as Template')}
                    </button>
                    {activeFilterCount > 0 ? (
                      <button
                        type="button"
                        className="pd-btn xs ghost"
                        disabled={loading}
                        onClick={() => resetAllFilters()}
                      >
                        <RotateCcw size={11} />
                        {tr('Сбросить', 'Reset')}
                      </button>
                    ) : null}
                  </div>
                  <button
                    type="button"
                    className="pd-btn xs gold"
                    data-testid="btn-apply-pots-filters"
                    disabled={loading}
                    onClick={() => void runReport(undefined, undefined, true)}
                  >
                    <Play size={12} />
                    {tr('Применить фильтры', 'Apply Filters')}
                  </button>
                </div>
              </div>
            );
          })() : null}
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
            <button
              type="button"
              className="pd-btn gold"
              onClick={() =>
                void runReport(
                  buildRequestPayload({
                    save: true,
                    title: tr(`Банки и позиции · ${subjectLabel}`, `Pots & Positions · ${subjectLabel}`),
                  })
                )
              }
            >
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
                    ['hand_strength', tr('Сила руки', 'Hand Strength')],
                    ...(result.by_br_stage?.length
                      ? ([['br_stage', tr('Стадии BR', 'BR Stages')]] as const)
                      : []),
                    ...(result.mtt_entries
                      ? ([['mtt_entries', tr('Турниры и входы', 'Tournaments & Entries')]] as const)
                      : []),
                  ] as ReadonlyArray<readonly [BreakdownTab, string]>
                ).map(([id, lbl]) => (
                  <button
                    key={id}
                    type="button"
                    role="tab"
                    data-testid={`pots-tab-${id}`}
                    aria-selected={breakdownTab === id}
                    aria-pressed={breakdownTab === id}
                    onClick={() => {
                      setBreakdownTab(id);
                      setBreakdownSort(null);
                    }}
                  >
                    {lbl}
                  </button>
                ))}
              </div>
              {breakdownTab === 'hand_strength' ? (
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  <div className="pd-seg sm" role="group" aria-label={tr('Улица оценки силы руки', 'Hand strength street')}>
                    {(
                      [
                        ['last', tr('Итоговая', 'Final')],
                        ['flop', tr('Флоп', 'Flop')],
                        ['turn', tr('Тёрн', 'Turn')],
                        ['river', tr('Ривер', 'River')],
                      ] as const
                    ).map(([stKey, stLbl]) => (
                      <button
                        key={stKey}
                        type="button"
                        className={handStrengthStreet === stKey ? 'active' : ''}
                        aria-pressed={handStrengthStreet === stKey}
                        disabled={loading}
                        onClick={() => {
                          if (handStrengthStreet === stKey) return;
                          setHandStrengthStreet(stKey);
                          const keepOtherDrill = !activeDrill?.key.startsWith('hand_strength:');
                          void runReport(
                            buildRequestPayload({ hand_strength_street: stKey }),
                            undefined,
                            keepOtherDrill
                          );
                        }}
                      >
                        {stLbl}
                      </button>
                    ))}
                  </div>
                  <span className="faint" style={{ fontSize: 11.5 }}>
                    {tr('Клик по строке отфильтрует раздачи', 'Click a row to filter hands')}
                  </span>
                </div>
              ) : result.mtt_entries && !result.mtt_entries.needs_backfill && !result.mtt_entries.limit_exceeded && breakdownTab !== 'mtt_entries' ? (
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
                if (mtt.limit_exceeded) {
                  const handLim = mtt.hand_limit && mtt.hand_limit > 0 ? mtt.hand_limit : 2000000;
                  return (
                    <div
                      data-testid="mtt-limit-exceeded"
                      style={{
                        padding: '14px 16px',
                        display: 'grid',
                        gap: 4,
                      }}
                    >
                      <b style={{ fontSize: 13 }}>
                        {tr('Слишком большая выборка для списка турниров', 'Sample too large for tournament list')}
                      </b>
                      <span className="dim" style={{ fontSize: 12 }}>
                        {tr(
                          `В выборке больше ${fmtInt(handLim)} MTT-раздач — сузьте период (например, 7d / 30d), фильтры или выберите конкретного игрока.`,
                          `Selection exceeds ${fmtInt(handLim)} MTT hands — narrow the date range (e.g. 7d / 30d), add filters, or select a specific player.`
                        )}
                      </span>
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

                    {mtt.tournaments && mtt.tournaments.length > 0 ? (
                      (() => {
                        const rawTourneys = mtt.tournaments ?? [];
                        const distinctPlayers = new Set(
                          rawTourneys.map((t) => (t.player_name ?? '').trim()).filter(Boolean)
                        );
                        const showTourneyPlayerCol =
                          effectiveSubject.kind === 'alias' || effectiveSubject.kind === 'all' || distinctPlayers.size > 1;
                        const qTourney = rawTourneys.length > 10 ? mttSearch.trim().toLowerCase() : '';
                        const filteredTourneys = qTourney
                          ? rawTourneys.filter((t) => {
                              const title = (t.title ?? '').toLowerCase();
                              const pName = (t.player_name ?? '').toLowerCase();
                              const hash = t.tournament_hash.toLowerCase();
                              return title.includes(qTourney) || pName.includes(qTourney) || hash.includes(qTourney);
                            })
                          : rawTourneys;
                        const sortedTourneys = [...filteredTourneys].sort((a, b) => {
                          const { col, dir } = mttSort;
                          const mul = dir === 'desc' ? -1 : 1;
                          switch (col) {
                            case 'first_ts':
                              return (a.first_ts - b.first_ts) * mul || b.last_ts - a.last_ts;
                            case 'player_name':
                              return (
                                (a.player_name ?? '').localeCompare(b.player_name ?? '') * mul ||
                                b.first_ts - a.first_ts
                              );
                            case 'game_format':
                              return (
                                formatLabel(FORMAT_CODE_TO_KEY[a.game_format] ?? 'mtt', lang).localeCompare(
                                  formatLabel(FORMAT_CODE_TO_KEY[b.game_format] ?? 'mtt', lang)
                                ) * mul || b.first_ts - a.first_ts
                              );
                            case 'buyin_usd_cents': {
                              const va = a.buyin_known
                                ? a.buyin_usd_cents > 0
                                  ? a.buyin_usd_cents
                                  : a.buyin_cents
                                : null;
                              const vb = b.buyin_known
                                ? b.buyin_usd_cents > 0
                                  ? b.buyin_usd_cents
                                  : b.buyin_cents
                                : null;
                              return cmpNullableNum(va, vb, dir) || b.first_ts - a.first_ts;
                            }
                            case 'hands':
                              return (a.hands - b.hands) * mul || b.first_ts - a.first_ts;
                            case 'entries':
                              return (a.entries - b.entries) * mul || b.first_ts - a.first_ts;
                            case 'start_stack_bb':
                              return cmpNullableNum(a.start_stack_bb, b.start_stack_bb, dir) || b.first_ts - a.first_ts;
                            case 'net_bb':
                              return (a.net_bb - b.net_bb) * mul || b.first_ts - a.first_ts;
                            case 'ev_bb':
                              return (a.ev_bb - b.ev_bb) * mul || b.first_ts - a.first_ts;
                          }
                        });
                        const toggleMttCol = (col: MttSortCol) => {
                          setMttSort((cur) => {
                            if (cur.col === col) {
                              return { col, dir: cur.dir === 'desc' ? 'asc' : 'desc' };
                            }
                            return {
                              col,
                              dir: col === 'player_name' || col === 'game_format' ? 'asc' : 'desc',
                            };
                          });
                        };
                        const mttArrow = (col: MttSortCol) =>
                          mttSort.col === col ? (
                            <span className="pots-th-arrow">{mttSort.dir === 'desc' ? '↓' : '↑'}</span>
                          ) : null;
                        return (
                          <>
                            <div className="pots-mtt-bar">
                              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 10, flexWrap: 'wrap' }}>
                                <b style={{ fontSize: 12.5 }}>
                                  {tr('Сыгранные турниры', 'Played Tournaments')}
                                </b>
                                {rawTourneys.length > 10 ? (
                                  <div style={{ position: 'relative' }}>
                                    <Search
                                      size={11}
                                      style={{
                                        position: 'absolute',
                                        left: 7,
                                        top: '50%',
                                        transform: 'translateY(-50%)',
                                        color: 'var(--faint)',
                                        pointerEvents: 'none',
                                      }}
                                    />
                                    <input
                                      className="pd-input xs"
                                      data-testid="mtt-search-input"
                                      style={{ width: 190, paddingLeft: 23 }}
                                      placeholder={tr('Поиск турнира / игрока…', 'Search tourney / player…')}
                                      value={mttSearch}
                                      onChange={(e) => setMttSearch(e.target.value)}
                                    />
                                  </div>
                                ) : null}
                              </div>
                              <span className="faint" style={{ fontSize: 11.5 }}>
                                {mtt.total_tournaments_count != null && mtt.total_tournaments_count > rawTourneys.length
                                  ? tr(
                                      `Показано ${fmtInt(sortedTourneys.length)} из ${fmtInt(mtt.total_tournaments_count)}`,
                                      `Showing ${fmtInt(sortedTourneys.length)} of ${fmtInt(mtt.total_tournaments_count)}`
                                    )
                                  : tr(
                                      `${fmtInt(sortedTourneys.length)} турниров`,
                                      `${fmtInt(sortedTourneys.length)} tournaments`
                                    )}
                              </span>
                            </div>
                            <div className="pots-table-wrap">
                              <table className={`pots-table ${loading ? 'pots-table-loading' : ''}`} data-testid="mtt-tournaments-table">
                                <thead>
                                  <tr>
                                    <th
                                      className={`pots-th-sortable ${mttSort.col === 'first_ts' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-first_ts"
                                      onClick={() => toggleMttCol('first_ts')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>{tr('Турнир', 'Tournament')}</span>
                                        {mttArrow('first_ts')}
                                      </span>
                                    </th>
                                    {showTourneyPlayerCol ? (
                                      <th
                                        className={`pots-th-sortable ${mttSort.col === 'player_name' ? 'sorted' : ''}`}
                                        data-testid="mtt-col-player"
                                        onClick={() => toggleMttCol('player_name')}
                                      >
                                        <span className="pots-th-inner">
                                          <span>{tr('Игрок', 'Player')}</span>
                                          {mttArrow('player_name')}
                                        </span>
                                      </th>
                                    ) : null}
                                    <th
                                      className={`pots-th-sortable ${mttSort.col === 'game_format' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-game_format"
                                      onClick={() => toggleMttCol('game_format')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>{tr('Формат', 'Format')}</span>
                                        {mttArrow('game_format')}
                                      </span>
                                    </th>
                                    <th
                                      className={`pots-th-sortable ${mttSort.col === 'buyin_usd_cents' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-buyin_usd_cents"
                                      onClick={() => toggleMttCol('buyin_usd_cents')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>{tr('Бай-ин', 'Buy-in')}</span>
                                        {mttArrow('buyin_usd_cents')}
                                      </span>
                                    </th>
                                    <th
                                      className={`num pots-th-sortable ${mttSort.col === 'hands' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-hands"
                                      onClick={() => toggleMttCol('hands')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>{tr('Рук', 'Hands')}</span>
                                        {mttArrow('hands')}
                                      </span>
                                    </th>
                                    <th
                                      className={`num pots-th-sortable ${mttSort.col === 'entries' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-entries"
                                      onClick={() => toggleMttCol('entries')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>{tr('Входы', 'Entries')}</span>
                                        {mttArrow('entries')}
                                      </span>
                                    </th>
                                    <th
                                      className={`num pots-th-sortable ${mttSort.col === 'start_stack_bb' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-start_stack_bb"
                                      onClick={() => toggleMttCol('start_stack_bb')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>{tr('Старт BB', 'Start BB')}</span>
                                        {mttArrow('start_stack_bb')}
                                      </span>
                                    </th>
                                    <th
                                      className={`num pots-th-sortable ${mttSort.col === 'net_bb' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-net_bb"
                                      onClick={() => toggleMttCol('net_bb')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>Net BB</span>
                                        {mttArrow('net_bb')}
                                      </span>
                                    </th>
                                    <th
                                      className={`num pots-th-sortable ${mttSort.col === 'ev_bb' ? 'sorted' : ''}`}
                                      data-testid="mtt-sort-ev_bb"
                                      onClick={() => toggleMttCol('ev_bb')}
                                    >
                                      <span className="pots-th-inner">
                                        <span>EV BB</span>
                                        {mttArrow('ev_bb')}
                                      </span>
                                    </th>
                                    <th className="num">{tr('Реплеер', 'Replayer')}</th>
                                  </tr>
                                </thead>
                                <tbody>
                                  {sortedTourneys.map((t) => {
                                    const fmtKey = FORMAT_CODE_TO_KEY[t.game_format] ?? 'mtt';
                                    const buyinStr = fmtBuyin(
                                      t.buyin_cents,
                                      t.buyin_currency,
                                      t.buyin_known,
                                      t.buyin_usd_cents,
                                      lang
                                    );
                                    const titleStr = t.title?.trim() || `#${t.tournament_hash.slice(0, 8)}`;
                                    const pid = t.player_id && t.player_id > 0 ? t.player_id : 0;
                                    const rowKey = `${pid}:${t.room_id}:${t.tournament_hash}`;
                                    const loadingStart = loadingTourneyKey === `${rowKey}:start`;
                                    const loadingLate = loadingTourneyKey === `${rowKey}:late`;
                                    return (
                                      <tr key={rowKey} data-testid="mtt-tournament-row">
                                        <td style={{ maxWidth: 280 }}>
                                          <div
                                            style={{
                                              fontWeight: 600,
                                              whiteSpace: 'nowrap',
                                              overflow: 'hidden',
                                              textOverflow: 'ellipsis',
                                            }}
                                            title={titleStr}
                                          >
                                            {titleStr}
                                          </div>
                                          <div className="faint" style={{ fontSize: 10.8 }}>
                                            {fmtDateCompact(t.first_ts)}
                                          </div>
                                        </td>
                                        {showTourneyPlayerCol ? (
                                          <td
                                            data-testid="mtt-cell-player"
                                            style={{
                                              maxWidth: 160,
                                              whiteSpace: 'nowrap',
                                              overflow: 'hidden',
                                              textOverflow: 'ellipsis',
                                              fontWeight: 560,
                                            }}
                                            title={t.player_name || effectiveSubjectLabel}
                                          >
                                            {t.player_name || effectiveSubjectLabel}
                                          </td>
                                        ) : null}
                                        <td style={{ whiteSpace: 'nowrap' }}>
                                          <span className="pd-badge" style={{ fontSize: 10.5 }}>
                                            {formatLabel(fmtKey, lang)}
                                          </span>
                                        </td>
                                        <td className="num" style={{ textAlign: 'left', whiteSpace: 'nowrap' }}>
                                          {buyinStr}
                                        </td>
                                        <td className="num">{fmtInt(t.hands)}</td>
                                        <td className="num">
                                          {t.reentries > 0 ? `${fmtInt(t.entries)} (+${fmtInt(t.reentries)})` : fmtInt(t.entries)}
                                        </td>
                                        <td className="num">{fmtNum(t.start_stack_bb, 1)}</td>
                                        <td className="num" style={{ color: toneColor(t.net_bb), fontWeight: 600 }}>
                                          {fmtSigned(t.net_bb, 1)}
                                        </td>
                                        <td className="num" style={{ color: toneColor(t.ev_bb) }}>
                                          {fmtSigned(t.ev_bb, 1)}
                                        </td>
                                        <td className="num" style={{ whiteSpace: 'nowrap' }}>
                                          <div style={{ display: 'inline-flex', gap: 4 }}>
                                            <button
                                              type="button"
                                              className="pd-btn xs"
                                              data-testid="btn-tourney-watch"
                                              disabled={loadingTourneyKey != null}
                                              onClick={() => void handleOpenTournament(t, 'start')}
                                            >
                                              {loadingStart ? '…' : tr('Смотреть', 'Watch')}
                                            </button>
                                            {t.hands >= 2 ? (
                                              <button
                                                type="button"
                                                className="pd-btn xs gold"
                                                data-testid="btn-tourney-late"
                                                disabled={loadingTourneyKey != null}
                                                onClick={() => void handleOpenTournament(t, 'late')}
                                              >
                                                {loadingLate ? '…' : tr('С лейты', 'From Late')}
                                              </button>
                                            ) : null}
                                          </div>
                                        </td>
                                      </tr>
                                    );
                                  })}
                                </tbody>
                              </table>
                            </div>
                          </>
                        );
                      })()
                    ) : null}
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
              const bdArrow = (col: BreakdownSortKey) =>
                breakdownSort?.col === col ? (
                  <span className="pots-th-arrow">{breakdownSort.dir === 'desc' ? '↓' : '↑'}</span>
                ) : null;
              const bdTh = (col: BreakdownSortKey, label: string) => (
                <th
                  className={`num pots-th-sortable ${breakdownSort?.col === col ? 'sorted' : ''}`}
                  data-testid={`breakdown-sort-${col}`}
                  onClick={() => toggleBreakdownSort(col)}
                >
                  <span className="pots-th-inner">
                    <span>{label}</span>
                    {bdArrow(col)}
                  </span>
                </th>
              );
              return (
              <div className="pots-table-wrap">
                <table className={`pots-table ${loading ? 'pots-table-loading' : ''}`}>
                  <thead>
                    <tr>
                      <th>{tr('Группа', 'Group')}</th>
                      {bdTh('hands', tr('Руки', 'Hands'))}
                      {showCashCol ? bdTh('net_money', 'Net $') : null}
                      {bdTh('bb_per_100', 'bb/100')}
                      {bdTh('ev_bb_per_100', 'EV bb/100')}
                      {bdTh('nsd_bb_per_100', 'Non-SD bb/100')}
                      {bdTh('mean_pot_bb', tr('Ср. банк', 'Avg Pot'))}
                      {bdTh('mean_invested_bb', tr('Ср. влож.', 'Avg Inv'))}
                      {bdTh('win_pct', 'Win %')}
                    </tr>
                  </thead>
                  <tbody>
                    {sortedActiveRows.length === 0 ? (
                      <tr>
                        <td colSpan={emptyColSpan} className="faint" style={{ textAlign: 'center', padding: 14 }}>
                          {tr('Нет данных под выбранные фильтры', 'No hands matching filters')}
                        </td>
                      </tr>
                    ) : (
                      sortedActiveRows.map((r, idx) => {
                        const origIdx = activeRows.findIndex((x) => x.key === r.key);
                        const rowKey = `${breakdownTab}:${r.key}`;
                        const isSelected = activeDrill?.key === rowKey;
                        const wr = r.bb_per_100 ?? 0;
                        const barW = r.hands > 0 ? Math.min(44, (Math.abs(wr) / maxAbsBb100) * 44) : 0;
                        return (
                          <tr
                            key={r.key}
                            className={`${r.hands > 0 ? 'pots-row-click' : 'pots-row-empty'} ${isSelected ? 'pots-row-active' : ''}`}
                            onClick={() => handleSelectBucketRow(breakdownTab, r, origIdx >= 0 ? origIdx : idx)}
                          >
                            <td style={{ fontWeight: 600, whiteSpace: 'nowrap' }}>
                              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                                <span>
                                  {breakdownTab === 'br_stage'
                                    ? formatBrStageLabel(r.key, r.label, lang)
                                    : r.label}
                                </span>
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
                      : breakdownTab === 'hand_strength'
                        ? tr('Итого · сила руки', 'Total · hand strength')
                        : breakdownTab === 'br_stage'
                          ? tr('Итого · все стадии BR', 'Total · all BR stages')
                          : tr('Итого', 'Total')}
                  </span>
                ) : null}
              </div>

              <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                {/* Compact 3-preset bidirectional sort bar (all table headers remain sortable!) */}
                {(() => {
                  const sortButtons: Array<{
                    id: string;
                    primary: PotHandsSort;
                    reverse: PotHandsSort;
                    label: string;
                    title: string;
                  }> = [
                    {
                      id: 'date',
                      primary: 'date_desc',
                      reverse: 'date_asc',
                      label:
                        handsSort === 'date_asc'
                          ? tr('Новые ↑', 'Newest ↑')
                          : handsSort === 'date_desc'
                            ? tr('Новые ↓', 'Newest ↓')
                            : tr('Новые', 'Newest'),
                      title: tr(
                        'Сортировать по дате: Новые ↓ / Старые ↑',
                        'Sort by date: Newest ↓ / Oldest ↑'
                      ),
                    },
                    {
                      id: 'bb',
                      primary: 'won_desc',
                      reverse: 'lost_asc',
                      label:
                        handsSort === 'lost_asc'
                          ? 'Net bb ↑'
                          : handsSort === 'won_desc'
                            ? 'Net bb ↓'
                            : 'Net bb',
                      title: tr(
                        'Сортировать по Net bb (выигрыши ↓ / проигрыши ↑)',
                        'Sort by Net bb (won ↓ / lost ↑)'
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
                        'Сортировать по размеру банка в bb (↓ / ↑)',
                        'Sort by pot size in bb (↓ / ↑)'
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

                {onOpenExport && handsItems.length > 0 ? (
                  <button
                    type="button"
                    className="pd-btn xs"
                    data-testid="pots-export-btn"
                    onClick={() =>
                      onOpenExport({
                        mode: 'pot_report',
                        label: activeDrill
                          ? `${activeDrill.label} · ${effectiveSubjectLabel}`
                          : tr(`Банки · ${effectiveSubjectLabel}`, `Pots · ${effectiveSubjectLabel}`),
                        potReportReq: lastAppliedReqRef.current ?? buildRequestPayload(),
                        potDrill: activeDrill?.drill ?? null,
                        expectedDbUuid: resultDbUuidRef.current,
                        subject: effectiveSubject,
                        subjectLabel: effectiveSubjectLabel,
                      })
                    }
                    title={tr(
                      'Экспортировать все раздачи отчёта / спота (.txt / .zip)',
                      'Export all hands matching this report / drill (.txt / .zip)'
                    )}
                  >
                    <Download size={12} />
                    {tr('Экспорт', 'Export')}
                  </button>
                ) : null}

                {!IS_OFFLINE_BUILD && !isOfflineEdition() && bulochkaStatus?.connected && (onOpenStudySet || onSendHandsToVychitka) && handsItems.length > 0 ? (
                  <button
                    type="button"
                    className="pd-btn xs"
                    onClick={() => {
                      if (onOpenStudySet) {
                        setAiModalOpen(true);
                      } else {
                        onSendHandsToVychitka?.(
                          handsItems.map((h) => h.hand_uid),
                          activeDrill
                            ? `${activeDrill.label} · ${effectiveSubjectLabel}`
                            : tr(`Банки · ${effectiveSubjectLabel}`, `Pots · ${effectiveSubjectLabel}`)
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
                const activeCols = HAND_COL_DEFS.filter(
                  (c) => visibleCols.includes(c.id) && !(c.id === 'buyin' && Boolean(result?.summary.is_cash))
                );
                const isPloList = handsItems.some((h) => h.hole_cards.length >= 4);
                const hasAnyBulBadge = handsItems.some((h) => Boolean(handsBulBadges[String(h.hand_uid)]));
                return (
                  <>
                    <div className="pots-table-wrap">
                      <table className="pots-table pots-hands-table">
                        <colgroup>
                          {onToggleStar ? <col style={{ width: '26px' }} /> : null}
                          {activeCols.map((col) => {
                            const baseW =
                              col.id === 'cards' && isPloList && colWidths[col.id] == null
                                ? 104
                                : col.id === 'pos' && hasAnyBulBadge && colWidths[col.id] == null
                                  ? 98
                                  : colWidths[col.id] ?? col.defaultWidth;
                            return <col key={col.id} style={{ width: `${baseW}px` }} />;
                          })}
                        </colgroup>
                        <thead>
                          <tr>
                            {onToggleStar ? (
                              <th
                                className="pots-star-th"
                                data-testid="pots-star-th"
                                title={tr('Избранные раздачи (★)', 'Starred hands (★)')}
                              >
                                <Star size={11} />
                              </th>
                            ) : null}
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
                          {handsItems.map((h) => {
                            const isStarred = Boolean(starredMap?.has(h.hand_uid));
                            return (
                            <tr
                              key={potHandKey(h)}
                              className="pots-row-click"
                              onClick={() => handleOpenHandWithPager(h)}
                              onContextMenu={(e) => {
                                e.preventDefault();
                                setCtxMenu({
                                  x: e.clientX,
                                  y: e.clientY,
                                  handUid: h.hand_uid,
                                  targetPlayerId: resolveRowTargetPid(h),
                                });
                              }}
                            >
                              {onToggleStar ? (
                                <td className="pots-star-td">
                                  <button
                                    type="button"
                                    className={`pots-star-btn ${isStarred ? 'is-starred' : ''}`}
                                    data-testid={`pots-star-btn-${h.hand_uid}`}
                                    aria-pressed={isStarred}
                                    title={
                                      isStarred
                                        ? tr('Убрать из избранного ★', 'Remove bookmark ★')
                                        : tr('Отметить раздачу ★', 'Bookmark hand ★')
                                    }
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      void onToggleStar(h.hand_uid, resolveRowTargetPid(h));
                                    }}
                                  >
                                    <Star size={13} fill={isStarred ? 'currentColor' : 'none'} />
                                  </button>
                                </td>
                              ) : null}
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
                                      <td key={col.id} style={{ whiteSpace: 'nowrap' }}>
                                        <span className="pd-badge" style={{ fontSize: 10 }}>{h.position}</span>
                                        <BulochkaBadgeGroup
                                          badge={handsBulBadges[String(h.hand_uid)]}
                                          lang={lang}
                                          testId="pots-hand-bul-badge"
                                          style={{ marginLeft: 4, verticalAlign: 'middle' }}
                                        />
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
                                  case 'buyin': {
                                    const buyinLbl = fmtBuyin(
                                      h.buyin_cents,
                                      h.buyin_currency,
                                      h.buyin_known,
                                      h.buyin_usd_cents,
                                      lang
                                    );
                                    return (
                                      <td key={col.id} className="dim num pots-cell-clip" style={{ fontSize: 11.5, textAlign: 'left' }} title={buyinLbl}>
                                        {buyinLbl}
                                      </td>
                                    );
                                  }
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
                                        {!visibleCols.includes('pos') ? (
                                          <BulochkaBadgeGroup
                                            badge={handsBulBadges[String(h.hand_uid)]}
                                            lang={lang}
                                            testId="pots-hand-bul-badge"
                                            style={{ marginLeft: 5, verticalAlign: 'middle' }}
                                          />
                                        ) : null}
                                      </td>
                                    );
                                }
                              })}
                            </tr>
                            );
                          })}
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
      </div>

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
                  aliasId: targetAliasId,
                  handList: handsItems.map((h) => h.hand_uid),
                  handTargets: handsItems.map((h) => resolveRowTargetPid(h)),
                  handAliases: targetAliasId != null ? handsItems.map(() => targetAliasId) : [],
                  mode: 'plain',
                  dbPath: dbIdentity ?? null,
                  onNotify,
                })
            : undefined
        }
      />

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
              data-testid="pots-save-title-input"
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
            <button type="submit" className="pd-btn gold" data-testid="pots-save-confirm" disabled={saving || !saveName.trim()}>
              {saving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить', 'Save')}
            </button>
          </div>
        </form>
      </Modal>

      {/* Save / Edit Spot Modal («Мои споты») */}
      <Modal
        open={spotModalOpen}
        title={
          editingSpot
            ? tr(`Редактировать спот «${editingSpot.name}»`, `Edit Spot "${editingSpot.name}"`)
            : tr('Сохранить текущие фильтры в «Мои споты»', 'Save Current Filters to My Spots')
        }
        onClose={() => !spotSaving && setSpotModalOpen(false)}
      >
        <form onSubmit={(e) => void handleSaveSpotSubmit(e)} style={{ display: 'grid', gap: 10 }}>
          <label className="pots-field-col">
            <span>{tr('Название спота', 'Spot Name')}</span>
            <input
              className="pd-input"
              required
              autoFocus
              value={spotNameInput}
              onChange={(e) => setSpotNameInput(e.target.value)}
            />
          </label>
          <label className="pots-field-col">
            <span>{tr('Папка (вложенные через /)', 'Folder (use / for nested)')}</span>
            <input
              className="pd-input"
              list="pots-spot-folder-suggestions"
              value={spotFolderInput}
              onChange={(e) => setSpotFolderInput(e.target.value)}
              placeholder={tr('Корень (напр. 3-Bet Pots/OOP)', 'Root (e.g. 3-Bet Pots/OOP)')}
            />
            <datalist id="pots-spot-folder-suggestions">
              {spotFolders.map((f) => (
                <option key={f} value={f} />
              ))}
            </datalist>
          </label>
          <label className="pots-field-col">
            <span>{tr('Описание / заметка', 'Description / Note')}</span>
            <input
              className="pd-input"
              value={spotDescInput}
              onChange={(e) => setSpotDescInput(e.target.value)}
              placeholder={tr('Напр.: Колл 3-бета на поздних позициях', 'e.g. Late position call vs 3-bet')}
            />
          </label>
          <div style={{ display: 'flex', gap: 12, flexWrap: 'wrap', alignItems: 'center' }}>
            <label className="pots-chk">
              <input
                type="checkbox"
                checked={spotHasLineInput}
                onChange={(e) => setSpotHasLineInput(e.target.checked)}
              />
              {tr('Условие линии', 'Line condition')}
            </label>
          </div>
          {spotHasLineInput ? (
            <div style={{ display: 'grid', gap: 7, padding: 9, borderRadius: 8, border: '1px solid var(--line)', background: 'var(--surface-sub)' }}>
              <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', alignItems: 'center' }}>
                <PdSelect
                  size="sm"
                  ariaLabel={tr('Режим совпадения линии', 'Line match mode')}
                  value={spotMatchInput}
                  options={[
                    { value: 'act', label: tr('Действие (act)', 'Action (act)') },
                    { value: 'opp', label: tr('Ситуация (opp)', 'Opportunity (opp)') },
                  ]}
                  onChange={(v) => setSpotMatchInput(v === 'opp' ? 'opp' : 'act')}
                />
                {customPlainStats.length > 0 ? (
                  <PdSelect
                    size="sm"
                    ariaLabel={tr('Подставить из моих статов', 'Load from custom stats')}
                    value=""
                    options={[
                      { value: '', label: tr('Взять из конструктора статов…', 'Pick custom stat spec…') },
                      ...customPlainStats.map((st) => ({
                        value: st.stat_id,
                        label: `${st.name} (${st.stat_id})`,
                      })),
                    ]}
                    onChange={(statId) => {
                      const picked = customPlainStats.find((st) => st.stat_id === statId);
                      if (!picked) return;
                      setSpotJsonInput(JSON.stringify(picked.definition, null, 2));
                      if (!spotDescInput.trim()) setSpotDescInput(picked.name);
                      setSpotJsonError(null);
                    }}
                  />
                ) : null}
              </div>
              <textarea
                className="pd-input"
                rows={6}
                style={{ fontFamily: 'var(--mono)', fontSize: 11.5, lineHeight: 1.4, resize: 'vertical' }}
                value={spotJsonInput}
                onChange={(e) => {
                  setSpotJsonInput(e.target.value);
                  if (spotJsonError) setSpotJsonError(null);
                }}
              />
              {spotJsonError ? (
                <div style={{ color: 'var(--bad)', fontSize: 11.5 }}>{spotJsonError}</div>
              ) : null}
            </div>
          ) : null}
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="pd-btn" disabled={spotSaving} onClick={() => setSpotModalOpen(false)}>
              {tr('Отмена', 'Cancel')}
            </button>
            <button type="submit" className="pd-btn gold" disabled={spotSaving || !spotNameInput.trim()}>
              {spotSaving ? tr('Сохраняю…', 'Saving…') : tr('Сохранить спот', 'Save Spot')}
            </button>
          </div>
        </form>
      </Modal>

      <SpotAnalysisModal
        open={aiModalOpen}
        onClose={() => setAiModalOpen(false)}
        subject={effectiveSubject}
        subjectLabel={effectiveSubjectLabel}
        filter={effectiveFilter}
        spotTitle={
          activeDrill
            ? `${activeDrill.label} · ${effectiveSubjectLabel}`
            : tr(`Банки · ${effectiveSubjectLabel}`, `Pots · ${effectiveSubjectLabel}`)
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

      <Modal
        open={pendingDelete !== null}
        onClose={() => {
          if (!deletingSpotItem) setPendingDelete(null);
        }}
        title={
          pendingDelete?.kind === 'folder'
            ? tr('Удалить папку спотов?', 'Delete Spot Folder?')
            : tr('Удалить спот?', 'Delete Spot?')
        }
        footer={
          <>
            <button
              type="button"
              className="pd-btn ghost"
              disabled={deletingSpotItem}
              onClick={() => setPendingDelete(null)}
            >
              {tr('Отмена', 'Cancel')}
            </button>
            <button
              type="button"
              className="pd-btn danger"
              disabled={deletingSpotItem}
              onClick={() => {
                if (!pendingDelete) return;
                const target = pendingDelete;
                setDeletingSpotItem(true);
                void (async () => {
                  try {
                    if (target.kind === 'spot') {
                      await handleDeleteSpot(target.spot);
                    } else {
                      await handleDeleteSpotFolder(target.folderPath);
                    }
                    setPendingDelete(null);
                  } finally {
                    setDeletingSpotItem(false);
                  }
                })();
              }}
            >
              {deletingSpotItem ? tr('Удаляю…', 'Deleting…') : tr('Удалить', 'Delete')}
            </button>
          </>
        }
      >
        <p style={{ margin: 0, fontSize: 13 }}>
          {pendingDelete?.kind === 'folder'
            ? tr(
                `Удалить папку «${pendingDelete.folderPath}»? Споты из неё будут перенесены уровнем выше.`,
                `Delete folder "${pendingDelete.folderPath}"? Its spots will be moved up one level.`
              )
            : pendingDelete?.kind === 'spot'
              ? tr(
                  `Удалить сохранённый спот «${pendingDelete.spot.name}»? Это действие нельзя отменить.`,
                  `Delete saved spot "${pendingDelete.spot.name}"? This cannot be undone.`
                )
              : null}
        </p>
      </Modal>
    </div>
  );
};
