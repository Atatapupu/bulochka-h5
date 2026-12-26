import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, BookmarkPlus, ChevronDown, ChevronRight, Copy, ExternalLink, Play, Plus, RefreshCw, Save, Search, Trash2, X } from 'lucide-react';
import { api } from '../api/client';
import type {
  AddStatToPopupResponse,
  CustomStatDto,
  FilterSpec,
  HandPreviewItemDto,
  PlainStatPreviewSpec,
  PopupDetailDto,
  PopupStatItemDto,
  PopupSummaryDto,
  SizeRangeSpec,
  SizingBasis,
  StatCatalogItem,
  StatsPreviewResponse,
  SubjectSpec,
  UpsertCustomStatRequest,
} from '../api/types';
import {
  actionColor,
  actionLabelRu,
  fmtInt,
  fmtRatioBp,
  fmtSignedBb,
  normalizeStatSearchQuery,
} from '../utils/format';
import { CardRow } from '../components/CardTile';
import { PdSelect } from '../components/PdSelect';
import { useI18n } from '../i18n';

interface StatBuilderViewProps {
  subject: SubjectSpec;
  filter: FilterSpec | null;
  catalog: StatCatalogItem[];
  numericFields: string[];
  popups?: PopupSummaryDto[];
  activePopupId?: number | null;
  activePopup?: PopupDetailDto | null;
  initialEditStatId?: string | null;
  onOpenHand: (
    handUid: number,
    handList: number[],
    previews?: HandPreviewItemDto[],
    targetPlayerId?: number | null,
    pager?: null,
    aliasId?: number | null
  ) => void;
  onNotify: (tone: 'info' | 'good' | 'bad', msg: string) => void;
  onCatalogChanged?: () => void;
  onStatSaved?: () => void;
  onStatAddedToPopup?: (popupId: number, pageId: string) => void;
  onPickSavedStat?: (stat: CustomStatDto) => void;
}

interface QuickStatPreset {
  id: string;
  labelRu: string;
  labelEn: string;
  nameRu: string;
  nameEn: string;
  mode: 'plain' | 'expression';
  scope?: PlainStatPreviewSpec['scope'];
  positions?: string[];
  openerPositions?: string[];
  potTypes?: string[];
  ipMode?: 'any' | 'ip' | 'oop';
  isPfa?: 'any' | 'yes' | 'no';
  unopened?: 'any' | 'yes' | 'no';
  raiseAvailable?: 'any' | 'yes' | 'no';
  heroPrevOnStreet?: string;
  fieldComps?: string[];
  lineAnchor?: PlainStatPreviewSpec['line_anchor'];
  crossStreet?: boolean;
  steps?: VisualLineStep[];
  actionKinds?: string[];
  exprFormula?: string;
}

const QUICK_STAT_PRESETS: QuickStatPreset[] = [
  {
    id: 'rfi_btn',
    labelRu: 'RFI BTN',
    labelEn: 'BTN Raise Pre',
    nameRu: 'Оупен-рейз BTN (тест)',
    nameEn: 'BTN Open Raise (custom)',
    mode: 'plain',
    scope: 'Preflop',
    positions: ['BTN'],
    potTypes: [],
    isPfa: 'any',
    unopened: 'yes',
    raiseAvailable: 'yes',
    lineAnchor: 'Suffix',
    steps: [],
    actionKinds: ['raise'],
  },
  {
    id: '3bet_co',
    labelRu: '3-Bet vs CO',
    labelEn: '3-Bet vs CO',
    nameRu: '3-Бет против CO',
    nameEn: '3-Bet vs CO',
    mode: 'plain',
    scope: 'Preflop',
    positions: ['BTN', 'SB', 'BB'],
    openerPositions: ['CO'],
    potTypes: [],
    isPfa: 'no',
    fieldComps: ['n_bets == 1'],
    lineAnchor: 'Suffix',
    steps: [{ actor: 'O1', action: 'r', street: 'pre' }],
    actionKinds: ['raise'],
  },
  {
    id: 'cbet_flop_ip',
    labelRu: 'CBet Flop IP',
    labelEn: 'CBet Flop IP',
    nameRu: 'Контбет флопа в позиции',
    nameEn: 'Flop CBet IP',
    mode: 'plain',
    scope: 'Flop',
    positions: [],
    potTypes: ['Srp'],
    ipMode: 'ip',
    isPfa: 'yes',
    unopened: 'yes',
    lineAnchor: 'Suffix',
    steps: [{ actor: 'O1', action: 'x', street: 'flop' }],
    actionKinds: ['bet'],
  },
  {
    id: 'fold_cbet_flop',
    labelRu: 'Fold vs CBet F',
    labelEn: 'Fold vs CBet Flop',
    nameRu: 'Фолд на контбет флопа',
    nameEn: 'Fold vs Flop CBet',
    mode: 'plain',
    scope: 'Flop',
    positions: [],
    potTypes: ['Srp'],
    ipMode: 'any',
    isPfa: 'no',
    lineAnchor: 'Suffix',
    steps: [{ actor: 'PFA', action: 'b', street: 'flop' }],
    actionKinds: ['fold'],
  },
  {
    id: 'xr_flop',
    labelRu: 'Check-Raise F',
    labelEn: 'Check-Raise Flop',
    nameRu: 'Чек-рейз флопа',
    nameEn: 'Flop Check-Raise',
    mode: 'plain',
    scope: 'Flop',
    positions: [],
    potTypes: ['Srp'],
    ipMode: 'oop',
    isPfa: 'no',
    lineAnchor: 'Suffix',
    steps: [
      { actor: 'H', action: 'x', street: 'flop' },
      { actor: 'O1', action: 'b', street: 'flop' },
    ],
    actionKinds: ['raise'],
  },
  {
    id: 'vpip_pfr_gap',
    labelRu: 'VPIP − PFR (Формула)',
    labelEn: 'VPIP − PFR (Formula)',
    nameRu: 'Разрыв VPIP − PFR',
    nameEn: 'VPIP − PFR Gap',
    mode: 'expression',
    exprFormula: 'Value(VPIP) - Value(PFR)',
  },
];

type LineStreet = 'pre' | 'flop' | 'turn' | 'river';
type LineActor = 'H' | 'O1' | 'O2' | 'O' | '*' | 'PFA';
type LineAction = 'x' | 'b' | 'c' | 'r' | 'a' | 'a[!]' | 'f';

interface VisualLineStep {
  actor: LineActor;
  action: LineAction;
  street: LineStreet;
}

const ALL_POSITIONS = ['EP', 'EP1', 'EP2', 'MP', 'LJ', 'HJ', 'CO', 'BTN', 'SB', 'BB'];

const CYRILLIC_MAP: Record<string, string> = {
  а: 'A', б: 'B', в: 'V', г: 'G', д: 'D', е: 'E', ё: 'E', ж: 'ZH', з: 'Z',
  и: 'I', й: 'Y', к: 'K', л: 'L', м: 'M', н: 'N', о: 'O', п: 'P', р: 'R',
  с: 'S', т: 'T', у: 'U', ф: 'F', х: 'KH', ц: 'TS', ч: 'CH', ш: 'SH',
  щ: 'SCH', ъ: '', ы: 'Y', ь: '', э: 'E', ю: 'YU', я: 'YA',
};

function slugifyStatId(raw: string): string {
  let out = '';
  for (const ch of raw.toLowerCase()) {
    if (ch in CYRILLIC_MAP) {
      out += CYRILLIC_MAP[ch];
    } else if (/[a-z0-9]/.test(ch)) {
      out += ch.toUpperCase();
    } else {
      out += '_';
    }
  }
  const cleaned = out.replace(/_+/g, '_').replace(/^_+|_+$/g, '').slice(0, 48);
  if (!cleaned) return 'CUSTOM_STAT';
  return /^[0-9]/.test(cleaned) ? `S_${cleaned}` : cleaned;
}

function scopeToLineStreet(scope: PlainStatPreviewSpec['scope']): LineStreet | null {
  switch (scope) {
    case 'Preflop':
      return 'pre';
    case 'Flop':
      return 'flop';
    case 'Turn':
      return 'turn';
    case 'River':
      return 'river';
    default:
      return null;
  }
}

interface EditableSizeRange {
  minText: string;
  maxText: string;
  basis: SizingBasis | '';
}

function normalizeSizingBasis(raw?: string | null): SizingBasis {
  switch ((raw ?? '').trim().toLowerCase()) {
    case 'amount_to_initial_pot':
    case 'init_pot':
    case 'pct_init':
      return 'amount_to_initial_pot';
    case 'amount_to_prev_action':
    case 'prev':
    case 'x_prev':
      return 'amount_to_prev_action';
    case 'pl_pot_pct':
      return 'pl_pot_pct';
    case 'in_bb':
    case 'bb':
      return 'in_bb';
    case 'amount_to_pot':
    case 'pot':
    case 'pct_pot':
    default:
      return 'amount_to_pot';
  }
}

function sizingBasisMult(basis: SizingBasis): number {
  return basis === 'amount_to_prev_action' || basis === 'in_bb' ? 10000 : 100;
}

function sizingBasisUnit(basis: SizingBasis): string {
  return basis === 'in_bb' ? 'bb' : basis === 'amount_to_prev_action' ? '×' : '%';
}

function formatBpValue(bp: number | null | undefined, basis: SizingBasis): string {
  if (bp == null || !Number.isFinite(bp)) return '';
  return String(Number((bp / sizingBasisMult(basis)).toFixed(4)));
}

function parseBpValue(raw: string, basis: SizingBasis): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const n = Number(trimmed.replace(',', '.'));
  return Number.isFinite(n) ? Math.round(n * sizingBasisMult(basis)) : null;
}

function defaultStreetForScope(scope: PlainStatPreviewSpec['scope']): LineStreet {
  return scopeToLineStreet(scope) ?? 'flop';
}

function buildPreviewConditionKey(
  mode: 'plain' | 'expression',
  plain: Partial<PlainStatPreviewSpec> | null,
  formula: string
): string {
  if (mode === 'expression') {
    return JSON.stringify(['expression', formula.trim()]);
  }
  const p = plain ?? {};
  const normArr = (arr?: string[] | null) => (arr && arr.length > 0 ? arr : null);
  const normTri = (val?: boolean | null) => (val === undefined ? null : val);
  const mainBasis = normalizeSizingBasis(p.sizing_basis);
  const lineDslClean = (p.line_dsl ?? '').trim();
  const normSizeRanges =
    p.size_ranges_bp && p.size_ranges_bp.length > 0
      ? p.size_ranges_bp.map((r) => [
          r.min_bp ?? null,
          r.max_bp ?? null,
          r.basis ? normalizeSizingBasis(r.basis) : mainBasis,
        ])
      : null;
  return JSON.stringify([
    'plain',
    p.scope ?? 'Flop',
    normArr(p.positions),
    normArr(p.villain_positions),
    normArr(p.opener_positions),
    normArr(p.aggressor_positions),
    normArr(p.pot_types),
    p.ip_mode ?? 'any',
    p.players_mode ?? 'any',
    lineDslClean,
    lineDslClean ? (p.line_street ?? null) : null,
    p.line_anchor ?? 'Suffix',
    Boolean(p.cross_street),
    p.field_comparisons && p.field_comparisons.length > 0 ? p.field_comparisons : null,
    normArr(p.action_kinds),
    mainBasis,
    p.min_size_bp ?? null,
    p.max_size_bp ?? null,
    normSizeRanges,
    Boolean(p.only_allin),
    Boolean(p.exclude_allin),
    normTri(p.is_pfa),
    normTri(p.unopened),
    normTri(p.open_first_in),
    normTri(p.aggr_is_pfa),
    p.hero_prev_on_street ?? null,
    normTri(p.facing_allin),
    normTri(p.raise_available),
    normTri(p.raise_nonallin_available),
    normTri(p.has_hole_cards),
    p.game_format ?? 'any',
    normArr(p.board_textures),
    normArr(p.board_textures) ? (p.board_textures_mode ?? 'all') : null,
    normArr(p.exclude_board_textures),
    normArr(p.hand_classes),
    normArr(p.hand_classes) ? (p.hand_classes_mode ?? 'any') : null,
    normArr(p.exclude_hand_classes),
    normArr(p.combo_ranges),
    normArr(p.exclude_combo_ranges),
  ]);
}

function normalizeStreetPrefix(token: string): LineStreet | null {
  switch (token.toLowerCase()) {
    case 'pre':
    case 'preflop':
    case 'p':
      return 'pre';
    case 'flop':
    case 'f':
      return 'flop';
    case 'turn':
    case 't':
      return 'turn';
    case 'river':
    case 'r':
      return 'river';
    default:
      return null;
  }
}

function parseVisualSteps(
  dsl: string,
  lineStreet: LineStreet | null,
  scope: PlainStatPreviewSpec['scope']
): { steps: VisualLineStep[]; manualOverride: string } {
  const trimmed = dsl.trim();
  if (!trimmed) return { steps: [], manualOverride: '' };
  const tokens = trimmed
    .replace(/\s*(?:->|→)\s*/g, ' ')
    .split(/\s+/)
    .filter(Boolean);
  const fallbackStreet = lineStreet ?? defaultStreetForScope(scope);
  const steps: VisualLineStep[] = [];
  for (const tok of tokens) {
    let street = fallbackStreet;
    let body = tok;
    const colon = tok.indexOf(':');
    if (colon >= 0) {
      const parsedStreet = normalizeStreetPrefix(tok.slice(0, colon));
      if (!parsedStreet) return { steps: [], manualOverride: trimmed };
      street = parsedStreet;
      body = tok.slice(colon + 1);
    }
    const dot = body.indexOf('.');
    if (dot <= 0) return { steps: [], manualOverride: trimmed };
    const rawActor = body.slice(0, dot).toUpperCase();
    const rawAct = body.slice(dot + 1).toLowerCase();
    const actor: LineActor | null =
      rawActor === 'H' ||
      rawActor === 'O1' ||
      rawActor === 'O2' ||
      rawActor === 'O' ||
      rawActor === 'PFA'
        ? rawActor
        : rawActor === '*' || rawActor === 'ANY'
          ? '*'
          : null;
    const action: LineAction | null =
      rawAct === 'x' || rawAct === 'b' || rawAct === 'c' || rawAct === 'r' || rawAct === 'a' || rawAct === 'f'
        ? rawAct
        : rawAct === 'a[!]' || rawAct === 'allin' || rawAct === 'ai'
          ? 'a[!]'
          : null;
    if (!actor || !action) {
      return { steps: [], manualOverride: trimmed };
    }
    steps.push({ actor, action, street });
  }
  return { steps, manualOverride: '' };
}

interface PlainDraftValues {
  effectiveStatId: string;
  statName: string;
  scope: PlainStatPreviewSpec['scope'];
  positions: string[];
  villainPositions: string[];
  openerPositions: string[];
  aggressorPositions: string[];
  potTypes: string[];
  ipMode: 'any' | 'ip' | 'oop';
  playersMode: 'any' | 'hu' | 'multiway';
  visualSteps: VisualLineStep[];
  crossStreet: boolean;
  manualLineDsl: string;
  manualLineStreet: LineStreet | null;
  lineAnchor: PlainStatPreviewSpec['line_anchor'];
  fieldComps: string[];
  actionKinds: string[];
  sizingBasis: SizingBasis;
  minSizePct: string;
  maxSizePct: string;
  sizeRanges: EditableSizeRange[];
  onlyAllin: boolean;
  excludeAllin: boolean;
  isPfa: 'any' | 'yes' | 'no';
  unopened: 'any' | 'yes' | 'no';
  openFirstIn: 'any' | 'yes' | 'no';
  aggrIsPfa: 'any' | 'yes' | 'no';
  heroPrevOnStreet: string;
  facingAllin: 'any' | 'yes' | 'no';
  raiseAvailable: 'any' | 'yes' | 'no';
  raiseNonAllinAvailable: 'any' | 'yes' | 'no';
  hasHoleCards: 'any' | 'yes' | 'no';
  gameFormat: 'any' | 'cash' | 'mtt' | 'pko';
  boardTextures: string[];
  boardTexturesMode: 'all' | 'any';
  excludeBoardTextures: string[];
  handClasses: string[];
  handClassesMode: 'any' | 'all';
  excludeHandClasses: string[];
  comboRangesText: string;
  excludeComboRangesText: string;
}

