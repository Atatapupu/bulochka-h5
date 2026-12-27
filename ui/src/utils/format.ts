/* ============================================================================
 * Honest Data Formatting & Statistical Helpers (NO MEDIANS, NEVER FAKE ZEROS)
 * ============================================================================ */

import { getActiveUiLang, type UiLang } from '../i18n';
import type { BattleRoyaleStage, GameFormat, Room } from '../api/types';

export const ROOM_OPTIONS: Array<{ id: Room; label: string }> = [
  { id: '888poker', label: '888poker' },
  { id: 'coinpoker', label: 'CoinPoker' },
  { id: 'pokerstars', label: 'PokerStars' },
  { id: 'ggpoker', label: 'GGPoker' },
  { id: 'wpn', label: 'WPN' },
  { id: 'winamax', label: 'Winamax' },
  { id: 'ipoker', label: 'iPoker' },
  { id: 'wpt', label: 'WPT Global' },
  { id: 'chico', label: 'Chico' },
  { id: 'clubgg', label: 'ClubGG' },
  { id: 'suprema', label: 'Suprema' },
  { id: 'clawpoker', label: 'ClawPoker' },
  { id: 'partypoker', label: 'PartyPoker' },
  { id: 'pppoker', label: 'PPPoker' },
  { id: 'pokerdom', label: 'Pokerdom' },
  { id: 'xpoker', label: 'XPoker' },
  { id: 'vbet', label: 'VBet' },
  { id: 'autopilotpoker', label: 'AutopilotPoker' },
];

export const FORMAT_OPTIONS: Array<{ id: GameFormat; label: string }> = [
  { id: 'cash', label: 'Кэш' },
  { id: 'mtt', label: 'MTT' },
  { id: 'pko', label: 'PKO' },
  { id: 'mystery_bounty', label: 'Mystery' },
  { id: 'blast_spin', label: 'BLAST/Spin' },
  { id: 'sng', label: 'SNG' },
  { id: 'snap_zoom', label: 'Snap/Zoom' },
  { id: 'allin_or_fold', label: 'AoF' },
  { id: 'satellite', label: 'Сателлит' },
  { id: 'flipout', label: 'Flipout' },
  { id: 'battle_royale', label: 'Battle Royale' },
  { id: 'rocket_dash', label: 'Rocket Dash' },
];

/** Strips stray NUL bytes from legacy H2N3 XML strings and trims whitespace. */
export function cleanText(s: string | null | undefined): string {
  if (!s) return '';
  return s.replace(/\u0000/g, '').trim();
}

/** Strips Windows extended-length UNC prefix (`\\?\`) for clean user display. */
export function cleanPath(p: string | null | undefined): string {
  if (!p) return '';
  return p.replace(/^\\\\\?\\/, '');
}

/** Returns just the filename (last path segment) from a Windows or POSIX path. */
export function fileBasename(p: string | null | undefined): string {
  const c = cleanPath(p);
  if (!c) return '--';
  const parts = c.split(/[\\/]+/).filter(Boolean);
  return parts[parts.length - 1] ?? c;
}

export function ruPlural(n: number, one: string, few: string, many: string): string {
  const abs = Math.abs(n) % 100;
  const last = abs % 10;
  if (abs >= 11 && abs <= 19) return many;
  if (last === 1) return one;
  if (last >= 2 && last <= 4) return few;
  return many;
}

export function fmtPct(v: number | null | undefined, decimals = 1): string {
  if (v == null || !Number.isFinite(v)) return '--';
  return `${v.toFixed(decimals)}%`;
}

export function fmtNum(v: number | null | undefined, decimals = 1): string {
  if (v == null || !Number.isFinite(v)) return '--';
  return v.toFixed(decimals);
}

export function fmtPValue(p: number | null | undefined): string {
  if (p == null || !Number.isFinite(p)) return '--';
  if (p < 0.0001) return '<0.0001';
  return fmtNum(p, 4);
}

export function fmtInt(v: number | null | undefined, lang: UiLang = getActiveUiLang()): string {
  if (v == null || !Number.isFinite(v)) return '--';
  return Math.round(v).toLocaleString(lang === 'en' ? 'en-US' : 'ru-RU');
}

