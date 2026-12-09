import type { HandDetailResponse } from '../api/types';
import {
  currencySymbol,
  feltVariantForFormat,
  fmtBuyin,
  fmtDate,
  fmtDateCompact,
  fmtInt,
  formatLabel,
  gameTypeLabel,
  isCashFormatKey,
  isTournamentFormatKey,
  roomLabel,
} from './format';

/** Unique hand identity key that handles `hand_uid === 0` (bulochka.gg cabinet / cloud study hands). */
export function getHandIdentityKey(hand: HandDetailResponse): string {
  return `${hand.hand_uid}:${hand.room_hand_id ?? ''}:${hand.timestamp_utc}:${hand.plain_view.header_line}`;
}

/** Returns original raw HH text if stored, otherwise exported synthetic PokerStars HH. */
export function getHandRawSource(hand: HandDetailResponse): string {
  return hand.raw_text && hand.raw_text.trim().length > 0
    ? hand.raw_text
    : (hand.export_hh ?? '');
}

/** Copies hand raw/exported HH text with normalized CRLF line endings. */
export async function copyHandRawToClipboard(hand: HandDetailResponse): Promise<boolean> {
  const rawSource = getHandRawSource(hand);
  if (!rawSource.trim()) return false;
  const crlf = rawSource.replace(/\r?\n/g, '\r\n');
  try {
    await navigator.clipboard.writeText(crlf);
    return true;
  } catch {
    try {
      const ta = document.createElement('textarea');
      ta.value = crlf;
      ta.style.position = 'fixed';
      ta.style.left = '-9999px';
      ta.style.top = '-9999px';
      document.body.appendChild(ta);
      ta.focus();
      ta.select();
      const ok = document.execCommand('copy');
      document.body.removeChild(ta);
      return ok;
    } catch {
      return false;
    }
  }
}

export function formatBadgeShort(format: string | null | undefined, lang: 'ru' | 'en'): string {
  const f = (format || '').toLowerCase();
  if (f === 'pko') return 'PKO';
  if (f === 'mystery_bounty' || f === 'mystery') return 'Mystery';
  if (f === 'mtt') return 'Freezeout';
  if (f === 'battle_royale') return 'Battle Royale';
  if (f === 'blast_spin') return 'Spin';
  if (f === 'sng') return 'SNG';
  if (f === 'satellite') return lang === 'en' ? 'Satellite' : 'Сателлит';
  if (f === 'flipout') return 'Flipout';
  if (f === 'cash' || f === 'cash_hu' || f === 'snap_zoom' || f === 'allin_or_fold') {
    return formatLabel(f, lang);
  }
  return format ? formatLabel(format, lang) : '';
}

export function feltLegendHint(format: string | null | undefined, lang: 'ru' | 'en'): string {
  const variant = feltVariantForFormat(format);
  const f = (format || '').toLowerCase();
  if (variant === 'pko') {
    const name = f === 'battle_royale' ? 'Battle Royale' : 'PKO';
    return lang === 'en' ? `${name} · burgundy felt` : `${name} · бордовое сукно`;
  }
  if (variant === 'mystery') {
    return lang === 'en' ? 'Mystery Bounty · violet felt' : 'Mystery Bounty · фиолетовое сукно';
  }
  const base = formatBadgeShort(format, lang) || 'Freezeout';
  return lang === 'en' ? `${base} · emerald felt` : `${base} · изумрудное сукно`;
}

export interface HandContextMeta {
  isTournament: boolean;
  feltVariant: 'standard' | 'pko' | 'mystery';
  formatBadge: string;
  formatTooltip: string;
  primaryTitle: string;
  buyinSuffix: string;
  roomText: string;
  blindsText: string;
  levelText: string;
  dateText: string;
  fullTooltip: string;
}

function titleAlreadyContainsBuyin(title: string, buyin: string): boolean {
  const normTitle = title.replace(/\s+/g, '').toLowerCase();
  const baseBuyin = buyin.split('(')[0]?.trim() ?? buyin;
  const normBuyin = baseBuyin.replace(/\s+/g, '').toLowerCase();
  return Boolean(normBuyin && normTitle.includes(normBuyin));
}

