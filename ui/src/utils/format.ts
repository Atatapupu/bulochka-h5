/* ============================================================================
 * Honest Data Formatting & Statistical Helpers (NO MEDIANS, NEVER FAKE ZEROS)
 * ============================================================================ */

import { getActiveUiLang, type UiLang } from '../i18n';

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
    case 'chips':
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
  if (!sym) {
    return `${sign}${Math.round(abs).toLocaleString(lang === 'en' ? 'en-US' : 'ru-RU')}`;
  }
  const formatted = abs >= 1000 ? abs.toFixed(0) : abs >= 100 ? abs.toFixed(1) : abs.toFixed(2);
  return `${sign}${sym}${formatted}`;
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
    mtt: 'Freezeout',
    pko: 'PKO',
    mystery_bounty: 'Mystery',
    blast_spin: 'BLAST/Spin',
    sng: 'SNG',
    snap_zoom: 'Snap/Zoom',
    allin_or_fold: 'AoF',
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

export function feltVariantForFormat(format?: string | null): 'standard' | 'pko' | 'mystery' {
  const f = (format || '').toLowerCase();
  if (f === 'pko') return 'pko';
  if (f === 'mystery_bounty' || f === 'mystery') return 'mystery';
  return 'standard';
}

/** Canonical preflop action order matching H2N / bulochka seat roster order. */
const PREFLOP_POS_ORDER: Record<string, number> = {
  UTG: 1,
  'UTG+1': 2,
  'UTG+2': 3,
  EP: 3,
  LJ: 4,
  MP: 4,
  MP1: 4,
  MP2: 5,
  HJ: 6,
  CO: 7,
  BTN: 8,
  SB: 9,
  BB: 10,
  STR: 11,
  UNK: 99,
};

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
