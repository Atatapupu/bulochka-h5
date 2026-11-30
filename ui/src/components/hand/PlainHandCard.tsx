import React, { useMemo, useState } from 'react';
import { Check, Copy, FileText, Image as ImageIcon, Sparkles } from 'lucide-react';
import type { HandDetailResponse, PlainStreetItem } from '../../api/types';
import { useI18n } from '../../i18n';
import {
  actionColor,
  actionLabelRu,
  currencySymbol,
  fmtBb,
  fmtDate,
  fmtMoney,
  fmtPct,
  fmtSignedBb,
  gameTypeLabel,
  preflopPositionRank,
  roomLabel,
  ruPlural,
  streetLabelRu,
} from '../../utils/format';
import { CardRow } from '../CardTile';

interface PlainHandCardProps {
  hand: HandDetailResponse;
  unitMode: 'bb' | 'cash';
  maskNames: boolean;
  currentStepIdx: number;
  onSelectStep?: (stepIdx: number) => void;
  heroDecisionZones?: Map<number, string>;
  showBulochkaPromoBtn?: boolean;
  onOpenBulochka?: () => void;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
}

export const PlainHandCard: React.FC<PlainHandCardProps> = ({
  hand,
  unitMode,
  maskNames,
  currentStepIdx,
  onSelectStep,
  heroDecisionZones,
  showBulochkaPromoBtn = false,
  onOpenBulochka,
  onNotify,
}) => {
  const { lang, tr } = useI18n();
  const [showRaw, setShowRaw] = useState(false);
  const [copiedKey, setCopiedKey] = useState<'plain' | 'raw' | null>(null);
  const playersWord = (n: number) =>
    lang === 'en' ? (n === 1 ? 'player' : 'players') : ruPlural(n, 'игрок', 'игрока', 'игроков');
  const foldsWord = (n: number) =>
    lang === 'en' ? (n === 1 ? 'fold' : 'folds') : ruPlural(n, 'пас', 'паса', 'пасов');

  // Canonical preflop action order (UTG .. CO, BTN, SB, BB — matching H2N & bulochka!)
  const orderedSeats = useMemo(() => {
    return [...hand.seats].sort((a, b) => {
      const ra = preflopPositionRank(a.position);
      const rb = preflopPositionRank(b.position);
      if (ra !== rb) return ra - rb;
      return a.seat_no - b.seat_no;
    });
  }, [hand.seats]);

  const nameMap = useMemo(() => {
    const map = new Map<string, string>();
    const hasTarget = orderedSeats.some((x) => x.is_target);
    orderedSeats.forEach((s, idx) => {
      if (!maskNames) {
        map.set(s.player_name, s.player_name);
      } else if (hasTarget ? s.is_target : s.is_hero) {
        map.set(s.player_name, 'Hero');
      } else {
        map.set(s.player_name, `${s.position || `Игрок ${idx + 1}`}`);
      }
    });
    return map;
  }, [orderedSeats, maskNames]);

  const dispName = (raw: string) => nameMap.get(raw) ?? raw;

  const isTournament =
    hand.format === 'mtt' ||
    hand.format === 'pko' ||
    hand.format === 'mystery_bounty' ||
    hand.format === 'blast_spin' ||
    hand.format === 'sng';
  const chipCurrency = isTournament ? 'chips' : hand.currency;
  const bountySym =
    hand.currency && hand.currency !== 'chips'
      ? hand.currency_symbol || currencySymbol(hand.currency) || '$'
      : hand.currency_symbol && !/^(chips|t|)$/i.test(hand.currency_symbol.trim())
        ? hand.currency_symbol
        : '$';
  const fmtBounty = (b: number) => `${bountySym}${b.toFixed(2)}`;

  const stakesHeader = `${hand.sb}/${hand.bb}${hand.ante > 0 ? ` (ante ${hand.ante})` : ''} ${gameTypeLabel(hand.game_type)}`;

  const fmtAmt = (cash: number, bb: number) =>
    unitMode === 'bb' ? fmtBb(bb) : fmtMoney(cash, chipCurrency);

  const fmtSignedAmt = (cash: number, bb: number) => {
    if (unitMode === 'bb') return fmtSignedBb(bb, 2);
    const sign = cash > 0 ? '+' : cash < 0 ? '−' : '';
    return `${sign}${fmtMoney(Math.abs(cash), chipCurrency)}`;
  };

  const seatNetForWinner = (w: { seat_no: number; player_name: string; collected: number; collected_bb: number }) => {
    const s =
      hand.seats.find((x) => x.seat_no === w.seat_no) ??
      hand.seats.find((x) => x.player_name === w.player_name);
    if (!s || hand.boards.length > 1) {
      return { cash: w.collected, bb: w.collected_bb, isNet: false };
    }
    return { cash: s.net, bb: s.net_bb, isNet: true };
  };

  const formatWinnerOutcome = (
    w: { seat_no: number; player_name: string; collected: number; collected_bb: number },
    capitalize = true
  ) => {
    const res = seatNetForWinner(w);
    if (res.isNet && res.bb < 0) {
      const verb = capitalize ? tr('Забрал', 'Collected') : tr('забрал', 'collected');
      const netLbl = tr('итог', 'net');
      return `${verb} ${fmtAmt(w.collected, w.collected_bb)} (${netLbl} ${fmtSignedAmt(res.cash, res.bb)})`;
    }
    if (res.isNet) {
      const verb = capitalize ? tr('Выиграл', 'Won') : tr('выиграл', 'won');
      return `${verb} ${fmtSignedAmt(res.cash, res.bb)}`;
    }
    const verb = capitalize ? tr('Забрал', 'Collected') : tr('забрал', 'collected');
    return `${verb} ${fmtAmt(res.cash, res.bb)}`;
  };

  const formatPlainActionRu = (item: Extract<PlainStreetItem, { kind: 'action' }>) => {
    const verb = actionLabelRu(item.action, lang);
    const k = item.action.toLowerCase();
    const parts = [verb];
    if (k === 'bet' || k === 'raise' || k === 'call' || k === 'allin' || k === 'all_in') {
      if (item.amount_bb > 0) {
        parts.push(fmtAmt(item.amount, item.amount_bb));
      }
    }
    if (item.pot_pct != null && (k === 'bet' || k === 'raise' || k === 'allin' || k === 'all_in')) {
      parts.push(`(${fmtPct(item.pot_pct, 0)})`);
    }
    if (item.is_allin && k !== 'allin' && k !== 'all_in') {
      parts.push(tr('олл-ин', 'all-in'));
    }
    return parts.join(' ');
  };

  const copyText = async (text: string, which: 'plain' | 'raw') => {
    let ok = false;
    try {
      await navigator.clipboard.writeText(text);
      ok = true;
    } catch {
      try {
        const ta = document.createElement('textarea');
        ta.value = text;
        ta.style.position = 'fixed';
        ta.style.left = '-9999px';
        ta.style.top = '-9999px';
        document.body.appendChild(ta);
        ta.focus();
        ta.select();
        ok = document.execCommand('copy');
        document.body.removeChild(ta);
      } catch {
        ok = false;
      }
    }
    if (ok) {
      setCopiedKey(which);
      onNotify?.(
        'good',
        which === 'plain'
          ? tr('Текст раздачи скопирован', 'Hand summary copied')
          : tr('Сырой HH (CRLF) скопирован', 'Raw HH (CRLF) copied')
      );
      window.setTimeout(() => setCopiedKey(null), 1600);
    } else {
      onNotify?.('bad', tr('Не удалось скопировать в буфер обмена', 'Failed to copy to clipboard'));
    }
  };

  const hasTargetSeat = hand.seats.some((s) => s.is_target);
  const isFocusSeat = (s: { is_target: boolean; is_hero: boolean }) =>
    hasTargetSeat ? s.is_target : s.is_hero;

  const rakeBb = hand.bb > 0 ? hand.rake / hand.bb : 0;
  const splashBb = hand.bb > 0 ? hand.splash / hand.bb : 0;

  const buildPlainCopyText = (): string => {
    const out: string[] = [];
    out.push(stakesHeader);
    out.push(
      `${hand.n_players} ${playersWord(hand.n_players)}, ${fmtDate(hand.timestamp_utc, true, lang)}, ${roomLabel(hand.room)}`
    );
    for (const s of orderedSeats) {
      const cards = s.hole_cards.length > 0 && isFocusSeat(s) ? ` [${s.hole_cards.join(' ')}]` : '';
      const stackText =
        unitMode === 'bb'
          ? `${Math.round(s.starting_stack_bb)} bb`
          : `${fmtMoney(s.starting_stack, chipCurrency)} (${Math.round(s.starting_stack_bb)} bb)`;
      const koText = s.bounty > 0 ? ` (KO ${fmtBounty(s.bounty)})` : '';
      out.push(`${s.position.padEnd(5)} ${dispName(s.player_name)} ${stackText}${koText}${cards}`);
    }
    for (const st of hand.plain_view.streets) {
      const bStr = st.board_cards.length ? ` [${st.board_cards.join(' ')}]` : '';
      out.push(
        `\n--- ${streetLabelRu(st.street, lang).toUpperCase()} (${st.players_count} ${playersWord(st.players_count)}, ${fmtAmt(st.initial_pot, st.initial_pot_bb)})${bStr} ---`
      );
      const parts = st.items.map((it) =>
        it.kind === 'collapsed_folds'
          ? `${it.count} ${foldsWord(it.count)}`
          : `${dispName(it.actor_name)} ${formatPlainActionRu(it)}`
      );
      if (parts.length > 0) out.push(parts.join(', '));
    }
    out.push(`\n${tr('Итог', 'Summary')}:`);
    for (const w of hand.plain_view.result.winners) {
      const cards = w.hole_cards.length ? ` [${w.hole_cards.join(' ')}]` : '';
      out.push(`  ${dispName(w.player_name)}${cards} ${formatWinnerOutcome(w, false)}`);
    }
    for (const sd of hand.plain_view.result.showdown) {
      if (
        !hand.plain_view.result.winners.some(
          (w) => w.player_name === sd.player_name && w.hole_cards.length > 0
        )
      ) {
        out.push(`  ${dispName(sd.player_name)} [${sd.hole_cards.join(' ')}]`);
      }
    }
    if (hand.total_pot > 0 || hand.rake > 0 || hand.splash > 0) {
      const metaParts = [`${tr('Банк:', 'Pot:')} ${fmtAmt(hand.total_pot, hand.total_pot_bb)}`];
      if (hand.rake > 0) metaParts.push(`${tr('Рейк:', 'Rake:')} ${fmtAmt(hand.rake, rakeBb)}`);
      if (hand.splash > 0) metaParts.push(`${tr('Сплеш:', 'Splash:')} ${fmtAmt(hand.splash, splashBb)}`);
      out.push(`  ${metaParts.join(' · ')}`);
    }
    return out.join('\n');
  };

  const hasRawText = Boolean((hand.has_raw_text ?? true) && hand.raw_text && hand.raw_text.trim().length > 0);

  const handleCopyRawCrlf = () => {
    if (!hand.raw_text) return;
    const crlf = hand.raw_text.replace(/\r?\n/g, '\r\n');
    void copyText(crlf, 'raw');
  };

  const handleDownloadCardPng = () => {
    const W = 520;
    const lines: Array<{ text: string; color: string; bold?: boolean; size?: number }> = [];
    lines.push({ text: stakesHeader, color: '#ffffff', bold: true, size: 17 });
    lines.push({
      text: `${hand.n_players} ${playersWord(hand.n_players)} · ${fmtDate(hand.timestamp_utc, true, lang)} · ${roomLabel(hand.room)}`,
      color: '#aaa8a3',
      size: 12,
    });
    lines.push({ text: '', color: '#2a2e31', size: 8 });
    for (const s of orderedSeats) {
      const hud =
        s.live_stats && s.live_stats.vpip_pct != null && s.live_stats.pfr_pct != null
          ? ` · ${Math.round(s.live_stats.vpip_pct)}/${Math.round(s.live_stats.pfr_pct)}`
          : '';
      const ko = s.bounty > 0 ? ` KO ${fmtBounty(s.bounty)}` : '';
      lines.push({
        text: `${s.position.padEnd(5)} ${dispName(s.player_name).slice(0, 18).padEnd(19)} ${fmtMoney(
          s.starting_stack,
          chipCurrency
        ).padStart(8)}  ${fmtBb(s.starting_stack_bb, 0).padStart(7)}${ko}${hud}`,
        color: isFocusSeat(s) ? '#3ddc84' : '#efebe4',
        bold: isFocusSeat(s),
        size: 12.5,
      });
    }
    for (const st of hand.plain_view.streets) {
      lines.push({ text: '', color: '#2a2e31', size: 8 });
      const bStr = st.board_cards.length ? `  [${st.board_cards.join(' ')}]` : '';
      lines.push({
        text: `${streetLabelRu(st.street, lang).toUpperCase()} (${st.players_count} ${playersWord(st.players_count)}, ${fmtAmt(st.initial_pot, st.initial_pot_bb)})${bStr}`,
        color: '#e8b873',
        bold: true,
        size: 13,
      });
      const actSummary = st.items
        .map((it) =>
          it.kind === 'collapsed_folds'
            ? `${it.count} ${foldsWord(it.count)}`
            : `${dispName(it.actor_name)} ${formatPlainActionRu(it)}`
        )
        .join(', ');
      const words = actSummary.split(' ');
      let cur = '';
      for (const w of words) {
        if ((cur + ' ' + w).length > 62) {
          lines.push({ text: cur.trim(), color: '#efebe4', size: 12.5 });
          cur = w;
        } else {
          cur += ' ' + w;
        }
      }
      if (cur.trim()) lines.push({ text: cur.trim(), color: '#efebe4', size: 12.5 });
    }
    lines.push({ text: '', color: '#2a2e31', size: 8 });
    lines.push({
      text: `${tr('ИТОГ', 'SUMMARY')} · ${tr('Банк', 'Pot')} ${fmtAmt(hand.plain_view.result.total_pot, hand.plain_view.result.total_pot_bb)}`,
      color: '#ffffff',
      bold: true,
      size: 13,
    });
    for (const w of hand.plain_view.result.winners) {
      const hc = w.hole_cards.length ? `[${w.hole_cards.join(' ')}] ` : '';
      const res = seatNetForWinner(w);
      lines.push({
        text: `${hc}${dispName(w.player_name)} ${formatWinnerOutcome(w, false)}`,
        color: res.isNet && res.bb < 0 ? '#f2777a' : '#3ddc84',
        bold: true,
        size: 12.5,
      });
    }

    const H = 36 + lines.reduce((acc, l) => acc + (l.size ? l.size + 8 : 14), 0) + 20;
    const canvas = document.createElement('canvas');
    canvas.width = W * 2;
    canvas.height = H * 2;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    ctx.scale(2, 2);
    ctx.fillStyle = '#1b1e21';
    ctx.fillRect(0, 0, W, H);
    ctx.strokeStyle = '#35383a';
    ctx.lineWidth = 1;
    ctx.strokeRect(0.5, 0.5, W - 1, H - 1);

    let y = 26;
    for (const l of lines) {
      if (!l.text) {
        ctx.strokeStyle = '#2a2e31';
        ctx.beginPath();
        ctx.moveTo(16, y);
        ctx.lineTo(W - 16, y);
        ctx.stroke();
        y += 12;
        continue;
      }
      const sz = l.size ?? 13;
      ctx.font = `${l.bold ? '700' : '400'} ${sz}px ui-monospace, Consolas, "Segoe UI", sans-serif`;
      ctx.fillStyle = l.color;
      ctx.fillText(l.text, 16, y);
      y += sz + 7;
    }

    const url = canvas.toDataURL('image/png');
    const a = document.createElement('a');
    a.href = url;
    a.download = `hand_${hand.hand_uid}.png`;
    a.click();
    onNotify?.(
      'good',
      tr(`Скрин карты hand_${hand.hand_uid}.png сохранён`, `Saved card PNG hand_${hand.hand_uid}.png`)
    );
  };

  return (
    <div className="h2n-card-wrap">
      <div className="h2n-card-scroll">
        <div className="h2n-card">
        {/* Header (no duplicate #hand_uid — already in modal title badge!) */}
        <div className="h2n-top">
          <div className="h2n-top-line1">
            <span>{stakesHeader}</span>
          </div>
          <div className="h2n-top-line2">
            {hand.n_players} {playersWord(hand.n_players)},{' '}
            {fmtDate(hand.timestamp_utc, true, lang)}, {roomLabel(hand.room)}
            {hand.flags.is_two_boards ? tr(' · 2 борда', ' · 2 Boards') : hand.flags.is_rit ? ' · RIT' : ''}
            {hand.flags.is_bomb_pot ? ' · Bomb Pot' : ''}
            {hand.flags.is_pko ? ' · PKO' : ''}
          </div>
        </div>

        {/* Compact Seat Table in canonical preflop action order (HUD stats in hover tooltip, zero 0/0 noise!) */}
        <div className="h2n-seats" aria-label={tr('Игроки за столом', 'Table seats')}>
          {orderedSeats.map((s) => {
            const vpip =
              s.live_stats && s.live_stats.vpip_pct != null
                ? Math.round(s.live_stats.vpip_pct)
                : null;
            const pfr =
              s.live_stats && s.live_stats.pfr_pct != null
                ? Math.round(s.live_stats.pfr_pct)
                : null;
            const seatTooltip =
              s.live_stats && s.live_stats.hands > 0 && vpip != null && pfr != null
                ? `${dispName(s.player_name)} · VPIP ${vpip}% / PFR ${pfr}% (${s.live_stats.hands} ${tr('рук', 'hands')})`
                : dispName(s.player_name);
            return (
              <div
                key={s.seat_no}
                className={`h2n-seat-row ${isFocusSeat(s) ? 'target' : ''}`}
                title={seatTooltip}
              >
                <span className="h2n-seat-pos">{s.position}</span>
                <span className="h2n-seat-nick">
                  {dispName(s.player_name)}
                  {s.hole_cards.length > 0 && isFocusSeat(s) ? (
                    <span style={{ marginLeft: 6 }}>
                      <CardRow cards={s.hole_cards} width={16} flat tight />
                    </span>
                  ) : null}
                </span>
                <span className="h2n-seat-cash">
                  {fmtMoney(s.starting_stack, chipCurrency)}
                  {s.bounty > 0 ? (
                    <span
                      style={{
                        marginLeft: 5,
                        fontSize: 11,
                        fontWeight: 700,
                        color: 'var(--accent)',
                      }}
                    >
                      {fmtBounty(s.bounty)}
                    </span>
                  ) : null}
                </span>
                <span className="h2n-seat-bb">{Math.round(s.starting_stack_bb)} bb</span>
              </div>
            );
          })}
        </div>

        {/* Streets in unified Russian */}
        {hand.plain_view.streets.map((st) => {
          const potStr = fmtAmt(st.initial_pot, st.initial_pot_bb);
          const stKey = st.street.toLowerCase();
          const sliceLen = stKey === 'flop' ? 3 : stKey === 'turn' ? 4 : stKey === 'river' ? 5 : 0;
          const multiBoards =
            sliceLen > 0 && hand.boards.length > 1
              ? hand.boards.map((b) => b.slice(0, sliceLen)).filter((b) => b.length > 0)
              : null;

          return (
            <div key={st.street} className="h2n-street">
              <div className="h2n-street-head">
                <div className="h2n-street-title">
                  <b>{streetLabelRu(st.street, lang)}</b>
                  <small>
                    {st.players_count} {playersWord(st.players_count)},{' '}
                    {potStr}
                  </small>
                </div>
                <div className="h2n-boards">
                  {multiBoards ? (
                    multiBoards.map((b, bi) => (
                      <div key={bi} className="h2n-board-row">
                        <span className="h2n-board-tag">#{bi + 1}</span>
                        <CardRow cards={b} width={23} flat />
                      </div>
                    ))
                  ) : st.board_cards.length > 0 ? (
                    <div className="h2n-board-row">
                      <CardRow cards={st.board_cards} width={28} flat />
                    </div>
                  ) : null}
                </div>
              </div>

              <div className="h2n-street-actions">
                {st.items.map((item, idx) => {
                  const sep = idx > 0 ? ', ' : '';
                  if (item.kind === 'collapsed_folds') {
                    return (
                      <React.Fragment key={`fold-${idx}`}>
                        {sep}
                        <span className="h2n-folds" title={item.positions.join(', ')}>
                          {item.count} {foldsWord(item.count)}
                        </span>
                      </React.Fragment>
                    );
                  }
                  const isCurrent = item.step_index === currentStepIdx;
                  const actTint = item.is_target
                    ? undefined
                    : item.action_color_kind === 'allin'
                      ? 'var(--a-allin)'
                      : item.action_color_kind === 'bet_raise'
                        ? 'var(--a-raise)'
                        : item.action_color_kind === 'call'
                          ? 'var(--a-call)'
                          : item.action_color_kind === 'check'
                            ? 'var(--a-check)'
                            : actionColor(item.action);

                  const decZone = heroDecisionZones?.get(item.step_index);
                  const decDotCls =
                    decZone === '<10%'
                      ? 'zone-red'
                      : decZone === '10-20%'
                        ? 'zone-warn'
                        : decZone
                          ? 'zone-ok'
                          : null;

                  return (
                    <React.Fragment key={`act-${item.step_index}-${idx}`}>
                      {sep}
                      <button
                        type="button"
                        className={`h2n-act-btn ${item.is_target ? 'is-target' : ''} ${
                          isCurrent ? 'current' : ''
                        }`}
                        onClick={() => onSelectStep?.(item.step_index)}
                      >
                        <span className="h2n-act-actor">{dispName(item.actor_name)}</span>{' '}
                        <span className="h2n-act-verb" style={actTint ? { color: actTint } : undefined}>
                          {formatPlainActionRu(item)}
                        </span>
                        {decDotCls ? (
                          <span
                            className={`h2n-dec-dot ${decDotCls}`}
                            title={`Bulochka.gg: ${decZone}`}
                          />
                        ) : null}
                      </button>
                    </React.Fragment>
                  );
                })}
              </div>
            </div>
          );
        })}

        {/* Summary / Result */}
        <div className="h2n-result">
          <div className="h2n-result-title">{tr('Итог', 'Summary')}</div>
          {hand.plain_view.result.winners.map((w, idx) => {
            const res = seatNetForWinner(w);
            return (
              <div key={`${w.seat_no}-${idx}`} className="h2n-result-row">
                {w.hole_cards.length > 0 ? (
                  <CardRow cards={w.hole_cards} width={24} flat />
                ) : (
                  <span className="pd-badge">{w.position}</span>
                )}
                <div className="h2n-result-info">
                  <span className="h2n-result-name">
                    {dispName(w.player_name)}
                    {hand.boards.length > 1 ? ` · ${tr('Борд', 'Board')} #${w.board_idx + 1}` : ''}
                  </span>
                  <span
                    className="h2n-result-won"
                    style={res.isNet && res.bb < 0 ? { color: 'var(--a-allin)' } : undefined}
                  >
                    {formatWinnerOutcome(w, true)}
                  </span>
                </div>
              </div>
            );
          })}

          {hand.plain_view.result.showdown
            .filter(
              (sd) =>
                !hand.plain_view.result.winners.some(
                  (w) => w.player_name === sd.player_name && w.hole_cards.length > 0
                )
            )
            .map((sd, idx) => (
              <div key={`sd-${idx}`} className="h2n-result-row">
                <CardRow cards={sd.hole_cards} width={22} flat />
                <span className="dim" style={{ fontSize: 13 }}>
                  {dispName(sd.player_name)}
                </span>
              </div>
            ))}

          {(hand.flags.has_allin_equity || hand.plain_view.result.allin_ev.length > 0) && (
            <div className="h2n-ev-strip">
              <span>All-in EV:</span>
              {hand.plain_view.result.allin_ev.length > 0
                ? hand.plain_view.result.allin_ev.map((ev, i) => (
                    <span key={i}>
                      {dispName(ev.player_name)}{' '}
                      <b style={{ color: ev.ev_net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)' }}>
                        {fmtSignedBb(ev.ev_net_bb, 2)}
                      </b>{' '}
                      <span className="faint">(Δ {fmtSignedBb(ev.ev_diff_bb, 2)})</span>
                    </span>
                  ))
                : orderedSeats
                    .filter((s) => s.is_target || Math.abs(s.ev_diff_bb) > 0.01)
                    .map((s) => (
                      <span key={s.seat_no}>
                        {dispName(s.player_name)}{' '}
                        <b>{fmtSignedBb(s.ev_net_bb, 2)}</b>
                      </span>
                    ))}
            </div>
          )}

          {hand.total_pot > 0 || hand.rake > 0 || hand.splash > 0 ? (
            <div style={{ fontSize: 12, color: 'var(--faint)', display: 'flex', gap: 12, flexWrap: 'wrap' }}>
              <span>{tr('Банк:', 'Pot:')} {fmtAmt(hand.total_pot, hand.total_pot_bb)}</span>
              {hand.rake > 0 ? <span>{tr('Рейк:', 'Rake:')} {fmtAmt(hand.rake, rakeBb)}</span> : null}
              {hand.splash > 0 ? <span>{tr('Сплеш:', 'Splash:')} {fmtAmt(hand.splash, splashBb)}</span> : null}
            </div>
          ) : null}
        </div>
      </div>

      {/* Raw HH Text Drawer (only when raw text was stored) */}
      {showRaw && hasRawText ? (
        <div className="h2n-raw-wrap">
          <div className="h2n-raw-head">
            <span className="faint" style={{ fontSize: 11.5 }}>{tr('Исходный текст раздачи', 'Raw Hand History')}</span>
            <button type="button" className="pd-btn xs ghost" onClick={handleCopyRawCrlf}>
              {copiedKey === 'raw' ? <Check size={12} /> : <Copy size={12} />}
              {tr('Копировать HH', 'Copy HH')}
            </button>
          </div>
          <pre className="h2n-raw-pre">{hand.raw_text}</pre>
        </div>
      ) : null}
      </div>

      {/* Pinned Bottom Footer (always visible without scrolling!) */}
      <div className="h2n-footer">
        <button
          type="button"
          className="pd-btn sm gold"
          onClick={() => void copyText(buildPlainCopyText(), 'plain')}
        >
          {copiedKey === 'plain' ? <Check size={14} /> : <Copy size={14} />}
          {tr('Копировать', 'Copy')}
        </button>
        {hasRawText ? (
          <button
            type="button"
            className={`pd-btn sm ${showRaw ? 'active' : ''}`}
            aria-pressed={showRaw}
            onClick={() => setShowRaw((v) => !v)}
          >
            <FileText size={14} />
            {tr('Исходник', 'Raw HH')}
          </button>
        ) : null}
        <button
          type="button"
          className="pd-btn sm ghost"
          style={{ flex: 'none', padding: '0 10px' }}
          onClick={handleDownloadCardPng}
          title={tr('Сохранить карточку раздачи как PNG', 'Save hand card as PNG')}
        >
          <ImageIcon size={13} />
          PNG
        </button>
        {showBulochkaPromoBtn && onOpenBulochka ? (
          <button
            type="button"
            className="pd-btn sm"
            style={{
              flex: 'none',
              padding: '0 10px',
              borderColor: 'var(--accent-border)',
              color: 'var(--accent)',
              background: 'var(--accent-bg)',
            }}
            onClick={onOpenBulochka}
            title={tr('Разобрать раздачу моделями и Булочкой (bulochka.gg)', 'Analyze hand with 3 MTT models & Bulochka.gg')}
          >
            <Sparkles size={13} />
            Bulochka.gg
          </button>
        ) : null}
      </div>
    </div>
  );
};