export function buildHandContextMeta(
  hand: HandDetailResponse,
  lang: 'ru' | 'en'
): HandContextMeta {
  const effFormat =
    hand.format === 'cash' && hand.seats.length === 2 ? 'cash_hu' : hand.format;
  const isCash = isCashFormatKey(effFormat);
  const isTournament = !isCash && isTournamentFormatKey(effFormat);
  const feltVariant = feltVariantForFormat(effFormat);
  const formatBadge = formatBadgeShort(effFormat, lang);
  const formatTooltip = isTournament ? feltLegendHint(effFormat, lang) : formatBadge;

  const fmtBlind = (val: number) => {
    if (isTournament) {
      return Number.isInteger(val) ? fmtInt(val, lang) : String(val);
    }
    const sym =
      hand.currency_symbol || currencySymbol(hand.currency) || (hand.currency === 'other' ? '' : '$');
    return `${sym}${Number.isInteger(val) ? val : val.toFixed(2)}`;
  };
  const blindsBase = `${fmtBlind(hand.sb)}/${fmtBlind(hand.bb)}`;
  const rawBlinds =
    hand.ante > 0
      ? `${blindsBase} (${lang === 'en' ? 'ante' : 'анте'} ${fmtBlind(hand.ante)})`
      : blindsBase;

  const buyinFallback = isTournament && hand.buyin_known
    ? fmtBuyin(
        hand.buyin_cents,
        hand.buyin_currency,
        hand.buyin_known,
        hand.buyin_usd_cents,
        lang
      )
    : '';
  const buyinExpr = isTournament ? hand.tournament_buyin_raw?.trim() || buyinFallback : '';
  const titleTrimmed = isTournament ? hand.tournament_title?.trim() || '' : '';
  const rawTid = isTournament ? hand.tournament_id?.trim() || '' : '';
  const tidTrimmed = rawTid === '0' ? '' : rawTid;

  let primaryTitle = '';
  let buyinSuffix = '';
  if (isTournament) {
    if (titleTrimmed) {
      primaryTitle = titleTrimmed;
      if (buyinExpr && !titleAlreadyContainsBuyin(titleTrimmed, buyinExpr)) {
        buyinSuffix = buyinExpr;
      }
    } else if (buyinExpr) {
      primaryTitle = buyinExpr;
    } else if (tidTrimmed) {
      primaryTitle = `#${tidTrimmed}`;
    }
  } else {
    primaryTitle = rawBlinds;
  }

  const levelText =
    isTournament && hand.tournament_level && hand.tournament_level > 0
      ? lang === 'en'
        ? `Lvl ${hand.tournament_level}`
        : `ур. ${hand.tournament_level}`
      : '';
  const roomText = hand.room ? roomLabel(hand.room) : '';
  const blindsText = isTournament ? rawBlinds : '';
  const dateText = hand.timestamp_utc > 0 ? fmtDateCompact(hand.timestamp_utc) : '';

  const tipParts: string[] = [];
  if (hand.room_hand_id) {
    tipParts.push(`#${hand.room_hand_id}`);
  } else if (hand.hand_uid > 0) {
    tipParts.push(`#${hand.hand_uid}`);
  }
  if (formatTooltip) tipParts.push(formatTooltip);
  if (titleTrimmed) tipParts.push(titleTrimmed);
  if (tidTrimmed) tipParts.push(`${lang === 'en' ? 'Tournament' : 'Турнир'} #${tidTrimmed}`);
  if (buyinExpr) tipParts.push(buyinExpr);
  if (roomText) tipParts.push(roomText);
  tipParts.push(`${gameTypeLabel(hand.game_type)} · ${rawBlinds}`);
  if (levelText) tipParts.push(levelText);
  if (hand.timestamp_utc > 0) tipParts.push(fmtDate(hand.timestamp_utc, true, lang));

  return {
    isTournament,
    feltVariant,
    formatBadge,
    formatTooltip,
    primaryTitle,
    buyinSuffix,
    roomText,
    blindsText,
    levelText,
    dateText,
    fullTooltip: tipParts.join(' · '),
  };
}
