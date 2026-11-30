import React from 'react';
import { parseCard, suitGlyph } from '../utils/cards';

interface CardTileProps {
  card?: string | null;
  width?: number | string;
  flat?: boolean;
  back?: boolean;
  backVariant?: 'blue' | 'red';
  showSuit?: boolean;
  className?: string;
}

export const CardTile: React.FC<CardTileProps> = ({
  card,
  width,
  flat = false,
  back = false,
  backVariant = 'blue',
  showSuit = false,
  className = '',
}) => {
  const style =
    width != null && width !== 'css'
      ? ({ '--w': typeof width === 'number' ? `${width}px` : width } as React.CSSProperties)
      : undefined;

  if (back) {
    return (
      <span
        className={`pc ${backVariant === 'red' ? 'back-red' : 'back'} ${flat ? 'flat' : ''} ${className}`}
        style={style}
        aria-hidden="true"
      />
    );
  }

  if (!card) {
    return (
      <span className={`pc unknown ${flat ? 'flat' : ''} ${className}`} style={style}>
        ?
      </span>
    );
  }

  const parsed = parseCard(card);
  const suitCls = parsed.suit === 'unknown' ? 'unknown' : parsed.suit;
  return (
    <span
      className={`pc ${suitCls} ${flat ? 'flat' : ''} ${className}`}
      style={style}
      title={`${parsed.rank}${suitGlyph(parsed.suit)}`}
    >
      {parsed.rank}
      {showSuit && parsed.suit !== 'unknown' ? (
        <span style={{ fontSize: '0.46em', position: 'absolute', bottom: '8%', right: '10%', opacity: 0.9 }}>
          {suitGlyph(parsed.suit)}
        </span>
      ) : null}
    </span>
  );
};

export const CardRow: React.FC<{
  cards: string[];
  width?: number | string;
  flat?: boolean;
  tight?: boolean;
  fan?: boolean;
  backCount?: number;
  backVariant?: 'blue' | 'red';
  emptyPlaceholder?: boolean;
}> = ({
  cards,
  width,
  flat = false,
  tight = false,
  fan = false,
  backCount = 0,
  backVariant = 'blue',
  emptyPlaceholder = false,
}) => {
  // IMPORTANT: when `width` is omitted, DO NOT apply an inline `--w` so container CSS (`--hw`/`--hhw`) controls size!
  if (cards.length === 0 && backCount > 0) {
    return (
      <span className={fan ? 'pc-fan' : `pc-row ${tight ? 'tight' : ''}`}>
        {Array.from({ length: backCount }).map((_, idx) => (
          <CardTile key={idx} back backVariant={backVariant} width={width} flat={flat} />
        ))}
      </span>
    );
  }
  if (cards.length === 0 && emptyPlaceholder) {
    return <span className="no-data">--</span>;
  }
  return (
    <span className={fan ? 'pc-fan' : `pc-row ${tight ? 'tight' : ''}`}>
      {cards.map((c, idx) => (
        <CardTile key={`${c}-${idx}`} card={c} width={width} flat={flat} />
      ))}
    </span>
  );
};