export function fmtSigned(v: number | null | undefined, decimals = 2, suffix = ''): string {
  if (v == null || !Number.isFinite(v)) return '--';
  const sign = v > 0 ? '+' : v < 0 ? '−' : '';
  return `${sign}${Math.abs(v).toFixed(decimals)}${suffix}`;
}

export function fmtBb(v: number | null | undefined, decimals?: number): string {
  if (v == null || !Number.isFinite(v)) return '--';
  const d = decimals ?? (Math.abs(v) >= 100 ? 0 : Math.abs(v) >= 10 ? 1 : 2);
  return `${v.toFixed(d)} bb`;
}

export function fmtSignedBb(v: number | null | undefined, decimals = 2): string {
  if (v == null || !Number.isFinite(v)) return '--';
  const sign = v > 0 ? '+' : v < 0 ? '−' : '';
  return `${sign}${Math.abs(v).toFixed(decimals)} bb`;
}

export function currencySymbol(currency?: string | null): string {
  switch ((currency || '').toLowerCase()) {
    case 'usd':
      return '$';
    case 'eur':
      return '€';
    case 'gbp':
      return '£';
    case 'usdt':
      return '₮';
    case 'cny':
      return '¥';
    case 'cad':
      return 'C$';
    case 'brl':
      return 'R$';
    case 'rub':
      return '₽';
    case 'chips':
    case 'other':
      return '';
    default:
      return '$';
  }
}

export function fmtMoney(v: number | null | undefined, currency = 'usd', lang: UiLang = getActiveUiLang()): string {
  if (v == null || !Number.isFinite(v)) return '--';
  const sym = currencySymbol(currency);
  const abs = Math.abs(v);
  const sign = v < 0 ? '−' : '';
  if (!sym && currency.toLowerCase() !== 'other') {
    return `${sign}${Math.round(abs).toLocaleString(lang === 'en' ? 'en-US' : 'ru-RU')}`;
  }
  const formatted = abs >= 1000 ? abs.toFixed(0) : abs >= 100 ? abs.toFixed(1) : abs.toFixed(2);
  return `${sign}${sym}${formatted}`;
}

export function fmtBuyin(
  buyinCents: number | null | undefined,
  buyinCurrency?: string | null,
  buyinKnown?: boolean | null,
  buyinUsdCents?: number | null,
  lang: UiLang = getActiveUiLang()
): string {
  if (!buyinKnown) return '--';
  if ((buyinCents ?? 0) === 0) {
    return lang === 'en' ? 'Freeroll ($0)' : 'Фриролл ($0)';
  }
  const amt = (buyinCents ?? 0) / 100;
  const cur = (buyinCurrency || 'usd').toLowerCase();
  const sym = cur === 'other' ? '' : currencySymbol(cur === 'chips' ? 'usd' : cur) || '$';
  const fmtAmt = (v: number) =>
    v >= 1000 ? v.toFixed(0) : Number.isInteger(v) ? String(v) : v.toFixed(2);
  const nativeStr = `${sym}${fmtAmt(amt)}`;
  if (
    buyinUsdCents != null &&
    buyinUsdCents > 0 &&
    cur !== 'usd' &&
    cur !== 'usdt' &&
    cur !== 'chips' &&
    cur !== ''
  ) {
    return `${nativeStr} (≈$${fmtAmt(buyinUsdCents / 100)})`;
  }
  return nativeStr;
}

