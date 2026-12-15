import React, { useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import {
  AlertTriangle,
  Check,
  ExternalLink,
  Gift,
  KeyRound,
  Lock,
  Maximize2,
  MessageSquare,
  RefreshCw,
  Send,
  Sparkles,
  Star,
  X,
} from 'lucide-react';
import { api } from '../../api/client';
import type {
  BulochkaAskModelDto,
  BulochkaDecisionDto,
  BulochkaEvalPayload,
  BulochkaHandAskRecord,
  BulochkaHandStateResponse,
  BulochkaModelVoteDto,
  BulochkaStatusDto,
  HandDetailResponse,
  HandSeatDto,
} from '../../api/types';
import { useI18n } from '../../i18n';
import { registerEscapeHandler } from '../../utils/escapeStack';
import { fmtInt, formatPositionLabel } from '../../utils/format';
import { CardRow } from '../CardTile';
import {
  BULOCHKA_ASK_FONT_MAX,
  BULOCHKA_ASK_FONT_MIN,
  type ActiveBulochkaHandTarget,
  type BulochkaHandSummarySnapshot,
  broadcastActiveBulochkaHand,
  broadcastBulochkaAskUpdated,
  bulochkaHandTargetKey,
  detachBulochkaAskToWindow,
  subscribeBulochkaAskSync,
  useBulochkaAskFontPx,
} from './bulochkaAskSync';
import {
  DEFAULT_BULOCHKA_MODELS,
  RETIRED_BULOCHKA_MODELS,
  getBulochkaModelButtonLabel,
  getBulochkaModelTooltip,
  normalizeBulochkaAskModel,
  openBulochkaTopup,
} from './bulochkaModels';

export function findExactEvalSeat(
  hand: HandDetailResponse | undefined,
  evalHero: string | null | undefined
): HandSeatDto | null {
  if (!hand || hand.seats.length === 0) return null;
  const needle = (evalHero || '').trim().toLowerCase();
  if (!needle) return null;
  return (
    hand.seats.find(
      (s) => (s.player_name || '').trim().toLowerCase() === needle
    ) ?? null
  );
}

export function resolveEvalSeat(
  hand: HandDetailResponse | undefined,
  evalHero: string | null | undefined,
  fallbackSeat?: HandSeatDto | null
): HandSeatDto | null {
  return (
    findExactEvalSeat(hand, evalHero) ??
    fallbackSeat ??
    (hand && hand.seats.length > 0
      ? hand.seats.find((s) => s.is_target) ??
        hand.seats.find((s) => s.is_hero) ??
        hand.seats.find((s) => s.hole_cards.length >= 2) ??
        null
      : null)
  );
}

/** Map hero decision index (0-based across hero's fold/check/call/bet/raise) to HandDetail step_index */
export function buildHeroDecisionStepMap(
  hand: HandDetailResponse,
  seatOverride?: HandSeatDto | null
): number[] {
  const focusSeat =
    seatOverride ??
    hand.seats.find((s) => s.is_target) ??
    hand.seats.find((s) => s.is_hero) ??
    hand.seats.find((s) => s.hole_cards.length >= 2);
  if (!focusSeat) return [];
  const stepIndices: number[] = [];
  for (const st of hand.steps) {
    if (st.actor_seat_idx !== focusSeat.seat_idx) continue;
    const act = st.action.toLowerCase();
    if (
      act === 'fold' ||
      act === 'check' ||
      act === 'call' ||
      act === 'bet' ||
      act === 'raise' ||
      act === 'allin' ||
      act === 'all_in'
    ) {
      stepIndices.push(st.step_index);
    }
  }
  return stepIndices;
}

export function bulochkaActionLabel(action: string, lang: 'ru' | 'en'): string {
  const k = action.toLowerCase();
  if (lang === 'en') {
    if (k === 'fold') return 'Fold';
    if (k === 'check') return 'Check';
    if (k === 'call') return 'Call';
    if (k === 'raise' || k === 'bet') return 'Bet / Raise';
    if (k === 'allin' || k === 'all_in') return 'All-in';
    return action;
  }
  if (k === 'fold') return 'Пас';
  if (k === 'check') return 'Чек';
  if (k === 'call') return 'Колл';
  if (k === 'raise' || k === 'bet') return 'Ставка / Рейз';
  if (k === 'allin' || k === 'all_in') return 'Олл-ин';
  return action;
}

const BULOCHKA_ACTIONS = ['fold', 'check', 'call', 'raise', 'allin'] as const;

export function bulochkaContextualActionLabel(
  action: string,
  toCallBb: number | null | undefined,
  lang: 'ru' | 'en'
): string {
  const k = action.toLowerCase();
  if ((k === 'raise' || k === 'bet') && toCallBb != null) {
    if (toCallBb > 1e-6) return lang === 'en' ? 'Raise' : 'Рейз';
    return lang === 'en' ? 'Bet' : 'Ставка';
  }
  return bulochkaActionLabel(action, lang);
}

export function computeDecisionConsensus(decision: BulochkaDecisionDto): {
  isSplit: boolean;
  topPair: [string, string] | null;
  primary: string;
} {
  const models = decision.models ?? [];
  if (models.length === 0) {
    return {
      isSplit: decision.agree === false,
      topPair: null,
      primary: decision.models_consensus,
    };
  }
  const counts = new Map<string, number>();
  const sums = new Map<string, number>();
  for (const act of BULOCHKA_ACTIONS) {
    sums.set(
      act,
      models.reduce((acc, m) => acc + modelProbForAction(m, act), 0)
    );
  }
  for (const m of models) {
    let bestAct: string = BULOCHKA_ACTIONS[0];
    let bestVal = -1;
    for (const act of BULOCHKA_ACTIONS) {
      const v = modelProbForAction(m, act);
      if (v > bestVal) {
        bestVal = v;
        bestAct = act;
      }
    }
    counts.set(bestAct, (counts.get(bestAct) ?? 0) + 1);
  }
  const ordered = [...counts.entries()]
    .sort((a, b) => b[1] - a[1] || (sums.get(b[0]) ?? 0) - (sums.get(a[0]) ?? 0))
    .map(([act]) => act);
  const isSplit = decision.agree === false || ordered.length > 1;
  const topPair: [string, string] | null =
    ordered.length > 1 ? [ordered[0], ordered[1]] : null;
  return {
    isSplit,
    topPair,
    primary: ordered[0] ?? decision.models_consensus,
  };
}

export function bulochkaConsensusDisplay(
  decision: BulochkaDecisionDto | null | undefined,
  fallbackConsensus: string,
  lang: 'ru' | 'en'
): { label: string; isSplit: boolean; topPair: [string, string] | null } {
  if (!decision) {
    return {
      label: bulochkaActionLabel(fallbackConsensus, lang),
      isSplit: false,
      topPair: null,
    };
  }
  const info = computeDecisionConsensus(decision);
  if (info.isSplit && info.topPair) {
    return {
      label: `${bulochkaContextualActionLabel(info.topPair[0], decision.to_call_bb, lang)} / ${bulochkaContextualActionLabel(info.topPair[1], decision.to_call_bb, lang)}`,
      isSplit: true,
      topPair: info.topPair,
    };
  }
  return {
    label: bulochkaContextualActionLabel(info.primary, decision.to_call_bb, lang),
    isSplit: info.isSplit,
    topPair: null,
  };
}

export function findDecisionForCard(
  evalPayload: BulochkaEvalPayload | null | undefined,
  decIdx?: number,
  street?: string
): BulochkaDecisionDto | null {
  const decs = evalPayload?.decisions;
  if (!decs || decs.length === 0) return null;
  if (decIdx != null) {
    const exact = decs.find((d) => d.hero_dec_index === decIdx);
    if (exact) return exact;
  }
  const zoneOrder = (z: string) => (z === '<10%' ? 0 : z === '10-20%' ? 1 : 2);
  if (street) {
    const normStreet = street.toLowerCase();
    const onStreet = decs.filter((d) => (d.street || '').toLowerCase() === normStreet);
    if (onStreet.length > 0) {
      return [...onStreet].sort((a, b) => zoneOrder(a.zone) - zoneOrder(b.zone))[0];
    }
  }
  return [...decs].sort((a, b) => zoneOrder(a.zone) - zoneOrder(b.zone))[0];
}

export function bulochkaStreetLabel(street: string, lang: 'ru' | 'en'): string {
  const k = street.toLowerCase();
  if (lang === 'en') {
    if (k === 'preflop') return 'Preflop';
    if (k === 'flop') return 'Flop';
    if (k === 'turn') return 'Turn';
    if (k === 'river') return 'River';
    return street;
  }
  if (k === 'preflop') return 'Префлоп';
  if (k === 'flop') return 'Флоп';
  if (k === 'turn') return 'Тёрн';
  if (k === 'river') return 'Ривер';
  return street;
}

export function zoneCssClass(zone?: string | null): 'zone-red' | 'zone-warn' | 'zone-ok' {
  if (zone === '<10%') return 'zone-red';
  if (zone === '10-20%') return 'zone-warn';
  return 'zone-ok';
}

function modelProbForAction(m: BulochkaModelVoteDto, act: string): number {
  const k = act.toLowerCase();
  if (k === 'fold') return m.fold;
  if (k === 'check') return m.check;
  if (k === 'call') return m.call;
  if (k === 'raise' || k === 'bet') return m.raise;
  if (k === 'allin' || k === 'all_in') return m.allin;
  return 0;
}

/** Lightweight safe Markdown + 4-color poker suit renderer (♠ ♥ ♦ ♣) */
function renderInlineWithSuits(text: string): React.ReactNode[] {
  // Split bold **...**, inline code `...`, and suit glyphs
  const tokens = text.split(/(\*\*[^*]+\*\*|`[^`]+`|[♠♥♦♣])/g);
  return tokens.map((tok, idx) => {
    if (!tok) return null;
    if (tok.startsWith('**') && tok.endsWith('**') && tok.length > 4) {
      return <strong key={idx}>{renderInlineWithSuits(tok.slice(2, -2))}</strong>;
    }
    if (tok.startsWith('`') && tok.endsWith('`') && tok.length > 2) {
      return <code key={idx}>{tok.slice(1, -1)}</code>;
    }
    if (tok === '♥') return <span key={idx} className="bul-suit-h">♥</span>;
    if (tok === '♦') return <span key={idx} className="bul-suit-d">♦</span>;
    if (tok === '♣') return <span key={idx} className="bul-suit-c">♣</span>;
    if (tok === '♠') return <span key={idx} className="bul-suit-s">♠</span>;
    return <React.Fragment key={idx}>{tok}</React.Fragment>;
  });
}

function parsePipeCells(raw: string): string[] {
  const stripped = raw.trim().replace(/^\|/, '').replace(/\|$/, '');
  return stripped.split('|').map((c) => c.trim());
}

function parseGfmSeparator(raw: string): Array<'left' | 'center' | 'right'> | null {
  const trimmed = raw.trim();
  if (!trimmed.includes('|')) return null;
  const cells = parsePipeCells(trimmed);
  if (cells.length === 0) return null;
  const aligns: Array<'left' | 'center' | 'right'> = [];
  for (const cell of cells) {
    if (!/^:?-{2,}:?$/.test(cell)) return null;
    if (cell.startsWith(':') && cell.endsWith(':')) aligns.push('center');
    else if (cell.endsWith(':')) aligns.push('right');
    else aligns.push('left');
  }
  return aligns;
}

export const BulochkaMarkdown: React.FC<{ text: string; fontPx?: number }> = ({
  text,
  fontPx,
}) => {
  const blocks = useMemo(() => {
    const lines = text.replace(/\r\n/g, '\n').split('\n');
    const out: React.ReactNode[] = [];
    let listItems: string[] = [];
    let para: string[] = [];

    const flushPara = (key: string) => {
      if (para.length === 0) return;
      out.push(<p key={key}>{renderInlineWithSuits(para.join(' '))}</p>);
      para = [];
    };
    const flushList = (key: string) => {
      if (listItems.length === 0) return;
      out.push(
        <ul key={key}>
          {listItems.map((it, i) => (
            <li key={i}>{renderInlineWithSuits(it)}</li>
          ))}
        </ul>
      );
      listItems = [];
    };

    for (let i = 0; i < lines.length; i++) {
      const raw = lines[i];
      const line = raw.trim();
      if (!line) {
        flushPara(`p-${i}`);
        flushList(`l-${i}`);
        continue;
      }

      if (i + 1 < lines.length && line.includes('|')) {
        const header = parsePipeCells(line);
        const aligns = parseGfmSeparator(lines[i + 1]);
        if (aligns && header.length >= 1 && header.length === aligns.length) {
          flushPara(`p-${i}`);
          flushList(`l-${i}`);
          const bodyRows: string[][] = [];
          let j = i + 2;
          while (j < lines.length) {
            const rowTrim = lines[j].trim();
            if (!rowTrim || !rowTrim.includes('|')) break;
            bodyRows.push(parsePipeCells(rowTrim));
            j += 1;
          }
          out.push(
            <div key={`tbl-${i}`} className="bul-ask-table-wrap">
              <table className="bul-ask-table">
                <thead>
                  <tr>
                    {header.map((cell, ci) => (
                      <th
                        key={ci}
                        style={aligns[ci] !== 'left' ? { textAlign: aligns[ci] } : undefined}
                      >
                        {renderInlineWithSuits(cell)}
                      </th>
                    ))}
                  </tr>
                </thead>
                {bodyRows.length > 0 ? (
                  <tbody>
                    {bodyRows.map((row, ri) => (
                      <tr key={ri}>
                        {header.map((_, ci) => (
                          <td
                            key={ci}
                            style={aligns[ci] !== 'left' ? { textAlign: aligns[ci] } : undefined}
                          >
                            {renderInlineWithSuits(row[ci] ?? '')}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                ) : null}
              </table>
            </div>
          );
          i = j - 1;
          continue;
        }
      }

      if (line.startsWith('#### ')) {
        flushPara(`p-${i}`);
        flushList(`l-${i}`);
        out.push(<h4 key={`h-${i}`}>{renderInlineWithSuits(line.slice(5))}</h4>);
      } else if (line.startsWith('### ')) {
        flushPara(`p-${i}`);
        flushList(`l-${i}`);
        out.push(<h4 key={`h-${i}`}>{renderInlineWithSuits(line.slice(4))}</h4>);
      } else if (line.startsWith('## ')) {
        flushPara(`p-${i}`);
        flushList(`l-${i}`);
        out.push(<h3 key={`h-${i}`}>{renderInlineWithSuits(line.slice(3))}</h3>);
      } else if (line.startsWith('# ')) {
        flushPara(`p-${i}`);
        flushList(`l-${i}`);
        out.push(<h3 key={`h-${i}`}>{renderInlineWithSuits(line.slice(2))}</h3>);
      } else if (/^[-*•]\s+/.test(line)) {
        flushPara(`p-${i}`);
        listItems.push(line.replace(/^[-*•]\s+/, ''));
      } else if (/^\d+\.\s+/.test(line)) {
        flushPara(`p-${i}`);
        listItems.push(line.replace(/^\d+\.\s+/, ''));
      } else {
        flushList(`l-${i}`);
        para.push(line);
      }
    }
    flushPara('p-end');
    flushList('l-end');
    return out;
  }, [text]);

  const mdStyle =
    fontPx != null ? ({ '--bul-ask-font': `${fontPx}px` } as React.CSSProperties) : undefined;
  return (
    <div className="bul-ask-md" style={mdStyle}>
      {blocks}
    </div>
  );
};

export const BulochkaFontControls: React.FC<{
  fontPx: number;
  onChange: (next: number | ((cur: number) => number)) => void;
}> = ({ fontPx, onChange }) => {
  const { tr } = useI18n();
  return (
    <div className="bul-ask-font-ctrl" role="group" aria-label={tr('Размер шрифта', 'Font size')}>
      <button
        type="button"
        className="pd-btn xs ghost bul-ask-font-btn"
        disabled={fontPx <= BULOCHKA_ASK_FONT_MIN}
        onClick={() => onChange((p) => p - 1)}
        title={tr('Уменьшить шрифт', 'Decrease font size')}
      >
        A−
      </button>
      <span className="bul-ask-font-val mono" title={`${fontPx}px`}>
        {fontPx}
      </span>
      <button
        type="button"
        className="pd-btn xs ghost bul-ask-font-btn"
        disabled={fontPx >= BULOCHKA_ASK_FONT_MAX}
        onClick={() => onChange((p) => p + 1)}
        title={tr('Увеличить шрифт', 'Increase font size')}
      >
        A+
      </button>
    </div>
  );
};

export const BulochkaAutoTextarea: React.FC<{
  value: string;
  onChange: (value: string) => void;
  onSubmit: () => void;
  placeholder: string;
  disabled?: boolean;
  maxHeightPx?: number;
  className?: string;
  ariaLabel?: string;
}> = ({
  value,
  onChange,
  onSubmit,
  placeholder,
  disabled = false,
  maxHeightPx = 150,
  className = '',
  ariaLabel,
}) => {
  const ref = useRef<HTMLTextAreaElement | null>(null);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    el.style.height = 'auto';
    const nextH = Math.min(maxHeightPx, Math.max(44, el.scrollHeight));
    el.style.height = `${nextH}px`;
  }, [value, maxHeightPx]);

  return (
    <textarea
      ref={ref}
      rows={2}
      className={`pd-input bul-ask-textarea ${className}`}
      style={{ maxHeight: maxHeightPx }}
      value={value}
      disabled={disabled}
      placeholder={placeholder}
      aria-label={ariaLabel ?? placeholder}
      onChange={(e) => onChange(e.target.value)}
      onKeyDown={(e) => {
        if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
          e.preventDefault();
          if (!disabled) onSubmit();
        }
      }}
    />
  );
};

export const BulochkaHandSummaryStrip: React.FC<{
  hand?: HandDetailResponse | null;
  focusSeat?: HandSeatDto | null;
  fallbackSummary?: BulochkaHandSummarySnapshot | null;
}> = ({ hand, focusSeat, fallbackSummary }) => {
  const { tr } = useI18n();
  const seat =
    focusSeat ??
    hand?.seats.find((s) => s.is_target) ??
    hand?.seats.find((s) => s.is_hero) ??
    hand?.seats.find((s) => s.hole_cards.length >= 2) ??
    null;
  const holeCards =
    seat?.hole_cards && seat.hole_cards.length > 0
      ? seat.hole_cards
      : (fallbackSummary?.holeCards ?? []);
  const boardCards =
    hand?.boards?.[0] && hand.boards[0].length > 0
      ? hand.boards[0]
      : (fallbackSummary?.boardCards ?? []);
  const position = seat?.position || fallbackSummary?.position || '';
  const heroName = seat?.player_name || fallbackSummary?.heroName || '';
  const tourLabel =
    hand?.tournament_title ||
    fallbackSummary?.tournamentTitle ||
    (hand?.room || fallbackSummary?.room || '');
  const handRef = hand?.room_hand_id || fallbackSummary?.roomHandId || '';

  return (
    <div className="bul-hand-summary">
      {holeCards.length > 0 ? <CardRow cards={holeCards} width={20} flat tight /> : null}
      {position ? (
        <span className="pd-badge" style={{ fontSize: 10 }}>
          {formatPositionLabel(position)}
        </span>
      ) : null}
      {boardCards.length > 0 ? (
        <CardRow cards={boardCards.slice(0, 5)} width={16} flat tight />
      ) : (
        <span className="faint" style={{ fontSize: 11 }}>
          {tr('Префлоп', 'Preflop')}
        </span>
      )}
      {heroName ? <span className="dim" style={{ fontSize: 11.5 }}>{heroName}</span> : null}
      {tourLabel || handRef ? (
        <span
          className="faint bul-hand-summary-meta"
          title={[tourLabel, handRef ? `#${handRef}` : ''].filter(Boolean).join(' · ')}
        >
          {[tourLabel, handRef ? `#${handRef}` : ''].filter(Boolean).join(' · ')}
        </span>
      ) : null}
    </div>
  );
};

