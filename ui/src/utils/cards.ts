/* ============================================================================
 * Card parsing & 13x13 matrix ordering helpers
 * ============================================================================ */

export type SuitChar = 's' | 'h' | 'd' | 'c';

export interface ParsedCard {
  raw: string;
  rank: string;
  suit: SuitChar | 'unknown';
}

export const RANKS = ['A', 'K', 'Q', 'J', 'T', '9', '8', '7', '6', '5', '4', '3', '2'] as const;

export function parseCard(code: string): ParsedCard {
  const clean = (code || '').trim();
  if (clean.length < 2) {
    return { raw: clean, rank: '?', suit: 'unknown' };
  }
  let rank = clean.slice(0, -1).toUpperCase();
  if (rank === '10') rank = 'T';
  const s = clean.slice(-1).toLowerCase();
  const suit: SuitChar | 'unknown' =
    s === 's' || s === '♠'
      ? 's'
      : s === 'h' || s === '♥'
        ? 'h'
        : s === 'd' || s === '♦'
          ? 'd'
          : s === 'c' || s === '♣'
            ? 'c'
            : 'unknown';
  return { raw: `${rank}${suit === 'unknown' ? '' : suit}`, rank, suit };
}

export function suitGlyph(suit: SuitChar | 'unknown'): string {
  switch (suit) {
    case 's':
      return '♠';
    case 'h':
      return '♥';
    case 'd':
      return '♦';
    case 'c':
      return '♣';
    default:
      return '';
  }
}

export function comboLabelAt(row: number, col: number): string {
  const r1 = RANKS[row];
  const r2 = RANKS[col];
  if (row === col) return `${r1}${r2}`;
  if (row < col) return `${r1}${r2}s`;
  return `${r2}${r1}o`;
}

/** Exact NLH combinatorial multiplicity for a 13×13 matrix cell: pairs=6, suited=4, offsuit=12. */
export function comboMultiplicityAt(row: number, col: number): 6 | 4 | 12 {
  if (row === col) return 6;
  if (row < col) return 4;
  return 12;
}