export function fmtBytes(bytes: number | null | undefined, lang: UiLang = getActiveUiLang()): string {
  if (bytes == null || !Number.isFinite(bytes)) return '--';
  const en = lang === 'en';
  if (bytes < 1024) return `${bytes} ${en ? 'B' : 'Б'}`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(1)} ${en ? 'KB' : 'КБ'}`;
  const mb = kb / 1024;
  if (mb < 1024) return `${mb.toFixed(1)} ${en ? 'MB' : 'МБ'}`;
  return `${(mb / 1024).toFixed(2)} ${en ? 'GB' : 'ГБ'}`;
}

export function fmtDurationSec(sec: number | null | undefined, lang: UiLang = getActiveUiLang()): string {
  if (sec == null || !Number.isFinite(sec) || sec < 0) return '--';
  const en = lang === 'en';
  const total = Math.round(sec);
  if (total < 60) return `${total} ${en ? 's' : 'с'}`;
  const mins = Math.floor(total / 60);
  const remS = total % 60;
  if (mins < 60) return `${mins}${en ? 'm' : ' м'} ${String(remS).padStart(2, '0')}${en ? 's' : ' с'}`;
  const hrs = Math.floor(mins / 60);
  const remM = mins % 60;
  return `${hrs}${en ? 'h' : ' ч'} ${String(remM).padStart(2, '0')}${en ? 'm' : ' м'}`;
}

export function fmtDate(tsUtc: number | null | undefined, withTime = true, lang: UiLang = getActiveUiLang()): string {
  if (!tsUtc || !Number.isFinite(tsUtc)) return '--';
  const d = new Date(tsUtc * 1000);
  if (Number.isNaN(d.getTime())) return '--';
  const opts: Intl.DateTimeFormatOptions = withTime
    ? { day: '2-digit', month: 'short', year: 'numeric', hour: '2-digit', minute: '2-digit', second: '2-digit' }
    : { day: '2-digit', month: 'short', year: 'numeric' };
  return d.toLocaleString(lang === 'en' ? 'en-US' : 'ru-RU', opts);
}

export function fmtDateCompact(tsUtc: number | null | undefined): string {
  if (!tsUtc || !Number.isFinite(tsUtc)) return '--';
  const d = new Date(tsUtc * 1000);
  if (Number.isNaN(d.getTime())) return '--';
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${pad(d.getDate())}.${pad(d.getMonth() + 1)}.${d.getFullYear()} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function fmtRatioBp(bp: number | null | undefined, basis: string): string {
  if (bp == null || !Number.isFinite(bp)) return '--';
  if (basis === 'in_bb') return `${(bp / 10000).toFixed(1)} bb`;
  if (basis === 'amount_to_prev_action') return `${(bp / 10000).toFixed(2)}×`;
  return `${(bp / 100).toFixed(0)}%`;
}

export function roomLabel(room: string): string {
  const key = (room || '').toLowerCase();
  const map: Record<string, string> = {
    '888poker': '888poker',
    coinpoker: 'CoinPoker',
    pokerstars: 'PokerStars',
    ggpoker: 'GGPoker',
    wpn: 'WPN',
    winamax: 'Winamax',
    ipoker: 'iPoker',
    wpt: 'WPT Global',
    chico: 'Chico',
    clubgg: 'ClubGG',
    suprema: 'Suprema',
    clawpoker: 'ClawPoker',
    partypoker: 'PartyPoker',
    pppoker: 'PPPoker',
    pokerdom: 'Pokerdom',
    xpoker: 'XPoker',
    vbet: 'VBet',
    autopilotpoker: 'AutopilotPoker',
    unknown: getActiveUiLang() === 'en' ? 'Other' : 'Другой',
  };
  return map[key] ?? room;
}

export function gameTypeLabel(gt: string): string {
  const map: Record<string, string> = {
    nlh: "NL Hold'em",
    plo4: 'PLO4',
    plo5: 'PLO5',
    plo6: 'PLO6',
    short_deck: 'Short Deck',
  };
  return map[gt] ?? gt.toUpperCase();
}

export function formatLabel(fmt: string, lang: UiLang = getActiveUiLang()): string {
  const en = lang === 'en';
  const map: Record<string, string> = {
    all_mtt: en ? 'MTT (All)' : 'MTT (все)',
    cash: en ? 'Cash' : 'Кэш',
    cash_hu: en ? 'Cash HU' : 'Кэш HU',
    mtt: 'Freezeout',
    pko: 'PKO',
    mystery_bounty: 'Mystery',
    blast_spin: 'BLAST/Spin',
    sng: 'SNG',
    snap_zoom: 'Snap/Zoom',
    allin_or_fold: 'AoF',
    satellite: en ? 'Satellite' : 'Сателлит',
    flipout: 'Flipout / Flip&Go',
    battle_royale: 'Battle Royale',
    rocket_dash: 'Rocket Dash',
  };
  return map[fmt] ?? fmt;
}

export function actionColor(kind: string): string {
  const k = (kind || '').toLowerCase();
  if (k.includes('fold')) return 'var(--a-fold)';
  if (k.includes('check')) return 'var(--a-check)';
  if (k.includes('call')) return 'var(--a-call)';
  if (k.includes('allin') || k.includes('all_in') || k.includes('all-in')) return 'var(--a-allin)';
  if (k.includes('bet') || k.includes('raise')) return 'var(--a-raise)';
  return 'var(--dim)';
}

/** Unified localized poker verbs (`RU` & `EN`) everywhere across Replayer & Inspector. */
export function actionLabelRu(kind: string, lang: UiLang = getActiveUiLang()): string {
  const en = lang === 'en';
  const k = (kind || '').toLowerCase();
  if (k === 'fold') return en ? 'folds' : 'пас';
  if (k === 'check') return en ? 'checks' : 'чек';
  if (k === 'call') return en ? 'calls' : 'колл';
  if (k === 'bet') return en ? 'bets' : 'ставка';
  if (k === 'raise') return en ? 'raises to' : 'рейз до';
  if (k === 'allin' || k === 'all_in') return en ? 'all-in' : 'олл-ин';
  if (k === 'post_sb') return 'SB';
  if (k === 'post_bb') return 'BB';
  if (k === 'post_ante') return en ? 'ante' : 'анте';
  if (k === 'post_dead') return en ? 'dead blind' : 'мертвый блайнд';
  if (k === 'post_straddle') return en ? 'straddle' : 'страдл';
  if (k === 'deal_flop') return en ? 'flop dealt' : 'выложен флоп';
  if (k === 'deal_turn') return en ? 'turn dealt' : 'выложен тёрн';
  if (k === 'deal_river') return en ? 'river dealt' : 'выложен ривер';
  if (k === 'uncalled_return') return en ? 'returned' : 'возврат';
  if (k === 'collect') return en ? 'won' : 'выиграл';
  if (k === 'show') return en ? 'shows' : 'показывает';
  if (k === 'muck') return en ? 'mucks' : 'мак';
  return kind;
}

export function streetLabelRu(street: string, lang: UiLang = getActiveUiLang()): string {
  const en = lang === 'en';
  switch ((street || '').toLowerCase()) {
    case 'preflop':
      return en ? 'Preflop' : 'Префлоп';
    case 'flop':
      return en ? 'Flop' : 'Флоп';
    case 'turn':
      return en ? 'Turn' : 'Тёрн';
    case 'river':
      return en ? 'River' : 'Ривер';
    case 'showdown':
      return en ? 'Showdown' : 'Шоудаун';
    default:
      return street;
  }
}

export function isCashFormatKey(fmt?: string | null): boolean {
  const f = (fmt || '').toLowerCase();
  return f === 'cash' || f === 'cash_hu' || f === 'snap_zoom' || f === 'allin_or_fold';
}

export interface BuyinQuickPreset {
  key: 'freeroll' | 'micro' | 'low' | 'mid' | 'high' | 'unknown';
  ru: string;
  en: string;
  minUsd: string;
  maxUsd: string;
  unknown: boolean;
}

export const BUYIN_QUICK_PRESETS: BuyinQuickPreset[] = [
  { key: 'freeroll', ru: 'Фрироллы', en: 'Freerolls', minUsd: '0', maxUsd: '0', unknown: false },
  { key: 'micro', ru: '<$11', en: '<$11', minUsd: '0.01', maxUsd: '10.99', unknown: false },
  { key: 'low', ru: '$11–<$33', en: '$11–<$33', minUsd: '11', maxUsd: '32.99', unknown: false },
  { key: 'mid', ru: '$33–<$109', en: '$33–<$109', minUsd: '33', maxUsd: '108.99', unknown: false },
  { key: 'high', ru: '$109+', en: '$109+', minUsd: '109', maxUsd: '', unknown: false },
  { key: 'unknown', ru: 'Неизвестен', en: 'Unknown', minUsd: '', maxUsd: '', unknown: true },
];

export function parseBuyinUsdRange(
  minStr: string,
  maxStr: string
): { minUsd: number | null; maxUsd: number | null; minCents: number | null; maxCents: number | null } {
  const parseOne = (raw: string): number | null => {
    const t = raw.trim().replace(',', '.');
    if (!t) return null;
    const n = Number(t);
    return Number.isFinite(n) && n >= 0 ? n : null;
  };
  const lo = parseOne(minStr);
  const hi = parseOne(maxStr);
  const minUsd = lo != null && hi != null ? Math.min(lo, hi) : lo;
  const maxUsd = lo != null && hi != null ? Math.max(lo, hi) : hi;
  return {
    minUsd,
    maxUsd,
    minCents: minUsd != null ? Math.round(minUsd * 100) : null,
    maxCents: maxUsd != null ? Math.round(maxUsd * 100) : null,
  };
}

export function isTournamentFormatKey(fmt?: string | null): boolean {
  const f = (fmt || '').toLowerCase();
  return (
    f === 'mtt' ||
    f === 'pko' ||
    f === 'mystery_bounty' ||
    f === 'blast_spin' ||
    f === 'sng' ||
    f === 'satellite' ||
    f === 'flipout' ||
    f === 'battle_royale' ||
    f === 'rocket_dash'
  );
}

export function battleRoyaleStageForTableMax(
  tableMax?: number | null
): BattleRoyaleStage | null {
  if (tableMax == null || !Number.isFinite(tableMax) || tableMax <= 0) return null;
  if (tableMax >= 6) return 'mystery_ft';
  if (tableMax === 5) return 'rush';
  return 'flipout';
}

export function feltVariantForFormat(
  format?: string | null,
  tableMax?: number | null
): 'standard' | 'pko' | 'mystery' {
  const f = (format || '').toLowerCase();
  if (f === 'pko') return 'pko';
  if (f === 'mystery_bounty' || f === 'mystery') return 'mystery';
  if (f === 'battle_royale') {
    return battleRoyaleStageForTableMax(tableMax) === 'mystery_ft' ? 'mystery' : 'standard';
  }
  return 'standard';
}

/** Canonical preflop cut-from-left position order (10-max EP .. BB). */
const PREFLOP_POS_ORDER: Record<string, number> = {
  EP: 0,
  EP1: 1,
  UTG: 1,
  EP2: 2,
  'UTG+1': 2,
  UTG1: 2,
  MP: 3,
  'UTG+2': 3,
  UTG2: 3,
  LJ: 4,
  MP1: 4,
  HJ: 5,
  MP2: 5,
  CO: 6,
  BTN: 7,
  SB: 8,
  BB: 9,
  STR: 10,
  UNK: 99,
};

/** Normalize legacy UTG/UTG+1/UTG+2 strings into unified EP1/EP2/MP labels for display. */
export function formatPositionLabel(pos?: string | null): string {
  const s = (pos || '').trim();
  if (!s) return '';
  switch (s.toUpperCase()) {
    case 'UTG':
      return 'EP1';
    case 'UTG+1':
    case 'UTG1':
      return 'EP2';
    case 'UTG+2':
    case 'UTG2':
      return 'MP';
    default:
      return s;
  }
}

export function preflopPositionRank(pos: string): number {
  return PREFLOP_POS_ORDER[(pos || '').toUpperCase()] ?? 50;
}

/**
 * Pure statistical summary (strictly Mean / Sum / n / Min..Max / Sigma — NO MEDIAN).
 */
export function computeStatsSummary(values: number[]): {
  n: number;
  sum: number;
  mean: number | null;
  min: number | null;
  max: number | null;
  sigma: number | null;
} {
  const valid = values.filter((x) => Number.isFinite(x));
  const n = valid.length;
  if (n === 0) {
    return { n: 0, sum: 0, mean: null, min: null, max: null, sigma: null };
  }
  let sum = 0;
  let min = valid[0];
  let max = valid[0];
  for (const x of valid) {
    sum += x;
    if (x < min) min = x;
    if (x > max) max = x;
  }
  const mean = sum / n;
  let variance = 0;
  for (const x of valid) {
    const d = x - mean;
    variance += d * d;
  }
  const sigma = Math.sqrt(variance / n);
  return { n, sum, mean, min, max, sigma };
}

/**
 * Strip leading `#` on numeric H2N3 ID tokens (`#12345`, `#-257761586`) for uniform search matching.
 */