export const BulochkaModelPillsRow: React.FC<{
  modelsList: BulochkaAskModelDto[];
  askModel: string;
  onSelectModel: (id: string) => void;
  trialAllowed: Set<string> | null;
  lang: 'ru' | 'en';
}> = ({ modelsList, askModel, onSelectModel, trialAllowed, lang }) => {
  const { tr } = useI18n();
  return (
    <div className="bul-model-pills">
      {modelsList.map((m) => {
        const locked = Boolean(trialAllowed && !trialAllowed.has(m.id));
        const active = askModel === m.id;
        const lbl = getBulochkaModelButtonLabel(m, lang);
        return (
          <button
            key={m.id}
            type="button"
            disabled={locked}
            className={`bul-dec-chip bul-model-pill ${active ? 'active' : ''}`}
            style={locked ? { opacity: 0.48, cursor: 'not-allowed' } : undefined}
            onClick={() => onSelectModel(m.id)}
            title={
              locked
                ? tr('Доступно на платном тарифе bulochka.gg', 'Available on paid bulochka.gg plans')
                : getBulochkaModelTooltip(m, lang)
            }
          >
            {locked ? <Lock size={10} /> : null}
            <span>{lbl}</span>
            <span className="faint" style={{ fontSize: 10 }}>
              {m.credits} {tr('кр.', 'cr.')}
            </span>
          </button>
        );
      })}
    </div>
  );
};

export const BulochkaAskThreadList: React.FC<{
  asks: BulochkaHandAskRecord[];
  fontPx: number;
}> = ({ asks, fontPx }) => {
  const { tr } = useI18n();
  if (asks.length === 0) return null;
  return (
    <div className="bul-ask-list">
      {asks.map((a) => (
        <div key={a.ask_id} className="bul-ask-item">
          <div className="bul-ask-q">
            <b style={{ color: 'var(--text)' }}>{tr('Вопрос:', 'Q:')}</b> {a.prompt_text}
          </div>
          {a.status === 'running' ? (
            <div style={{ display: 'flex', alignItems: 'center', gap: 7, fontSize: 12, color: 'var(--accent)' }}>
              <span className="pop-eval-dot" />
              <span>{tr('Булочка разбирает раздачу…', 'Bulochka is analyzing the hand…')}</span>
            </div>
          ) : a.status === 'error' ? (
            <div style={{ fontSize: 12, color: 'var(--a-allin)' }}>
              {a.error_text || tr('Ошибка при получении ответа', 'Failed to get answer')}
            </div>
          ) : (
            <>
              <BulochkaMarkdown text={a.answer_md} fontPx={fontPx} />
              {a.answered_by ? (
                <div className="faint" style={{ fontSize: 10.5, textAlign: 'right' }}>
                  {a.answered_by}
                </div>
              ) : null}
            </>
          )}
        </div>
      ))}
    </div>
  );
};

