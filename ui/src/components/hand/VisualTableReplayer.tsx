import React, { useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowDown,
  ArrowUp,
  Check,
  ChevronLeft,
  ChevronRight,
  Copy,
  Eye,
  EyeOff,
  FileText,
  HelpCircle,
  Pause,
  Play,
} from 'lucide-react';
import type { HandDetailResponse, HandSeatDto, HandStepDto } from '../../api/types';
import { useI18n } from '../../i18n';
import {
  actionColor,
  actionLabelRu,
  currencySymbol,
  fmtBb,
  fmtInt,
  fmtMoney,
  fmtPct,
  fmtSignedBb,
  formatPositionLabel,
  isCashFormatKey,
  isTournamentFormatKey,
  ruPlural,
  streetLabelRu,
} from '../../utils/format';
import {
  buildHandContextMeta,
  copyHandRawToClipboard,
  getHandIdentityKey,
  getHandRawSource,
} from '../../utils/handText';
import { CardRow, CardTile } from '../CardTile';
import { registerEscapeHandler } from '../../utils/escapeStack';
import { getUiPref, setUiPref, subscribeUiPrefs } from '../../utils/uiPrefs';
import { PlainHandCard } from './PlainHandCard';
import { computeReplayerPotOdds } from './replayerPotOdds';
import {
  buildReplayNavStops,
  findNavStopIndex,
  getReplayStartStepIdx,
  isOpeningSetupAction,
} from './replayerSteps';

export interface ReplayerHandNav {
  index: number;
  total: number;
  totalIsLowerBound?: boolean;
  hasPrev: boolean;
  hasNext: boolean;
  onPrev: () => void;
  onNext: () => void;
}

interface VisualTableReplayerProps {
  hand: HandDetailResponse;
  stepIdx: number;
  onStepChange: (next: number) => void;
  unitMode: 'bb' | 'cash';
  onUnitModeChange: (u: 'bb' | 'cash') => void;
  maskNames: boolean;
  onMaskNamesChange: (m: boolean) => void;
  /** Show tournament title, format/felt badge, buy-in, room, blinds & level in the top context strip. */
  showTableMeta?: boolean;
  /** Show "Copy" and "Text" controls in the table context bar (when PlainHandCard is not side-by-side). */
  showHandActions?: boolean;
  onNotify?: (tone: 'info' | 'good' | 'bad', msg: string) => void;
  /** Whether the parent container handles `M` / Star bookmarking hotkeys. */
  canBookmark?: boolean;
  /** Whether the parent modal handles `F` expand and `Ctrl +/−/0` window resizing. */
  canResizeModal?: boolean;
  /** Optional hand-list navigation rendered in its own visually isolated capsule on the bottom-left anchor. */
  handNav?: ReplayerHandNav | null;
}

interface SeatReplayState {
  seat: HandSeatDto;
  stack: number;
  stackBb: number;
  streetBet: number;
  streetBetBb: number;
  folded: boolean;
  allin: boolean;
  lastAction: HandStepDto | null;
  wonAmount: number;
  wonBb: number;
  showed: boolean;
}

const PRESET_COORDS: Record<number, Array<{ x: number; y: number; bx: number; by: number; dx: number; dy: number }>> = {
  2: [
    { x: 50, y: 86.5, bx: 50, by: 67.5, dx: 66, dy: 78 },
    { x: 50, y: 12.5, bx: 50, by: 28.5, dx: 34, dy: 21 },
  ],
  3: [
    { x: 50, y: 86.5, bx: 50, by: 67.5, dx: 66, dy: 78 },
    { x: 15, y: 26, bx: 30, by: 36, dx: 24, dy: 39 },
    { x: 85, y: 26, bx: 70, by: 36, dx: 76, dy: 39 },
  ],
  4: [
    { x: 50, y: 86.5, bx: 50, by: 67.5, dx: 66, dy: 78 },
    { x: 11.5, y: 49, bx: 26, by: 56, dx: 21, dy: 60 },
    { x: 50, y: 12.5, bx: 50, by: 28.5, dx: 34, dy: 21 },
    { x: 88.5, y: 49, bx: 74, by: 56, dx: 79, dy: 39 },
  ],
  5: [
    { x: 50, y: 86.5, bx: 50, by: 67.5, dx: 66, dy: 78 },
    { x: 12, y: 63, bx: 32, by: 60, dx: 23, dy: 69 },
    { x: 20, y: 18, bx: 34, by: 31, dx: 30, dy: 25 },
    { x: 80, y: 18, bx: 66, by: 31, dx: 70, dy: 25 },
    { x: 88, y: 63, bx: 68, by: 60, dx: 77, dy: 69 },
  ],
  6: [
    { x: 50, y: 86.5, bx: 50, by: 67.5, dx: 66, dy: 78 },
    { x: 12, y: 64, bx: 32, by: 60, dx: 23, dy: 69 },
    { x: 12, y: 27, bx: 32, by: 36, dx: 23, dy: 31 },
    { x: 50, y: 12.5, bx: 50, by: 28.5, dx: 34, dy: 21 },
    { x: 88, y: 27, bx: 68, by: 36, dx: 77, dy: 31 },
    { x: 88, y: 64, bx: 68, by: 60, dx: 77, dy: 69 },
  ],
  7: [
    { x: 50, y: 87, bx: 50, by: 68, dx: 65, dy: 79 },
    { x: 14, y: 71, bx: 31, by: 63, dx: 24, dy: 73 },
    { x: 11, y: 39, bx: 28, by: 43, dx: 21, dy: 43 },
    { x: 31, y: 14, bx: 39, by: 29, dx: 34, dy: 22 },
    { x: 69, y: 14, bx: 61, by: 29, dx: 66, dy: 22 },
    { x: 89, y: 39, bx: 72, by: 43, dx: 79, dy: 43 },
    { x: 86, y: 71, bx: 69, by: 63, dx: 76, dy: 73 },
  ],
  8: [
    { x: 50, y: 87, bx: 50, by: 68, dx: 64, dy: 79 },
    { x: 17, y: 76, bx: 32, by: 65, dx: 25, dy: 74 },
    { x: 10.5, y: 49, bx: 27, by: 49, dx: 20, dy: 50 },
    { x: 19, y: 21, bx: 34, by: 34, dx: 27, dy: 28 },
    { x: 50, y: 12.5, bx: 50, by: 28.5, dx: 37, dy: 21 },
    { x: 81, y: 21, bx: 66, by: 34, dx: 73, dy: 28 },
    { x: 89.5, y: 49, bx: 73, by: 49, dx: 80, dy: 50 },
    { x: 83, y: 76, bx: 68, by: 65, dx: 75, dy: 74 },
  ],
  9: [
    { x: 50, y: 87.5, bx: 50, by: 67, dx: 63, dy: 78 },
    { x: 20, y: 79, bx: 33, by: 64, dx: 30, dy: 74 },
    { x: 10.5, y: 56, bx: 29, by: 53, dx: 22.5, dy: 59 },
    { x: 12.5, y: 29, bx: 30, by: 39, dx: 24, dy: 35 },
    { x: 35, y: 13, bx: 41, by: 30.5, dx: 46, dy: 20 },
    { x: 65, y: 13, bx: 59, by: 30.5, dx: 54, dy: 20 },
    { x: 87.5, y: 29, bx: 70, by: 39, dx: 76, dy: 35 },
    { x: 89.5, y: 56, bx: 71, by: 53, dx: 77.5, dy: 59 },
    { x: 80, y: 79, bx: 67, by: 64, dx: 70, dy: 74 },
  ],
  10: [
    { x: 50, y: 87.5, bx: 50, by: 68.5, dx: 62, dy: 79 },
    { x: 22, y: 80, bx: 34, by: 66, dx: 28, dy: 75 },
    { x: 10.5, y: 60, bx: 27, by: 56, dx: 20, dy: 60 },
    { x: 10.5, y: 36, bx: 27, by: 41, dx: 20, dy: 39 },
    { x: 26, y: 15, bx: 36, by: 30, dx: 30, dy: 23 },
    { x: 50, y: 12, bx: 50, by: 28, dx: 39, dy: 20 },
    { x: 74, y: 15, bx: 64, by: 30, dx: 70, dy: 23 },
    { x: 89.5, y: 36, bx: 73, by: 41, dx: 80, dy: 39 },
    { x: 89.5, y: 60, bx: 73, by: 56, dx: 80, dy: 60 },
    { x: 78, y: 80, bx: 66, by: 66, dx: 72, dy: 75 },
  ],
};