export function normalizeStatSearchQuery(raw: string): string {
  return raw
    .trim()
    .split(/\s+/)
    .map((tok) => (/^#-?\d+$/.test(tok) ? tok.slice(1) : tok))
    .filter(Boolean)
    .join(' ')
    .toLowerCase();
}

/**
 * Structural filter equality for comparing computed report snapshots against current header filters.
 */
const FILTER_SET_ARRAY_KEYS = new Set([
  'rooms',
  'game_types',
  'game_formats',
  'positions',
  'board_texture_all',
  'board_texture_any',
  'board_texture_none',
  'hand_flags_all',
  'hand_flags_none',
]);

function normalizeFilterValue(val: unknown, key?: string): unknown {
  if (val === undefined || val === null || val === false) return undefined;
  if (Array.isArray(val)) {
    const items: unknown[] = [];
    for (const item of val) {
      const norm = normalizeFilterValue(item);
      if (norm !== undefined) items.push(norm);
    }
    if (items.length === 0) return undefined;
    if (key && FILTER_SET_ARRAY_KEYS.has(key) && items.every((x) => typeof x === 'string')) {
      return [...(items as string[])].sort((a, b) => a.localeCompare(b));
    }
    return items;
  }
  if (typeof val === 'object') {
    const out: Record<string, unknown> = {};
    const entries = Object.entries(val as Record<string, unknown>).sort(([a], [b]) =>
      a.localeCompare(b)
    );
    for (const [k, v] of entries) {
      const norm = normalizeFilterValue(v, k);
      if (norm !== undefined) out[k] = norm;
    }
    if (key !== undefined && Object.keys(out).length === 0) return undefined;
    return out;
  }
  return val;
}

export function canonicalFilterJson(f: unknown): string {
  if (!f || typeof f !== 'object' || Array.isArray(f)) return '{}';
  const norm = normalizeFilterValue(f);
  return JSON.stringify(norm && typeof norm === 'object' ? norm : {});
}

export function filtersStructurallyEqual(a: unknown, b: unknown): boolean {
  return canonicalFilterJson(a) === canonicalFilterJson(b);
}

/**
 * Format raw engine quarantine reason (`chip conservation failed: imbalance=30000 units (bb=20000)`)
 * into a human-readable summary while keeping exact raw text available separately.
 */
export function formatQuarantineReason(
  reason: string,
  lang: 'ru' | 'en',
  rawSnippet?: string
): { headline: string; technical: string | null } {
  const m = reason.match(/chip conservation failed:\s*imbalance=(-?\d+)\s*units\s*\(bb=(\d+)\)/i);
  if (m) {
    const imbUnits = Number(m[1]);
    const bbUnits = Number(m[2]);
    const snippet = rawSnippet ?? '';
    const currSym = snippet.includes('€')
      ? '€'
      : snippet.includes('£')
        ? '£'
        : snippet.includes('¥')
          ? '¥'
          : snippet.includes('$')
            ? '$'
            : '';
    const imbVal = Math.abs(imbUnits) / 10_000;
    const bbVal = bbUnits / 10_000;
    const imbBb = bbUnits > 0 ? Math.abs(imbUnits) / bbUnits : null;
    const imbMoneyStr = `${currSym}${fmtNum(imbVal, 2)}`;
    const bbMoneyStr = `${currSym}${fmtNum(bbVal, 2)}`;
    const headline =
      lang === 'en'
        ? imbBb !== null
          ? `Pot imbalance of ${imbMoneyStr} (${fmtNum(imbBb, 2)} bb at BB ${bbMoneyStr})`
          : `Pot imbalance of ${imbMoneyStr}`
        : imbBb !== null
          ? `Не сходится банк на ${imbMoneyStr} (${fmtNum(imbBb, 2)} bb при BB ${bbMoneyStr})`
          : `Не сходится банк на ${imbMoneyStr}`;
    return { headline, technical: reason };
  }
  return { headline: reason, technical: null };
}