function compilePlainSpecFromDraft(
  v: PlainDraftValues,
  idOverride?: string
): PlainStatPreviewSpec {
  const line = compileLineFromState(
    v.visualSteps,
    v.scope,
    v.crossStreet,
    v.manualLineDsl,
    v.manualLineStreet
  );
  const minBp = parseBpValue(v.minSizePct, v.sizingBasis);
  const maxBp = parseBpValue(v.maxSizePct, v.sizingBasis);
  const compiledRanges: SizeRangeSpec[] = [];
  for (const r of v.sizeRanges) {
    const effBasis = r.basis || v.sizingBasis;
    const lo = parseBpValue(r.minText, effBasis);
    const hi = parseBpValue(r.maxText, effBasis);
    if (lo == null && hi == null) continue;
    compiledRanges.push({
      min_bp: lo,
      max_bp: hi,
      ...(r.basis ? { basis: r.basis } : {}),
    });
  }

  return {
    id: idOverride ?? v.effectiveStatId,
    description: v.statName.trim() || undefined,
    scope: v.scope,
    positions: v.positions.length ? v.positions : undefined,
    villain_positions: v.villainPositions.length ? v.villainPositions : undefined,
    opener_positions: v.openerPositions.length ? v.openerPositions : undefined,
    aggressor_positions: v.aggressorPositions.length ? v.aggressorPositions : undefined,
    pot_types: v.potTypes.length ? v.potTypes : undefined,
    ip_mode: v.ipMode,
    players_mode: v.playersMode,
    line_dsl: line.lineDsl || undefined,
    line_street: line.lineStreet ?? null,
    line_anchor: v.lineAnchor,
    cross_street: line.crossStreet,
    field_comparisons: v.fieldComps.length ? v.fieldComps : undefined,
    action_kinds: v.actionKinds.length ? v.actionKinds : undefined,
    sizing_basis: v.sizingBasis,
    min_size_bp: minBp,
    max_size_bp: maxBp,
    size_ranges_bp: compiledRanges.length > 0 ? compiledRanges : undefined,
    only_allin: v.onlyAllin,
    exclude_allin: v.excludeAllin,
    is_pfa: v.isPfa === 'any' ? null : v.isPfa === 'yes',
    unopened: v.unopened === 'any' ? null : v.unopened === 'yes',
    open_first_in: v.openFirstIn === 'any' ? null : v.openFirstIn === 'yes',
    aggr_is_pfa: v.aggrIsPfa === 'any' ? null : v.aggrIsPfa === 'yes',
    hero_prev_on_street: v.heroPrevOnStreet === 'any' ? null : v.heroPrevOnStreet,
    facing_allin: v.facingAllin === 'any' ? null : v.facingAllin === 'yes',
    raise_available: v.raiseAvailable === 'any' ? null : v.raiseAvailable === 'yes',
    raise_nonallin_available:
      v.raiseNonAllinAvailable === 'any' ? null : v.raiseNonAllinAvailable === 'yes',
    has_hole_cards: v.hasHoleCards === 'any' ? null : v.hasHoleCards === 'yes',
    game_format: v.gameFormat,
    board_textures: v.boardTextures.length ? v.boardTextures : undefined,
    board_textures_mode: v.boardTextures.length ? v.boardTexturesMode : undefined,
    exclude_board_textures: v.excludeBoardTextures.length ? v.excludeBoardTextures : undefined,
    hand_classes: v.handClasses.length ? v.handClasses : undefined,
    hand_classes_mode: v.handClasses.length ? v.handClassesMode : undefined,
    exclude_hand_classes: v.excludeHandClasses.length ? v.excludeHandClasses : undefined,
    combo_ranges: v.comboRangesText.trim()
      ? v.comboRangesText
          .split(/[\s,]+/)
          .map((s) => s.trim())
          .filter(Boolean)
      : undefined,
    exclude_combo_ranges: v.excludeComboRangesText.trim()
      ? v.excludeComboRangesText
          .split(/[\s,]+/)
          .map((s) => s.trim())
          .filter(Boolean)
      : undefined,
  };
}

function compileLineFromState(
  visualSteps: VisualLineStep[],
  scope: PlainStatPreviewSpec['scope'],
  crossStreet: boolean,
  manualLineDsl: string,
  manualLineStreet: LineStreet | null = null
): { lineDsl: string; lineStreet: LineStreet | undefined; crossStreet: boolean } {
  const manual = manualLineDsl.trim();
  if (manual) {
    const tokens = manual.replace(/\s*(?:->|→)\s*/g, ' ').split(/\s+/).filter(Boolean);
    const prefixed = new Set<LineStreet>();
    for (const tok of tokens) {
      const c = tok.indexOf(':');
      if (c > 0) {
        const st = normalizeStreetPrefix(tok.slice(0, c));
        if (st) prefixed.add(st);
      }
    }
    const scopeStreet = scopeToLineStreet(scope);
    const keptManualStreet =
      prefixed.size === 0 && manualLineStreet && manualLineStreet !== scopeStreet
        ? manualLineStreet
        : undefined;
    return {
      lineDsl: manual,
      lineStreet: keptManualStreet,
      crossStreet: crossStreet || prefixed.size > 1,
    };
  }
  if (visualSteps.length === 0) {
    return { lineDsl: '', lineStreet: undefined, crossStreet: false };
  }
  const uniqueStreets = new Set(visualSteps.map((s) => s.street));
  const useCross = crossStreet || uniqueStreets.size > 1;
  if (useCross) {
    return {
      lineDsl: visualSteps.map((s) => `${s.street}:${s.actor}.${s.action}`).join(' '),
      lineStreet: undefined,
      crossStreet: true,
    };
  }
  const onlyStreet = visualSteps[0].street;
  const scopeStreet = scopeToLineStreet(scope);
  return {
    lineDsl: visualSteps.map((s) => `${s.actor}.${s.action}`).join(' '),
    lineStreet: scopeStreet !== onlyStreet ? onlyStreet : undefined,
    crossStreet: false,
  };
}

const FIELD_LABELS_RU: Record<string, string> = {
  eff_stack: 'Эфф. стек (bb)',
  own_stack: 'Свой стек (bb)',
  eff_stack_vpiped: 'Эфф. стек вошедших (bb)',
  pairwise_stack: 'Попарный стек (bb)',
  starting_stack: 'Начальный стек (bb)',
  pot_before_bb: 'Банк до хода (bb)',
  street_initial_pot_bb: 'Нач. банк улицы (bb)',
  spr: 'SPR',
  to_call_bb: 'Сумма колла (bb)',
  amount_bb: 'Размер действия (bb)',
  effective_amount_bb: 'Эфф. размер ставки (bb)',
  open_to_bb: 'Опен-рейз (bb)',
  size_to_pot_pct: 'Размер (% банка)',
  size_to_pot_bp: 'Размер (б.п. банка)',
  raise_x: 'Множитель рейза (×)',
  facing_bet_bb: 'Ставка оппонента (bb)',
  n_bets: 'Число ставок на улице',
  n_callers: 'Число коллеров',
  n_players: 'Игроков за столом',
  n_flop: 'Игроков на флопе',
  n_active: 'Активных с фишками',
  time_ms: 'Тайминг (мс)',
  net_bb: 'Итог раздачи (bb)',
  ev_net_bb: 'EV олл-ина (bb)',
  ev_from_node_bb: 'EV от решения (bb)',
  aggressor_starting_stack_bb: 'Старт. стек агрессора (bb)',
  max_starting_stack_behind_bb: 'Макс. старт. стек за спиной (bb)',
  max_opp_starting_stack_bb: 'Макс. старт. стек оппонентов (bb)',
  aggressor_bounty_units: 'Баунти агрессора',
  aggressor_bounty_x: 'Баунти агрессора (× старт)',
};

const FIELD_LABELS_EN: Record<string, string> = {
  eff_stack: 'Eff. stack (bb)',
  own_stack: 'Own stack (bb)',
  eff_stack_vpiped: 'Eff. stack VPIPed (bb)',
  pairwise_stack: 'Pairwise stack (bb)',
  starting_stack: 'Starting stack (bb)',
  pot_before_bb: 'Pot before action (bb)',
  street_initial_pot_bb: 'Street initial pot (bb)',
  spr: 'SPR',
  to_call_bb: 'To call (bb)',
  amount_bb: 'Action amount (bb)',
  effective_amount_bb: 'Effective bet (bb)',
  open_to_bb: 'Open raise (bb)',
  size_to_pot_pct: 'Size (% pot)',
  size_to_pot_bp: 'Size (pot bp)',
  raise_x: 'Raise multiple (×)',
  facing_bet_bb: 'Facing bet (bb)',
  n_bets: 'Bets on street',
  n_callers: 'Callers',
  n_players: 'Players at table',
  n_flop: 'Players on flop',
  n_active: 'Active with chips',
  time_ms: 'Timing (ms)',
  net_bb: 'Hand net (bb)',
  ev_net_bb: 'All-in EV (bb)',
  ev_from_node_bb: 'Decision EV (bb)',
  aggressor_starting_stack_bb: 'Aggressor start stack (bb)',
  max_starting_stack_behind_bb: 'Max start stack behind (bb)',
  max_opp_starting_stack_bb: 'Max opp start stack (bb)',
  aggressor_bounty_units: 'Aggressor bounty',
  aggressor_bounty_x: 'Aggressor bounty (× start)',
};

function formatFieldComparison(expr: string, lang: 'ru' | 'en'): string {
  const m = expr.match(/^(\S+)\s+(>=|<=|>|<|==|!=)\s+(.+)$/);
  if (!m) return expr;
  const [, field, op, val] = m;
  const opPretty = op === '>=' ? '≥' : op === '<=' ? '≤' : op === '!=' ? '≠' : op;
  const dict = lang === 'en' ? FIELD_LABELS_EN : FIELD_LABELS_RU;
  return `${dict[field] ?? field} ${opPretty} ${val}`;
}