export const BulochkaAskComposer: React.FC<{
  asksCount: number;
  lastThreadId: string;
  question: string;
  onQuestionChange: (v: string) => void;
  followupText: string;
  onFollowupChange: (v: string) => void;
  asking: boolean;
  connected: boolean;
  canAsk: boolean;
  creditsCost: number;
  onSubmit: (threadId: string | null, customText?: string) => void;
  maxHeightPx?: number;
}> = ({
  asksCount,
  lastThreadId,
  question,
  onQuestionChange,
  followupText,
  onFollowupChange,
  asking,
  connected,
  canAsk,
  creditsCost,
  onSubmit,
  maxHeightPx = 150,
}) => {
  const { tr } = useI18n();
  if (asksCount === 0) {
    return (
      <div className="bul-ask-composer">
        <BulochkaAutoTextarea
          value={question}
          onChange={onQuestionChange}
          onSubmit={() => {
            if (!asking && connected && canAsk) onSubmit(null);
          }}
          maxHeightPx={maxHeightPx}
          placeholder={tr(
            'Уточнение (необязательно): например, «а если опп — нит?»',
            'Optional note: e.g. "what if villain is a nit?"'
          )}
        />
        <button
          type="button"
          className="pd-btn sm gold"
          disabled={asking || !connected || !canAsk}
          onClick={() => onSubmit(null)}
          style={{ justifyContent: 'center' }}
        >
          <Send size={12} />
          {asking
            ? tr('Отправка…', 'Sending…')
            : tr(`Спросить Булочку (${creditsCost} кр.)`, `Ask Bulochka (${creditsCost} cr.)`)}
        </button>
      </div>
    );
  }
  if (!lastThreadId) return null;
  return (
    <div className="bul-ask-followup-row">
      <div style={{ flex: '1 1 0', minWidth: 0 }}>
        <BulochkaAutoTextarea
          value={followupText}
          onChange={onFollowupChange}
          onSubmit={() => {
            if (followupText.trim() && !asking && connected && canAsk) {
              onSubmit(lastThreadId, followupText);
            }
          }}
          maxHeightPx={maxHeightPx}
          placeholder={tr('Уточнить в этой ветке… (Enter — отправить)', 'Ask a follow-up… (Enter to send)')}
        />
      </div>
      <button
        type="button"
        className="pd-btn sm gold bul-ask-send-btn"
        disabled={asking || !followupText.trim() || !connected || !canAsk}
        onClick={() => onSubmit(lastThreadId, followupText)}
        title={tr('Отправить уточнение', 'Send follow-up')}
      >
        <Send size={13} />
      </button>
    </div>
  );
};

const VY_SIZE_GROUPS = [
  { ruBet: 'Очень мал.', ruRaise: 'Очень мал.', en: 'Very small', lo: 0, hi: 0.308 },
  { ruBet: 'Маленькая', ruRaise: 'Маленький', en: 'Small', lo: 0.308, hi: 0.444 },
  { ruBet: 'Средняя', ruRaise: 'Средний', en: 'Medium', lo: 0.444, hi: 0.767 },
  { ruBet: 'Крупная', ruRaise: 'Крупный', en: 'Large', lo: 0.767, hi: 1.104 },
  { ruBet: 'Овербет', ruRaise: 'Очень крупн.', en: 'Overbet', lo: 1.104, hi: Infinity },
] as const;

interface DecisionSizingCtx {
  isRaise: boolean;
  isPotPct: boolean;
  potBb: number;
  toCallBb: number;
  selfPutBb: number;
  minRaiseBb: number;
  effBb: number;
}

function fmtBbCompact(v: number): string {
  if (!Number.isFinite(v)) return '∞';
  if (v >= 10) return String(Math.round(v));
  const r = Math.round(v * 10) / 10;
  return Number.isInteger(r) ? String(r) : r.toFixed(1);
}

/** Extract the 34 raise-sizing bins from Bulochka's 38-bin output (`[0]=fold, [1]=check, [2]=call, [3..36]=34 sizes, [37]=allin`). */
function extractRaiseBins(bins: number[] | null | undefined, sizeCount: number): number[] {
  if (!Array.isArray(bins) || bins.length === 0 || sizeCount <= 0) return [];
  if (bins.length >= sizeCount + 4) {
    return bins.slice(3, 3 + sizeCount);
  }
  if (bins.length === sizeCount) {
    return bins;
  }
  return [];
}

/** Compute exact effective stack, hero street investment, and min-raise at the decision step (matches Vychitka canon). */
function computeDecisionSizingCtx(
  hand: HandDetailResponse | undefined,
  decision: BulochkaDecisionDto,
  heroStepMap?: number[],
  seatOverride?: HandSeatDto | null
): DecisionSizingCtx {
  const streetLower = (decision.street || '').toLowerCase();
  const isPreflop = streetLower === 'preflop';
  const potBb = Math.max(0, decision.pot_bb || 0);
  const toCallBb = Math.max(0, decision.to_call_bb || 0);
  const isRaise = toCallBb > 1e-6;
  const isPotPct = !isRaise && !isPreflop;

  let selfPutBb = 0;
  let minRaiseBb = 1;
  let effBb = Infinity;

  if (hand && hand.seats.length > 0) {
    const focusSeat =
      seatOverride ??
      hand.seats.find((s) => s.is_target) ??
      hand.seats.find((s) => s.is_hero) ??
      hand.seats.find((s) => s.hole_cards.length >= 2);
    const targetStepIdx =
      decision.hero_dec_index != null &&
      heroStepMap &&
      decision.hero_dec_index >= 0 &&
      decision.hero_dec_index < heroStepMap.length
        ? heroStepMap[decision.hero_dec_index]
        : -1;

    if (focusSeat && targetStepIdx >= 0) {
      const stacks = new Map<number, number>();
      const streetPut = new Map<number, number>();
      const folded = new Set<number>();
      for (const s of hand.seats) {
        stacks.set(s.seat_idx, Math.max(0, s.starting_stack_bb));
        streetPut.set(s.seat_idx, 0);
      }
      let curStreet = '';
      let lv = 0;
      let inc = 1;

      for (const st of hand.steps) {
        if (st.step_index >= targetStepIdx) break;
        const act = (st.action || '').toLowerCase();
        if (st.street !== curStreet) {
          curStreet = st.street;
          streetPut.clear();
          for (const s of hand.seats) streetPut.set(s.seat_idx, 0);
          lv = 0;
          inc = 1;
        }
        const seat = st.actor_seat_idx;
        if (seat < 0) continue;
        if (act === 'fold') {
          folded.add(seat);
          continue;
        }
        if (act === 'uncalled_return') {
          const ret = Math.max(0, st.amount_bb || 0);
          stacks.set(seat, (stacks.get(seat) ?? 0) + ret);
          streetPut.set(seat, Math.max(0, (streetPut.get(seat) ?? 0) - ret));
          continue;
        }
        if (act === 'post_ante') {
          const amt = Math.max(0, st.amount_bb || 0);
          stacks.set(seat, Math.max(0, (stacks.get(seat) ?? 0) - amt));
          continue;
        }
        if (
          act === 'post_sb' ||
          act === 'post_bb' ||
          act === 'post_straddle' ||
          act === 'post_dead' ||
          act === 'call' ||
          act === 'bet' ||
          act === 'raise' ||
          act === 'allin' ||
          act === 'all_in'
        ) {
          const prevPut = streetPut.get(seat) ?? 0;
          const nextPut =
            st.total_street_bet_bb > 0
              ? st.total_street_bet_bb
              : prevPut + Math.max(0, st.amount_bb || 0);
          const delta = Math.max(0, nextPut - prevPut);
          stacks.set(seat, Math.max(0, (stacks.get(seat) ?? 0) - delta));
          streetPut.set(seat, nextPut);
          if (nextPut > lv) {
            if (act !== 'post_sb') {
              inc = Math.max(inc, nextPut - lv);
            }
            lv = nextPut;
          }
        }
      }

      selfPutBb = streetPut.get(focusSeat.seat_idx) ?? 0;
      minRaiseBb = Math.max(1, lv + inc);
      const myCap = (stacks.get(focusSeat.seat_idx) ?? 0) + selfPutBb;
      const villCaps: number[] = [];
      for (const s of hand.seats) {
        if (s.seat_idx === focusSeat.seat_idx || folded.has(s.seat_idx)) continue;
        villCaps.push((stacks.get(s.seat_idx) ?? 0) + (streetPut.get(s.seat_idx) ?? 0));
      }
      if (villCaps.length > 0 && myCap > 0) {
        effBb = Math.min(myCap, Math.max(...villCaps));
      }
    }
  }

  return { isRaise, isPotPct, potBb, toCallBb, selfPutBb, minRaiseBb, effBb };
}

/** Reusable model stacked probability bars + Vychitka-canonical 5-bucket sizing table (smallest -> largest) */
function orderDecisionModels(
  decision: BulochkaDecisionDto,
  modelsOrder?: string[]
): BulochkaDecisionDto {
  if (!modelsOrder || modelsOrder.length === 0 || decision.models.length <= 1) {
    return decision;
  }
  const rank = new Map(modelsOrder.map((m, idx) => [m, idx]));
  const sorted = [...decision.models].sort((a, b) => {
    const ra = rank.get(a.model) ?? 999;
    const rb = rank.get(b.model) ?? 999;
    return ra - rb;
  });
  return { ...decision, models: sorted };
}

