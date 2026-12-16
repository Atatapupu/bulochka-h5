import React, { useEffect, useMemo, useState } from 'react';
import { ArrowLeft, Check, Copy, FileText, Image as ImageIcon, Sparkles } from 'lucide-react';
import { api } from '../../api/client';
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
  formatPositionLabel,
  gameTypeLabel,
  isTournamentFormatKey,
  preflopPositionRank,
  roomLabel,
  ruPlural,
  streetLabelRu,
} from '../../utils/format';
import {
  buildHandContextMeta,
  copyHandRawToClipboard,
  getHandIdentityKey,
  getHandRawSource,
} from '../../utils/handText';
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
  const handIdentityKey = useMemo(() => getHandIdentityKey(hand), [hand]);
  const [copiedKey, setCopiedKey] = useState<'raw' | 'png' | null>(null);
  const [showRaw, setShowRaw] = useState(false);

  useEffect(() => {
    setShowRaw(false);
    setCopiedKey(null);
  }, [handIdentityKey]);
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
        map.set(
          s.player_name,
          `${formatPositionLabel(s.position) || tr(`Игрок ${idx + 1}`, `Player ${idx + 1}`)}`
        );
      }
    });
    return map;
  }, [orderedSeats, maskNames]);

  const dispName = (raw: string) => nameMap.get(raw) ?? raw;

  const isTournament = isTournamentFormatKey(hand.format);
  const chipCurrency = isTournament ? 'chips' : hand.currency;
  const bountySym =
    hand.currency && hand.currency !== 'chips'
      ? hand.currency_symbol || currencySymbol(hand.currency) || (hand.currency === 'other' ? '' : '$')
      : hand.currency_symbol && !/^(chips|t|)$/i.test(hand.currency_symbol.trim())
        ? hand.currency_symbol
        : '$';
  const fmtBounty = (b: number) => `${bountySym}${b.toFixed(2)}`;

  const contextMeta = useMemo(() => buildHandContextMeta(hand, lang), [hand, lang]);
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

  const rawSource = useMemo(() => getHandRawSource(hand), [hand]);

  const handleCopySource = async () => {
    if (!rawSource.trim()) return;
    const ok = await copyHandRawToClipboard(hand);
    if (ok) {
      setCopiedKey('raw');
      onNotify?.('good', tr('Исходник раздачи скопирован', 'Hand history copied'));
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

  const encodeUint8Base64 = (bytes: Uint8Array | Uint8ClampedArray): string => {
    let bin = '';
    const chunkSize = 0x8000;
    for (let i = 0; i < bytes.length; i += chunkSize) {
      const sub = bytes.subarray(i, i + chunkSize);
      bin += String.fromCharCode(...sub);
    }
    return btoa(bin);
  };

  const handleCopyCardPng = async () => {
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
        text: `${formatPositionLabel(s.position).padEnd(5)} ${dispName(s.player_name).slice(0, 18).padEnd(19)} ${fmtMoney(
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

    let copied = false;
    try {
      const imgData = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
      const rgba_base64 = encodeUint8Base64(imgData);
      const dataUrl = canvas.toDataURL('image/png');
      const png_base64 = dataUrl.includes(',') ? dataUrl.split(',')[1] : undefined;
      const res = await api.copyImageToClipboard({
        width: canvas.width,
        height: canvas.height,
        rgba_base64,
        png_base64,
      });
      copied = Boolean(res?.ok);
    } catch {
      copied = false;
    }

    if (!copied && typeof ClipboardItem !== 'undefined' && navigator.clipboard?.write) {
      try {
        const blob = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, 'image/png'));
        if (blob) {
          await navigator.clipboard.write([new ClipboardItem({ 'image/png': blob })]);
          copied = true;
        }
      } catch {
        copied = false;
      }
    }

    if (copied) {
      setCopiedKey('png');
      onNotify?.(
        'good',
        tr('Скрин раздачи скопирован в буфер обмена', 'Hand card copied to clipboard')
      );
      window.setTimeout(() => setCopiedKey(null), 1600);
    } else {
      onNotify?.(
        'bad',
        tr('Не удалось скопировать скрин в буфер обмена', 'Failed to copy hand image to clipboard')
      );
    }
  };

  return (
    <div className="h2n-card-wrap">
      <div className="h2n-card-scroll">
        {showRaw && rawSource.trim() ? (
          <div className="h2n-raw-pane">
            <div className="h2n-raw-head">
              <span className="dim" style={{ fontSize: 12, fontWeight: 600 }}>
                {hand.raw_text && hand.raw_text.trim().length > 0
                  ? tr('Оригинал раздачи', 'Original Hand History')
                  : tr('Восстановленный HH (без сырого текста)', 'Exported HH (no raw text stored)')}
              </span>
              <button
                type="button"
                className="pd-btn xs ghost"
                onClick={() => setShowRaw(false)}
              >
                <ArrowLeft size={12} />
                {tr('Карточка', 'Card')}
              </button>
            </div>
            <pre className="h2n-raw-pre h2n-raw-pre-full">{rawSource}</pre>
          </div>
        ) : null}
        <div
          className="h2n-card"
          style={showRaw && rawSource.trim() ? { display: 'none' } : undefined}
        >
        {/* Header (no duplicate #hand_uid — already in modal title badge!) */}
        <div className="h2n-top">
          <div className="h2n-top-line1">
            <span>{stakesHeader}</span>
            {contextMeta.isTournament && contextMeta.formatBadge ? (
              <span
                className="tbl-fmt-badge"
                data-felt={contextMeta.feltVariant}
                title={contextMeta.formatTooltip}
              >
                <i className="tbl-fmt-dot" aria-hidden="true" />
                {contextMeta.formatBadge}
              </span>
            ) : null}
          </div>
          {contextMeta.isTournament &&
          (hand.tournament_title || hand.tournament_buyin_raw || contextMeta.buyinSuffix) ? (
            <div className="h2n-top-tourney" title={contextMeta.fullTooltip}>
              {hand.tournament_title ? <b>{hand.tournament_title}</b> : null}
              {hand.tournament_title && contextMeta.buyinSuffix ? (
                <span> · {contextMeta.buyinSuffix}</span>
              ) : !hand.tournament_title && hand.tournament_buyin_raw ? (
                <b>{hand.tournament_buyin_raw}</b>
              ) : null}
            </div>
          ) : null}
          <div className="h2n-top-line2">
            {hand.n_players} {playersWord(hand.n_players)},{' '}
            {fmtDate(hand.timestamp_utc, true, lang)}, {roomLabel(hand.room)}
            {contextMeta.levelText ? ` · ${contextMeta.levelText}` : ''}
            {hand.flags.is_two_boards ? tr(' · 2 борда', ' · 2 Boards') : hand.flags.is_rit ? ' · RIT' : ''}
            {hand.flags.is_bomb_pot ? ' · Bomb Pot' : ''}
            {hand.flags.is_pko && !contextMeta.isTournament ? ' · PKO' : ''}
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
                ? `${dispName(s.player_name)} · ${
                    s.live_stats.game_type ? `${s.live_stats.game_type} · ` : ''
                  }VPIP ${vpip}% / PFR ${pfr}% (${s.live_stats.hands} ${tr('рук', 'hands')})`
                : dispName(s.player_name);
            return (
              <div
                key={s.seat_no}
                className={`h2n-seat-row ${isFocusSeat(s) ? 'target' : ''}`}
                title={seatTooltip}
              >
                <span className="h2n-seat-pos">{formatPositionLabel(s.position)}</span>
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
                  <span className="pd-badge">{formatPositionLabel(w.position)}</span>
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

          {!hand.ev_pending && (hand.flags.has_allin_equity || hand.plain_view.result.allin_ev.length > 0) && (
            <div className="h2n-ev-strip">
              <span>All-in EV:</span>
              {hand.plain_view.result.allin_ev.length > 0
                ? hand.plain_view.result.allin_ev.map((ev, i) => (
                    <span key={i}>
                      {dispName(ev.player_name)}{' '}
                      <b style={{ color: ev.ev_net_bb != null ? (ev.ev_net_bb >= 0 ? 'var(--hero)' : 'var(--a-allin)') : 'var(--faint)' }}>
                        {fmtSignedBb(ev.ev_net_bb, 2)}
                      </b>{' '}
                      <span className="faint">(Δ {fmtSignedBb(ev.ev_diff_bb, 2)})</span>
                    </span>
                  ))
                : orderedSeats
                    .filter((s) => s.is_target || (s.ev_diff_bb != null && Math.abs(s.ev_diff_bb) > 0.01))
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

      </div>

      {/* Pinned Bottom Footer (always visible without scrolling!) */}
      <div className="h2n-footer">
        <button
          type="button"
          className="pd-btn sm gold"
          disabled={!rawSource.trim()}
          onClick={handleCopySource}
          title={tr(
            'Скопировать исходник раздачи (для GTO Wizard, HRC, H2N)',
            'Copy raw hand history (for GTO Wizard, HRC, H2N)'
          )}
        >
          {copiedKey === 'raw' ? <Check size={14} /> : <Copy size={14} />}
          {tr('Копировать', 'Copy')}
        </button>
        <button
          type="button"
          className={`pd-btn sm ${showRaw ? 'active' : 'ghost'}`}
          style={{ flex: 'none', padding: '0 10px' }}
          aria-pressed={showRaw}
          disabled={!rawSource.trim()}
          onClick={() => setShowRaw((v) => !v)}
          title={tr(
            'Показать оригинальный текст раздачи прямо здесь',
            'Show original raw hand history text inline'
          )}
        >
          <FileText size={13} />
          {tr('Оригинал', 'Raw')}
        </button>
        <button
          type="button"
          className="pd-btn sm ghost"
          style={{ flex: 'none', padding: '0 10px' }}
          onClick={() => void handleCopyCardPng()}
          title={tr('Скопировать скрин раздачи в буфер обмена', 'Copy hand card image to clipboard')}
        >
          {copiedKey === 'png' ? <Check size={13} /> : <ImageIcon size={13} />}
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