export const StatBuilderView: React.FC<StatBuilderViewProps> = ({
  subject,
  filter,
  catalog,
  numericFields,
  popups = [],
  activePopupId = null,
  activePopup = null,
  initialEditStatId = null,
  onOpenHand,
  onNotify,
  onCatalogChanged,
  onStatSaved,
  onStatAddedToPopup,
  onPickSavedStat,
}) => {
  const { lang, tr } = useI18n();
  const fieldLabels = lang === 'en' ? FIELD_LABELS_EN : FIELD_LABELS_RU;

  const potTypesList = useMemo(
    () => [
      { id: 'Srp', label: 'SRP' },
      { id: 'Iso', label: tr('Изолейт', 'Isolate') },
      { id: '3bp', label: tr('3-бет пот', '3-Bet Pot') },
      { id: '4bp', label: tr('4-бет+ пот', '4-Bet+ Pot') },
      { id: 'Limp', label: tr('Лимп-пот', 'Limped Pot') },
    ],
    [tr]
  );

  const actionKindsList = useMemo(
    () => [
      { id: 'fold', label: tr('Пас', 'Fold'), cls: 'act-fold' },
      { id: 'check', label: tr('Чек', 'Check'), cls: 'act-check' },
      { id: 'call', label: tr('Колл', 'Call'), cls: 'act-call' },
      { id: 'bet', label: tr('Ставка', 'Bet'), cls: 'act-raise' },
      { id: 'raise', label: tr('Рейз', 'Raise'), cls: 'act-raise' },
      { id: 'allin', label: tr('Олл-ин', 'All-in'), cls: 'act-allin' },
    ],
    [tr]
  );

  const boardTextureList = useMemo(
    () => [
      { id: 'monotone', label: tr('Монотон', 'Monotone') },
      { id: 'not_monotone', label: tr('Не монотон', 'Not monotone') },
      { id: 'two_tone', label: tr('2 масти', 'Two-tone') },
      { id: 'rainbow', label: tr('Радуга', 'Rainbow') },
      { id: 'paired', label: tr('Спаренный', 'Paired') },
      { id: 'unpaired', label: tr('Не спаренный', 'Unpaired') },
      { id: 'trips', label: tr('Трипс на доске', 'Trips board') },
      { id: 'ace_high', label: tr('Туз-хай', 'Ace-high') },
      { id: 'king_high', label: tr('Король-хай', 'King-high') },
      { id: 'queen_high', label: tr('Дама-хай', 'Queen-high') },
      { id: 'jt_high', label: tr('J/T-хай', 'J/T-high') },
      { id: 'low', label: tr('Низкий (≤9)', 'Low (≤9)') },
      { id: 'broadway_2plus', label: tr('2+ бродвея', '2+ broadway') },
      { id: 'connected', label: tr('Связанный', 'Connected') },
      { id: 'scattered', label: tr('Разрозненный', 'Dry / scattered') },
      { id: 'turn_overcard', label: tr('Тёрн оверкарта', 'Turn overcard') },
      { id: 'turn_flush_complete', label: tr('Тёрн закрыл флеш', 'Turn completes flush') },
      { id: 'turn_blank', label: tr('Бланк на тёрне', 'Turn blank') },
      { id: 'river_flush_complete', label: tr('Ривер закрыл флеш', 'River completes flush') },
      { id: 'river_blank', label: tr('Бланк на ривере', 'River blank') },
    ],
    [tr]
  );

  const handClassList = useMemo(
    () => [
      { id: 'air', label: tr('Воздух', 'Air') },
      { id: 'weak_pair', label: tr('Слабая пара', 'Weak pair') },
      { id: 'top_pair', label: tr('Топ-пара', 'Top pair') },
      { id: 'overpair', label: tr('Оверпара', 'Overpair') },
      { id: 'two_pair', label: tr('Две пары', 'Two pair') },
      { id: 'set', label: tr('Сет / Трипс', 'Set / Trips') },
      { id: 'straight', label: tr('Стрит', 'Straight') },
      { id: 'flush', label: tr('Флеш', 'Flush') },
      { id: 'full_house', label: tr('Фулл+', 'Full house+') },
      { id: 'flush_draw', label: tr('Флеш-дро', 'Flush draw') },
      { id: 'oesd', label: tr('Двусторонка', 'OESD') },
      { id: 'gutshot', label: tr('Гатшот', 'Gutshot') },
    ],
    [tr]
  );

  const streetLabels = useMemo<Record<LineStreet, string>>(
    () => ({
      pre: tr('Префлоп', 'Preflop'),
      flop: tr('Флоп', 'Flop'),
      turn: tr('Тёрн', 'Turn'),
      river: tr('Ривер', 'River'),
    }),
    [tr]
  );

  const previewSeqRef = useRef(0);
  const previewAbortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    return () => {
      previewAbortRef.current?.abort();
      previewAbortRef.current = null;
    };
  }, []);

  const addPopupMetricOptions = useMemo<Array<{ value: string; label: string }>>(
    () => [
      { value: '', label: tr('Авто (% / по стату)', 'Auto (% / by stat)') },
      { value: 'bb_per_100', label: 'bb/100' },
      { value: 'ev_bb_per_100', label: 'EV bb/100' },
      { value: 'ev_bb_per_case', label: tr('EV bb / случай', 'EV bb / case') },
      { value: 'count', label: tr('Количество (Count)', 'Count') },
      { value: 'raw_number', label: tr('Число (Raw)', 'Raw Number') },
    ],
    [tr]
  );

  // Saved custom stats state
  const [customStats, setCustomStats] = useState<CustomStatDto[]>([]);
  const [savedSearch, setSavedSearch] = useState('');
  const [savedCollapsed, setSavedCollapsed] = useState(false);
  const [editingStatId, setEditingStatId] = useState<string | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const initEditAppliedRef = useRef<string | null>(null);

  // Builder identity
  const [mode, setMode] = useState<'plain' | 'expression'>('plain');
  const [statName, setStatName] = useState(() => tr('Контбет флопа (тест)', 'Flop CBet (test)'));
  const [statId, setStatId] = useState(() => slugifyStatId(tr('Контбет флопа (тест)', 'Flop CBet (test)')));
  const [statIdTouched, setStatIdTouched] = useState(false);
  const [statGroup, setStatGroup] = useState(() => tr('Мои статы', 'Custom'));

  // Core plain builder fields
  const [scope, setScope] = useState<PlainStatPreviewSpec['scope']>('Flop');
  const [positions, setPositions] = useState<string[]>([]);
  const [potTypes, setPotTypes] = useState<string[]>(['Srp']);
  const [ipMode, setIpMode] = useState<'any' | 'ip' | 'oop'>('any');
  const [playersMode, setPlayersMode] = useState<'any' | 'hu' | 'multiway'>('any');
  const [isPfa, setIsPfa] = useState<'any' | 'yes' | 'no'>('yes');
  const [lineAnchor, setLineAnchor] = useState<PlainStatPreviewSpec['line_anchor']>('Suffix');
  const [crossStreet, setCrossStreet] = useState(false);
  const [visualSteps, setVisualSteps] = useState<VisualLineStep[]>([
    { actor: 'O1', action: 'x', street: 'flop' },
  ]);
  const [manualLineDsl, setManualLineDsl] = useState('');
  const [manualLineStreet, setManualLineStreet] = useState<LineStreet | null>(null);
  const [actionKinds, setActionKinds] = useState<string[]>(['bet']);
  const [sizingBasis, setSizingBasis] = useState<SizingBasis>('amount_to_pot');
  const [minSizePct, setMinSizePct] = useState('');
  const [maxSizePct, setMaxSizePct] = useState('');
  const [sizeRanges, setSizeRanges] = useState<EditableSizeRange[]>([]);
  const [onlyAllin, setOnlyAllin] = useState(false);
  const [excludeAllin, setExcludeAllin] = useState(false);
  const [fieldComps, setFieldComps] = useState<string[]>([]);
  const [newCompField, setNewCompField] = useState(numericFields[0] || 'spr');
  const [newCompOp, setNewCompOp] = useState('>=');
  const [newCompVal, setNewCompVal] = useState('3.0');

  // Advanced collapsible fields
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [villainPositions, setVillainPositions] = useState<string[]>([]);
  const [openerPositions, setOpenerPositions] = useState<string[]>([]);
  const [aggressorPositions, setAggressorPositions] = useState<string[]>([]);
  const [gameFormat, setGameFormat] = useState<'any' | 'cash' | 'mtt' | 'pko'>('any');
  const [facingAllin, setFacingAllin] = useState<'any' | 'yes' | 'no'>('any');
  const [raiseAvailable, setRaiseAvailable] = useState<'any' | 'yes' | 'no'>('any');
  const [raiseNonAllinAvailable, setRaiseNonAllinAvailable] = useState<'any' | 'yes' | 'no'>('any');
  const [unopened, setUnopened] = useState<'any' | 'yes' | 'no'>('any');
  const [openFirstIn, setOpenFirstIn] = useState<'any' | 'yes' | 'no'>('any');
  const [aggrIsPfa, setAggrIsPfa] = useState<'any' | 'yes' | 'no'>('any');
  const [hasHoleCards, setHasHoleCards] = useState<'any' | 'yes' | 'no'>('any');
  const [heroPrevOnStreet, setHeroPrevOnStreet] = useState<string>('any');
  const [boardTextures, setBoardTextures] = useState<string[]>([]);
  const [boardTexturesMode, setBoardTexturesMode] = useState<'all' | 'any'>('all');
  const [excludeBoardTextures, setExcludeBoardTextures] = useState<string[]>([]);
  const [handClasses, setHandClasses] = useState<string[]>([]);
  const [handClassesMode, setHandClassesMode] = useState<'any' | 'all'>('any');
  const [excludeHandClasses, setExcludeHandClasses] = useState<string[]>([]);
  const [comboRangesText, setComboRangesText] = useState('');
  const [excludeComboRangesText, setExcludeComboRangesText] = useState('');

  // Expression mode
  const [exprFormula, setExprFormula] = useState('Value(VPIP) - Value(PFR)');
  const [exprSearch, setExprSearch] = useState('');
  const [popupFormulaStats, setPopupFormulaStats] = useState<PopupStatItemDto[]>([]);
  const formulaRef = useRef<HTMLTextAreaElement | null>(null);

  // Preview state
  const [preview, setPreview] = useState<StatsPreviewResponse | null>(null);
  const [previewMeta, setPreviewMeta] = useState<{
    conditionKey: string;
    evaluatedLabel: string;
  } | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Add-to-popup state
  const [targetPopupChoice, setTargetPopupChoice] = useState<string>('__new__');
  const [popupTargetTouched, setPopupTargetTouched] = useState(false);
  const [newPopupName, setNewPopupName] = useState(() => tr('Мои статы', 'My Stats'));
  const [fetchedPopupDetail, setFetchedPopupDetail] = useState<PopupDetailDto | null>(null);
  const [targetPageChoice, setTargetPageChoice] = useState<string>('__new_page__');
  const [newPageTitle, setNewPageTitle] = useState(() => tr('Мои статы', 'My Stats'));
  const [popupCellLabel, setPopupCellLabel] = useState('');
  const [popupCellMetric, setPopupCellMetric] = useState('');
  const [addingToPopup, setAddingToPopup] = useState(false);
  const [lastAddedTarget, setLastAddedTarget] = useState<AddStatToPopupResponse | null>(null);

  const lineCompiled = useMemo(
    () => compileLineFromState(visualSteps, scope, crossStreet, manualLineDsl, manualLineStreet),
    [visualSteps, scope, crossStreet, manualLineDsl, manualLineStreet]
  );

  const advancedActiveCount = useMemo(
    () =>
      (villainPositions.length > 0 ? 1 : 0) +
      (openerPositions.length > 0 ? 1 : 0) +
      (aggressorPositions.length > 0 ? 1 : 0) +
      (gameFormat !== 'any' ? 1 : 0) +
      (facingAllin !== 'any' ? 1 : 0) +
      (raiseAvailable !== 'any' ? 1 : 0) +
      (raiseNonAllinAvailable !== 'any' ? 1 : 0) +
      (unopened !== 'any' ? 1 : 0) +
      (openFirstIn !== 'any' ? 1 : 0) +
      (aggrIsPfa !== 'any' ? 1 : 0) +
      (hasHoleCards !== 'any' ? 1 : 0) +
      (heroPrevOnStreet !== 'any' ? 1 : 0) +
      (boardTextures.length > 0 || excludeBoardTextures.length > 0 ? 1 : 0) +
      (handClasses.length > 0 || excludeHandClasses.length > 0 ? 1 : 0) +
      (comboRangesText.trim() ? 1 : 0) +
      (excludeComboRangesText.trim() ? 1 : 0),
    [
      villainPositions,
      openerPositions,
      aggressorPositions,
      gameFormat,
      facingAllin,
      raiseAvailable,
      raiseNonAllinAvailable,
      unopened,
      openFirstIn,
      aggrIsPfa,
      hasHoleCards,
      heroPrevOnStreet,
      boardTextures,
      excludeBoardTextures,
      handClasses,
      excludeHandClasses,
      comboRangesText,
      excludeComboRangesText,
    ]
  );

  const effectiveStatId = useMemo(
    () => (statId.trim() ? statId.trim() : slugifyStatId(statName)),
    [statId, statName]
  );

  const buildPlainSpec = useCallback(
    (idOverride?: string): PlainStatPreviewSpec =>
      compilePlainSpecFromDraft(
        {
          effectiveStatId,
          statName,
          scope,
          positions,
          villainPositions,
          openerPositions,
          aggressorPositions,
          potTypes,
          ipMode,
          playersMode,
          visualSteps,
          crossStreet,
          manualLineDsl,
          manualLineStreet,
          lineAnchor,
          fieldComps,
          actionKinds,
          sizingBasis,
          minSizePct,
          maxSizePct,
          sizeRanges,
          onlyAllin,
          excludeAllin,
          isPfa,
          unopened,
          openFirstIn,
          aggrIsPfa,
          heroPrevOnStreet,
          facingAllin,
          raiseAvailable,
          raiseNonAllinAvailable,
          hasHoleCards,
          gameFormat,
          boardTextures,
          boardTexturesMode,
          excludeBoardTextures,
          handClasses,
          handClassesMode,
          excludeHandClasses,
          comboRangesText,
          excludeComboRangesText,
        },
        idOverride
      ),
    [
      actionKinds,
      aggrIsPfa,
      aggressorPositions,
      boardTextures,
      boardTexturesMode,
      comboRangesText,
      crossStreet,
      effectiveStatId,
      excludeAllin,
      excludeBoardTextures,
      excludeComboRangesText,
      excludeHandClasses,
      facingAllin,
      fieldComps,
      gameFormat,
      handClasses,
      handClassesMode,
      hasHoleCards,
      heroPrevOnStreet,
      ipMode,
      isPfa,
      lineAnchor,
      manualLineDsl,
      manualLineStreet,
      maxSizePct,
      minSizePct,
      onlyAllin,
      openFirstIn,
      openerPositions,
      playersMode,
      positions,
      potTypes,
      raiseAvailable,
      raiseNonAllinAvailable,
      scope,
      sizeRanges,
      sizingBasis,
      statName,
      unopened,
      villainPositions,
      visualSteps,
    ]
  );

  const toggleArr = (list: string[], val: string, setter: (v: string[]) => void) => {
    setter(list.includes(val) ? list.filter((x) => x !== val) : [...list, val]);
  };

  const refreshCustomStats = useCallback(async () => {
    try {
      const res = await api.listCustomStats();
      setCustomStats(res.stats);
    } catch {
      /* optional initial fetch; manual actions surface errors */
    }
  }, []);

  useEffect(() => {
    void refreshCustomStats();
  }, [refreshCustomStats]);

  // Fetch active popup native H2N3 stats when building formulas
  // Debounced H2N3 popup stats lookup inside Expression formula builder (active + cross-popup fallback)
  const [globalFormulaStats, setGlobalFormulaStats] = useState<PopupStatItemDto[]>([]);

  useEffect(() => {
    if (mode !== 'expression') {
      setPopupFormulaStats([]);
      setGlobalFormulaStats([]);
      return;
    }
    const ctrl = new AbortController();
    const timer = window.setTimeout(async () => {
      try {
        const qTrim = normalizeStatSearchQuery(exprSearch);
        if (activePopupId != null) {
          const res = await api.listPopupStats(
            activePopupId,
            { q: qTrim || undefined, limit: 100 },
            ctrl.signal
          );
          setPopupFormulaStats(res.stats);
        } else {
          setPopupFormulaStats([]);
        }
        if (qTrim.length >= 2) {
          const gRes = await api.searchAllPopupStats(
            { q: qTrim, exclude_popup_id: activePopupId ?? undefined, limit: 60 },
            ctrl.signal
          );
          setGlobalFormulaStats(gRes.stats);
        } else {
          setGlobalFormulaStats([]);
        }
      } catch {
        /* aborted or unavailable */
      }
    }, 180);
    return () => {
      window.clearTimeout(timer);
      ctrl.abort();
    };
  }, [activePopupId, exprSearch, mode]);

  // Default popup target prefers existing "Мои статы" / "My Stats" if user hasn't picked another target
  useEffect(() => {
    if (popupTargetTouched) return;
    const myPopup = popups.find(
      (p) => p.name.trim().toLowerCase() === 'мои статы' || p.name.trim().toLowerCase() === 'my stats'
    );
    if (myPopup) {
      setTargetPopupChoice(String(myPopup.popup_id));
    } else if (popups.length > 0 && activePopupId != null) {
      setTargetPopupChoice('__new__');
    } else {
      setTargetPopupChoice('__new__');
    }
  }, [popups, activePopupId, popupTargetTouched]);

  // Resolve pages of selected target popup
  const selectedPopupDetail = useMemo(() => {
    if (targetPopupChoice === '__new__') return null;
    const idNum = Number(targetPopupChoice);
    if (!Number.isFinite(idNum)) return null;
    if (activePopup?.popup_id === idNum) return activePopup;
    if (fetchedPopupDetail?.popup_id === idNum) return fetchedPopupDetail;
    return null;
  }, [targetPopupChoice, activePopup, fetchedPopupDetail]);

  useEffect(() => {
    if (targetPopupChoice === '__new__') {
      setTargetPageChoice('__new_page__');
      return;
    }
    const idNum = Number(targetPopupChoice);
    if (!Number.isFinite(idNum)) return;
    if (activePopup?.popup_id === idNum) {
      setTargetPageChoice((prev) =>
        activePopup.pages.some((p) => p.id === prev) ? prev : (activePopup.pages[0]?.id ?? '__new_page__')
      );
      return;
    }
    let cancelled = false;
    api
      .getPopup(idNum)
      .then((detail) => {
        if (cancelled) return;
        setFetchedPopupDetail(detail);
        setTargetPageChoice((prev) =>
          detail.pages.some((p) => p.id === prev) ? prev : (detail.pages[0]?.id ?? '__new_page__')
        );
      })
      .catch(() => {
        if (!cancelled) setTargetPageChoice('__new_page__');
      });
    return () => {
      cancelled = true;
    };
  }, [targetPopupChoice, activePopup]);

  const runPreviewWithSpec = useCallback(
    async (
      overrideMode?: 'plain' | 'expression',
      overridePlain?: PlainStatPreviewSpec,
      overrideFormula?: string,
      overrideLabel?: string
    ) => {
      previewAbortRef.current?.abort();
      const ac = new AbortController();
      previewAbortRef.current = ac;
      const seq = ++previewSeqRef.current;
      const effMode = overrideMode ?? mode;
      const effPlain =
        effMode === 'plain' ? (overridePlain ?? buildPlainSpec('CUSTOM_PREVIEW')) : null;
      const effFormula = effMode === 'expression' ? (overrideFormula ?? exprFormula) : '';
      const conditionKey = buildPreviewConditionKey(effMode, effPlain, effFormula);
      const evaluatedLabel = (overrideLabel ?? statName).trim() || effectiveStatId;
      setLoading(true);
      setError(null);
      try {
        const res = await api.previewStat(
          {
            subject,
            filter,
            mode: effMode,
            plain: effPlain,
            expression:
              effMode === 'expression'
                ? {
                    id: 'CUSTOM_EXPR',
                    formula: effFormula,
                  }
                : null,
            sample_limit: 10,
          },
          ac.signal
        );
        if (ac.signal.aborted || previewSeqRef.current !== seq) return;
        setPreview(res);
        setPreviewMeta({ conditionKey, evaluatedLabel });
      } catch (err: unknown) {
        if (ac.signal.aborted || previewSeqRef.current !== seq) return;
        const msg = err instanceof Error ? err.message : tr('Ошибка расчёта стата', 'Failed to evaluate stat');
        setPreview(null);
        setPreviewMeta(null);
        setError(msg);
        onNotify('bad', msg);
      } finally {
        if (previewSeqRef.current === seq) {
          if (previewAbortRef.current === ac) previewAbortRef.current = null;
          setLoading(false);
        }
      }
    },
    [buildPlainSpec, effectiveStatId, exprFormula, filter, mode, onNotify, statName, subject, tr]
  );

  const runPreview = useCallback(() => runPreviewWithSpec(), [runPreviewWithSpec]);

  const currentConditionKey = useMemo(
    () =>
      buildPreviewConditionKey(
        mode,
        mode === 'plain' ? buildPlainSpec('CUSTOM_PREVIEW') : null,
        exprFormula
      ),
    [mode, buildPlainSpec, exprFormula]
  );

  const isPreviewStale = Boolean(
    preview && previewMeta && previewMeta.conditionKey !== currentConditionKey
  );

  useEffect(() => {
    if (subject.kind === 'all') {
      previewSeqRef.current += 1;
      previewAbortRef.current?.abort();
      previewAbortRef.current = null;
      setLoading(false);
      setPreview(null);
      setPreviewMeta(null);
      setError(null);
      return;
    }
    setPreview(null);
    setPreviewMeta(null);
    setError(null);
    void runPreview();
    return () => {
      previewAbortRef.current?.abort();
      previewAbortRef.current = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [subject, filter]);

  const handleResetDraft = () => {
    previewSeqRef.current += 1;
    previewAbortRef.current?.abort();
    previewAbortRef.current = null;
    setLoading(false);
    setPreview(null);
    setPreviewMeta(null);
    setError(null);
    setEditingStatId(null);
    setConfirmDeleteId(null);
    setLastAddedTarget(null);
    setMode('plain');
    const defName = tr('Новый стат', 'New Stat');
    setStatName(defName);
    setStatId(slugifyStatId(defName));
    setStatIdTouched(false);
    setStatGroup(tr('Мои статы', 'Custom'));
    setScope('Flop');
    setPositions([]);
    setPotTypes(['Srp']);
    setIpMode('any');
    setPlayersMode('any');
    setIsPfa('yes');
    setLineAnchor('Suffix');
    setCrossStreet(false);
    setVisualSteps([{ actor: 'O1', action: 'x', street: 'flop' }]);
    setManualLineDsl('');
    setManualLineStreet(null);
    setActionKinds(['bet']);
    setSizingBasis('amount_to_pot');
    setMinSizePct('');
    setMaxSizePct('');
    setSizeRanges([]);
    setOnlyAllin(false);
    setExcludeAllin(false);
    setFieldComps([]);
    setVillainPositions([]);
    setOpenerPositions([]);
    setAggressorPositions([]);
    setGameFormat('any');
    setFacingAllin('any');
    setRaiseAvailable('any');
    setRaiseNonAllinAvailable('any');
    setUnopened('any');
    setOpenFirstIn('any');
    setAggrIsPfa('any');
    setHasHoleCards('any');
    setHeroPrevOnStreet('any');
    setBoardTextures([]);
    setBoardTexturesMode('all');
    setExcludeBoardTextures([]);
    setHandClasses([]);
    setHandClassesMode('any');
    setExcludeHandClasses([]);
    setComboRangesText('');
    setExcludeComboRangesText('');
    setAdvancedOpen(false);
    setPopupCellLabel('');
  };

  const handleLoadCustomStat = (item: CustomStatDto) => {
    setEditingStatId(item.stat_id);
    setConfirmDeleteId(null);
    setLastAddedTarget(null);
    setStatName(item.name || item.stat_id);
    setStatId(item.stat_id);
    setStatIdTouched(true);
    setStatGroup(item.group || tr('Мои статы', 'Custom'));
    setPopupCellLabel('');

    const def = (item.definition ?? {}) as Record<string, unknown>;
    const rawKind = String(def.kind ?? item.kind ?? 'plain');
    if (rawKind === 'expression') {
      const exprObj = (def.expression ?? def) as { formula?: string };
      const formula = typeof exprObj.formula === 'string' ? exprObj.formula : 'Value(VPIP)';
      setMode('expression');
      setExprFormula(formula);
      void runPreviewWithSpec('expression', undefined, formula, item.name || item.stat_id);
      return;
    }

    const p = (def.plain ?? def) as Partial<PlainStatPreviewSpec>;
    const nextScope: PlainStatPreviewSpec['scope'] = p.scope ?? 'Flop';
    const basis = normalizeSizingBasis(p.sizing_basis);
    const parsed = parseVisualSteps(
      typeof p.line_dsl === 'string' ? p.line_dsl : '',
      p.line_street ?? null,
      nextScope
    );

    const nextVillains = Array.isArray(p.villain_positions) ? p.villain_positions : [];
    const nextOpeners = Array.isArray(p.opener_positions) ? p.opener_positions : [];
    const nextAggs = Array.isArray(p.aggressor_positions) ? p.aggressor_positions : [];
    const nextFormat = p.game_format ?? 'any';
    const nextFacingAllin =
      p.facing_allin == null ? 'any' : p.facing_allin ? 'yes' : 'no';
    const nextRaiseAvail =
      p.raise_available == null ? 'any' : p.raise_available ? 'yes' : 'no';
    const nextRaiseNaiAvail =
      p.raise_nonallin_available == null ? 'any' : p.raise_nonallin_available ? 'yes' : 'no';
    const nextUnopened = p.unopened == null ? 'any' : p.unopened ? 'yes' : 'no';
    const nextOpenFirstIn =
      p.open_first_in == null ? 'any' : p.open_first_in ? 'yes' : 'no';
    const nextAggrIsPfa = p.aggr_is_pfa == null ? 'any' : p.aggr_is_pfa ? 'yes' : 'no';
    const nextHasHoleCards =
      p.has_hole_cards == null ? 'any' : p.has_hole_cards ? 'yes' : 'no';
    const nextHeroPrev = p.hero_prev_on_street?.trim() || 'any';
    const nextTextures = Array.isArray(p.board_textures) ? p.board_textures : [];
    const nextTexturesMode = p.board_textures_mode === 'any' ? 'any' : 'all';
    const nextExclTextures = Array.isArray(p.exclude_board_textures)
      ? p.exclude_board_textures
      : [];
    const nextHands = Array.isArray(p.hand_classes) ? p.hand_classes : [];
    const nextHandsMode = p.hand_classes_mode === 'all' ? 'all' : 'any';
    const nextExclHands = Array.isArray(p.exclude_hand_classes)
      ? p.exclude_hand_classes
      : [];
    const nextComboRanges = Array.isArray(p.combo_ranges)
      ? p.combo_ranges.join(', ')
      : '';
    const nextExclComboRanges = Array.isArray(p.exclude_combo_ranges)
      ? p.exclude_combo_ranges.join(', ')
      : '';
    const hasAdv =
      nextVillains.length > 0 ||
      nextOpeners.length > 0 ||
      nextAggs.length > 0 ||
      nextFormat !== 'any' ||
      nextFacingAllin !== 'any' ||
      nextRaiseAvail !== 'any' ||
      nextRaiseNaiAvail !== 'any' ||
      nextUnopened !== 'any' ||
      nextOpenFirstIn !== 'any' ||
      nextAggrIsPfa !== 'any' ||
      nextHasHoleCards !== 'any' ||
      nextHeroPrev !== 'any' ||
      nextTextures.length > 0 ||
      nextExclTextures.length > 0 ||
      nextHands.length > 0 ||
      nextExclHands.length > 0 ||
      nextComboRanges.length > 0 ||
      nextExclComboRanges.length > 0;

    const nextPositions = Array.isArray(p.positions) ? p.positions : [];
    const nextPotTypes = Array.isArray(p.pot_types) ? p.pot_types : [];
    const nextIpMode = p.ip_mode ?? 'any';
    const nextPlayersMode = p.players_mode ?? 'any';
    const nextIsPfa: 'any' | 'yes' | 'no' = p.is_pfa == null ? 'any' : p.is_pfa ? 'yes' : 'no';
    const nextLineAnchor: PlainStatPreviewSpec['line_anchor'] = p.line_anchor ?? 'Suffix';
    const nextCrossStreet = Boolean(p.cross_street);
    const nextManualLineStreet: LineStreet | null =
      parsed.manualOverride && typeof p.line_street === 'string'
        ? normalizeStreetPrefix(p.line_street)
        : null;
    const nextActionKinds = Array.isArray(p.action_kinds) ? p.action_kinds : [];
    const nextMinSizePct = formatBpValue(p.min_size_bp, basis);
    const nextMaxSizePct = formatBpValue(p.max_size_bp, basis);
    const nextSizeRanges: EditableSizeRange[] = Array.isArray(p.size_ranges_bp)
      ? p.size_ranges_bp.map((r) => {
          const explicitBasis =
            typeof r.basis === 'string' && r.basis.trim()
              ? normalizeSizingBasis(r.basis)
              : '';
          const effBasis = explicitBasis || basis;
          return {
            minText: formatBpValue(r.min_bp, effBasis),
            maxText: formatBpValue(r.max_bp, effBasis),
            basis: explicitBasis,
          };
        })
      : [];
    const nextOnlyAllin = Boolean(p.only_allin);
    const nextExcludeAllin = Boolean(p.exclude_allin);
    const nextFieldComps = Array.isArray(p.field_comparisons) ? p.field_comparisons : [];
    const nextLabel = item.name || item.stat_id;

    setMode('plain');
    setScope(nextScope);
    setPositions(nextPositions);
    setPotTypes(nextPotTypes);
    setIpMode(nextIpMode);
    setPlayersMode(nextPlayersMode);
    setIsPfa(nextIsPfa);
    setLineAnchor(nextLineAnchor);
    setCrossStreet(nextCrossStreet);
    setVisualSteps(parsed.steps);
    setManualLineDsl(parsed.manualOverride);
    setManualLineStreet(nextManualLineStreet);
    setActionKinds(nextActionKinds);
    setSizingBasis(basis);
    setMinSizePct(nextMinSizePct);
    setMaxSizePct(nextMaxSizePct);
    setSizeRanges(nextSizeRanges);
    setOnlyAllin(nextOnlyAllin);
    setExcludeAllin(nextExcludeAllin);
    setFieldComps(nextFieldComps);
    setVillainPositions(nextVillains);
    setOpenerPositions(nextOpeners);
    setAggressorPositions(nextAggs);
    setGameFormat(nextFormat);
    setFacingAllin(nextFacingAllin);
    setRaiseAvailable(nextRaiseAvail);
    setRaiseNonAllinAvailable(nextRaiseNaiAvail);
    setUnopened(nextUnopened);
    setOpenFirstIn(nextOpenFirstIn);
    setAggrIsPfa(nextAggrIsPfa);
    setHasHoleCards(nextHasHoleCards);
    setHeroPrevOnStreet(nextHeroPrev);
    setBoardTextures(nextTextures);
    setBoardTexturesMode(nextTexturesMode);
    setExcludeBoardTextures(nextExclTextures);
    setHandClasses(nextHands);
    setHandClassesMode(nextHandsMode);
    setExcludeHandClasses(nextExclHands);
    setComboRangesText(nextComboRanges);
    setExcludeComboRangesText(nextExclComboRanges);
    setAdvancedOpen(hasAdv);

    const normalizedPreviewSpec = compilePlainSpecFromDraft(
      {
        effectiveStatId: 'CUSTOM_PREVIEW',
        statName: nextLabel,
        scope: nextScope,
        positions: nextPositions,
        villainPositions: nextVillains,
        openerPositions: nextOpeners,
        aggressorPositions: nextAggs,
        potTypes: nextPotTypes,
        ipMode: nextIpMode,
        playersMode: nextPlayersMode,
        visualSteps: parsed.steps,
        crossStreet: nextCrossStreet,
        manualLineDsl: parsed.manualOverride,
        manualLineStreet: nextManualLineStreet,
        lineAnchor: nextLineAnchor,
        fieldComps: nextFieldComps,
        actionKinds: nextActionKinds,
        sizingBasis: basis,
        minSizePct: nextMinSizePct,
        maxSizePct: nextMaxSizePct,
        sizeRanges: nextSizeRanges,
        onlyAllin: nextOnlyAllin,
        excludeAllin: nextExcludeAllin,
        isPfa: nextIsPfa,
        unopened: nextUnopened,
        openFirstIn: nextOpenFirstIn,
        aggrIsPfa: nextAggrIsPfa,
        heroPrevOnStreet: nextHeroPrev,
        facingAllin: nextFacingAllin,
        raiseAvailable: nextRaiseAvail,
        raiseNonAllinAvailable: nextRaiseNaiAvail,
        hasHoleCards: nextHasHoleCards,
        gameFormat: nextFormat,
        boardTextures: nextTextures,
        boardTexturesMode: nextTexturesMode,
        excludeBoardTextures: nextExclTextures,
        handClasses: nextHands,
        handClassesMode: nextHandsMode,
        excludeHandClasses: nextExclHands,
        comboRangesText: nextComboRanges,
        excludeComboRangesText: nextExclComboRanges,
      },
      'CUSTOM_PREVIEW'
    );

    void runPreviewWithSpec('plain', normalizedPreviewSpec, undefined, nextLabel);
  };

  useEffect(() => {
    initEditAppliedRef.current = null;
  }, [initialEditStatId]);

  useEffect(() => {
    if (!initialEditStatId || initEditAppliedRef.current === initialEditStatId) return;
    const found = customStats.find(
      (s) => s.stat_id.toUpperCase() === initialEditStatId.toUpperCase()
    );
    if (found) {
      initEditAppliedRef.current = initialEditStatId;
      handleLoadCustomStat(found);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [customStats, initialEditStatId]);

  const handleDuplicateCustomStat = (item: CustomStatDto) => {
    handleLoadCustomStat(item);
    setEditingStatId(null);
    const copyName = `${item.name || item.stat_id} (${tr('копия', 'copy')})`;
    setStatName(copyName);
    setStatId(slugifyStatId(copyName));
    setStatIdTouched(false);
  };

  const handleApplyPreset = (preset: QuickStatPreset) => {
    handleResetDraft();
    const localizedName = tr(preset.nameRu, preset.nameEn);
    setStatName(localizedName);
    setStatId(slugifyStatId(localizedName));
    setStatIdTouched(false);
    if (preset.mode === 'expression') {
      const f = preset.exprFormula ?? 'Value(VPIP) - Value(PFR)';
      setMode('expression');
      setExprFormula(f);
      if (subject.kind !== 'all') {
        void runPreviewWithSpec('expression', undefined, f, localizedName);
      }
      return;
    }
    setMode('plain');
    setScope(preset.scope ?? 'Flop');
    setPositions(preset.positions ?? []);
    setOpenerPositions(preset.openerPositions ?? []);
    setPotTypes(preset.potTypes ?? []);
    setIpMode(preset.ipMode ?? 'any');
    setIsPfa(preset.isPfa ?? 'any');
    setUnopened(preset.unopened ?? 'any');
    setRaiseAvailable(preset.raiseAvailable ?? 'any');
    setHeroPrevOnStreet(preset.heroPrevOnStreet ?? 'any');
    setFieldComps(preset.fieldComps ?? []);
    setLineAnchor(preset.lineAnchor ?? 'Suffix');
    setCrossStreet(Boolean(preset.crossStreet));
    setVisualSteps(preset.steps ?? []);
    setActionKinds(preset.actionKinds ?? ['bet']);
    if ((preset.openerPositions ?? []).length > 0 || (preset.fieldComps ?? []).length > 0) {
      setAdvancedOpen(true);
    }
    if (subject.kind !== 'all') {
      const previewSpec = compilePlainSpecFromDraft(
        {
          effectiveStatId: 'CUSTOM_PREVIEW',
          statName: localizedName,
          scope: preset.scope ?? 'Flop',
          positions: preset.positions ?? [],
          villainPositions: [],
          openerPositions: preset.openerPositions ?? [],
          aggressorPositions: [],
          potTypes: preset.potTypes ?? [],
          ipMode: preset.ipMode ?? 'any',
          playersMode: 'any',
          visualSteps: preset.steps ?? [],
          crossStreet: Boolean(preset.crossStreet),
          manualLineDsl: '',
          manualLineStreet: null,
          lineAnchor: preset.lineAnchor ?? 'Suffix',
          fieldComps: preset.fieldComps ?? [],
          actionKinds: preset.actionKinds ?? ['bet'],
          sizingBasis: 'amount_to_pot',
          minSizePct: '',
          maxSizePct: '',
          sizeRanges: [],
          onlyAllin: false,
          excludeAllin: false,
          isPfa: preset.isPfa ?? 'any',
          unopened: preset.unopened ?? 'any',
          openFirstIn: 'any',
          aggrIsPfa: 'any',
          heroPrevOnStreet: preset.heroPrevOnStreet ?? 'any',
          facingAllin: 'any',
          raiseAvailable: preset.raiseAvailable ?? 'any',
          raiseNonAllinAvailable: 'any',
          hasHoleCards: 'any',
          gameFormat: 'any',
          boardTextures: [],
          boardTexturesMode: 'all',
          excludeBoardTextures: [],
          handClasses: [],
          handClassesMode: 'any',
          excludeHandClasses: [],
          comboRangesText: '',
          excludeComboRangesText: '',
        },
        'CUSTOM_PREVIEW'
      );
      void runPreviewWithSpec('plain', previewSpec, undefined, localizedName);
    }
  };

  const insertFormulaSnippet = (snippet: string) => {
    const el = formulaRef.current;
    const resolveSnippet = (raw: string, beforeText: string): string => {
      const m = /^Value\(([^)]+)\)$/.exec(raw);
      if (!m) return raw;
      const trimmedBefore = beforeText.trimEnd();
      if (
        trimmedBefore.endsWith('Value(') ||
        trimmedBefore.endsWith('Cases(') ||
        trimmedBefore.endsWith('Opps(')
      ) {
        return `${m[1]})`;
      }
      return raw;
    };
    if (!el) {
      setExprFormula((prev) => {
        const resolved = resolveSnippet(snippet, prev);
        if (resolved !== snippet && prev.trimEnd().endsWith('(')) {
          return `${prev.trimEnd()}${resolved}`;
        }
        return `${prev}${prev && !prev.endsWith(' ') ? ' ' : ''}${resolved}`;
      });
      return;
    }
    const start = el.selectionStart ?? exprFormula.length;
    const end = el.selectionEnd ?? start;
    const before = exprFormula.slice(0, start);
    const resolved = resolveSnippet(snippet, before);
    const next = before + resolved + exprFormula.slice(end);
    setExprFormula(next);
    window.requestAnimationFrame(() => {
      el.focus();
      const caret = start + resolved.length;
      el.setSelectionRange(caret, caret);
    });
  };

  const handleCancelPreview = () => {
    previewSeqRef.current += 1;
    previewAbortRef.current?.abort();
    previewAbortRef.current = null;
    setLoading(false);
  };

  const configSummary = useMemo(() => {
    if (mode === 'expression') {
      return `${tr('Формула', 'Formula')}: ${exprFormula.trim() || '—'}`;
    }
    const parts: string[] = [
      scope,
      `${tr('Поз', 'Pos')}: ${positions.length > 0 ? positions.join('/') : tr('Все', 'Any')}`,
    ];
    if (potTypes.length > 0) parts.push(`${tr('Банк', 'Pot')}: ${potTypes.join('/')}`);
    if (ipMode !== 'any') parts.push(ipMode.toUpperCase());
    if (openerPositions.length > 0) parts.push(`Opener: ${openerPositions.join('/')}`);
    if (aggressorPositions.length > 0) parts.push(`Aggr: ${aggressorPositions.join('/')}`);
    parts.push(`${tr('Линия', 'Line')}: ${lineCompiled.lineDsl || tr('Любая', 'Any')}`);
    parts.push(`${tr('Действие', 'Act')}: ${actionKinds.join('/') || tr('Любое', 'Any')}`);
    return parts.join(' · ');
  }, [
    mode,
    exprFormula,
    scope,
    positions,
    potTypes,
    ipMode,
    openerPositions,
    aggressorPositions,
    lineCompiled.lineDsl,
    actionKinds,
    tr,
  ]);

  const saveStatInternal = async (): Promise<CustomStatDto> => {
    const cleanId = effectiveStatId;
    if (!cleanId) {
      throw new Error(tr('Укажите ID стата', 'Specify stat ID'));
    }
    if (mode === 'expression' && !exprFormula.trim()) {
      throw new Error(tr('Введите формулу стата', 'Enter stat formula'));
    }
    const payload: UpsertCustomStatRequest = {
      stat_id: cleanId,
      name: statName.trim() || cleanId,
      kind: mode,
      group: statGroup.trim() || tr('Мои статы', 'Custom'),
      plain: mode === 'plain' ? buildPlainSpec(cleanId) : null,
      expression:
        mode === 'expression'
          ? { id: cleanId, formula: exprFormula.trim() }
          : null,
    };
    const saved = await api.saveCustomStat(payload);
    setEditingStatId(saved.stat_id);
    setStatId(saved.stat_id);
    setStatIdTouched(true);
    setCustomStats((prev) => {
      const rest = prev.filter((s) => s.stat_id !== saved.stat_id);
      return [saved, ...rest];
    });
    onCatalogChanged?.();
    onStatSaved?.();
    return saved;
  };

  const handleSaveStat = async () => {
    setSaving(true);
    setError(null);
    try {
      const saved = await saveStatInternal();
      onNotify('good', tr(`Стат «${saved.name}» (${saved.stat_id}) сохранён`, `Saved stat "${saved.name}" (${saved.stat_id})`));
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : tr('Не удалось сохранить стат', 'Failed to save stat');
      setError(msg);
      onNotify('bad', msg);
    } finally {
      setSaving(false);
    }
  };

  const handleDeleteCustomStat = async (targetId: string) => {
    try {
      await api.deleteCustomStat(targetId);
      setCustomStats((prev) => prev.filter((s) => s.stat_id !== targetId));
      setConfirmDeleteId(null);
      if (editingStatId === targetId) {
        setEditingStatId(null);
      }
      if (lastAddedTarget?.stat_id === targetId) {
        setLastAddedTarget(null);
      }
      onCatalogChanged?.();
      onStatSaved?.();
      onNotify('info', tr(`Стат ${targetId} удалён`, `Deleted stat ${targetId}`));
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : tr('Не удалось удалить стат', 'Failed to delete stat');
      onNotify('bad', msg);
    }
  };

  const handleAddToPopup = async () => {
    setAddingToPopup(true);
    setError(null);
    try {
      const saved = await saveStatInternal();
      const isNewPopup = targetPopupChoice === '__new__';
      const isNewPage = isNewPopup || targetPageChoice === '__new_page__';
      const res = await api.addStatToPopup({
        popup_id: isNewPopup ? null : Number(targetPopupChoice),
        new_popup_name: isNewPopup ? (newPopupName.trim() || tr('Мои статы', 'My Stats')) : null,
        page_id: isNewPage ? null : targetPageChoice,
        new_page_title: isNewPage ? (newPageTitle.trim() || tr('Мои статы', 'My Stats')) : null,
        stat_id: saved.stat_id,
        label: popupCellLabel.trim() || saved.name || saved.stat_id,
        metric: popupCellMetric || null,
      });
      setLastAddedTarget(res);
      setPopupTargetTouched(true);
      setTargetPopupChoice(String(res.popup_id));
      onCatalogChanged?.();
      onStatSaved?.();
      onNotify(
        'good',
        res.already_present
          ? tr(
              `Ячейка «${saved.stat_id}» обновлена в «${res.popup_name}»`,
              `Cell "${saved.stat_id}" updated in "${res.popup_name}"`
            )
          : tr(
              `Стат «${saved.name}» добавлен в «${res.popup_name} → ${res.page_title}»`,
              `Added "${saved.name}" to "${res.popup_name} → ${res.page_title}"`
            )
      );
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : tr('Не удалось добавить стат в попап', 'Failed to add stat to popup');
      setError(msg);
      onNotify('bad', msg);
    } finally {
      setAddingToPopup(false);
    }
  };

  const handleSaveAndPick = async () => {
    if (!onPickSavedStat) return;
    setAddingToPopup(true);
    setError(null);
    try {
      const saved = await saveStatInternal();
      onNotify(
        'good',
        tr(`Стат «${saved.name}» (${saved.stat_id}) вставлен в ячейку`, `Inserted "${saved.name}" (${saved.stat_id})`)
      );
      onPickSavedStat(saved);
    } catch (err: unknown) {
      const msg = err instanceof Error ? err.message : tr('Не удалось сохранить стат', 'Failed to save stat');
      setError(msg);
      onNotify('bad', msg);
    } finally {
      setAddingToPopup(false);
    }
  };

  // Merge saved custom stats, popup H2N3 stats, and catalog for Formula mode autocomplete
  const formulaCatalog = useMemo(() => {
    const q = normalizeStatSearchQuery(exprSearch);
    const tokens = q ? q.split(/\s+/).filter(Boolean) : [];
    const seen = new Set<string>();
    const combined: Array<{
      id: string;
      group: string;
      description: string;
      formula?: string | null;
      isCustom?: boolean;
      fromServerSearch?: boolean;
    }> = [];
    for (const c of customStats) {
      if (c.stat_id === effectiveStatId || seen.has(c.stat_id)) continue;
      seen.add(c.stat_id);
      combined.push({
        id: c.stat_id,
        group: c.group || tr('Мои статы', 'Custom'),
        description: c.name || c.stat_id,
        isCustom: true,
      });
    }
    for (const ps of popupFormulaStats) {
      if (ps.stat_id === effectiveStatId || seen.has(ps.stat_id)) continue;
      seen.add(ps.stat_id);
      combined.push({
        id: ps.stat_id,
        group: ps.page_title || tr('Попап', 'Popup'),
        description: ps.label || ps.stat_id,
        formula: ps.formula,
        fromServerSearch: true,
      });
    }
    for (const gs of globalFormulaStats) {
      if (gs.stat_id === effectiveStatId || seen.has(gs.stat_id)) continue;
      seen.add(gs.stat_id);
      combined.push({
        id: gs.stat_id,
        group: gs.source_popup_name
          ? `${gs.source_popup_name} · ${gs.page_title || tr('Попап', 'Popup')}`
          : gs.page_title || tr('Другие попапы', 'Other Popups'),
        description: gs.label || gs.stat_id,
        formula: gs.formula,
        fromServerSearch: true,
      });
    }
    for (const c of catalog) {
      if (seen.has(c.id)) continue;
      seen.add(c.id);
      combined.push(c);
    }
    const filtered = tokens.length > 0
      ? combined
          .filter((c) => {
            if (c.fromServerSearch) return true;
            const hay = `${c.id} ${c.group} ${c.description} ${c.formula ?? ''}`.toLowerCase();
            return tokens.every((tok) => hay.includes(tok));
          })
          .sort((a, b) => {
            const rank = (id: string): number => {
              const lo = id.toLowerCase();
              const num = lo.replace(/^h2n_[ef]_/, '');
              if (lo === q || num === q || lo === `h2n_f_${q}` || lo === `h2n_e_${q}`) return 2;
              if (lo.startsWith(q) || num.startsWith(q)) return 1;
              return 0;
            };
            return rank(b.id) - rank(a.id);
          })
      : combined;
    return {
      items: filtered.slice(0, 60),
      filteredCount: filtered.length,
      totalCount: combined.length,
    };
  }, [catalog, customStats, popupFormulaStats, globalFormulaStats, effectiveStatId, exprSearch, tr]);

  // Reset collapsed state automatically if saved stats shrink back to <= 8
  useEffect(() => {
    if (customStats.length <= 8 && savedCollapsed) {
      setSavedCollapsed(false);
    }
  }, [customStats.length, savedCollapsed]);

  const actionUids = preview?.action_hands.map((h) => h.hand_uid) ?? [];
  const missUids = preview?.miss_hands.map((h) => h.hand_uid) ?? [];

  return (
    <div className="view-pad">
      <div className="split-2-wide">
        {/* Left: Visual Line / Formula Builder */}
        <section className="pd-panel scroll-col">
          <div className="pd-panel-head">
            <h2 className="pd-panel-title">{tr('Параметры', 'Setup')}</h2>
            <div className="pd-seg" role="group">
              <button
                type="button"
                aria-pressed={mode === 'plain'}
                onClick={() => setMode('plain')}
              >
                {tr('Линия / Фильтр', 'Line / Filter')}
              </button>
              <button
                type="button"
                aria-pressed={mode === 'expression'}
                onClick={() => setMode('expression')}
              >
                {tr('Формула', 'Formula')}
              </button>
            </div>
          </div>

          <div className="scroll-body form-grid">
            {/* Saved custom stats switcher */}
            <div className="sb-street-card">
              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
                  {customStats.length > 8 || savedCollapsed ? (
                    <button
                      type="button"
                      className="pd-btn xs ghost icon-only"
                      aria-expanded={!savedCollapsed}
                      aria-label={tr('Свернуть или развернуть сохранённые статы', 'Toggle saved stats list')}
                      onClick={() => setSavedCollapsed((v) => !v)}
                    >
                      {savedCollapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
                    </button>
                  ) : null}
                  <span style={{ fontSize: 12.5, fontWeight: 700, color: 'var(--dim)' }}>
                    {tr(`Сохранённые статы (${customStats.length})`, `Saved Stats (${customStats.length})`)}
                  </span>
                </div>
                <button type="button" className="pd-btn xs" onClick={handleResetDraft}>
                  <Plus size={12} />
                  {tr('Новый', 'New')}
                </button>
              </div>
              {!savedCollapsed ? (
                <>
                  {customStats.length > 5 || savedSearch.trim() ? (
                    <div style={{ position: 'relative', display: 'flex', alignItems: 'center' }}>
                      <Search size={12} style={{ position: 'absolute', left: 8, color: 'var(--faint)', pointerEvents: 'none' }} />
                      <input
                        className="pd-input xs"
                        style={{ paddingLeft: 26, width: '100%' }}
                        value={savedSearch}
                        onChange={(e) => setSavedSearch(e.target.value)}
                        placeholder={tr('Фильтр сохранённых статов (имя, ID, группа)...', 'Filter saved stats (name, ID, group)...')}
                      />
                    </div>
                  ) : null}
                  {customStats.length > 0 ? (() => {
                    const q = savedSearch.trim().toLowerCase();
                    const filteredSaved = customStats.filter((item) =>
                      !q ||
                      item.stat_id.toLowerCase().includes(q) ||
                      (item.name || '').toLowerCase().includes(q) ||
                      (item.group || '').toLowerCase().includes(q)
                    );
                    const ungroupedLabel = tr('Без группы', 'Ungrouped');
                    const groupsMap = new Map<string, CustomStatDto[]>();
                    for (const item of filteredSaved) {
                      const g = (item.group || '').trim() || ungroupedLabel;
                      const list = groupsMap.get(g);
                      if (list) list.push(item);
                      else groupsMap.set(g, [item]);
                    }
                    const groupedEntries = Array.from(groupsMap.entries());
                    const showGroupHeaders = groupedEntries.length > 1;
                    const renderPill = (item: CustomStatDto) => {
                      const isActive = editingStatId === item.stat_id;
                      const confirming = confirmDeleteId === item.stat_id;
                      return (
                        <div key={item.stat_id} className={`sb-saved-pill ${isActive ? 'active' : ''}`}>
                          <button
                            type="button"
                            className="sb-saved-pill-main"
                            title={item.group ? `${item.group} · ${item.stat_id}` : item.stat_id}
                            onClick={() => handleLoadCustomStat(item)}
                          >
                            <span>{item.name || item.stat_id}</span>
                            <code>{item.stat_id}</code>
                          </button>
                          <button
                            type="button"
                            className="sb-saved-pill-copy"
                            aria-label={tr(`Дублировать ${item.stat_id}`, `Duplicate ${item.stat_id}`)}
                            title={tr('Дублировать как новый стат', 'Duplicate as new stat')}
                            onClick={() => handleDuplicateCustomStat(item)}
                          >
                            <Copy size={11} />
                          </button>
                          {confirming ? (
                            <button
                              type="button"
                              className="sb-saved-pill-del confirm"
                              onClick={() => void handleDeleteCustomStat(item.stat_id)}
                              title={tr('Подтвердить удаление', 'Confirm delete')}
                            >
                              {tr('Удалить?', 'Delete?')}
                            </button>
                          ) : (
                            <button
                              type="button"
                              className="sb-saved-pill-del"
                              aria-label={tr(`Удалить ${item.stat_id}`, `Delete ${item.stat_id}`)}
                              onClick={() => setConfirmDeleteId(item.stat_id)}
                            >
                              <Trash2 size={11} />
                            </button>
                          )}
                        </div>
                      );
                    };
                    return filteredSaved.length === 0 ? (
                      <div className="faint" style={{ fontSize: 11.5 }}>
                        {tr('По фильтру статы не найдены.', 'No saved stats match the filter.')}
                      </div>
                    ) : (
                      <div className="sb-saved-strip" data-testid="sb-saved-strip">
                        {showGroupHeaders
                          ? groupedEntries.map(([gName, items]) => (
                              <div key={gName} className="sb-saved-group">
                                <div className="sb-saved-group-head">
                                  <span>{gName}</span>
                                  <span className="faint num">({items.length})</span>
                                </div>
                                <div className="sb-saved-group-items">{items.map(renderPill)}</div>
                              </div>
                            ))
                          : filteredSaved.map(renderPill)}
                      </div>
                    );
                  })() : (
                    <div className="faint" style={{ fontSize: 11.5 }}>
                      {tr('Сохранённых статов пока нет.', 'No saved stats yet.')}
                    </div>
                  )}
                </>
              ) : null}
              <div className="sb-presets-row">
                <span className="sb-presets-lbl">{tr('Быстрый старт:', 'Quick Start:')}</span>
                {QUICK_STAT_PRESETS.map((pr) => (
                  <button
                    key={pr.id}
                    type="button"
                    className="pd-chip"
                    onClick={() => handleApplyPreset(pr)}
                  >
                    {tr(pr.labelRu, pr.labelEn)}
                  </button>
                ))}
              </div>
            </div>

            {/* Stat identity */}
            <div className="sb-meta-grid">
              <div className="form-row">
                <label>{tr('Название стата', 'Stat name')}</label>
                <input
                  className="pd-input"
                  value={statName}
                  onChange={(e) => {
                    const nextName = e.target.value;
                    setStatName(nextName);
                    setLastAddedTarget(null);
                    if (!statIdTouched && !editingStatId) {
                      setStatId(slugifyStatId(nextName));
                    }
                  }}
                />
              </div>
              <div className="form-row">
                <label>{tr('ID стата', 'Stat ID')}</label>
                <input
                  className="pd-input"
                  value={statId}
                  onChange={(e) => {
                    setStatIdTouched(true);
                    setStatId(e.target.value.toUpperCase().replace(/[^A-Z0-9_]/g, '_'));
                    setLastAddedTarget(null);
                  }}
                  placeholder="MY_STAT_ID"
                />
              </div>
              <div className="form-row">
                <label>{tr('Группа', 'Group')}</label>
                <input
                  className="pd-input"
                  value={statGroup}
                  onChange={(e) => setStatGroup(e.target.value)}
                  placeholder={tr('Мои статы', 'Custom')}
                />
              </div>
            </div>

            {mode === 'plain' ? (
              <>
                <div className="sb-core-grid">
                  <div className="form-row">
                    <label>{tr('Улица', 'Street')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Улица', 'Street')}
                      value={scope}
                      options={[
                        { value: 'Preflop', label: tr('Префлоп', 'Preflop') },
                        { value: 'Flop', label: tr('Флоп', 'Flop') },
                        { value: 'Turn', label: tr('Тёрн', 'Turn') },
                        { value: 'River', label: tr('Ривер', 'River') },
                        { value: 'Postflop', label: tr('Весь постфлоп', 'Postflop') },
                        { value: 'AnyStreet', label: tr('Любая', 'Any') },
                      ]}
                      onChange={(val) => setScope(val as PlainStatPreviewSpec['scope'])}
                    />
                  </div>
                  <div className="form-row">
                    <label>{tr('Позиция', 'Position')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Позиция', 'Position')}
                      value={ipMode}
                      options={[
                        { value: 'any', label: tr('Любая', 'Any') },
                        { value: 'ip', label: tr('В позиции (IP)', 'In Position (IP)') },
                        { value: 'oop', label: tr('Без позиции (OOP)', 'Out of Position (OOP)') },
                      ]}
                      onChange={(val) => setIpMode(val as 'any' | 'ip' | 'oop')}
                    />
                  </div>
                  <div className="form-row">
                    <label>{tr('Игроков на улице', 'Players in pot')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Игроков на улице', 'Players in pot')}
                      value={playersMode}
                      options={[
                        { value: 'any', label: tr('Любое', 'Any') },
                        { value: 'hu', label: tr('ХА (1 на 1)', 'Heads-Up (HU)') },
                        { value: 'multiway', label: tr('Мультивей (3+)', 'Multiway (3+)') },
                      ]}
                      onChange={(val) => setPlayersMode(val as 'any' | 'hu' | 'multiway')}
                    />
                  </div>
                  <div className="form-row">
                    <label>{tr('Агрессор префлопа', 'Preflop aggressor')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Агрессор префлопа', 'Preflop aggressor')}
                      value={isPfa}
                      options={[
                        { value: 'any', label: tr('Не важно', 'Any') },
                        { value: 'yes', label: tr('Да (PFA)', 'Yes (PFA)') },
                        { value: 'no', label: tr('Нет', 'No') },
                      ]}
                      onChange={(val) => setIsPfa(val as 'any' | 'yes' | 'no')}
                    />
                  </div>
                </div>

                <div className="form-row">
                  <label>{tr('Позиции игрока', 'Hero positions')}</label>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                    {ALL_POSITIONS.map((p) => (
                      <button
                        key={p}
                        type="button"
                        className="pd-chip"
                        aria-pressed={positions.includes(p)}
                        onClick={() => toggleArr(positions, p, setPositions)}
                      >
                        {p}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="form-row">
                  <label>{tr('Тип банка', 'Pot type')}</label>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                    {potTypesList.map((pt) => (
                      <button
                        key={pt.id}
                        type="button"
                        className="pd-chip"
                        aria-pressed={potTypes.includes(pt.id)}
                        onClick={() => toggleArr(potTypes, pt.id, setPotTypes)}
                      >
                        {pt.label}
                      </button>
                    ))}
                  </div>
                </div>

                <div className="form-row">
                  <label>{tr('Целевое действие', 'Target action')}</label>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                    {actionKindsList.map((ak) => (
                      <button
                        key={ak.id}
                        type="button"
                        className={`pd-chip ${ak.cls}`}
                        aria-pressed={actionKinds.includes(ak.id)}
                        onClick={() => toggleArr(actionKinds, ak.id, setActionKinds)}
                      >
                        {ak.label}
                      </button>
                    ))}
                  </div>
                </div>

                {/* Visual Action Line Builder */}
                <div className="sb-street-card">
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                    <span style={{ fontSize: 13, fontWeight: 700 }}>{tr('Предшествующая линия', 'Preceding line')}</span>
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={() =>
                        setVisualSteps((s) => [
                          ...s,
                          { actor: 'O1', action: 'x', street: defaultStreetForScope(scope) },
                        ])
                      }
                    >
                      <Plus size={12} />
                      {tr('Шаг', 'Step')}
                    </button>
                  </div>

                  {visualSteps.map((step, i) => (
                    <div key={i} className="sb-step-row">
                      <PdSelect
                        size="xs"
                        fullWidth
                        ariaLabel={tr('Улица шага', 'Step street')}
                        value={step.street}
                        options={[
                          { value: 'pre', label: tr('Префлоп', 'Preflop') },
                          { value: 'flop', label: tr('Флоп', 'Flop') },
                          { value: 'turn', label: tr('Тёрн', 'Turn') },
                          { value: 'river', label: tr('Ривер', 'River') },
                        ]}
                        onChange={(val) =>
                          setVisualSteps((prev) =>
                            prev.map((x, idx) =>
                              idx === i ? { ...x, street: val as LineStreet } : x
                            )
                          )
                        }
                      />
                      <PdSelect
                        size="xs"
                        fullWidth
                        ariaLabel={tr('Участник шага', 'Step actor')}
                        value={step.actor}
                        options={[
                          { value: 'H', label: tr('Игрок', 'Hero') },
                          { value: 'O1', label: tr('Оппонент 1', 'Villain 1') },
                          { value: 'O2', label: tr('Оппонент 2', 'Villain 2') },
                          { value: 'O', label: tr('Любой опп.', 'Any Villain') },
                          { value: '*', label: tr('Любой', 'Any') },
                          { value: 'PFA', label: 'PFA' },
                        ]}
                        onChange={(val) =>
                          setVisualSteps((prev) =>
                            prev.map((x, idx) =>
                              idx === i ? { ...x, actor: val as LineActor } : x
                            )
                          )
                        }
                      />
                      <PdSelect
                        size="xs"
                        fullWidth
                        ariaLabel={tr('Действие шага', 'Step action')}
                        value={step.action}
                        options={[
                          { value: 'x', label: tr('Чек', 'Check') },
                          { value: 'b', label: tr('Ставка', 'Bet') },
                          { value: 'c', label: tr('Колл', 'Call') },
                          { value: 'r', label: tr('Рейз', 'Raise') },
                          { value: 'a', label: tr('Ставка/Рейз', 'Bet/Raise') },
                          { value: 'a[!]', label: tr('Олл-ин', 'All-in') },
                          { value: 'f', label: tr('Пас', 'Fold') },
                        ]}
                        onChange={(val) =>
                          setVisualSteps((prev) =>
                            prev.map((x, idx) =>
                              idx === i ? { ...x, action: val as LineAction } : x
                            )
                          )
                        }
                      />
                      <button
                        type="button"
                        className="pd-btn xs ghost icon-only"
                        aria-label={tr('Удалить шаг', 'Remove step')}
                        onClick={() => setVisualSteps((prev) => prev.filter((_, idx) => idx !== i))}
                      >
                        <Trash2 size={12} />
                      </button>
                    </div>
                  ))}

                  {lineCompiled.lineDsl ? (
                    <div className="sb-dsl-preview">
                      <span>{tr('Линия:', 'Line:')}</span>
                      <code>{lineCompiled.lineDsl}</code>
                      {lineCompiled.lineStreet ? (
                        <span className="pd-badge gold">
                          {streetLabels[lineCompiled.lineStreet]}
                        </span>
                      ) : null}
                      {lineCompiled.crossStreet ? (
                        <span className="pd-badge blue">{tr('Сквозная', 'Cross-street')}</span>
                      ) : null}
                    </div>
                  ) : null}

                  <input
                    className="pd-input"
                    value={manualLineDsl}
                    onChange={(e) => {
                      const val = e.target.value;
                      setManualLineDsl(val);
                      if (!val.trim()) setManualLineStreet(null);
                    }}
                    placeholder={tr(
                      'Своя DSL-линия (напр. O1.r H.c)',
                      'Custom DSL (e.g. O1.r H.c)'
                    )}
                    style={{ fontSize: 12 }}
                  />

                  <div className="form-inline" style={{ justifyContent: 'space-between' }}>
                    <PdSelect
                      size="xs"
                      ariaLabel={tr('Привязка линии', 'Line anchor')}
                      style={{ flex: '1 1 160px' }}
                      value={lineAnchor ?? 'Suffix'}
                      options={[
                        { value: 'Suffix', label: tr('Перед решением (хвост)', 'Before decision (Suffix)') },
                        { value: 'Contains', label: tr('Подряд в линии', 'Contiguous (Contains)') },
                        { value: 'Prefix', label: tr('В начале улицы', 'Start of street (Prefix)') },
                        { value: 'Exact', label: tr('Точно вся линия', 'Exact whole line') },
                        { value: 'Subsequence', label: tr('С пропусками', 'Subsequence') },
                      ]}
                      onChange={(val) => setLineAnchor(val as PlainStatPreviewSpec['line_anchor'])}
                    />
                    <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5, fontSize: 12, color: 'var(--dim)' }}>
                      <input
                        type="checkbox"
                        checked={crossStreet}
                        onChange={(e) => setCrossStreet(e.target.checked)}
                      />
                      {tr('Сквозная по улицам', 'Cross-street')}
                    </label>
                  </div>
                </div>

                {/* Sizing & All-in bounds */}
                <div className="sb-sizing-grid">
                  <div className="form-row">
                    <label>{tr('Базис сайзинга', 'Sizing basis')}</label>
                    <PdSelect
                      fullWidth
                      ariaLabel={tr('Базис сайзинга', 'Sizing basis')}
                      value={sizingBasis}
                      options={[
                        { value: 'amount_to_pot', label: tr('% банка', '% pot') },
                        { value: 'amount_to_initial_pot', label: tr('% нач. банка', '% init pot') },
                        { value: 'amount_to_prev_action', label: tr('× пред. ставка', '× prev bet') },
                        { value: 'in_bb', label: 'bb' },
                        { value: 'pl_pot_pct', label: tr('PL % банка', 'PL % pot') },
                      ]}
                      onChange={(val) => setSizingBasis(val as SizingBasis)}
                    />
                  </div>
                  <div className="form-row">
                    <label>
                      {tr('От', 'Min')} ({sizingBasisUnit(sizingBasis)})
                    </label>
                    <input
                      className="pd-input"
                      type="number"
                      aria-label={tr('Мин. сайзинг', 'Min sizing')}
                      step={sizingBasis === 'amount_to_prev_action' || sizingBasis === 'in_bb' ? '0.1' : '1'}
                      value={minSizePct}
                      onChange={(e) => setMinSizePct(e.target.value)}
                      placeholder={sizingBasis === 'amount_to_prev_action' ? '2.2' : sizingBasis === 'in_bb' ? '2.5' : '25'}
                    />
                  </div>
                  <div className="form-row">
                    <label>
                      {tr('До', 'Max')} ({sizingBasisUnit(sizingBasis)})
                    </label>
                    <input
                      className="pd-input"
                      type="number"
                      aria-label={tr('Макс. сайзинг', 'Max sizing')}
                      step={sizingBasis === 'amount_to_prev_action' || sizingBasis === 'in_bb' ? '0.1' : '1'}
                      value={maxSizePct}
                      onChange={(e) => setMaxSizePct(e.target.value)}
                      placeholder={sizingBasis === 'amount_to_prev_action' ? '3.5' : sizingBasis === 'in_bb' ? '6.0' : '75'}
                    />
                  </div>
                </div>

                <div className="sb-size-ranges">
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6, flexWrap: 'wrap' }}>
                    <span style={{ fontSize: 12, color: 'var(--dim)' }}>
                      {sizeRanges.length > 1
                        ? tr(
                            'Сработает при попадании в любой из диапазонов (ИЛИ)',
                            'Matches if sizing falls into any range (OR)'
                          )
                        : sizeRanges.length === 1
                          ? tr('Доп. диапазон сайзинга (OR)', 'Additional sizing range (OR)')
                          : ''}
                    </span>
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={() =>
                        setSizeRanges((prev) => [
                          ...prev,
                          { minText: '', maxText: '', basis: '' },
                        ])
                      }
                    >
                      <Plus size={12} />
                      {tr('Диапазон сайзинга (OR)', 'Sizing range (OR)')}
                    </button>
                  </div>
                  {sizeRanges.map((rng, idx) => {
                    const effBasis = rng.basis || sizingBasis;
                    const stepVal =
                      effBasis === 'amount_to_prev_action' || effBasis === 'in_bb' ? '0.1' : '1';
                    const unit = sizingBasisUnit(effBasis);
                    return (
                      <div key={idx} className="sb-size-range-row">
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr(
                            `Базис диапазона ${idx + 1}`,
                            `Sizing range ${idx + 1} basis`
                          )}
                          value={rng.basis}
                          options={[
                            { value: '', label: tr('Общий базис', 'Shared basis') },
                            { value: 'amount_to_pot', label: tr('% банка', '% pot') },
                            { value: 'amount_to_initial_pot', label: tr('% нач. банка', '% init pot') },
                            { value: 'amount_to_prev_action', label: tr('× пред. ставка', '× prev bet') },
                            { value: 'in_bb', label: 'bb' },
                            { value: 'pl_pot_pct', label: tr('PL % банка', 'PL % pot') },
                          ]}
                          onChange={(val) =>
                            setSizeRanges((prev) =>
                              prev.map((row, rIdx) =>
                                rIdx === idx ? { ...row, basis: val as SizingBasis | '' } : row
                              )
                            )
                          }
                        />
                        <input
                          className="pd-input"
                          type="number"
                          aria-label={tr(
                            `Диапазон ${idx + 1}: от (${unit})`,
                            `Range ${idx + 1}: min (${unit})`
                          )}
                          step={stepVal}
                          value={rng.minText}
                          onChange={(e) =>
                            setSizeRanges((prev) =>
                              prev.map((row, rIdx) =>
                                rIdx === idx ? { ...row, minText: e.target.value } : row
                              )
                            )
                          }
                          placeholder={`${tr('От', 'Min')} (${unit})`}
                        />
                        <input
                          className="pd-input"
                          type="number"
                          aria-label={tr(
                            `Диапазон ${idx + 1}: до (${unit})`,
                            `Range ${idx + 1}: max (${unit})`
                          )}
                          step={stepVal}
                          value={rng.maxText}
                          onChange={(e) =>
                            setSizeRanges((prev) =>
                              prev.map((row, rIdx) =>
                                rIdx === idx ? { ...row, maxText: e.target.value } : row
                              )
                            )
                          }
                          placeholder={`${tr('До', 'Max')} (${unit})`}
                        />
                        <button
                          type="button"
                          className="pd-btn xs ghost icon-only"
                          aria-label={tr('Удалить диапазон сайзинга', 'Remove sizing range')}
                          onClick={() =>
                            setSizeRanges((prev) => prev.filter((_, rIdx) => rIdx !== idx))
                          }
                        >
                          <X size={12} />
                        </button>
                      </div>
                    );
                  })}
                </div>

                <div className="form-inline" style={{ fontSize: 12.5, color: 'var(--dim)' }}>
                  <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                    <input
                      type="checkbox"
                      checked={onlyAllin}
                      onChange={(e) => {
                        setOnlyAllin(e.target.checked);
                        if (e.target.checked) setExcludeAllin(false);
                      }}
                    />
                    {tr('Только олл-ин', 'All-in only')}
                  </label>
                  <label style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                    <input
                      type="checkbox"
                      checked={excludeAllin}
                      onChange={(e) => {
                        setExcludeAllin(e.target.checked);
                        if (e.target.checked) setOnlyAllin(false);
                      }}
                    />
                    {tr('Исключить олл-ин', 'Exclude all-in')}
                  </label>
                </div>

                {/* Collapsible Advanced Filters */}
                <details
                  className="sb-street-card sb-details"
                  open={advancedOpen}
                  onToggle={(e) => setAdvancedOpen((e.currentTarget as HTMLDetailsElement).open)}
                >
                  <summary>
                    <span>
                      {tr('Доп. условия', 'Advanced Filters')}
                      {advancedActiveCount > 0 ? ` (${advancedActiveCount})` : ''}
                    </span>
                    <ChevronDown size={14} style={{ color: 'var(--dim)' }} />
                  </summary>
                  <div className="sb-details-body">
                    <div className="sb-core-grid">
                      <div className="form-row">
                        <label>{tr('Формат игры', 'Game format')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Формат игры', 'Game format')}
                          value={gameFormat}
                          options={[
                            { value: 'any', label: tr('Любой', 'Any') },
                            { value: 'cash', label: tr('Кэш', 'Cash') },
                            { value: 'mtt', label: tr('МТТ', 'MTT') },
                            { value: 'pko', label: 'PKO' },
                          ]}
                          onChange={(val) => setGameFormat(val as 'any' | 'cash' | 'mtt' | 'pko')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Перед игроком олл-ин', 'Facing all-in')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Перед игроком олл-ин', 'Facing all-in')}
                          value={facingAllin}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'yes', label: tr('Да', 'Yes') },
                            { value: 'no', label: tr('Нет', 'No') },
                          ]}
                          onChange={(val) => setFacingAllin(val as 'any' | 'yes' | 'no')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Рейз доступен', 'Raise available')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Рейз доступен', 'Raise available')}
                          value={raiseAvailable}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'yes', label: tr('Да', 'Yes') },
                            { value: 'no', label: tr('Нет', 'No') },
                          ]}
                          onChange={(val) => setRaiseAvailable(val as 'any' | 'yes' | 'no')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Неолл-ин рейз доступен', 'Non-all-in raise avail')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Неолл-ин рейз доступен', 'Non-all-in raise available')}
                          value={raiseNonAllinAvailable}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'yes', label: tr('Да', 'Yes') },
                            { value: 'no', label: tr('Нет', 'No') },
                          ]}
                          onChange={(val) => setRaiseNonAllinAvailable(val as 'any' | 'yes' | 'no')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Неоткрытый банк (Unopened)', 'Unopened pot')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Неоткрытый банк', 'Unopened pot')}
                          value={unopened}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'yes', label: tr('Да', 'Yes') },
                            { value: 'no', label: tr('Нет', 'No') },
                          ]}
                          onChange={(val) => setUnopened(val as 'any' | 'yes' | 'no')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Первый вход рейзом (OFI)', 'Open First In')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Первый вход рейзом', 'Open First In')}
                          value={openFirstIn}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'yes', label: tr('Да', 'Yes') },
                            { value: 'no', label: tr('Нет', 'No') },
                          ]}
                          onChange={(val) => setOpenFirstIn(val as 'any' | 'yes' | 'no')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Агрессор = PFA', 'Aggressor is PFA')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Агрессор равен PFA', 'Aggressor is PFA')}
                          value={aggrIsPfa}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'yes', label: tr('Да', 'Yes') },
                            { value: 'no', label: tr('Нет', 'No') },
                          ]}
                          onChange={(val) => setAggrIsPfa(val as 'any' | 'yes' | 'no')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Карты игрока известны', 'Has hole cards')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Карты игрока известны', 'Has hole cards')}
                          value={hasHoleCards}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'yes', label: tr('Да', 'Yes') },
                            { value: 'no', label: tr('Нет', 'No') },
                          ]}
                          onChange={(val) => setHasHoleCards(val as 'any' | 'yes' | 'no')}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Пред. ход Hero на улице', 'Hero prev on street')}</label>
                        <PdSelect
                          size="xs"
                          fullWidth
                          ariaLabel={tr('Предыдущий ход Hero на улице', 'Hero previous action on street')}
                          value={heroPrevOnStreet}
                          options={[
                            { value: 'any', label: tr('Не важно', 'Any') },
                            { value: 'empty', label: tr('Ещё не ходил', 'Empty') },
                            { value: 'check', label: tr('Чек', 'Check') },
                            { value: 'empty_or_check', label: tr('Не ходил / чек', 'Empty or check') },
                            { value: 'has_bet_or_raise', label: tr('Уже бетил / рейзил', 'Bet / Raise') },
                            { value: 'has_call', label: tr('Коллил', 'Called') },
                            { value: 'non_empty', label: tr('Уже действовал', 'Acted before') },
                          ]}
                          onChange={(val) => setHeroPrevOnStreet(val)}
                        />
                      </div>
                    </div>

                    <div className="sb-core-grid">
                      <div className="form-row">
                        <label>{tr('Диапазон рук (169)', 'Combo range (169)')}</label>
                        <input
                          className="pd-input"
                          type="text"
                          placeholder="AA, KK, ATs+, 77-JJ"
                          aria-label={tr('Диапазон рук (169)', 'Combo range (169)')}
                          value={comboRangesText}
                          onChange={(e) => setComboRangesText(e.target.value)}
                        />
                      </div>
                      <div className="form-row">
                        <label>{tr('Исключить комбинации (169)', 'Exclude combos (169)')}</label>
                        <input
                          className="pd-input"
                          type="text"
                          placeholder="AA, KK, AKo"
                          aria-label={tr('Исключить комбинации (169)', 'Exclude combos (169)')}
                          value={excludeComboRangesText}
                          onChange={(e) => setExcludeComboRangesText(e.target.value)}
                        />
                      </div>
                    </div>

                    <div className="form-row">
                      <label>{tr('Позиции оппонентов', 'Villain positions')}</label>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                        {ALL_POSITIONS.map((p) => (
                          <button
                            key={`vp-${p}`}
                            type="button"
                            className="pd-chip"
                            aria-pressed={villainPositions.includes(p)}
                            onClick={() => toggleArr(villainPositions, p, setVillainPositions)}
                          >
                            {p}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="form-row">
                      <label>{tr('Позиции оупен-рейзера', 'Opener positions')}</label>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                        {ALL_POSITIONS.map((p) => (
                          <button
                            key={`op-${p}`}
                            type="button"
                            className="pd-chip"
                            aria-pressed={openerPositions.includes(p)}
                            onClick={() => toggleArr(openerPositions, p, setOpenerPositions)}
                          >
                            {p}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="form-row">
                      <label>{tr('Позиции агрессора на улице', 'Aggressor positions')}</label>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                        {ALL_POSITIONS.map((p) => (
                          <button
                            key={`ag-${p}`}
                            type="button"
                            className="pd-chip"
                            aria-pressed={aggressorPositions.includes(p)}
                            onClick={() => toggleArr(aggressorPositions, p, setAggressorPositions)}
                          >
                            {p}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="form-row">
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                        <label style={{ marginBottom: 0 }}>{tr('Текстура борда', 'Board texture')}</label>
                        <PdSelect
                          size="xs"
                          ariaLabel={tr('Режим текстур борда', 'Board textures mode')}
                          style={{ width: 120 }}
                          value={boardTexturesMode}
                          options={[
                            { value: 'all', label: tr('Все (И)', 'All (AND)') },
                            { value: 'any', label: tr('Любая (ИЛИ)', 'Any (OR)') },
                          ]}
                          onChange={(val) => setBoardTexturesMode(val as 'all' | 'any')}
                        />
                      </div>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                        {boardTextureList.map((bt) => (
                          <button
                            key={bt.id}
                            type="button"
                            className="pd-chip"
                            aria-pressed={boardTextures.includes(bt.id)}
                            onClick={() => toggleArr(boardTextures, bt.id, setBoardTextures)}
                          >
                            {bt.label}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="form-row">
                      <label>{tr('Исключить текстуры борда', 'Exclude board textures')}</label>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                        {boardTextureList.map((bt) => (
                          <button
                            key={`exbt-${bt.id}`}
                            type="button"
                            className="pd-chip"
                            aria-pressed={excludeBoardTextures.includes(bt.id)}
                            onClick={() =>
                              toggleArr(excludeBoardTextures, bt.id, setExcludeBoardTextures)
                            }
                          >
                            {bt.label}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="form-row">
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
                        <label style={{ marginBottom: 0 }}>{tr('Сила руки', 'Hand strength')}</label>
                        <PdSelect
                          size="xs"
                          ariaLabel={tr('Режим силы руки', 'Hand classes mode')}
                          style={{ width: 120 }}
                          value={handClassesMode}
                          options={[
                            { value: 'any', label: tr('Любая (ИЛИ)', 'Any (OR)') },
                            { value: 'all', label: tr('Все (И)', 'All (AND)') },
                          ]}
                          onChange={(val) => setHandClassesMode(val as 'any' | 'all')}
                        />
                      </div>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                        {handClassList.map((hc) => (
                          <button
                            key={hc.id}
                            type="button"
                            className="pd-chip"
                            aria-pressed={handClasses.includes(hc.id)}
                            onClick={() => toggleArr(handClasses, hc.id, setHandClasses)}
                          >
                            {hc.label}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="form-row">
                      <label>{tr('Исключить силу руки', 'Exclude hand strength')}</label>
                      <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                        {handClassList.map((hc) => (
                          <button
                            key={`exhc-${hc.id}`}
                            type="button"
                            className="pd-chip"
                            aria-pressed={excludeHandClasses.includes(hc.id)}
                            onClick={() =>
                              toggleArr(excludeHandClasses, hc.id, setExcludeHandClasses)
                            }
                          >
                            {hc.label}
                          </button>
                        ))}
                      </div>
                    </div>
                  </div>
                </details>

                {/* Numeric parameter comparisons */}
                <div className="sb-street-card">
                  <span style={{ fontSize: 13, fontWeight: 700 }}>{tr('Условия по стеку, SPR и банку', 'Stack, SPR & pot conditions')}</span>
                  <div className="form-inline" style={{ flexWrap: 'wrap' }}>
                    <PdSelect
                      size="xs"
                      ariaLabel={tr('Параметр условия', 'Condition field')}
                      style={{ flex: '1 1 130px', minWidth: 0 }}
                      value={newCompField}
                      options={(numericFields.length
                        ? numericFields
                        : ['eff_stack', 'own_stack', 'spr', 'pot_before_bb']
                      ).map((f) => ({
                        value: f,
                        label: fieldLabels[f] ?? f,
                      }))}
                      onChange={(val) => setNewCompField(val)}
                    />
                    <PdSelect
                      size="xs"
                      ariaLabel={tr('Оператор условия', 'Condition operator')}
                      style={{ width: 64 }}
                      value={newCompOp}
                      options={[
                        { value: '>=', label: '≥' },
                        { value: '<=', label: '≤' },
                        { value: '>', label: '>' },
                        { value: '<', label: '<' },
                        { value: '==', label: '=' },
                        { value: '!=', label: '≠' },
                      ]}
                      onChange={(val) => setNewCompOp(val)}
                    />
                    <input
                      className="pd-input"
                      style={{ width: 68 }}
                      type="number"
                      step="0.5"
                      value={newCompVal}
                      onChange={(e) => setNewCompVal(e.target.value)}
                    />
                    <button
                      type="button"
                      className="pd-btn xs"
                      onClick={() => {
                        const v = newCompVal.trim().replace(',', '.');
                        if (!v) return;
                        const expr = `${newCompField} ${newCompOp} ${v}`;
                        if (!fieldComps.includes(expr)) {
                          setFieldComps((prev) => [...prev, expr]);
                        }
                      }}
                    >
                      + {tr('Добавить', 'Add')}
                    </button>
                  </div>
                  {fieldComps.length > 0 ? (
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 5 }}>
                      {fieldComps.map((fc, idx) => (
                        <button
                          key={idx}
                          type="button"
                          className="pd-chip"
                          aria-pressed="true"
                          title={fc}
                          onClick={() => setFieldComps((prev) => prev.filter((_, i) => i !== idx))}
                        >
                          {formatFieldComparison(fc, lang)} ×
                        </button>
                      ))}
                    </div>
                  ) : null}
                </div>
              </>
            ) : (
              <>
                <div className="form-row">
                  <label>{tr('Формула расчёта', 'Formula expression')}</label>
                  <div className="sb-formula-chips">
                    {['Value(', 'Cases(', 'Opps(', ' + ', ' - ', ' * ', ' / ', '(', ')'].map((tok) => (
                      <button
                        key={`fn_${tok}`}
                        type="button"
                        className="pd-chip"
                        onClick={() => insertFormulaSnippet(tok)}
                      >
                        {tok.trim()}
                      </button>
                    ))}
                  </div>
                  <textarea
                    ref={formulaRef}
                    className="pd-textarea"
                    value={exprFormula}
                    onChange={(e) => setExprFormula(e.target.value)}
                    placeholder="Value(VPIP) - Value(PFR)"
                  />
                </div>
                <div className="form-row">
                  <label>
                    {tr(
                      `Вставить стат (${formulaCatalog.totalCount})`,
                      `Insert stat (${formulaCatalog.totalCount})`
                    )}
                  </label>
                  <input
                    className="pd-input"
                    value={exprSearch}
                    onChange={(e) => setExprSearch(e.target.value)}
                    placeholder={tr('Поиск стата (VPIP, PFR, RFI, свой...)', 'Search stat (VPIP, PFR, RFI, custom...)')}
                  />
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4, marginTop: 4 }}>
                    {formulaCatalog.items.map((s) => (
                      <button
                        key={s.id}
                        type="button"
                        className="pd-chip"
                        title={`${s.group}: ${s.description}`}
                        onClick={() => insertFormulaSnippet(`Value(${s.id})`)}
                      >
                        {s.id}
                      </button>
                    ))}
                  </div>
                  {formulaCatalog.filteredCount > formulaCatalog.items.length ? (
                    <div className="faint" style={{ fontSize: 11, marginTop: 3 }}>
                      {tr(
                        `Показано ${formulaCatalog.items.length} из ${formulaCatalog.filteredCount} — уточните поиск`,
                        `Showing ${formulaCatalog.items.length} of ${formulaCatalog.filteredCount} — refine search`
                      )}
                    </div>
                  ) : null}
                </div>
              </>
            )}

            <div className="sb-summary-bar">{configSummary}</div>

            {/* Preview + Save Actions */}
            <div className="sb-actions-bar">
              <button
                type="button"
                className="pd-btn gold"
                disabled={loading}
                onClick={() => void runPreview()}
              >
                <Play size={14} />
                {loading ? tr('Пересчёт...', 'Evaluating...') : tr('Проверить на базе', 'Preview on DB')}
              </button>
              {loading && (
                <button
                  type="button"
                  className="pd-btn ghost-danger"
                  onClick={handleCancelPreview}
                >
                  <X size={14} />
                  {tr('Отмена', 'Cancel')}
                </button>
              )}
              <button
                type="button"
                className="pd-btn"
                disabled={saving || addingToPopup}
                onClick={() => void handleSaveStat()}
              >
                <Save size={14} />
                {saving
                  ? tr('Сохранение...', 'Saving...')
                  : editingStatId
                    ? tr('Обновить стат', 'Update Stat')
                    : tr('Сохранить стат', 'Save Stat')}
              </button>
            </div>

            {/* Pick for PopupEditor Cell OR Standalone Add-to-Popup Card */}
            {onPickSavedStat ? (
              <div className="sb-street-card">
                <div className="sb-actions-bar">
                  <button
                    type="button"
                    className="pd-btn gold"
                    disabled={addingToPopup || saving}
                    onClick={() => void handleSaveAndPick()}
                  >
                    <BookmarkPlus size={14} />
                    {addingToPopup || saving
                      ? tr('Сохранение...', 'Saving...')
                      : tr('Сохранить и вставить в ячейку', 'Save & Insert into Cell')}
                  </button>
                </div>
              </div>
            ) : (
              <div className="sb-street-card">
              <span style={{ fontSize: 13, fontWeight: 700 }}>
                {tr('Добавить стат в попап', 'Add Stat to Popup')}
              </span>

              <div className="sb-popup-grid">
                <div className="form-row">
                  <label>{tr('Попап', 'Popup')}</label>
                  <PdSelect
                    size="xs"
                    fullWidth
                    ariaLabel={tr('Целевой попап', 'Target popup')}
                    value={targetPopupChoice}
                    options={[
                      { value: '__new__', label: tr('+ Новый попап', '+ New popup') },
                      ...popups.map((p) => ({
                        value: String(p.popup_id),
                        label: p.name,
                      })),
                    ]}
                    onChange={(val) => {
                      setPopupTargetTouched(true);
                      setTargetPopupChoice(val);
                      setLastAddedTarget(null);
                    }}
                  />
                </div>

                {targetPopupChoice === '__new__' ? (
                  <div className="form-row">
                    <label>{tr('Название попапа', 'Popup name')}</label>
                    <input
                      className="pd-input"
                      value={newPopupName}
                      onChange={(e) => setNewPopupName(e.target.value)}
                      placeholder={tr('Мои статы', 'My Stats')}
                    />
                  </div>
                ) : (
                  <div className="form-row">
                    <label>{tr('Вкладка', 'Tab')}</label>
                    <PdSelect
                      size="xs"
                      fullWidth
                      ariaLabel={tr('Целевая вкладка', 'Target tab')}
                      value={targetPageChoice}
                      options={[
                        ...(selectedPopupDetail?.pages ?? []).map((pg) => ({
                          value: pg.id,
                          label: pg.title,
                        })),
                        { value: '__new_page__', label: tr('+ Новая вкладка', '+ New tab') },
                      ]}
                      onChange={(val) => {
                        setTargetPageChoice(val);
                        setLastAddedTarget(null);
                      }}
                    />
                  </div>
                )}
              </div>

              {(targetPopupChoice === '__new__' || targetPageChoice === '__new_page__') ? (
                <div className="form-row">
                  <label>{tr('Название вкладки', 'Tab title')}</label>
                  <input
                    className="pd-input"
                    value={newPageTitle}
                    onChange={(e) => setNewPageTitle(e.target.value)}
                    placeholder={tr('Мои статы', 'My Stats')}
                  />
                </div>
              ) : null}

              <div className="sb-popup-grid">
                <div className="form-row">
                  <label>{tr('Подпись в ячейке', 'Cell label')}</label>
                  <input
                    className="pd-input"
                    value={popupCellLabel}
                    onChange={(e) => setPopupCellLabel(e.target.value)}
                    placeholder={statName || effectiveStatId}
                  />
                </div>
                <div className="form-row">
                  <label>{tr('Метрика', 'Metric')}</label>
                  <PdSelect
                    size="xs"
                    fullWidth
                    ariaLabel={tr('Метрика ячейки', 'Cell metric')}
                    value={popupCellMetric}
                    onChange={setPopupCellMetric}
                    options={addPopupMetricOptions}
                  />
                </div>
              </div>

              <div className="sb-actions-bar">
                <button
                  type="button"
                  className="pd-btn"
                  disabled={addingToPopup || saving}
                  onClick={() => void handleAddToPopup()}
                >
                  <BookmarkPlus size={14} />
                  {addingToPopup
                    ? tr('Добавление...', 'Adding...')
                    : tr('Добавить в попап', 'Add to Popup')}
                </button>
                {lastAddedTarget && onStatAddedToPopup ? (
                  <button
                    type="button"
                    className="pd-btn gold"
                    onClick={() => onStatAddedToPopup(lastAddedTarget.popup_id, lastAddedTarget.page_id)}
                  >
                    <ExternalLink size={14} />
                    {tr('Открыть в попапе', 'Open in Popup')}
                  </button>
                ) : null}
              </div>
              </div>
            )}
          </div>
        </section>

        {/* Right: Instant Preview + 10 Action & 10 Miss Hands */}
        <section className="pd-panel scroll-col">
          <div className="pd-panel-head">
            <h2 className="pd-panel-title">{tr('Предпросмотр результата', 'Live Preview')}</h2>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
              {isPreviewStale && !loading ? (
                <span className="pd-badge gold">{tr('Условия изменены', 'Conditions changed')}</span>
              ) : null}
              {preview ? (
                <span className="dim" style={{ fontSize: 12 }}>
                  {tr(`Расчёт за ${preview.eval_ms.toFixed(1)} мс`, `Evaluated in ${preview.eval_ms.toFixed(1)} ms`)}
                </span>
              ) : null}
            </div>
          </div>

          <div className="scroll-body" style={{ display: 'grid', alignContent: 'start', gap: 12 }}>
            {error ? (
              <div style={{ color: 'var(--a-allin)', fontSize: 13 }}>{error}</div>
            ) : null}

            {isPreviewStale && !loading ? (
              <div className="sb-stale-strip" role="status">
                <span className="sb-stale-msg">
                  <AlertTriangle size={14} style={{ color: 'var(--accent)', flex: 'none' }} />
                  <span>
                    {tr(
                      `Условия изменены — показан прошлый расчёт («${previewMeta?.evaluatedLabel ?? statName}»).`,
                      `Conditions changed — showing previous preview ("${previewMeta?.evaluatedLabel ?? statName}").`
                    )}
                  </span>
                </span>
                <button
                  type="button"
                  className="pd-btn xs gold"
                  onClick={() => void runPreview()}
                >
                  <RefreshCw size={12} />
                  {tr('Пересчитать', 'Recalculate')}
                </button>
              </div>
            ) : null}

            {(() => {
              const previewIsExpr = Boolean(preview ? (preview.is_expression ?? mode === 'expression') : mode === 'expression');
              const exprComps = preview?.expression_components ?? [];
              if (previewIsExpr) {
                return (
                  <div className={isPreviewStale && !loading ? 'sb-preview-stale' : undefined} style={{ display: 'grid', gap: 12 }}>
                    <div className="stat-summary-grid">
                      <div className="stat-card">
                        <small>{tr('Результат формулы', 'Formula Result')}</small>
                        <b style={{ color: preview?.stat.no_data ? 'var(--faint)' : 'var(--accent)' }}>
                          {preview ? preview.stat.display : '--'}
                        </b>
                        <span>{preview ? (previewMeta?.evaluatedLabel || statName) : statName}</span>
                      </div>
                      <div className="stat-card">
                        <small>{tr('Компоненты', 'Components')}</small>
                        <b>{preview ? fmtInt(exprComps.length) : '--'}</b>
                        <span>{tr('Составная формула (без одной выборки)', 'Composite formula (no single sample)')}</span>
                      </div>
                    </div>
                    {exprComps.length > 0 ? (
                      <div className="ins-section" style={{ borderTop: 0, paddingTop: 0 }}>
                        <div className="ins-sec-head">
                          <span className="ins-sec-title">
                            {tr('Компоненты формулы', 'Formula Components')} ({exprComps.length})
                          </span>
                        </div>
                        <div className="pd-table-wrap" style={{ maxHeight: 360, overflowY: 'auto' }}>
                          <table className="pd-table">
                            <thead>
                              <tr>
                                <th>{tr('Компонент', 'Component')}</th>
                                <th className="num">{tr('Значение', 'Value')}</th>
                                <th className="num">{tr('Выборка', 'Sample')}</th>
                              </tr>
                            </thead>
                            <tbody>
                              {exprComps.map((comp) => (
                                <tr key={comp.stat_id}>
                                  <td>
                                    <div style={{ fontWeight: 600, fontSize: 12.5 }}>{comp.label}</div>
                                    {comp.label !== comp.stat_id ? (
                                      <div className="faint mono" style={{ fontSize: 10.5 }}>{comp.stat_id}</div>
                                    ) : null}
                                  </td>
                                  <td className="num" style={{ fontWeight: 700, color: comp.no_data ? 'var(--faint)' : 'var(--accent)' }}>
                                    {comp.display}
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
                    ) : (
                      <div className="pd-empty" style={{ padding: 14 }}>
                        {preview
                          ? tr('Для формулы не найдено базовых компонентов с выборкой.', 'No base stat components resolved for this formula.')
                          : tr('Нажмите «Пересчитать» для расчёта формулы и выборок компонентов.', 'Click Recalculate to evaluate the formula and component samples.')}
                      </div>
                    )}
                  </div>
                );
              }
              return (
                <>
            <div className={`stat-summary-grid${isPreviewStale && !loading ? ' sb-preview-stale' : ''}`}>
              <div className="stat-card">
                <small>{tr('Частота', 'Frequency')}</small>
                <b style={{ color: preview?.stat.no_data ? 'var(--faint)' : 'var(--accent)' }}>
                  {preview ? preview.stat.display : '--'}
                </b>
                <span>{preview ? (previewMeta?.evaluatedLabel || statName) : statName}</span>
              </div>
              <div className="stat-card">
                <small>{tr('Действия / Шансы', 'Actions / Opps')}</small>
                <b>
                  {preview
                    ? `${fmtInt(preview.stat.actions)} / ${fmtInt(preview.stat.opps)}`
                    : '--'}
                </b>
                <span>
                  {tr('Сделано:', 'Action:')} {preview ? fmtInt(preview.action_total) : '--'} · {tr('Пропуск:', 'Miss:')} {preview ? fmtInt(preview.miss_total) : '--'}
                </span>
              </div>
              <div className="stat-card">
                <small>{tr('EV от решения', 'Decision EV')}</small>
                <b
                  style={{
                    color:
                      preview?.stat.ev_from_node_bb_per_action == null
                        ? 'var(--faint)'
                        : preview.stat.ev_from_node_bb_per_action >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtSignedBb(preview?.stat.ev_from_node_bb_per_action, 2)}
                </b>
                <span>{tr('Сумма:', 'Total:')} {fmtSignedBb(preview?.stat.ev_from_node_bb_total, 1)}</span>
              </div>
              <div className="stat-card">
                <small>{tr('Факт от решения', 'Decision Net')}</small>
                <b
                  style={{
                    color:
                      preview?.stat.net_from_node_bb_per_action == null
                        ? 'var(--faint)'
                        : preview.stat.net_from_node_bb_per_action >= 0
                          ? 'var(--hero)'
                          : 'var(--a-allin)',
                  }}
                >
                  {fmtSignedBb(preview?.stat.net_from_node_bb_per_action, 2)}
                </b>
                <span>{tr('Сумма:', 'Total:')} {fmtSignedBb(preview?.stat.net_from_node_bb_total, 1)}</span>
              </div>
            </div>

            <div className={`sb-preview-split${isPreviewStale && !loading ? ' sb-preview-stale' : ''}`}>
              <div className="ins-section" style={{ borderTop: 0, paddingTop: 4 }}>
                <div className="ins-sec-head">
                  <span className="ins-sec-title" style={{ color: 'var(--hero)' }}>
                    {tr('Действие', 'Action')} ({preview ? fmtInt(preview.action_total) : '--'})
                  </span>
                  <span className="faint" style={{ fontSize: 11.5 }}>{tr('до 10 примеров', 'up to 10 hands')}</span>
                </div>
                {preview && preview.action_hands.length > 0 ? (
                  <div className="hlist">
                    {preview.action_hands.map((h) => (
                      <button
                        key={`a-${h.hand_uid}-${h.player_id}`}
                        type="button"
                        className="hlist-row"
                        onClick={() =>
                          onOpenHand(
                            h.hand_uid,
                            actionUids,
                            undefined,
                            h.player_id,
                            null,
                            subject.kind === 'alias' ? subject.alias_id : null
                          )
                        }
                      >
                        <CardRow cards={h.hole_cards} width={21} flat tight emptyPlaceholder />
                        <div className="hlist-meta">
                          <b>
                            <span className="dim">{h.position}</span>{' '}
                            <span style={{ color: actionColor(h.action || '') }}>
                              {actionLabelRu(h.action || '', lang)}
                            </span>
                            {h.sizing_bp != null ? ` ${fmtRatioBp(h.sizing_bp, sizingBasis)}` : ''}
                          </b>
                          <small>#{h.hand_uid} · {h.player_name}</small>
                        </div>
                        <CardRow cards={h.board_cards.slice(0, 5)} width={17} flat tight />
                        <span
                          className="hlist-net"
                          style={{
                            color:
                              h.net_bb == null
                                ? 'var(--faint)'
                                : h.net_bb >= 0
                                  ? 'var(--hero)'
                                  : 'var(--a-allin)',
                          }}
                        >
                          {fmtSignedBb(h.net_bb, 1)}
                        </span>
                      </button>
                    ))}
                  </div>
                ) : (
                  <div className="pd-empty" style={{ padding: 14 }}>{tr('Нет раздач', 'No hands')}</div>
                )}
              </div>

              <div className="ins-section" style={{ borderTop: 0, paddingTop: 4 }}>
                <div className="ins-sec-head">
                  <span className="ins-sec-title" style={{ color: 'var(--a-fold)' }}>
                    {tr('Пропуск', 'Miss')} ({preview ? fmtInt(preview.miss_total) : '--'})
                  </span>
                  <span className="faint" style={{ fontSize: 11.5 }}>{tr('до 10 примеров', 'up to 10 hands')}</span>
                </div>
                {preview && preview.miss_hands.length > 0 ? (
                  <div className="hlist">
                    {preview.miss_hands.map((h) => (
                      <button
                        key={`m-${h.hand_uid}-${h.player_id}`}
                        type="button"
                        className="hlist-row"
                        onClick={() =>
                          onOpenHand(
                            h.hand_uid,
                            missUids,
                            undefined,
                            h.player_id,
                            null,
                            subject.kind === 'alias' ? subject.alias_id : null
                          )
                        }
                      >
                        <CardRow cards={h.hole_cards} width={21} flat tight emptyPlaceholder />
                        <div className="hlist-meta">
                          <b>
                            <span className="dim">{h.position}</span>{' '}
                            <span style={{ color: actionColor(h.action || '') }}>
                              {actionLabelRu(h.action || '', lang)}
                            </span>
                          </b>
                          <small>#{h.hand_uid} · {h.player_name}</small>
                        </div>
                        <CardRow cards={h.board_cards.slice(0, 5)} width={17} flat tight />
                        <span
                          className="hlist-net"
                          style={{
                            color:
                              h.net_bb == null
                                ? 'var(--faint)'
                                : h.net_bb >= 0
                                  ? 'var(--hero)'
                                  : 'var(--a-allin)',
                          }}
                        >
                          {fmtSignedBb(h.net_bb, 1)}
                        </span>
                      </button>
                    ))}
                  </div>
                ) : (
                  <div className="pd-empty" style={{ padding: 14 }}>{tr('Нет раздач', 'No hands')}</div>
                )}
              </div>
            </div>
                </>
              );
            })()}
          </div>
        </section>
      </div>
    </div>
  );
};