export const ModelBarsBlock: React.FC<{
  decision: BulochkaDecisionDto;
  sizeLo?: number[];
  sizeHi?: number[];
  hand?: HandDetailResponse;
  heroStepMap?: number[];
  evalSeat?: HandSeatDto | null;
  lang: 'ru' | 'en';
}> = ({ decision, sizeLo = [], sizeHi = [], hand, heroStepMap, evalSeat = null, lang }) => {
  const { tr } = useI18n();
  const consInfo = useMemo(() => computeDecisionConsensus(decision), [decision]);
  const consDisp = useMemo(
    () => bulochkaConsensusDisplay(decision, decision.models_consensus, lang),
    [decision, lang]
  );
  const heroProbs = decision.models.map((m) => modelProbForAction(m, decision.hero_action));
  const minHeroP = heroProbs.length ? Math.round(Math.min(...heroProbs) * 100) : 0;
  const maxHeroP = heroProbs.length ? Math.round(Math.max(...heroProbs) * 100) : 0;
  const consProbs = decision.models.map((m) => modelProbForAction(m, consInfo.primary));
  const minP = consProbs.length ? Math.round(Math.min(...consProbs) * 100) : 0;
  const maxP = consProbs.length ? Math.round(Math.max(...consProbs) * 100) : 0;
  const singleModel = decision.models.length === 1 ? decision.models[0] : null;

  const szCtx = useMemo(
    () => computeDecisionSizingCtx(hand, decision, heroStepMap, evalSeat),
    [hand, decision, heroStepMap, evalSeat]
  );

  // Vychitka-canonical 5 sizing buckets strictly ordered smallest -> largest,
  // showing absolute share (%) across the whole decision (`bins.slice(3, -1)`),
  // skipping bins absorbed into all-in when `allin_eff` is set and adding an `All-in` bottom row.
  const sizingTable = useMemo(() => {
    const n = Math.min(sizeLo.length, sizeHi.length);
    if (n === 0) return null;

    // Show sizing table whenever at least one model actively bets/raises (>=15% or top action) and has raise bins
    const perModelRaiseBins = decision.models.map((m) => extractRaiseBins(m.bins, n));
    const hasBins = perModelRaiseBins.some((r) => r.reduce((a, b) => a + b, 0) > 1e-4);
    if (!hasBins) return null;

    const anyBet = decision.models.some((m) => {
      const top = Math.max(m.fold, m.check, m.call, m.raise, m.allin);
      return m.raise >= 0.15 || (m.raise > 0.05 && m.raise >= top - 1e-6);
    });
    if (!anyBet) return null;

    const toRawBb = (f: number) =>
      szCtx.toCallBb > 1e-6 || (decision.street || '').toLowerCase() === 'preflop'
        ? Math.max(szCtx.minRaiseBb, szCtx.selfPutBb + szCtx.toCallBb + f * (szCtx.potBb + szCtx.toCallBb))
        : f * szCtx.potBb;
    const toBb = (f: number) => Math.min(toRawBb(f), szCtx.effBb);
    const skipAllinEffBin = (midVal: number) =>
      Boolean(decision.allin_eff) &&
      Number.isFinite(szCtx.effBb) &&
      szCtx.potBb > 1e-6 &&
      toRawBb(midVal) >= szCtx.effBb - 1 - 1e-9;

    // Clip groups above effective stack (exact `sizeCols` rule from Vychitka)
    let cutIdx = VY_SIZE_GROUPS.length - 1;
    if (Number.isFinite(szCtx.effBb) && szCtx.potBb > 1e-6) {
      const found = VY_SIZE_GROUPS.findIndex(
        (g) => g.hi === Infinity || toRawBb(g.hi) >= szCtx.effBb - 1e-9
      );
      if (found >= 0) cutIdx = found;
    }

    const cols = VY_SIZE_GROUPS.slice(0, cutIdx + 1).map((g, j) => ({
      ...g,
      hi: j === cutIdx && cutIdx < VY_SIZE_GROUPS.length - 1 ? Infinity : g.hi,
      clipped: j === cutIdx && cutIdx < VY_SIZE_GROUPS.length - 1,
    }));

    const mids: number[] = new Array(n);
    for (let i = 0; i < n; i++) {
      mids[i] = Math.sqrt(Math.max(sizeLo[i], 1e-3) * Math.max(sizeHi[i], 1e-3));
    }

    // Absolute share (%) across the whole decision (`sizeBucketsAbs` parity)
    const modelBuckets: number[][] = perModelRaiseBins.map((r) =>
      cols.map((col) => {
        let sum = 0;
        for (let i = 0; i < r.length; i++) {
          const midVal = mids[i];
          if (midVal >= col.lo && midVal < col.hi) {
            if (skipAllinEffBin(midVal)) continue;
            sum += r[i];
          }
        }
        return sum * 100;
      })
    );

    const showAllin = decision.models.some((m) => (m.allin || 0) >= 0.005);
    const allinVals = decision.models.map((m) => (m.allin || 0) * 100);
    const perModelAllRows: number[][] = decision.models.map((_, mi) =>
      showAllin ? [...modelBuckets[mi], allinVals[mi]] : modelBuckets[mi]
    );

    const modelPeakIdx = perModelAllRows.map((vals) => {
      let bestIdx = -1;
      let bestVal = 0;
      vals.forEach((v, idx) => {
        if (v > bestVal) {
          bestVal = v;
          bestIdx = idx;
        }
      });
      return bestVal >= 0.5 ? bestIdx : -1;
    });

    const showBb = !szCtx.isPotPct && szCtx.potBb > 1e-6;
    const rows = cols.map((col, j) => {
      const name =
        lang === 'en' ? col.en : szCtx.isRaise ? col.ruRaise : col.ruBet;
      let rangeLabel: string;
      if (!showBb) {
        const loPct = Math.round(col.lo * 100);
        const topFrac = col.clipped && szCtx.potBb > 1e-6 ? szCtx.effBb / szCtx.potBb : col.hi;
        const hiPct = Number.isFinite(topFrac) ? Math.round(topFrac * 100) : Infinity;
        rangeLabel =
          col.hi === Infinity && !col.clipped
            ? tr(`от ${loPct}%`, `${loPct}%+`)
            : col.lo === 0
              ? tr(`до ${hiPct}%`, `≤${hiPct}%`)
              : loPct === hiPct
                ? `${loPct}%`
                : `${loPct}–${hiPct}%`;
      } else {
        const a = fmtBbCompact(toBb(col.lo));
        const b = col.clipped
          ? fmtBbCompact(szCtx.effBb)
          : Number.isFinite(col.hi)
            ? fmtBbCompact(toBb(col.hi))
            : '∞';
        rangeLabel =
          col.hi === Infinity && !col.clipped
            ? tr(`от ${a} bb`, `${a} bb+`)
            : col.lo === 0
              ? tr(`до ${b} bb`, `≤${b} bb`)
              : a === b
                ? `${a} bb`
                : `${a}–${b} bb`;
      }
      return {
        idx: j,
        name,
        rangeLabel,
        vals: modelBuckets.map((bk) => bk[j]),
        isPeak: modelPeakIdx.map((pIdx) => pIdx === j),
      };
    });

    const aiRow = showAllin
      ? {
          name: tr('Олл-ин', 'All-in'),
          sub:
            Number.isFinite(szCtx.effBb) && szCtx.effBb > 0
              ? !showBb && szCtx.potBb > 1e-6
                ? `${Math.round((szCtx.effBb / szCtx.potBb) * 100)}%`
                : `${fmtBbCompact(szCtx.effBb)} bb`
              : '',
          vals: allinVals,
          isPeak: modelPeakIdx.map((pIdx) => pIdx === cols.length),
        }
      : null;

    const title = szCtx.isRaise
      ? tr('Рейзы по размеру', 'Raise sizing')
      : szCtx.isPotPct
        ? tr('Ставки по размеру, % банка', 'Bet sizing, % of pot')
        : tr('Ставки по размеру', 'Bet sizing');

    return { title, rows, aiRow };
  }, [decision.models, decision.street, decision.allin_eff, sizeLo, sizeHi, szCtx, lang, tr]);

  const segmentsFor = (m: BulochkaModelVoteDto) => [
    { key: 'fold', label: tr('Пас', 'Fold'), pct: m.fold * 100 },
    { key: 'check', label: tr('Чек', 'Check'), pct: m.check * 100 },
    { key: 'call', label: tr('Колл', 'Call'), pct: m.call * 100 },
    { key: 'raise', label: tr('Ставка', 'Raise'), pct: m.raise * 100 },
    { key: 'allin', label: tr('Олл-ин', 'All-in'), pct: m.allin * 100 },
  ];

  return (
    <div style={{ display: 'grid', gap: 9 }}>
      <div className="bul-verdict">
        <div>
          <span className="faint">{tr('Ты:', 'You:')} </span>
          <b>{bulochkaContextualActionLabel(decision.hero_action, decision.to_call_bb, lang)}</b>
          {singleModel ? (
            <>
              <span className="faint">
                {' '}· {lang === 'en' ? `Model ${singleModel.model} prefers` : `Модель ${singleModel.model} за`}{' '}
              </span>
              <b style={{ color: 'var(--accent)' }}>{consDisp.label}</b>{' '}
              <span className="dim">({maxP}%)</span>
            </>
          ) : consDisp.isSplit && consDisp.topPair ? (
            <>
              <span className="faint"> · {tr('Модели:', 'Models:')} </span>
              <b style={{ color: 'var(--accent)' }}>{consDisp.label}</b>{' '}
              <span className="dim">
                ({tr('твой', 'yours')}{' '}
                {minHeroP === maxHeroP ? `${maxHeroP}%` : `${minHeroP}–${maxHeroP}%`})
              </span>
            </>
          ) : (
            <>
              <span className="faint"> · {tr('Модели за', 'Models prefer')} </span>
              <b style={{ color: 'var(--accent)' }}>{consDisp.label}</b>{' '}
              <span className="dim">
                ({minP === maxP ? `${maxP}%` : `${minP}–${maxP}%`})
              </span>
            </>
          )}
        </div>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
          {decision.topic ? <span className="pd-badge">{decision.topic}</span> : null}
          <span className={`bul-zone-pill ${zoneCssClass(decision.zone)}`}>
            {decision.zone === 'ok' ? tr('В линии', 'In line') : decision.zone}
          </span>
        </div>
      </div>

      <div className="bul-models-grid">
        {decision.models.map((m) => {
          const segs = segmentsFor(m).filter((s) => s.pct >= 0.5);
          const tip = segs.map((s) => `${s.label}: ${Math.round(s.pct)}%`).join(' · ');
          return (
            <div key={m.model} className="bul-model-row" title={tip}>
              <span className="bul-model-name">{m.model}</span>
              <div className="bul-stacked-bar">
                {segs.map((s) => (
                  <div
                    key={s.key}
                    className={`bul-seg ${s.key}`}
                    style={{ width: `${s.pct}%` }}
                  >
                    {s.pct >= 13 ? `${Math.round(s.pct)}%` : ''}
                  </div>
                ))}
              </div>
            </div>
          );
        })}
      </div>

      <div className="bul-legend">
        <span className="bul-legend-item">
          <i className="bul-legend-swatch" style={{ background: 'var(--a-fold)' }} />
          {tr('Пас', 'Fold')}
        </span>
        <span className="bul-legend-item">
          <i className="bul-legend-swatch" style={{ background: 'var(--a-check)' }} />
          {tr('Чек', 'Check')}
        </span>
        <span className="bul-legend-item">
          <i className="bul-legend-swatch" style={{ background: 'var(--a-call)' }} />
          {tr('Колл', 'Call')}
        </span>
        <span className="bul-legend-item">
          <i className="bul-legend-swatch" style={{ background: 'var(--a-raise)' }} />
          {tr('Бет/Рейз', 'Bet/Raise')}
        </span>
        <span className="bul-legend-item">
          <i className="bul-legend-swatch" style={{ background: 'var(--a-allin)' }} />
          {tr('Олл-ин', 'All-in')}
        </span>
      </div>

      {sizingTable && sizingTable.rows.length > 0 ? (
        <div className="bul-szt-wrap">
          <div className="bul-szt-title">{sizingTable.title}</div>
          <table className="bul-szt-table">
            <thead>
              <tr>
                <th>{tr('Сайзинг', 'Size')}</th>
                {decision.models.map((m) => (
                  <th key={m.model}>{m.model}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {sizingTable.rows.map((row) => (
                <tr key={row.idx}>
                  <td>
                    <span className="bul-szt-name">{row.name}</span>
                    <span className="bul-szt-range">{row.rangeLabel}</span>
                  </td>
                  {row.vals.map((v, mi) => (
                    <td key={mi} className={row.isPeak[mi] ? 'bul-szt-cell-peak' : undefined}>
                      {v >= 0.5 ? `${Math.round(v)}%` : '·'}
                    </td>
                  ))}
                </tr>
              ))}
              {sizingTable.aiRow ? (
                <tr className="bul-szt-ai-row">
                  <td>
                    <span className="bul-szt-ai-name">{sizingTable.aiRow.name}</span>
                    {sizingTable.aiRow.sub ? (
                      <span className="bul-szt-range">{sizingTable.aiRow.sub}</span>
                    ) : null}
                  </td>
                  {sizingTable.aiRow.vals.map((v, mi) => (
                    <td key={mi} className={sizingTable.aiRow?.isPeak[mi] ? 'bul-szt-cell-peak-ai' : undefined}>
                      {v >= 0.5 ? `${Math.round(v)}%` : '·'}
                    </td>
                  ))}
                </tr>
              ) : null}
            </tbody>
          </table>
        </div>
      ) : decision.models.some((m) => m.raise_size_pot != null && m.raise > 0.1) ? (
        <div className="faint" style={{ fontSize: 11.5 }}>
          {tr('Типовой сайзинг моделей:', 'Typical model sizing:')}{' '}
          {decision.models
            .filter((m) => m.raise_size_pot != null)
            .map((m) => `${m.model} ${Math.round((m.raise_size_pot ?? 0) * 100)}%`)
            .join(' · ')}
        </div>
      ) : null}
    </div>
  );
};

const SAMPLE_SHOWCASE_DECISION: BulochkaDecisionDto = {
  street: 'flop',
  pot_bb: 6.5,
  to_call_bb: 0,
  hero_action: 'check',
  models_consensus: 'raise',
  zone: '<10%',
  hero_dec_index: 1,
  hero_action_prob_avg: 0.06,
  topic: 'RvBB',
  decision: 'cbet_ip',
  tournament_type: 'mtt',
  bounty: false,
  models: [
    { model: 'Glum', fold: 0, check: 0.05, call: 0, raise: 0.95, allin: 0, raise_size_pot: 0.33, bins: null },
    { model: 'Arkadij-2y', fold: 0, check: 0.07, call: 0, raise: 0.93, allin: 0, raise_size_pot: 0.33, bins: null },
    { model: 'TylerRM', fold: 0, check: 0.06, call: 0, raise: 0.94, allin: 0, raise_size_pot: 0.33, bins: null },
  ],
};

interface BulochkaHandPanelProps {
  hand: HandDetailResponse;
  dbPath?: string | null;
  cabinetHandId?: string | null;
  studyEvalKey?: string | null;
  targetPlayerId?: number | null;
  aliasId?: number | null;
  currentStepIdx: number;
  onSelectStep?: (stepIdx: number) => void;
  bulochkaStatus: BulochkaStatusDto | null;
  onBulochkaChanged?: () => void;
  onMarkMetaChanged?: (
    handUid: number,
    patch: { reviewed?: boolean; starred?: boolean },
    cabinetHandId?: string | null,
    studyEvalKey?: string | null
  ) => void;
  onOpenVychitka?: () => void;
  onHandStateLoaded?: (state: BulochkaHandStateResponse | null) => void;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

function decisionStreetRank(street: string): number {
  switch ((street || '').toLowerCase()) {
    case 'preflop':
      return 0;
    case 'flop':
      return 1;
    case 'turn':
      return 2;
    case 'river':
      return 3;
    default:
      return 4;
  }
}

function decisionZoneRank(zone: string): number {
  if (zone === '<10%') return 0;
  if (zone === '10-20%') return 1;
  return 2;
}

function normalizeEvalPayload(evalData: BulochkaEvalPayload | null): BulochkaEvalPayload | null {
  if (!evalData) return null;
  const deduped: BulochkaDecisionDto[] = [];
  for (const d of evalData.decisions) {
    const idx = deduped.findIndex((c) => {
      if (c.hero_dec_index != null && d.hero_dec_index != null) {
        return c.hero_dec_index === d.hero_dec_index;
      }
      return (
        c.street.toLowerCase() === d.street.toLowerCase() &&
        c.hero_action.toLowerCase() === d.hero_action.toLowerCase() &&
        Math.abs((c.pot_bb || 0) - (d.pot_bb || 0)) < 0.15 &&
        Math.abs((c.to_call_bb || 0) - (d.to_call_bb || 0)) < 0.15
      );
    });
    if (idx >= 0) {
      const cur = deduped[idx];
      if (
        decisionZoneRank(d.zone) < decisionZoneRank(cur.zone) ||
        (decisionZoneRank(d.zone) === decisionZoneRank(cur.zone) && Boolean(d.topic) && !cur.topic)
      ) {
        deduped[idx] = d;
      }
    } else {
      deduped.push(d);
    }
  }
  deduped.sort((a, b) => {
    if (a.hero_dec_index != null && b.hero_dec_index != null) {
      return a.hero_dec_index - b.hero_dec_index;
    }
    const sDiff = decisionStreetRank(a.street) - decisionStreetRank(b.street);
    if (sDiff !== 0) return sDiff;
    const pDiff = (a.pot_bb || 0) - (b.pot_bb || 0);
    if (Math.abs(pDiff) > 1e-4) return pDiff;
    return (a.to_call_bb || 0) - (b.to_call_bb || 0);
  });
  return { ...evalData, decisions: deduped };
}

export const BulochkaHandPanel: React.FC<BulochkaHandPanelProps> = ({
  hand,
  dbPath = null,
  cabinetHandId = null,
  studyEvalKey = null,
  targetPlayerId,
  aliasId,
  currentStepIdx,
  onSelectStep,
  bulochkaStatus,
  onBulochkaChanged,
  onMarkMetaChanged,
  onOpenVychitka,
  onHandStateLoaded,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const instanceId = useId();
  const [handState, setHandState] = useState<BulochkaHandStateResponse | null>(null);
  const [loadingState, setLoadingState] = useState(false);
  const [stateLoadError, setStateLoadError] = useState(false);
  const [evaluating, setEvaluating] = useState(false);
  const [selectedDecIdx, setSelectedDecIdx] = useState<number>(0);
  const [fontPx, setFontPx] = useBulochkaAskFontPx();
  const [expandedAskOpen, setExpandedAskOpen] = useState(false);

  // Ask Bulochka state
  const [askModel, setAskModel] = useState<string>(() =>
    normalizeBulochkaAskModel(bulochkaStatus?.ask_model)
  );
  const [question, setQuestion] = useState('');
  const [followupText, setFollowupText] = useState('');
  const [asking, setAsking] = useState(false);

  // Inline connect state (used in disconnected native showcase)
  const [inlineKey, setInlineKey] = useState('');
  const [connecting, setConnecting] = useState(false);
  const [startingBrowser, setStartingBrowser] = useState(false);

  const pollTimerRef = useRef<number | null>(null);
  const browserPollRef = useRef<number | null>(null);
  const activeHandUidRef = useRef<number>(hand.hand_uid);
  activeHandUidRef.current = hand.hand_uid;
  const evalReqRef = useRef<number>(0);
  const askReqRef = useRef<number>(0);
  const onHandStateLoadedRef = useRef(onHandStateLoaded);
  onHandStateLoadedRef.current = onHandStateLoaded;
  const activeTargetKeyRef = useRef<string>('');

  useEffect(() => {
    evalReqRef.current += 1;
    askReqRef.current += 1;
    setEvaluating(false);
    setAsking(false);
    setHandState(null);
    setStateLoadError(false);
    setSelectedDecIdx(0);
    onHandStateLoadedRef.current?.(null);
  }, [hand.hand_uid, hand.db_uuid, cabinetHandId, studyEvalKey, targetPlayerId, aliasId, dbPath]);

  useEffect(() => {
    return () => {
      if (browserPollRef.current != null) {
        window.clearInterval(browserPollRef.current);
        browserPollRef.current = null;
      }
    };
  }, []);

  useEffect(() => {
    if (bulochkaStatus?.ask_model) {
      setAskModel(normalizeBulochkaAskModel(bulochkaStatus.ask_model));
    }
  }, [bulochkaStatus?.ask_model]);

  const focusSeat = useMemo(
    () =>
      hand.seats.find((s) => s.is_target) ??
      hand.seats.find((s) => s.is_hero) ??
      hand.seats.find((s) => s.hole_cards.length >= 2) ??
      null,
    [hand.seats]
  );
  const evalHeroNick = handState?.eval?.hero ?? null;
  const exactEvalSeat = useMemo(
    () => findExactEvalSeat(hand, evalHeroNick),
    [hand, evalHeroNick]
  );
  const evalSeat = exactEvalSeat ?? focusSeat;
  const heroStepMap = useMemo(
    () => buildHeroDecisionStepMap(hand, evalSeat),
    [hand, evalSeat]
  );

  const boundDbUuid = hand.db_uuid?.trim() || handState?.db_uuid?.trim() || null;
  const isLocalHand = !(cabinetHandId?.trim()) && !(studyEvalKey?.trim());

  const loadHandState = useCallback(
    async (signal?: AbortSignal, silent = false) => {
      const cabId = cabinetHandId?.trim() || null;
      const studyKey = studyEvalKey?.trim() || null;
      if (!silent) {
        setLoadingState(true);
        setStateLoadError(false);
      }
      try {
        const res = cabId
          ? await api.bulochkaCabinetHandState(cabId, signal)
          : studyKey
            ? await api.bulochkaStudyHandState(studyKey, signal)
            : await api.bulochkaHandState(hand.hand_uid, targetPlayerId, signal, aliasId, hand.db_uuid ?? null);
        if (signal?.aborted) return;
        const normalizedEval = normalizeEvalPayload(res.eval);
        const normalizedRes = { ...res, eval: normalizedEval };
        setStateLoadError(false);
        setHandState(normalizedRes);
        onHandStateLoaded?.(normalizedRes);
        if (normalizedEval && normalizedEval.decisions.length > 0) {
          const worstIdx = normalizedEval.decisions.findIndex((d) => d.zone === '<10%');
          const warnIdx = normalizedEval.decisions.findIndex((d) => d.zone === '10-20%');
          setSelectedDecIdx(worstIdx >= 0 ? worstIdx : warnIdx >= 0 ? warnIdx : 0);
        } else {
          setSelectedDecIdx(0);
        }
      } catch {
        if (!signal?.aborted) {
          setStateLoadError(true);
          if (!silent) {
            setHandState(null);
            onHandStateLoaded?.(null);
          }
        }
      } finally {
        if (!signal?.aborted && !silent) setLoadingState(false);
      }
    },
    [hand.hand_uid, hand.db_uuid, cabinetHandId, studyEvalKey, targetPlayerId, aliasId, onHandStateLoaded]
  );

  const handTarget = useMemo<ActiveBulochkaHandTarget>(() => {
    const cabId = cabinetHandId?.trim() || null;
    const studyKey = studyEvalKey?.trim() || null;
    const src: 'local' | 'cabinet' | 'study' = cabId ? 'cabinet' : studyKey ? 'study' : 'local';
    const dec = handState?.eval?.decisions[selectedDecIdx] ?? handState?.eval?.decisions[0] ?? null;
    return {
      src,
      dbPath: dbPath ?? null,
      dbUuid: boundDbUuid,
      handUid: hand.hand_uid,
      targetPlayerId: targetPlayerId ?? null,
      aliasId: aliasId ?? null,
      cabinetHandId: cabId,
      studyEvalKey: studyKey,
      focusDecIndex: dec?.hero_dec_index ?? null,
      summary: {
        room: hand.room,
        tournamentTitle: hand.tournament_title ?? null,
        roomHandId: hand.room_hand_id ?? null,
        heroName: focusSeat?.player_name ?? null,
        position: focusSeat?.position ?? null,
        holeCards: focusSeat?.hole_cards ?? null,
        boardCards: hand.boards[0] ?? null,
      },
    };
  }, [
    dbPath,
    boundDbUuid,
    hand.hand_uid,
    hand.room,
    hand.tournament_title,
    hand.room_hand_id,
    hand.boards,
    focusSeat,
    targetPlayerId,
    aliasId,
    cabinetHandId,
    studyEvalKey,
    handState?.eval?.decisions,
    selectedDecIdx,
  ]);
  const handTargetKey = useMemo(() => bulochkaHandTargetKey(handTarget), [handTarget]);
  activeTargetKeyRef.current = handTargetKey;

  useEffect(() => {
    broadcastActiveBulochkaHand(handTarget);
  }, [handTarget]);

  useEffect(() => {
    return subscribeBulochkaAskSync((ev) => {
      if (
        ev.type === 'ask-updated' &&
        handTargetKey &&
        ev.handKey === handTargetKey &&
        ev.sourceId !== instanceId
      ) {
        void loadHandState(undefined, true);
      }
    });
  }, [handTargetKey, instanceId, loadHandState]);

  useEffect(() => {
    if (!expandedAskOpen) return;
    return registerEscapeHandler(() => setExpandedAskOpen(false));
  }, [expandedAskOpen]);

  useEffect(() => {
    const ac = new AbortController();
    void loadHandState(ac.signal);
    return () => ac.abort();
  }, [loadHandState]);

  // Sync highlighted decision when user steps through the table replayer
  useEffect(() => {
    const decs = handState?.eval?.decisions;
    if (!decs || decs.length <= 1) return;
    const decOrderIdx = heroStepMap.indexOf(currentStepIdx);
    if (decOrderIdx < 0) return;
    const matched = decs.findIndex((d) => d.hero_dec_index === decOrderIdx);
    if (matched >= 0) {
      setSelectedDecIdx(matched);
    }
  }, [currentStepIdx, heroStepMap, handState?.eval?.decisions]);

  // Poll any running Ask Bulochka record until done/error
  const runningAskIds = useMemo(
    () => (handState?.asks ?? []).filter((a) => a.status === 'running').map((a) => a.ask_id),
    [handState?.asks]
  );
  const runningAskKey = runningAskIds.join(',');

  useEffect(() => {
    if (!runningAskKey) return;
    let cancelled = false;
    const curKey = handTargetKey;
    const tick = async () => {
      for (const id of runningAskKey.split(',')) {
        try {
          const updated = await api.bulochkaGetAsk(id);
          if (cancelled) return;
          if (activeTargetKeyRef.current === curKey) {
            setHandState((prev) =>
              prev
                ? {
                    ...prev,
                    asks: prev.asks.map((a) => (a.ask_id === updated.ask_id ? updated : a)),
                  }
                : prev
            );
          }
          if (updated.status !== 'running') {
            broadcastBulochkaAskUpdated(curKey, instanceId);
            onBulochkaChanged?.();
          }
        } catch {
          // retry next tick
        }
      }
      if (!cancelled) {
        pollTimerRef.current = window.setTimeout(() => void tick(), 2500);
      }
    };
    pollTimerRef.current = window.setTimeout(() => void tick(), 2000);
    return () => {
      cancelled = true;
      if (pollTimerRef.current != null) window.clearTimeout(pollTimerRef.current);
    };
  }, [runningAskKey, handTargetKey, instanceId, onBulochkaChanged]);

  const handleConnectInline = async () => {
    const k = inlineKey.trim();
    if (!k) return;
    setConnecting(true);
    try {
      await api.bulochkaConnect({ api_key: k });
      setInlineKey('');
      onBulochkaChanged?.();
      onNotify?.('good', tr('Bulochka.gg подключена!', 'Bulochka.gg connected!'));
    } catch (err: unknown) {
      onNotify?.('bad', err instanceof Error ? err.message : tr('Не удалось подключить ключ', 'Failed to connect key'));
    } finally {
      setConnecting(false);
    }
  };

  const handleStartBrowserConnect = async () => {
    setStartingBrowser(true);
    try {
      const res = await api.bulochkaStartBrowserConnect();
      const url = res.auth_url || res.open_url;
      if (url) window.open(url, '_blank', 'noopener');
      onNotify?.(
        'info',
        tr(
          'Открыли bulochka.gg — войдите по коду на почту, и ключ привяжется автоматически.',
          'Opened bulochka.gg — sign in with your email code and your key will link automatically.'
        )
      );
      // Light check after user completes browser step
      if (browserPollRef.current != null) {
        window.clearInterval(browserPollRef.current);
      }
      let tries = 0;
      let pollBusy = false;
      browserPollRef.current = window.setInterval(async () => {
        if (pollBusy) return;
        pollBusy = true;
        tries += 1;
        if (tries > 45) {
          if (browserPollRef.current != null) {
            window.clearInterval(browserPollRef.current);
            browserPollRef.current = null;
          }
          pollBusy = false;
          return;
        }
        try {
          const st = await api.bulochkaStatus(true);
          if (st.connected) {
            if (browserPollRef.current != null) {
              window.clearInterval(browserPollRef.current);
              browserPollRef.current = null;
            }
            onBulochkaChanged?.();
            onNotify?.('good', tr('Bulochka.gg успешно подключена!', 'Bulochka.gg connected!'));
          }
        } catch {
          // ignore
        } finally {
          pollBusy = false;
        }
      }, 2500);
    } catch (err: unknown) {
      onNotify?.('bad', err instanceof Error ? err.message : tr('Не удалось открыть вход', 'Failed to open sign-in'));
    } finally {
      setStartingBrowser(false);
    }
  };

  const handleHidePromo = async () => {
    try {
      await api.bulochkaPreferences({ show_promo_without_key: false });
      onBulochkaChanged?.();
      onNotify?.(
        'info',
        tr('Кнопка Bulochka.gg скрыта (можно вернуть в Настройках)', 'Bulochka.gg button hidden (re-enable in Settings)')
      );
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось сохранить настройку скрытия промо', 'Failed to save promo preference')
      );
    }
  };

  const handleEvaluate = async (force = false) => {
    if (cabinetHandId?.trim() || studyEvalKey?.trim()) return;
    const reqUid = hand.hand_uid;
    const reqToken = ++evalReqRef.current;
    setEvaluating(true);
    try {
      const res = await api.bulochkaEvaluateHand(reqUid, {
        target_player_id: targetPlayerId,
        alias_id: aliasId,
        force,
      });
      if (evalReqRef.current !== reqToken || activeHandUidRef.current !== reqUid) return;
      const normalizedEval = normalizeEvalPayload(res.eval) ?? res.eval;
      setHandState((prev) =>
        prev
          ? { ...prev, eval: normalizedEval }
          : {
              hand_uid: reqUid,
              eligibility: {
                is_mtt_nlh: true,
                is_supported_nlh: true,
                game_format: normalizedEval.game_format ?? null,
                has_hero_cards: true,
                has_hero_decisions: true,
                hero_player_id: targetPlayerId ?? null,
                hero_nick: focusSeat?.player_name ?? null,
                age_minutes: 999,
                min_age_minutes: 120,
                too_fresh_rta: false,
                can_evaluate: true,
                can_ask: true,
                reason: null,
              },
              eval: normalizedEval,
              eval_meta: null,
              asks: [],
            }
      );
      const worstIdx = normalizedEval.decisions.findIndex((d) => d.zone === '<10%');
      const warnIdx = normalizedEval.decisions.findIndex((d) => d.zone === '10-20%');
      setSelectedDecIdx(worstIdx >= 0 ? worstIdx : warnIdx >= 0 ? warnIdx : 0);
      onBulochkaChanged?.();
      if (!res.cached_locally) {
        onNotify?.(
          'good',
          tr(
            `Разбор моделей готов${res.charged > 0 ? ` (−${res.charged} разд.)` : ''}`,
            `Model evaluation ready${res.charged > 0 ? ` (−${res.charged} hands)` : ''}`
          )
        );
      }
    } catch (err: unknown) {
      if (evalReqRef.current === reqToken && activeHandUidRef.current === reqUid) {
        onNotify?.('bad', err instanceof Error ? err.message : tr('Ошибка разбора моделей', 'Model evaluation failed'));
      }
    } finally {
      if (evalReqRef.current === reqToken) {
        setEvaluating(false);
      }
    }
  };

  const handleAsk = async (threadId?: string | null, customText?: string) => {
    const rawSubmitted = customText ?? (threadId ? followupText : question);
    const stateSubmitted = threadId ? followupText : question;
    const q = rawSubmitted.trim();
    if (threadId && !q) return;
    const cabId = cabinetHandId?.trim() || null;
    const studyKey = studyEvalKey?.trim() || null;
    if (!cabId && !studyKey && (!boundDbUuid || stateLoadError)) {
      onNotify?.(
        'bad',
        tr(
          'База раздачи изменилась или состояние не загружено — откройте раздачу заново',
          'Hand database changed or state failed to load — reopen this hand'
        )
      );
      return;
    }
    const reqUid = hand.hand_uid;
    const curKey = handTargetKey;
    const reqToken = ++askReqRef.current;
    setAsking(true);
    try {
      const activeDec = handState?.eval?.decisions[selectedDecIdx];
      const rec = cabId
        ? await api.bulochkaCabinetHandAsk(cabId, {
            question: q || null,
            model: askModel,
            effort: bulochkaStatus?.ask_effort || 'high',
            lang,
            thread_id: threadId ?? null,
            focus_dec_index: activeDec?.hero_dec_index ?? null,
          })
        : studyKey
          ? await api.bulochkaStudyHandAsk(studyKey, {
              question: q || null,
              model: askModel,
              effort: bulochkaStatus?.ask_effort || 'high',
              lang,
              thread_id: threadId ?? null,
              focus_dec_index: activeDec?.hero_dec_index ?? null,
            })
          : await api.bulochkaAskHand(reqUid, {
              target_player_id: targetPlayerId,
              alias_id: aliasId,
              expected_db_uuid: boundDbUuid,
              question: q || null,
              model: askModel,
              effort: bulochkaStatus?.ask_effort || 'high',
              lang,
              thread_id: threadId ?? null,
              focus_dec_index: activeDec?.hero_dec_index ?? null,
            });
      broadcastBulochkaAskUpdated(curKey, instanceId);
      if (askReqRef.current !== reqToken || activeHandUidRef.current !== reqUid || activeTargetKeyRef.current !== curKey) return;
      setHandState((prev) =>
        prev ? { ...prev, asks: [...prev.asks, rec] } : prev
      );
      if (threadId) {
        setFollowupText((prev) =>
          prev === rawSubmitted || prev === stateSubmitted ? '' : prev
        );
      } else {
        setQuestion((prev) =>
          prev === rawSubmitted || prev === stateSubmitted ? '' : prev
        );
      }
      onNotify?.('info', tr('Вопрос отправлен Булочке — ответ придёт сюда автоматически', 'Sent to Bulochka — answer will appear here'));
    } catch (err: unknown) {
      if (askReqRef.current === reqToken && activeHandUidRef.current === reqUid && activeTargetKeyRef.current === curKey) {
        onNotify?.('bad', err instanceof Error ? err.message : tr('Не удалось спросить Булочку', 'Failed to ask Bulochka'));
      }
    } finally {
      if (askReqRef.current === reqToken && activeTargetKeyRef.current === curKey) {
        setAsking(false);
      }
    }
  };

  const handleMarkMeta = async (patch: { reviewed?: boolean; starred?: boolean }) => {
    const cabId = cabinetHandId?.trim() || null;
    const studyKey = studyEvalKey?.trim() || null;
    try {
      await api.bulochkaVychitkaMark(
        cabId
          ? { cabinet_hand_id: cabId, ...patch }
          : studyKey
            ? { study_eval_key: studyKey, ...patch }
            : {
                hand_uid: hand.hand_uid,
                hero_player_id: handState?.eligibility.hero_player_id ?? targetPlayerId ?? null,
                ...patch,
              }
      );
      setHandState((prev) =>
        prev && prev.eval_meta
          ? {
              ...prev,
              eval_meta: {
                ...prev.eval_meta,
                reviewed: patch.reviewed ?? prev.eval_meta.reviewed,
                starred: patch.starred ?? prev.eval_meta.starred,
              },
            }
          : prev
      );
      onMarkMetaChanged?.(hand.hand_uid, patch, cabId, studyKey);
    } catch (err: unknown) {
      onNotify?.(
        'bad',
        err instanceof Error
          ? err.message
          : tr('Не удалось сохранить статус раздачи', 'Failed to save hand status')
      );
    }
  };

  const connected = Boolean(bulochkaStatus?.connected);
  const acc = bulochkaStatus?.account ?? null;
  const trial = acc?.trial ?? null;
  const evalData: BulochkaEvalPayload | null = handState?.eval ?? null;
  const elig = handState?.eligibility ?? null;
  const asks: BulochkaHandAskRecord[] = handState?.asks ?? [];
  const lastThreadId = asks.length > 0 ? asks[asks.length - 1].thread_id : '';
  const activeDecision = evalData?.decisions[selectedDecIdx] ?? evalData?.decisions[0] ?? null;
  const orderedDecision = useMemo(
    () => (activeDecision ? orderDecisionModels(activeDecision, evalData?.models_order) : null),
    [activeDecision, evalData?.models_order]
  );
  const evalGameFormat = (
    evalData?.game_format ||
    activeDecision?.tournament_type ||
    elig?.game_format ||
    ''
  ).toLowerCase();
  const isCashEval = evalGameFormat === 'cash' || evalGameFormat === 'cash_hu';
  const cashBadgeLabel = isCashEval
    ? `${evalGameFormat === 'cash_hu' ? tr('Кэш HU', 'Cash HU') : tr('Кэш', 'Cash')}${evalData?.stakes ? ` ${evalData.stakes}` : ''}`
    : '';
  const evalHeroNeedle = (evalData?.hero || '').trim().toLowerCase();
  const focusNickNeedle = (focusSeat?.player_name || '').trim().toLowerCase();
  const isHeroAliasHit =
    exactEvalSeat == null &&
    (aliasId != null ||
      Boolean(focusSeat?.is_hero) ||
      focusNickNeedle === 'hero');
  const perspectiveMismatch = Boolean(
    evalHeroNeedle &&
      focusSeat &&
      ((exactEvalSeat != null && exactEvalSeat.seat_idx !== focusSeat.seat_idx) ||
        (exactEvalSeat == null &&
          focusNickNeedle &&
          focusNickNeedle !== evalHeroNeedle &&
          !isHeroAliasHit))
  );
  const evalHeroLabel = exactEvalSeat
    ? exactEvalSeat.position
      ? `${exactEvalSeat.player_name} (${formatPositionLabel(exactEvalSeat.position)})`
      : exactEvalSeat.player_name
    : evalData?.hero || '';
  const focusHeroLabel = focusSeat
    ? focusSeat.position
      ? `${focusSeat.player_name} (${formatPositionLabel(focusSeat.position)})`
      : focusSeat.player_name
    : '';

  // Disconnected & no local cached eval/asks -> tasteful native showcase
  if (!connected && !evalData && asks.length === 0) {
    return (
      <div className="bul-panel">
        <div className="bul-card gold">
          <div className="bul-card-head">
            <span className="bul-brand-pill">
              <Sparkles size={11} />
              Bulochka.gg
            </span>
            <span className="pd-badge">{tr('Пример разбора', 'Sample preview')}</span>
          </div>
          <div style={{ fontSize: 13, fontWeight: 700, lineHeight: 1.35 }}>
            {tr(
              'Сверьте ход с моделями (MTT и без-анте кеш 2–6max) и спросите Булочку',
              'Compare your line against models (MTT & no-ante cash 2–6max) & ask Bulochka'
            )}
          </div>
          <div className="dim" style={{ fontSize: 12, lineHeight: 1.45 }}>
            {tr(
              'Все модели работают на серверах bulochka.gg через ваш API-ключ. Вход по коду на почту — без Google OAuth и привязки карты.',
              'Models run on bulochka.gg servers via your API key. Sign in with an email code — no Google OAuth or card required.'
            )}
          </div>

          {/* Live visual sample of 3-model bars */}
          <ModelBarsBlock decision={SAMPLE_SHOWCASE_DECISION} lang={lang} />

          <div className="bul-ask-item" style={{ marginTop: 2 }}>
            <div className="faint" style={{ fontSize: 10.5, fontWeight: 650 }}>
              {tr('Пример ответа Булочки · Gemini 4 Neon', 'Sample Bulochka note · Gemini 4 Neon')}
            </div>
            <BulochkaMarkdown
              text={tr(
                'На **A♣ 7♦ 2♠** у BTN сильный перевес по натсам: чек с топ-парой упускает вэлью и даёт BB бесплатную реализацию. **Контбет 33%** — базовая линия всех трёх моделей.',
                'On **A♣ 7♦ 2♠** BTN holds a clear nut advantage: checking top pair gives BB free equity realization. **33% c-bet** is the baseline line across all 3 models.'
              )}
            />
          </div>

          <div className="bul-reward-box">
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 700, color: 'var(--accent)' }}>
              <Gift size={13} />
              {tr('Бесплатный триал для Bulochka-h5', 'Free Trial for Bulochka-h5')}
            </div>
            <div className="dim">
              {tr(
                'Сразу: 10 000 раздач на 30 дней в едином счёте с bulochka.gg (Вычитка ×1, точечный разбор ×20). Потратьте 5 000 раздач — и автоматически откроются +5 кредитов Булочки на любые модели.',
                'Instant: 10,000 hands for 30 days in your unified bulochka.gg account (Vychitka ×1, single-hand eval ×20). Spend 5,000 hands to unlock +5 Bulochka credits for any model.'
              )}
            </div>
          </div>

          <div style={{ display: 'grid', gap: 7 }}>
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={startingBrowser}
              onClick={() => void handleStartBrowserConnect()}
              style={{ width: '100%', justifyContent: 'center' }}
            >
              <ExternalLink size={13} />
              {startingBrowser
                ? tr('Открываем bulochka.gg…', 'Opening bulochka.gg…')
                : tr('Подключить Bulochka.gg (1 клик)', 'Connect Bulochka.gg (1 click)')}
            </button>

            <div style={{ display: 'flex', gap: 5 }}>
              <input
                type="password"
                className="pd-input mono"
                style={{ flex: '1 1 0', fontSize: 12 }}
                value={inlineKey}
                onChange={(e) => setInlineKey(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') void handleConnectInline();
                }}
                placeholder={tr('Или вставьте API-ключ vyk_…', 'Or paste API key vyk_…')}
              />
              <button
                type="button"
                className="pd-btn sm"
                disabled={connecting || !inlineKey.trim()}
                onClick={() => void handleConnectInline()}
              >
                <KeyRound size={12} />
                {connecting ? '…' : tr('Ок', 'Link')}
              </button>
            </div>
          </div>

          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
            <a
              href={bulochkaStatus?.keys_url || 'https://bulochka.gg/account#keys'}
              target="_blank"
              rel="noopener noreferrer"
              className="pd-ext-link"
              style={{ fontSize: 11 }}
            >
              {tr('Где взять ключ vyk_?', 'Where to get vyk_ key?')}
            </a>
            <button
              type="button"
              className="pd-btn xs ghost"
              style={{ fontSize: 11, color: 'var(--faint)' }}
              onClick={() => void handleHidePromo()}
            >
              {tr('Скрыть кнопку без ключа', 'Hide button without key')}
            </button>
          </div>
        </div>
      </div>
    );
  }

  const rawModelsList = acc?.ask_models?.length ? acc.ask_models : DEFAULT_BULOCHKA_MODELS;
  const activeFilteredModels = rawModelsList.filter(
    (m) => !RETIRED_BULOCHKA_MODELS.has(m.id.toLowerCase())
  );
  const modelsList = activeFilteredModels.length ? activeFilteredModels : DEFAULT_BULOCHKA_MODELS;
  const trialAllowed =
    trial?.active && trial.ask_models_allowed.length > 0
      ? new Set(trial.ask_models_allowed)
      : null;
  const selectedModelObj = modelsList.find((m) => m.id === askModel) ?? modelsList[0];
  const evalPriceText =
    acc?.eval_left != null && acc.eval_left > 0
      ? tr(`1 из ${fmtInt(acc.eval_left)} разборов`, `1 of ${fmtInt(acc.eval_left)} evals`)
      : `${acc?.limits.evaluate_price_hands ?? 20} ${tr('разд.', 'hands')}`;

  const evalModelCount = orderedDecision?.models.length ?? 0;
  const probCardTitle =
    evalModelCount === 1
      ? lang === 'en'
        ? `Model ${orderedDecision!.models[0].model} probabilities`
        : `Вероятности модели ${orderedDecision!.models[0].model}`
      : evalModelCount > 1
        ? lang === 'en'
          ? `${evalModelCount}-Model Probabilities`
          : `Вероятности ${evalModelCount} моделей`
        : tr('Вероятности моделей', 'Model Probabilities');

  return (
    <div className="bul-panel">
      {/* 1. Dynamic Model Probabilities Card (1..N models: MTT, Cash 3–6max, Cash HU) */}
      <div className="bul-card">
        <div className="bul-card-head">
          <span className="bul-card-title">
            <Sparkles size={13} style={{ color: 'var(--accent)' }} />
            {probCardTitle}
          </span>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
            {cashBadgeLabel ? (
              <span className="vy-fmt-tag" data-felt="cash">
                {cashBadgeLabel}
              </span>
            ) : null}
            {handState?.eval_meta ? (
              <>
                <button
                  type="button"
                  className={`pd-btn xs ${handState.eval_meta.starred ? 'active' : 'ghost'} icon-only`}
                  title={tr('Отметить звёздочкой', 'Star mistake')}
                  onClick={() => void handleMarkMeta({ starred: !handState.eval_meta?.starred })}
                >
                  <Star size={12} fill={handState.eval_meta.starred ? 'currentColor' : 'none'} />
                </button>
                <button
                  type="button"
                  className={`pd-btn xs ${handState.eval_meta.reviewed ? 'active' : 'ghost'}`}
                  title={tr('Отметить как разобранную', 'Mark as reviewed')}
                  onClick={() => void handleMarkMeta({ reviewed: !handState.eval_meta?.reviewed })}
                >
                  <Check size={12} />
                  {handState.eval_meta.reviewed ? tr('Разобрана', 'Reviewed') : tr('Готово', 'Mark')}
                </button>
              </>
            ) : null}
            {evalData && evalData.source === 'vychitka' ? (
              <span className="pd-badge" style={{ fontSize: 10 }}>
                {tr('Вычитка', 'Vychitka')}
              </span>
            ) : null}
          </div>
        </div>

        {loadingState && !evalData ? (
          <div className="faint" style={{ fontSize: 12 }}>
            {tr('Проверка кэша раздачи…', 'Checking hand cache…')}
          </div>
        ) : evalData && activeDecision ? (
          <>
            {perspectiveMismatch ? (
              <div className="bul-perspective-warn" role="alert">
                <div className="bul-perspective-warn-msg">
                  <AlertTriangle size={14} style={{ color: 'var(--accent)', flexShrink: 0, marginTop: 1 }} />
                  <span>
                    {tr(
                      `Разбор посчитан для игрока ${evalHeroLabel}, а выбран ${focusHeroLabel}.`,
                      `Evaluation was built for ${evalHeroLabel}, while viewing ${focusHeroLabel}.`
                    )}
                  </span>
                </div>
                {connected && !cabinetHandId && !studyEvalKey && elig?.can_evaluate ? (
                  <button
                    type="button"
                    className="pd-btn xs gold"
                    disabled={evaluating}
                    onClick={() => void handleEvaluate(true)}
                  >
                    <RefreshCw size={11} />
                    {evaluating
                      ? tr('Пересчитываем…', 'Re-evaluating…')
                      : tr(
                          `Пересчитать для ${focusSeat?.player_name ?? 'Hero'}`,
                          `Re-evaluate for ${focusSeat?.player_name ?? 'Hero'}`
                        )}
                  </button>
                ) : null}
              </div>
            ) : null}

            {evalData.decisions.length > 1 ? (
              <div className="bul-dec-chips">
                {evalData.decisions.map((d, idx) => {
                  const isSel = idx === selectedDecIdx;
                  const sameStreetCount = evalData.decisions.filter(
                    (x) => x.street.toLowerCase() === d.street.toLowerCase()
                  ).length;
                  const sameStreetOrder =
                    sameStreetCount > 1
                      ? evalData.decisions
                          .slice(0, idx + 1)
                          .filter((x) => x.street.toLowerCase() === d.street.toLowerCase()).length
                      : 0;
                  const suffix =
                    d.topic && sameStreetCount > 1
                      ? ` (${d.topic})`
                      : sameStreetCount > 1
                        ? ` #${sameStreetOrder}`
                        : '';
                  return (
                    <button
                      key={`${d.street}-${d.hero_dec_index ?? idx}-${idx}`}
                      type="button"
                      className={`bul-dec-chip ${isSel ? 'active' : ''}`}
                      onClick={() => {
                        setSelectedDecIdx(idx);
                        if (d.hero_dec_index != null && d.hero_dec_index < heroStepMap.length) {
                          onSelectStep?.(heroStepMap[d.hero_dec_index]);
                        }
                      }}
                    >
                      <span>
                        {bulochkaStreetLabel(d.street, lang)} · {bulochkaActionLabel(d.hero_action, lang)}
                        {suffix}
                      </span>
                      <span className={`h2n-dec-dot ${zoneCssClass(d.zone)}`} />
                    </button>
                  );
                })}
              </div>
            ) : null}

            <ModelBarsBlock
              decision={orderedDecision ?? activeDecision}
              sizeLo={evalData.size_lo}
              sizeHi={evalData.size_hi}
              hand={hand}
              heroStepMap={heroStepMap}
              evalSeat={evalSeat}
              lang={lang}
            />

            {connected && !cabinetHandId && !studyEvalKey && evalData.source === 'vychitka' && elig?.can_evaluate ? (
              <button
                type="button"
                className="pd-btn xs ghost"
                disabled={evaluating}
                onClick={() => void handleEvaluate(true)}
                style={{ justifySelf: 'start' }}
                title={tr('Запросить все решения и полные сайзинги по этой раздаче', 'Fetch all hero decisions and full sizing bins for this hand')}
              >
                <RefreshCw size={11} />
                {evaluating
                  ? tr('Запрос к моделям…', 'Evaluating…')
                  : tr(`Все улицы раздачи (${evalPriceText})`, `Evaluate all streets (${evalPriceText})`)}
              </button>
            ) : null}
          </>
        ) : elig && !elig.can_evaluate ? (
          <div className="faint" style={{ fontSize: 12, lineHeight: 1.45 }}>
            {elig.reason}
          </div>
        ) : (
          <div style={{ display: 'grid', gap: 6 }}>
            <button
              type="button"
              className="pd-btn sm gold"
              disabled={evaluating || !connected}
              onClick={() => void handleEvaluate(false)}
              style={{ justifyContent: 'center' }}
            >
              <Sparkles size={13} />
              {evaluating
                ? tr('Считаем модели…', 'Running models…')
                : tr(`Запросить вероятности (${evalPriceText})`, `Get model probabilities (${evalPriceText})`)}
            </button>
            {acc &&
            (acc.eval_left == null || acc.eval_left <= 0) &&
            acc.hands_left != null &&
            acc.hands_left < (acc.limits.evaluate_price_hands || 20) ? (
              <button
                type="button"
                className="pd-btn xs"
                onClick={() => openBulochkaTopup('hands')}
                style={{ justifySelf: 'start' }}
              >
                <ExternalLink size={11} />
                {tr('Докупить раздачи на bulochka.gg', 'Top up hands on bulochka.gg')}
              </button>
            ) : null}
          </div>
        )}
      </div>

      {/* 2. Ask Bulochka (LLM discussion + follow-up thread) */}
      <div className="bul-card">
        <div className="bul-card-head">
          <span className="bul-card-title">
            <MessageSquare size={13} style={{ color: 'var(--accent)' }} />
            {tr('Спросить Булочку', 'Ask Bulochka')}
          </span>
          <div className="bul-ask-head-tools">
            <BulochkaFontControls fontPx={fontPx} onChange={setFontPx} />
            <button
              type="button"
              className="pd-btn xs ghost"
              onClick={() => setExpandedAskOpen(true)}
              title={tr('Развернуть переписку шире', 'Expand conversation')}
            >
              <Maximize2 size={11} />
              <span>{tr('Развернуть', 'Expand')}</span>
            </button>
            <button
              type="button"
              className="pd-btn xs ghost"
              onClick={() =>
                void detachBulochkaAskToWindow({
                  src: handTarget.src,
                  dbPath: handTarget.dbPath,
                  dbUuid: handTarget.dbUuid,
                  handUid: handTarget.handUid,
                  targetPlayerId: handTarget.targetPlayerId,
                  aliasId: handTarget.aliasId,
                  cabinetHandId: handTarget.cabinetHandId,
                  studyEvalKey: handTarget.studyEvalKey,
                  focusDecIndex: handTarget.focusDecIndex,
                  onNotify,
                })
              }
              title={tr('Вынести «Спросить Булочку» в отдельное окно', 'Open Ask Bulochka in detached window')}
            >
              <ExternalLink size={11} />
              <span>{tr('Окно', 'Window')}</span>
            </button>
            {acc?.credits_balance != null ? (
              <div style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                <span className="faint" style={{ fontSize: 11.5, whiteSpace: 'nowrap' }}>
                  {tr('Кредиты:', 'Credits:')}{' '}
                  <b style={{ color: acc.credits_balance <= 0 ? 'var(--a-allin)' : 'var(--text)' }}>
                    {fmtInt(acc.credits_balance)}
                  </b>
                </span>
                {acc.credits_balance <= 0 ? (
                  <button
                    type="button"
                    className="pd-btn xs gold"
                    onClick={() => openBulochkaTopup('credits')}
                  >
                    <ExternalLink size={10} />
                    {tr('Докупить', 'Top up')}
                  </button>
                ) : null}
              </div>
            ) : null}
          </div>
        </div>

        {/* Reward Ladder status for Trial accounts */}
        {trial?.active && trial.neon_reward_status === 'locked_need_hands' && (acc?.credits_balance ?? 0) === 0 ? (
          <div className="bul-reward-box">
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
              <span style={{ fontWeight: 700, color: 'var(--accent)', display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                <Gift size={13} />
                {tr(
                  `Награда: +${trial.neon_reward_credits ?? 5} разборов Булочки`,
                  `Reward: +${trial.neon_reward_credits ?? 5} Bulochka reviews`
                )}
              </span>
              <span className="mono dim" style={{ fontSize: 11 }}>
                {fmtInt(trial.neon_reward_hands_done ?? 0)} / {fmtInt(trial.neon_reward_hands_need ?? 5000)}
              </span>
            </div>
            <div className="bul-progress-track">
              <div
                className="bul-progress-fill"
                style={{
                  width: `${Math.min(
                    100,
                    Math.round(
                      ((trial.neon_reward_hands_done ?? 0) / Math.max(1, trial.neon_reward_hands_need ?? 5000)) * 100
                    )
                  )}%`,
                }}
              />
            </div>
            <div className="dim">
              {tr(
                `Потратьте ${fmtInt(trial.neon_reward_hands_need ?? 5000)} раздач в Вычитке или разборах — и +${trial.neon_reward_credits ?? 5} кредитов Булочки на любые модели начислятся автоматически.`,
                `Spend ${fmtInt(trial.neon_reward_hands_need ?? 5000)} hands in Vychitka or hand evals to unlock +${trial.neon_reward_credits ?? 5} Bulochka credits for any model automatically.`
              )}
            </div>
            {onOpenVychitka ? (
              <button
                type="button"
                className="pd-btn xs gold"
                style={{ justifySelf: 'start' }}
                onClick={onOpenVychitka}
              >
                {tr('Перейти в Вычитку →', 'Open Vychitka →')}
              </button>
            ) : null}
          </div>
        ) : trial?.active && trial.neon_reward_status === 'paused_budget' ? (
          <div className="faint" style={{ fontSize: 11.5, lineHeight: 1.4 }}>
            {tr(
              'Триальные кредиты Булочки на паузе из-за суточного лимита — разборы моделей работают без ограничений.',
              'Free trial LLM credits are temporarily paused by daily cap — model evaluations continue uninterrupted.'
            )}
          </div>
        ) : null}

        {/* All available Bulochka models */}
        <BulochkaModelPillsRow
          modelsList={modelsList}
          askModel={askModel}
          onSelectModel={setAskModel}
          trialAllowed={trialAllowed}
          lang={lang}
        />

        {/* Existing Ask Bulochka thread */}
        <BulochkaAskThreadList asks={asks} fontPx={fontPx} />

        {/* Ask / Follow-up form */}
        <BulochkaAskComposer
          asksCount={asks.length}
          lastThreadId={lastThreadId}
          question={question}
          onQuestionChange={setQuestion}
          followupText={followupText}
          onFollowupChange={setFollowupText}
          asking={asking}
          connected={connected}
          canAsk={!loadingState && !stateLoadError && (!isLocalHand || Boolean(boundDbUuid)) && (elig == null || elig.can_ask)}
          creditsCost={selectedModelObj.credits}
          onSubmit={(tid, text) => void handleAsk(tid, text)}
          maxHeightPx={150}
        />
      </div>

      {expandedAskOpen
        ? createPortal(
            <div
              className="bul-ask-modal-backdrop"
              role="dialog"
              aria-modal="true"
              aria-label={tr('Спросить Булочку', 'Ask Bulochka')}
              onClick={(e) => {
                if (e.target === e.currentTarget) setExpandedAskOpen(false);
              }}
            >
              <div className="bul-ask-modal" onClick={(e) => e.stopPropagation()}>
                <div className="bul-ask-modal-head">
                  <div style={{ display: 'grid', gap: 5, minWidth: 0, flex: '1 1 280px' }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                      <span className="bul-card-title" style={{ fontSize: 14 }}>
                        <MessageSquare size={15} style={{ color: 'var(--accent)' }} />
                        {tr('Спросить Булочку', 'Ask Bulochka')}
                      </span>
                      {acc?.credits_balance != null ? (
                        <span className="faint" style={{ fontSize: 12 }}>
                          {tr('Кредиты:', 'Credits:')}{' '}
                          <b style={{ color: acc.credits_balance <= 0 ? 'var(--a-allin)' : 'var(--text)' }}>
                            {fmtInt(acc.credits_balance)}
                          </b>
                        </span>
                      ) : null}
                    </div>
                    <BulochkaHandSummaryStrip
                      hand={hand}
                      focusSeat={focusSeat}
                      fallbackSummary={handTarget.summary}
                    />
                  </div>
                  <div className="bul-ask-head-tools">
                    <BulochkaFontControls fontPx={fontPx} onChange={setFontPx} />
                    <button
                      type="button"
                      className="pd-btn sm ghost"
                      onClick={() => {
                        setExpandedAskOpen(false);
                        void detachBulochkaAskToWindow({
                          src: handTarget.src,
                          dbPath: handTarget.dbPath,
                          dbUuid: handTarget.dbUuid,
                          handUid: handTarget.handUid,
                          targetPlayerId: handTarget.targetPlayerId,
                          aliasId: handTarget.aliasId,
                          cabinetHandId: handTarget.cabinetHandId,
                          studyEvalKey: handTarget.studyEvalKey,
                          focusDecIndex: handTarget.focusDecIndex,
                          onNotify,
                        });
                      }}
                    >
                      <ExternalLink size={12} />
                      <span>{tr('В отдельное окно', 'Open in window')}</span>
                    </button>
                    <button
                      type="button"
                      className="pd-btn sm ghost icon-only"
                      onClick={() => setExpandedAskOpen(false)}
                      aria-label={tr('Закрыть', 'Close')}
                    >
                      <X size={16} />
                    </button>
                  </div>
                </div>

                <div className="bul-ask-modal-body">
                  {asks.length > 0 ? (
                    <BulochkaAskThreadList asks={asks} fontPx={fontPx} />
                  ) : (
                    <div className="dim" style={{ fontSize: Math.max(12, fontPx - 1), lineHeight: 1.5 }}>
                      {tr(
                        'Задайте вопрос по текущей раздаче — таблицы, сайзинги и детали удобно читать здесь или в отдельном окне.',
                        'Ask a question about this hand — tables, sizing plans, and follow-ups expand cleanly here or in a detached window.'
                      )}
                    </div>
                  )}
                </div>

                <div className="bul-ask-modal-foot">
                  <BulochkaModelPillsRow
                    modelsList={modelsList}
                    askModel={askModel}
                    onSelectModel={setAskModel}
                    trialAllowed={trialAllowed}
                    lang={lang}
                  />
                  <BulochkaAskComposer
                    asksCount={asks.length}
                    lastThreadId={lastThreadId}
                    question={question}
                    onQuestionChange={setQuestion}
                    followupText={followupText}
                    onFollowupChange={setFollowupText}
                    asking={asking}
                    connected={connected}
                    canAsk={!loadingState && !stateLoadError && (!isLocalHand || Boolean(boundDbUuid)) && (elig == null || elig.can_ask)}
                    creditsCost={selectedModelObj.credits}
                    onSubmit={(tid, text) => void handleAsk(tid, text)}
                    maxHeightPx={190}
                  />
                </div>
              </div>
            </div>,
            document.body
          )
        : null}
    </div>
  );
};