function seatCoords(relIndex: number, totalSeats: number) {
  const preset = PRESET_COORDS[totalSeats];
  if (preset && preset[relIndex]) return preset[relIndex];
  const ang = Math.PI / 2 + (relIndex * 2 * Math.PI) / Math.max(2, totalSeats);
  const rx = totalSeats >= 9 ? 43 : 41;
  const ry = totalSeats >= 9 ? 37.5 : 37;
  const brx = 27;
  const bry = 22.5;
  const c = Math.cos(ang);
  const s = Math.sin(ang);
  return {
    x: 50 + rx * c,
    y: relIndex === 0 ? 86.5 : 49 + ry * s,
    bx: 50 + brx * c,
    by: relIndex === 0 ? 67.5 : 49 + bry * s,
    dx: 50 + (rx - 9.5) * Math.cos(ang + 0.16),
    dy: 49 + (ry - 8.5) * Math.sin(ang + 0.16),
  };
}

export const VisualTableReplayer: React.FC<VisualTableReplayerProps> = ({
  hand,
  stepIdx,
  onStepChange,
  unitMode,
  onUnitModeChange,
  maskNames,
  onMaskNamesChange,
  showTableMeta = false,
  showHandActions = false,
  onNotify,
  canBookmark = false,
  canResizeModal = false,
  handNav = null,
}) => {
  const { lang, tr } = useI18n();
  const [revealAllKnown, setRevealAllKnownState] = useState<boolean>(() =>
    Boolean(getUiPref<boolean>('replayer_reveal_all', false))
  );
  const setRevealAllKnown = (updater: boolean | ((v: boolean) => boolean)) => {
    setRevealAllKnownState((prev) => {
      const next = typeof updater === 'function' ? updater(prev) : updater;
      setUiPref('replayer_reveal_all', next);
      return next;
    });
  };
  React.useEffect(() => {
    return subscribeUiPrefs(() => {
      const pref = getUiPref<boolean | null>('replayer_reveal_all', null);
      if (typeof pref === 'boolean') setRevealAllKnownState(pref);
    });
  }, []);
  const handIdentityKey = useMemo(() => getHandIdentityKey(hand), [hand]);
  const [playing, setPlaying] = useState(false);
  const [textOpen, setTextOpen] = useState(false);
  const [textTab, setTextTab] = useState<'raw' | 'card'>('raw');
  const [copiedRaw, setCopiedRaw] = useState(false);
  const [hotkeysOpen, setHotkeysOpen] = useState(false);
  const hotkeysRef = useRef<HTMLDivElement | null>(null);

  React.useEffect(() => {
    setPlaying(false);
    setTextOpen(false);
    setCopiedRaw(false);
  }, [handIdentityKey]);

  React.useEffect(() => {
    if (!textOpen) return;
    return registerEscapeHandler(() => setTextOpen(false));
  }, [textOpen]);

  React.useEffect(() => {
    if (!hotkeysOpen) return;
    const onDown = (e: MouseEvent) => {
      if (hotkeysRef.current && !hotkeysRef.current.contains(e.target as Node)) {
        setHotkeysOpen(false);
      }
    };
    const unregEsc = registerEscapeHandler(() => setHotkeysOpen(false));
    window.addEventListener('mousedown', onDown);
    return () => {
      unregEsc();
      window.removeEventListener('mousedown', onDown);
    };
  }, [hotkeysOpen]);

  // Adapt table canvas aspect ratio smoothly to actual stage dimensions (eliminates dead vertical black bars!)
  const stageRef = useRef<HTMLDivElement | null>(null);
  const wheelLockRef = useRef<number>(0);
  const [canvasDims, setCanvasDims] = useState<{ w: number; h: number } | null>(null);

  useLayoutEffect(() => {
    if (textOpen) return;
    const el = stageRef.current;
    if (!el) return;
    let rafId = 0;
    const measure = () => {
      rafId = 0;
      const sw = el.clientWidth;
      const sh = el.clientHeight;
      if (sw <= 0 || sh <= 0) return;
      const narrow = sw < 560;
      const padX = narrow ? 8 : 16;
      const padY = sh < 280 ? 6 : 12;
      const availW = Math.max(1, sw - padX);
      const availH = Math.max(1, sh - padY);
      const naturalAspect = availW / availH;
      const aspect = narrow
        ? Math.max(1.05, Math.min(1.28, naturalAspect))
        : Math.max(1.24, Math.min(1.52, naturalAspect));
      const maxW = narrow ? availW : Math.min(availW, 1680);
      let w = maxW;
      let h = w / aspect;
      if (h > availH) {
        h = availH;
        w = h * aspect;
      }
      const nw = Math.floor(w);
      const nh = Math.floor(h);
      setCanvasDims((prev) =>
        prev && Math.abs(prev.w - nw) < 2 && Math.abs(prev.h - nh) < 2 ? prev : { w: nw, h: nh }
      );
    };
    const schedule = () => {
      if (!rafId) rafId = window.requestAnimationFrame(measure);
    };
    measure();
    const ro = new ResizeObserver(schedule);
    ro.observe(el);
    return () => {
      ro.disconnect();
      if (rafId) window.cancelAnimationFrame(rafId);
    };
  }, [textOpen]);

  const minStepIdx = useMemo(() => getReplayStartStepIdx(hand.steps), [hand.steps]);
  const maxStepIdx = hand.steps.length - 1;
  const navStops = useMemo(
    () => buildReplayNavStops({ steps: hand.steps, seats: hand.seats }),
    [hand.steps, hand.seats]
  );
  const totalNavSteps = Math.max(0, navStops.length - 1);
  const curStopIdx = useMemo(
    () => findNavStopIndex(navStops, Math.max(minStepIdx, Math.min(stepIdx, maxStepIdx))),
    [navStops, stepIdx, minStepIdx, maxStepIdx]
  );
  const curNavStop = navStops[curStopIdx] ?? null;
  const isCollapsedFoldStop = Boolean(curNavStop && curNavStop.collapsedFolds.length >= 2);

  const openingSetupKind = useMemo<'blinds_antes' | 'blinds' | 'antes' | null>(() => {
    if (minStepIdx < 0) return null;
    const setupSteps = hand.steps.slice(0, minStepIdx + 1);
    const hasAntes =
      hand.ante > 0 ||
      setupSteps.some((s) => {
        const a = s.action.toLowerCase();
        return a === 'post_ante' || a === 'ante';
      });
    const hasBlinds =
      hand.bb > 0 ||
      setupSteps.some((s) => {
        const a = s.action.toLowerCase();
        return (
          a === 'post_sb' ||
          a === 'post_bb' ||
          a === 'post_straddle' ||
          a === 'post_dead' ||
          a === 'post_auto_allin'
        );
      });
    if (hasAntes && hasBlinds) return 'blinds_antes';
    if (hasBlinds) return 'blinds';
    if (hasAntes) return 'antes';
    return null;
  }, [hand.steps, hand.ante, hand.bb, minStepIdx]);

  React.useEffect(() => {
    if (!playing) return;
    if (curStopIdx >= totalNavSteps) {
      setPlaying(false);
      return;
    }
    const id = window.setInterval(() => {
      const nextStop = navStops[Math.min(totalNavSteps, curStopIdx + 1)];
      if (nextStop) onStepChange(nextStop.stepIdx);
    }, 900);
    return () => window.clearInterval(id);
  }, [playing, curStopIdx, totalNavSteps, navStops, onStepChange]);

  const contextMeta = useMemo(() => buildHandContextMeta(hand, lang), [hand, lang]);
  const rawSource = useMemo(() => getHandRawSource(hand), [hand]);
  const feltVariant = contextMeta.feltVariant;

  const handleCopyHand = async () => {
    const ok = await copyHandRawToClipboard(hand);
    if (ok) {
      setCopiedRaw(true);
      onNotify?.('good', tr('Исходник раздачи скопирован', 'Hand history copied'));
      window.setTimeout(() => setCopiedRaw(false), 1600);
    } else {
      onNotify?.('bad', tr('Не удалось скопировать в буфер обмена', 'Failed to copy to clipboard'));
    }
  };

  const orderedSeats = useMemo(() => {
    const seats = [...hand.seats].sort((a, b) => a.seat_no - b.seat_no);
    const hasTarget = seats.some((s) => s.is_target);
    const targetIdx = seats.findIndex((s) => (hasTarget ? s.is_target : s.is_hero));
    if (targetIdx <= 0) return seats;
    return [...seats.slice(targetIdx), ...seats.slice(0, targetIdx)];
  }, [hand.seats]);

  const streetStarts = useMemo(() => {
    const map: Record<'preflop' | 'flop' | 'turn' | 'river', number | null> = {
      preflop: hand.steps.length > 0 ? minStepIdx : null,
      flop: null,
      turn: null,
      river: null,
    };
    hand.steps.forEach((st, i) => {
      const k = st.street.toLowerCase();
      if (k === 'flop' && map.flop === null) map.flop = i;
      if (k === 'turn' && map.turn === null) map.turn = i;
      if (k === 'river' && map.river === null) map.river = i;
    });
    return map;
  }, [hand.steps, minStepIdx]);

  const snapshot = useMemo(() => {
    const clampedIdx = Math.max(minStepIdx, Math.min(stepIdx, maxStepIdx));
    const curStep: HandStepDto | null = clampedIdx >= 0 ? hand.steps[clampedIdx] : null;
    const activeStreet = (curStep?.street ?? 'preflop').toLowerCase();

    const bySeatNo = new Map<number, SeatReplayState>();
    for (const s of hand.seats) {
      bySeatNo.set(s.seat_no, {
        seat: s,
        stack: s.starting_stack,
        stackBb: s.starting_stack_bb,
        streetBet: 0,
        streetBetBb: 0,
        folded: false,
        allin: false,
        lastAction: null,
        wonAmount: 0,
        wonBb: 0,
        showed: false,
      });
    }

    let prevStreet = 'preflop';
    let pot = 0;
    let potBb = 0;

    for (let i = 0; i <= clampedIdx; i++) {
      const st = hand.steps[i];
      const stStreet = st.street.toLowerCase();
      if (stStreet !== prevStreet && stStreet !== 'meta') {
        for (const v of bySeatNo.values()) {
          v.streetBet = 0;
          v.streetBetBb = 0;
          if (stStreet !== 'showdown' && v.lastAction && !v.folded) {
            v.lastAction = null;
          }
        }
        prevStreet = stStreet;
      }

      const rec = bySeatNo.get(st.actor_seat_no);
      const act = st.action.toLowerCase();
      const isDealStep = act === 'deal_flop' || act === 'deal_turn' || act === 'deal_river';

      if (rec && !isDealStep) {
        if (act === 'fold') {
          rec.folded = true;
          rec.lastAction = st;
        } else if (act === 'collect') {
          for (const v of bySeatNo.values()) {
            v.streetBet = 0;
            v.streetBetBb = 0;
          }
          rec.wonAmount += st.amount;
          rec.wonBb += st.amount_bb;
          rec.stack = st.own_stack_after;
          rec.stackBb = st.own_stack_after_bb;
          rec.lastAction = st;
        } else if (act === 'show') {
          rec.showed = true;
        } else if (act === 'uncalled_return') {
          rec.stack = st.own_stack_after;
          rec.stackBb = st.own_stack_after_bb;
          rec.streetBet = Math.max(0, rec.streetBet - st.amount);
          rec.streetBetBb = Math.max(0, rec.streetBetBb - st.amount_bb);
        } else if (act === 'post_dead' || act === 'post_ante' || act === 'ante') {
          rec.stack = st.own_stack_after;
          rec.stackBb = st.own_stack_after_bb;
        } else if (act === 'cash_out' || act === 'cashout') {
          rec.stack = st.own_stack_after;
          rec.stackBb = st.own_stack_after_bb;
          rec.lastAction = st;
        } else {
          rec.stack = st.own_stack_after;
          rec.stackBb = st.own_stack_after_bb;
          if (st.total_street_bet > 0) {
            rec.streetBet = st.total_street_bet;
            rec.streetBetBb = st.total_street_bet_bb;
          } else if (st.amount > 0 && !act.includes('ante')) {
            rec.streetBet += st.amount;
            rec.streetBetBb += st.amount_bb;
          }
          if (st.is_allin || rec.stackBb <= 0.001) {
            rec.allin = true;
          }
          rec.lastAction = st;
        }
      }

      pot = st.pot_after;
      potBb = st.pot_after_bb;
    }

    const revealedCards =
      activeStreet === 'preflop'
        ? 0
        : activeStreet === 'flop'
          ? 3
          : activeStreet === 'turn'
            ? 4
            : 5;

    const visibleBoards = hand.boards.map((b) => b.slice(0, revealedCards));
    const isFinalStep = clampedIdx === hand.steps.length - 1;

    // Vychitka canon: center pot pill shows ONLY chips already collected in the middle
    // (prior streets + antes/dead/splash), NEVER double-counting active current-street bets
    // lying on the felt in front of players.
    let streetBetsSum = 0;
    let streetBetsSumBb = 0;
    if (!isFinalStep) {
      for (const v of bySeatNo.values()) {
        streetBetsSum += v.streetBet;
        streetBetsSumBb += v.streetBetBb;
      }
    }
    const centerPot = Math.max(0, pot - streetBetsSum);
    const centerPotBb = Math.max(0, potBb - streetBetsSumBb);

    return {
      clampedIdx,
      curStep,
      activeStreet,
      bySeatNo,
      pot,
      potBb,
      centerPot,
      centerPotBb,
      revealedCards,
      visibleBoards,
      isFinalStep,
    };
  }, [hand, stepIdx, minStepIdx, maxStepIdx]);

  const isTournament = isTournamentFormatKey(hand.format);
  const chipCurrency = isTournament ? 'chips' : hand.currency;
  const bountySym =
    hand.currency && hand.currency !== 'chips'
      ? hand.currency_symbol || currencySymbol(hand.currency) || (hand.currency === 'other' ? '' : '$')
      : hand.currency_symbol && !/^(chips|t|)$/i.test(hand.currency_symbol.trim())
        ? hand.currency_symbol
        : '$';
  const fmtBounty = (b: number) => `${bountySym}${b.toFixed(2)}`;

  const fmtAmt = (cash: number, bb: number) =>
    unitMode === 'bb' ? fmtBb(bb) : fmtMoney(cash, chipCurrency);

  const fmtSignedAmt = (cash: number, bb: number) => {
    if (unitMode === 'bb') return fmtSignedBb(bb, 2);
    const sign = cash > 0 ? '+' : cash < 0 ? '−' : '';
    return `${sign}${fmtMoney(Math.abs(cash), chipCurrency)}`;
  };

  const isPlo = hand.game_type.startsWith('plo');
  const holeBackCount =
    hand.game_type === 'plo6' ? 6 : hand.game_type === 'plo5' ? 5 : hand.game_type === 'plo4' ? 4 : 2;

  const buttonRelIdx = (() => {
    const exact = orderedSeats.findIndex((s) => s.seat_no === hand.button_seat);
    if (exact >= 0) return exact;
    return orderedSeats.findIndex((s) => (s.position || '').toUpperCase() === 'BTN');
  })();

  const curStep = snapshot.curStep;
  const potOdds = useMemo(
    () => computeReplayerPotOdds(hand, snapshot.clampedIdx),
    [hand, snapshot.clampedIdx]
  );

  return (
    <div className="tbl-wrap">
      {(showTableMeta || showHandActions) ? (
        <div className="tbl-context-bar" data-testid="tbl-context-bar">
          <div className="tbl-context-info" title={contextMeta.fullTooltip}>
            {contextMeta.formatBadge ? (
              <span
                className="tbl-fmt-badge"
                data-felt={isCashFormatKey(hand.format) ? 'cash' : feltVariant}
                data-testid="tbl-fmt-badge"
                title={contextMeta.formatTooltip}
              >
                <i className="tbl-fmt-dot" aria-hidden="true" />
                {contextMeta.formatBadge}
              </span>
            ) : null}
            {contextMeta.primaryTitle ? (
              <b className="tbl-context-title" data-testid="tbl-tournament-title">
                {contextMeta.primaryTitle}
              </b>
            ) : null}
            {contextMeta.buyinSuffix ? (
              <span className="tbl-context-buyin num">{contextMeta.buyinSuffix}</span>
            ) : null}
            <div className="tbl-context-meta">
              {contextMeta.roomText ? (
                <span className="tbl-context-room">{contextMeta.roomText}</span>
              ) : null}
              {contextMeta.blindsText ? (
                <span className="num">{contextMeta.blindsText}</span>
              ) : null}
              {contextMeta.levelText ? (
                <span className="num">{contextMeta.levelText}</span>
              ) : null}
              {contextMeta.dateText ? (
                <span className="tbl-context-date num">{contextMeta.dateText}</span>
              ) : null}
            </div>
          </div>

          {showHandActions ? (
            <div className="tbl-context-actions">
              <button
                type="button"
                className="pd-btn xs ghost"
                data-testid="tbl-copy-hh-btn"
                disabled={!rawSource.trim()}
                onClick={() => void handleCopyHand()}
                title={tr(
                  'Скопировать исходник раздачи (для GTO Wizard, HRC, H2N)',
                  'Copy raw hand history (for GTO Wizard, HRC, H2N)'
                )}
              >
                {copiedRaw ? <Check size={12} /> : <Copy size={12} />}
                <span>{copiedRaw ? tr('Скопировано', 'Copied') : tr('Копировать', 'Copy')}</span>
              </button>
              <button
                type="button"
                className={`pd-btn xs ${textOpen ? 'active' : 'ghost'}`}
                data-testid="tbl-toggle-text-btn"
                aria-pressed={textOpen}
                onClick={() => {
                  setPlaying(false);
                  if (!textOpen && !rawSource.trim()) {
                    setTextTab('card');
                  }
                  setTextOpen((v) => !v);
                }}
                title={tr(
                  'Показать текст раздачи (оригинал с нокаутами и карточку)',
                  'Show hand history text (raw HH & structured card)'
                )}
              >
                <FileText size={12} />
                <span>{tr('Текст', 'Text')}</span>
              </button>
            </div>
          ) : null}
        </div>
      ) : null}

      {/* Sub-bar: $, BB, Все карты, Скрыть ники | Живая телеметрия */}
      <div className="tbl-subbar">
        <div className="tbl-subbar-left">
          <div className="pd-seg" role="group" aria-label={tr('Единицы стеков', 'Stack units')}>
            <button
              type="button"
              aria-pressed={unitMode === 'cash'}
              onClick={() => onUnitModeChange('cash')}
            >
              {isTournament
                ? tr('Фиш', 'Ch')
                : hand.currency === 'other'
                  ? tr('Деньги', 'Cash')
                  : hand.currency_symbol || '$'}
            </button>
            <button
              type="button"
              aria-pressed={unitMode === 'bb'}
              onClick={() => onUnitModeChange('bb')}
            >
              bb
            </button>
          </div>

          <button
            type="button"
            className={`pd-btn sm ${revealAllKnown ? 'active' : ''}`}
            aria-pressed={revealAllKnown}
            onClick={() => setRevealAllKnown((v) => !v)}
            title={tr('Показать все известные карманные карты с префлопа', 'Reveal all known hole cards from preflop')}
          >
            {tr('Все карты', 'All Cards')}
          </button>

          <button
            type="button"
            className={`pd-btn sm ${maskNames ? 'active' : 'ghost'}`}
            aria-pressed={maskNames}
            onClick={() => onMaskNamesChange(!maskNames)}
            title={maskNames ? tr('Показать настоящие ники', 'Show real player names') : tr('Скрыть ники игроков', 'Hide player names')}
            aria-label={tr('Скрыть ники', 'Hide names')}
          >
            {maskNames ? <EyeOff size={14} /> : <Eye size={14} />}
          </button>
        </div>

        <div className="tbl-metric-pills">
          <span className="tbl-metric">
            {tr('Эфф. стек:', 'Eff. stack:')}{' '}
            <b>
              {curStep && curStep.eff_stack_at_decision_bb > 0
                ? fmtAmt(curStep.eff_stack_at_decision_bb * hand.bb, curStep.eff_stack_at_decision_bb)
                : '--'}
            </b>
          </span>
          {curStep && curStep.pot_pct != null ? (
            <span className="tbl-metric">
              {tr('% банка:', '% pot:')} <b>{fmtPct(curStep.pot_pct, 0)}</b>
            </span>
          ) : null}
          {potOdds ? (
            <span
              className="tbl-metric is-odds"
              data-testid="tbl-pot-odds"
              title={(() => {
                const posLbl = potOdds.actorPosition
                  ? formatPositionLabel(potOdds.actorPosition)
                  : '';
                const posPart = posLbl ? ` (${posLbl})` : '';
                const ratioStr = `${potOdds.ratioToOne.toFixed(1)}:1`;
                const callStr = fmtAmt(potOdds.toCall, potOdds.toCallBb);
                const potStr = fmtAmt(potOdds.finalPot, potOdds.finalPotBb);
                return tr(
                  `Шансы банка${posPart}: ${fmtPct(potOdds.reqEquityPct, 1)} (${ratioStr}) · колл ${callStr} в банк ${potStr}`,
                  `Pot odds${posPart}: ${fmtPct(potOdds.reqEquityPct, 1)} (${ratioStr}) · call ${callStr} into ${potStr} pot`
                );
              })()}
            >
              {tr('Шансы:', 'Odds:')}{' '}
              <b>{fmtPct(potOdds.reqEquityPct, potOdds.reqEquityPct < 10 ? 1 : 0)}</b>
            </span>
          ) : null}
          {curStep && curStep.time_ms > 0 ? (
            <span className="tbl-metric">
              {tr('Время:', 'Time:')} <b>{(curStep.time_ms / 1000).toFixed(1)} {tr('с', 's')}</b>
            </span>
          ) : null}
        </div>
      </div>

      {textOpen ? (
        <div className="tbl-text-pane" data-testid="tbl-text-pane">
          <div className="tbl-text-head">
            <div className="pd-seg sm" role="tablist" aria-label={tr('Формат текста раздачи', 'Hand text format')}>
              <button
                type="button"
                role="tab"
                data-testid="tbl-text-tab-raw"
                aria-selected={textTab === 'raw'}
                aria-pressed={textTab === 'raw'}
                disabled={!rawSource.trim()}
                onClick={() => setTextTab('raw')}
              >
                {tr('Оригинал', 'Raw')}
              </button>
              <button
                type="button"
                role="tab"
                data-testid="tbl-text-tab-card"
                aria-selected={textTab === 'card'}
                aria-pressed={textTab === 'card'}
                onClick={() => setTextTab('card')}
              >
                {tr('Карточка', 'Card')}
              </button>
            </div>

            <div className="tbl-text-head-actions">
              <button
                type="button"
                className="pd-btn xs ghost"
                disabled={!rawSource.trim()}
                onClick={() => void handleCopyHand()}
              >
                {copiedRaw ? <Check size={12} /> : <Copy size={12} />}
                <span>{copiedRaw ? tr('Скопировано', 'Copied') : tr('Копировать', 'Copy')}</span>
              </button>
              <button
                type="button"
                className="pd-btn xs"
                data-testid="tbl-back-to-table-btn"
                onClick={() => setTextOpen(false)}
              >
                <ChevronLeft size={12} />
                <span>{tr('К столу', 'Back to table')}</span>
              </button>
            </div>
          </div>

          <div className="tbl-text-body">
            {textTab === 'raw' && rawSource.trim() ? (
              <pre className="h2n-raw-pre h2n-raw-pre-full" data-testid="tbl-raw-hh-pre">
                {rawSource}
              </pre>
            ) : (
              <PlainHandCard
                hand={hand}
                unitMode={unitMode}
                maskNames={maskNames}
                currentStepIdx={stepIdx}
                onSelectStep={(idx) => {
                  onStepChange(idx);
                  setTextOpen(false);
                }}
                onNotify={onNotify}
              />
            )}
          </div>
        </div>
      ) : (
        <>
      {/* Stage with Leather Rail + Felt + Big bulochka.gg Plates & Hole Cards (mouse wheel steps hand!) */}
      <div
        className="tbl-stage"
        ref={stageRef}
        data-felt={feltVariant}
        onWheel={(e) => {
          if (e.ctrlKey || e.metaKey) return;
          if (Math.abs(e.deltaY) < 4 || navStops.length === 0) return;
          const now = Date.now();
          if (now - wheelLockRef.current < 90) return;
          wheelLockRef.current = now;
          setPlaying(false);
          const nextIdx =
            e.deltaY > 0
              ? Math.min(totalNavSteps, curStopIdx + 1)
              : Math.max(0, curStopIdx - 1);
          onStepChange(navStops[nextIdx].stepIdx);
        }}
      >
        <div
          className="tbl-canvas"
          data-seats={orderedSeats.length}
          style={
            canvasDims
              ? { width: `${canvasDims.w}px`, height: `${canvasDims.h}px` }
              : undefined
          }
        >
          <div className="tbl-felt" />

          {/* Center Pot (GG-inspired two-layer hierarchy) & Board(s) */}
          {(() => {
            const hasTotalPot = snapshot.potBb > 0.001 || snapshot.centerPotBb > 0.001;
            const displayTotalCash = snapshot.potBb > 0.001 ? snapshot.pot : snapshot.centerPot;
            const displayTotalBb = snapshot.potBb > 0.001 ? snapshot.potBb : snapshot.centerPotBb;
            const showCenterPot = !snapshot.isFinalStep && snapshot.centerPotBb > 0.001;
            const isDualBoard = snapshot.visibleBoards.length > 1;
            return (
              <div className={`tbl-center ${isDualBoard ? 'is-dual' : ''}`}>
                <div
                  className="tbl-pot-total"
                  style={!hasTotalPot ? { visibility: 'hidden' } : undefined}
                  title={
                    showCenterPot
                      ? `${tr('Общий банк со ставками улицы', 'Total pot incl. street bets')}: ${fmtAmt(displayTotalCash, displayTotalBb)} (${tr('в центре', 'center')}: ${fmtAmt(snapshot.centerPot, snapshot.centerPotBb)})`
                      : `${tr('Общий банк', 'Total pot')}: ${fmtAmt(displayTotalCash, displayTotalBb)}`
                  }
                >
                  <span className="tbl-pot-total-lbl">{tr('Общий банк:', 'Total pot:')}</span>
                  <span className="tbl-pot-total-val num">{fmtAmt(displayTotalCash, displayTotalBb)}</span>
                </div>

                <div className="tbl-boards-stack">
                  {(snapshot.visibleBoards.length > 0 ? snapshot.visibleBoards : [[]]).map(
                    (board, bi) => (
                      <div key={bi} className={`tbl-board-row ${isDualBoard ? 'dual' : ''}`}>
                        {isDualBoard ? <span className="tbl-board-label">#{bi + 1}</span> : null}
                        {Array.from({ length: 5 }).map((_, ci) => {
                          const card = board[ci];
                          if (card) {
                            return <CardTile key={`${bi}-${ci}-${card}`} card={card} />;
                          }
                          return <span key={`${bi}-${ci}-empty`} className="tbl-board-slot" />;
                        })}
                      </div>
                    )
                  )}
                </div>

                <div
                  className="tbl-pot-center"
                  style={!showCenterPot ? { visibility: 'hidden' } : undefined}
                  title={
                    showCenterPot
                      ? `${tr('Собранный банк в центре (прошлые улицы / анте)', 'Collected center pot (prior streets / antes)')}: ${fmtAmt(snapshot.centerPot, snapshot.centerPotBb)}`
                      : undefined
                  }
                >
                  <span className="tbl-chip-dot" aria-hidden="true" />
                  <span className="num">
                    {fmtAmt(snapshot.centerPot, snapshot.centerPotBb)}
                  </span>
                </div>
              </div>
            );
          })()}

          {/* Seats + On-Felt Bets */}
          {(() => {
            const hasTargetSeat = orderedSeats.some((x) => x.is_target);
            return orderedSeats.map((s, relIdx) => {
            const st = snapshot.bySeatNo.get(s.seat_no)!;
            const pos = seatCoords(relIdx, orderedSeats.length);
            const drawX = isPlo
              ? pos.x < 20
                ? Math.max(pos.x, 14.5)
                : pos.x > 80
                  ? Math.min(pos.x, 85.5)
                  : pos.x
              : pos.x;
            const isDealCur =
              curStep?.action === 'deal_flop' ||
              curStep?.action === 'deal_turn' ||
              curStep?.action === 'deal_river';
            const isSetupCur =
              snapshot.clampedIdx <= minStepIdx ||
              Boolean(curStep && isOpeningSetupAction(curStep.action));
            const isTurn =
              !isDealCur &&
              !isSetupCur &&
              !isCollapsedFoldStop &&
              curStep?.actor_seat_no === s.seat_no;
            const isWinner =
              snapshot.isFinalStep && (s.net > 0 || (st.wonAmount > 0 && s.net >= 0));
            const showCards =
              s.hole_cards.length > 0 &&
              (revealAllKnown || s.is_target || s.is_hero || st.showed || snapshot.isFinalStep);

            const isHeroOrTarget = Boolean(hasTargetSeat ? s.is_target : s.is_hero);
            const posLabel = formatPositionLabel(s.position);
            const displayNick = maskNames
              ? isHeroOrTarget
                ? 'Hero'
                : posLabel || tr('Игрок', 'Player')
              : s.player_name;
            const showPosPill = Boolean(posLabel) && displayNick !== posLabel;

            const lastAct = st.lastAction;
            const actKind = (lastAct?.action || '').toLowerCase();
            const actIsBlind = isOpeningSetupAction(actKind);
            const hasFeltBet = st.streetBet > 0 && !snapshot.isFinalStep;
            // Do NOT duplicate bet/raise chip label under plate when the bet chip is already on the felt!
            const showActionTag =
              Boolean(lastAct) &&
              !actIsBlind &&
              !(hasFeltBet && (actKind === 'bet' || actKind === 'raise' || actKind === 'call'));

            const ploCardCount = isPlo ? Math.max(holeBackCount, showCards ? s.hole_cards.length : 0) : 0;

            return (
              <React.Fragment key={s.seat_no}>
                <div
                  className={`tbl-seat ${isHeroOrTarget ? 'target' : ''} ${
                    isTurn ? 'turn' : ''
                  } ${st.folded ? 'folded' : ''} ${isWinner ? 'winner' : ''}`}
                  style={{ left: `${drawX}%`, top: `${pos.y}%` }}
                >
                  {/* Big legible hole cards standing cleanly ABOVE plate */}
                  <div className={`tbl-seat-hole ${isPlo ? `plo plo-${ploCardCount}` : ''}`}>
                    {showCards ? (
                      <CardRow cards={s.hole_cards} fan />
                    ) : !st.folded ? (
                      <CardRow
                        cards={[]}
                        backCount={holeBackCount}
                        backVariant="blue"
                        fan
                      />
                    ) : null}
                  </div>

                  {/* bulochka.gg Plate: Name + Position on top, BIG Cream Stack below */}
                  <div className="tbl-plate">
                    {relIdx === buttonRelIdx ? (
                      <div
                        className={`tbl-dealer ${drawX > 55 ? 'dealer-left' : 'dealer-right'}`}
                        title={tr('Кнопка дилера (BTN)', 'Dealer button (BTN)')}
                      >
                        D
                      </div>
                    ) : null}
                    <div className="tbl-plate-top">
                      <span className="tbl-nick" title={displayNick}>
                        {displayNick}
                      </span>
                      {showPosPill ? <span className="tbl-pos">{posLabel}</span> : null}
                    </div>
                    <div className="tbl-plate-bot">
                      <span className={`tbl-stack ${st.allin ? 'allin' : ''}`}>
                        {st.allin && st.stackBb <= 0.01
                          ? tr('Олл-ин', 'All-in')
                          : fmtAmt(st.stack, st.stackBb)}
                      </span>
                      {s.bounty > 0 ? (
                        <span className="tbl-bounty">
                          KO {fmtBounty(s.bounty)}
                        </span>
                      ) : null}
                    </div>
                  </div>

                  {/* Fixed-height action caption beneath plate (non-duplicating) */}
                  <div className="tbl-seat-act">
                    {st.wonAmount > 0 ? (
                      <span
                        className="tbl-act-tag"
                        style={{
                          color:
                            hand.boards.length === 1 && s.net_bb < 0
                              ? 'var(--a-allin)'
                              : 'var(--hero)',
                        }}
                      >
                        {hand.boards.length > 1
                          ? `+${fmtAmt(st.wonAmount, st.wonBb)}`
                          : fmtSignedAmt(s.net, s.net_bb)}
                      </span>
                    ) : showActionTag && lastAct ? (
                      <span
                        className="tbl-act-tag"
                        style={{ color: actionColor(lastAct.action) }}
                      >
                        {actionLabelRu(lastAct.action, lang)}
                        {lastAct.time_ms > 0 ? (
                          <span className="tbl-act-time">
                            {(lastAct.time_ms / 1000).toFixed(1)} {tr('с', 's')}
                          </span>
                        ) : null}
                      </span>
                    ) : null}
                  </div>
                </div>

                {/* Street bet chip on felt */}
                {hasFeltBet ? (
                  <div
                    className="tbl-bet"
                    style={{ left: `${pos.bx}%`, top: `${pos.by}%` }}
                  >
                    <span className="tbl-chip-dot" aria-hidden="true" />
                    <span>{fmtAmt(st.streetBet, st.streetBetBb)}</span>
                  </div>
                ) : null}
              </React.Fragment>
            );
          });
          })()}
        </div>
      </div>

      {/* Bottom Controls: Caption + Scrubber + Street Stepper (100% Russian) */}
      {(() => {
        const isInitialSetup = snapshot.clampedIdx <= minStepIdx || !curStep;
        const openingLabel =
          openingSetupKind === 'blinds_antes'
            ? tr('Блайнды и анте выставлены', 'Blinds & antes posted')
            : openingSetupKind === 'blinds'
              ? tr('Блайнды выставлены', 'Blinds posted')
              : openingSetupKind === 'antes'
                ? tr('Анте выставлены', 'Antes posted')
                : null;
        return (
      <div className="tbl-controls">
        <div className="tbl-caption-bar">
          {isInitialSetup ? (
            openingLabel ? (
              <>
                <span className="dim">{streetLabelRu('preflop', lang)}</span>
                <span>·</span>
                <span className="dim">{openingLabel}</span>
              </>
            ) : (
              <span className="dim">{tr('Начало раздачи', 'Start of hand')}</span>
            )
          ) : curStep && isCollapsedFoldStop && curNavStop ? (
            <>
              <span className="dim">{streetLabelRu(curStep.street, lang)}</span>
              <span>·</span>
              <span style={{ color: actionColor('fold'), fontWeight: 700 }}>
                {lang === 'en'
                  ? `${curNavStop.collapsedFolds.length} folds`
                  : `${curNavStop.collapsedFolds.length} ${ruPlural(curNavStop.collapsedFolds.length, 'пас', 'паса', 'пасов')}`}
              </span>
              <span className="dim">
                (
                {curNavStop.collapsedFolds
                  .map((f) => formatPositionLabel(f.position) || (maskNames ? tr('Игрок', 'Player') : f.name))
                  .join(', ')}
                )
              </span>
            </>
          ) : curStep ? (
            curStep.action === 'deal_flop' ||
            curStep.action === 'deal_turn' ||
            curStep.action === 'deal_river' ? (
              <>
                <span className="dim">{streetLabelRu(curStep.street, lang)}</span>
                <span>·</span>
                <span style={{ color: 'var(--accent)', fontWeight: 600 }}>
                  {actionLabelRu(curStep.action, lang)}
                </span>
                {(() => {
                  const primary = hand.boards[0] ?? [];
                  const dealCards =
                    curStep.action === 'deal_flop'
                      ? primary.slice(0, 3)
                      : curStep.action === 'deal_turn'
                        ? primary.slice(3, 4)
                        : primary.slice(4, 5);
                  return dealCards.length > 0 ? (
                    <CardRow cards={dealCards} width={18} flat tight />
                  ) : null;
                })()}
              </>
            ) : (
            <>
              <span className="dim">{streetLabelRu(curStep.street, lang)}</span>
              <span>·</span>
              <b>
                {(() => {
                  if (!maskNames) return curStep.actor_name;
                  const hasTarget = hand.seats.some((x) => x.is_target);
                  const actorSeat = hand.seats.find((x) => x.seat_no === curStep.actor_seat_no);
                  if (hasTarget ? actorSeat?.is_target : actorSeat?.is_hero) return 'Hero';
                  return curStep.actor_position || tr('Игрок', 'Player');
                })()}
              </b>
              <span style={{ color: actionColor(curStep.action), fontWeight: 700 }}>
                {curStep.action === 'collect' && hand.boards.length === 1
                  ? (() => {
                      const seat = hand.seats.find((x) => x.seat_no === curStep.actor_seat_no);
                      if (seat && seat.net_bb < 0) {
                        return `${tr('забрал', 'collected')} ${fmtAmt(curStep.amount, curStep.amount_bb)} (${tr('итог', 'net')} ${fmtSignedAmt(seat.net, seat.net_bb)})`;
                      }
                      const lbl = actionLabelRu(curStep.action, lang);
                      return seat
                        ? `${lbl} ${fmtSignedAmt(seat.net, seat.net_bb)}`
                        : curStep.amount_bb > 0
                          ? `${lbl} ${fmtAmt(curStep.amount, curStep.amount_bb)}`
                          : lbl;
                    })()
                  : `${actionLabelRu(curStep.action, lang)}${
                      curStep.amount_bb > 0
                        ? (() => {
                            const useTotal =
                              (curStep.action === 'raise' || curStep.action === 'allin') &&
                              curStep.total_street_bet_bb > 0;
                            return ` ${fmtAmt(
                              useTotal ? curStep.total_street_bet : curStep.amount,
                              useTotal ? curStep.total_street_bet_bb : curStep.amount_bb
                            )}`;
                          })()
                        : ''
                    }`}
              </span>
              {curStep.pot_pct != null ? (
                <span className="dim">({fmtPct(curStep.pot_pct, 0)} {tr('банка', 'pot')})</span>
              ) : null}
            </>
            )
          ) : (
            <span className="dim">{tr('Начало раздачи', 'Start of hand')}</span>
          )}
        </div>

        <div className="tbl-scrubber-row">
          <span className="tbl-step-count">
            {tr('Шаг', 'Step')} <b>{curStopIdx}</b> / {totalNavSteps}
          </span>
          <input
            type="range"
            className="tbl-range"
            min={0}
            max={totalNavSteps}
            value={curStopIdx}
            disabled={totalNavSteps <= 0}
            style={
              {
                '--scrubber-ratio':
                  totalNavSteps > 0
                    ? curStopIdx / totalNavSteps
                    : 0,
              } as React.CSSProperties
            }
            onChange={(e) => {
              setPlaying(false);
              const target = navStops[Number(e.target.value)];
              if (target) onStepChange(target.stepIdx);
            }}
            aria-label={tr('Перемотка шагов раздачи', 'Hand step scrubber')}
          />
          <button
            type="button"
            className={`tbl-auto-btn ${playing ? 'playing' : ''}`}
            onClick={() => setPlaying((p) => !p)}
            disabled={totalNavSteps <= 0}
          >
            {playing ? <Pause size={15} /> : <Play size={15} />}
            {playing ? tr('Пауза', 'Pause') : tr('Авто', 'Auto')}
          </button>
        </div>

        <div className={`tbl-streets-row ${handNav ? 'with-hand-nav' : ''}`}>
          {/* Left Anchor: Visually isolated Hand Switcher (vertical ↑/↓ arrows + label + counter — zero step mistaps!) */}
          <div className="tbl-dock-left">
            {handNav ? (
              <div
                className="tbl-hand-nav"
                role="group"
                aria-label={tr('Переключение раздач', 'Switch hands')}
              >
                <button
                  type="button"
                  className="tbl-hand-btn"
                  disabled={!handNav.hasPrev}
                  onClick={() => {
                    setPlaying(false);
                    handNav.onPrev();
                  }}
                  title={tr('Предыдущая раздача в списке (↑)', 'Previous hand in list (↑)')}
                  aria-label={tr('Предыдущая раздача', 'Previous hand')}
                >
                  <ArrowUp size={14} />
                </button>
                <span
                  className="tbl-hand-counter num"
                  title={tr('Переключение раздач клавишами ↑ и ↓', 'Switch hands with ↑ and ↓ keys')}
                >
                  <span className="tbl-hand-lbl">{tr('Разд.', 'Hand')}</span>
                  <b>{fmtInt(handNav.index)}</b>
                  <span className="faint">
                    /{fmtInt(handNav.total)}
                    {handNav.totalIsLowerBound ? '+' : ''}
                  </span>
                </span>
                <button
                  type="button"
                  className="tbl-hand-btn"
                  disabled={!handNav.hasNext}
                  onClick={() => {
                    setPlaying(false);
                    handNav.onNext();
                  }}
                  title={tr('Следующая раздача в списке (↓)', 'Next hand in list (↓)')}
                  aria-label={tr('Следующая раздача', 'Next hand')}
                >
                  <ArrowDown size={14} />
                </button>
              </div>
            ) : null}
          </div>

          {/* Center Anchor: Strictly In-Hand Action Stepper & Streets */}
          <div className="tbl-dock-center">
            <div className="tbl-step-pair" role="group" aria-label={tr('Пошаговая навигация', 'Step controls')}>
              <button
                type="button"
                className="tbl-step-btn"
                title={tr('Предыдущее действие (← или колесо мыши вверх)', 'Previous action (← or scroll up)')}
                disabled={curStopIdx <= 0}
                onClick={() => {
                  setPlaying(false);
                  const prev = navStops[Math.max(0, curStopIdx - 1)];
                  if (prev) onStepChange(prev.stepIdx);
                }}
              >
                <ChevronLeft size={19} />
                <span>{tr('Назад', 'Back')}</span>
              </button>

              <button
                type="button"
                className="tbl-step-btn primary"
                title={tr('Следующее действие (→ или колесо мыши вниз)', 'Next action (→ or scroll down)')}
                disabled={curStopIdx >= totalNavSteps}
                onClick={() => {
                  setPlaying(false);
                  const next = navStops[Math.min(totalNavSteps, curStopIdx + 1)];
                  if (next) onStepChange(next.stepIdx);
                }}
              >
                <span>{tr('Вперёд', 'Next')}</span>
                <ChevronRight size={19} />
              </button>
            </div>

            <span className="tbl-bar-sep" aria-hidden="true" />

            <div className="tbl-street-group" role="group" aria-label={tr('Переход к улице', 'Jump to street')}>
              {(['preflop', 'flop', 'turn', 'river'] as const).map((st) => {
                const start = streetStarts[st];
                const isCurrent = snapshot.activeStreet === st;
                return (
                  <button
                    key={st}
                    type="button"
                    className="tbl-street-btn"
                    disabled={start === null}
                    aria-current={isCurrent ? 'true' : undefined}
                    onClick={() => {
                      if (start !== null) {
                        setPlaying(false);
                        onStepChange(start);
                      }
                    }}
                  >
                    {streetLabelRu(st, lang)}
                  </button>
                );
              })}
            </div>
          </div>

          {/* Right Anchor: Hotkeys help */}
          <div className="tbl-dock-right">
            <div className="pd-popover-anchor" ref={hotkeysRef}>
              <button
                type="button"
                className={`tbl-jump-btn ghost ${hotkeysOpen ? 'active' : ''}`}
                aria-expanded={hotkeysOpen}
                aria-label={tr('Горячие клавиши', 'Keyboard shortcuts')}
                title={tr('Горячие клавиши (←/→ или колесо — шаги, ↑/↓ — раздачи)', 'Hotkeys (←/→ or wheel — steps, ↑/↓ — hands)')}
                onClick={() => setHotkeysOpen((v) => !v)}
              >
                <HelpCircle size={15} />
              </button>
              {hotkeysOpen ? (
                <div
                  className="pop-menu-popover"
                  style={{ top: 'auto', bottom: 'calc(100% + 6px)', right: 0, minWidth: 230, padding: '8px 10px', gap: 5, fontSize: 12 }}
                >
                  <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                    <span className="dim">{tr('Шаги', 'Steps')}</span>
                    <span><kbd className="tbl-kbd">←</kbd> <kbd className="tbl-kbd">→</kbd> / {tr('колесо', 'wheel')}</span>
                  </div>
                  <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                    <span className="dim">{tr('Раздачи', 'Hands')}</span>
                    <span><kbd className="tbl-kbd">↑</kbd> <kbd className="tbl-kbd">↓</kbd></span>
                  </div>
                  <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                    <span className="dim">{tr('Текст / Стол / Оба', 'Text / Table / Split')}</span>
                    <kbd className="tbl-kbd">P</kbd>
                  </div>
                  {canBookmark ? (
                    <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                      <span className="dim">{tr('Звёздочка', 'Star')}</span>
                      <kbd className="tbl-kbd">M</kbd>
                    </div>
                  ) : null}
                  {canResizeModal ? (
                    <>
                      <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                        <span className="dim">{tr('Развернуть', 'Expand')}</span>
                        <kbd className="tbl-kbd">F</kbd>
                      </div>
                      <div style={{ display: 'flex', justifyContent: 'space-between', gap: 10 }}>
                        <span className="dim">{tr('Размер окна', 'Window size')}</span>
                        <span><kbd className="tbl-kbd">Ctrl</kbd> <kbd className="tbl-kbd">+</kbd>/<kbd className="tbl-kbd">−</kbd>/<kbd className="tbl-kbd">0</kbd></span>
                      </div>
                    </>
                  ) : null}
                </div>
              ) : null}
            </div>
          </div>
        </div>
      </div>
        );
      })()}
        </>
      )}
    </div>
  );
};
