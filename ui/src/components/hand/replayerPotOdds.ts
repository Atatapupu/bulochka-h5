import type { HandDetailResponse, HandSeatDto, HandStepDto } from '../../api/types';

export interface ReplayerPotOdds {
  reqEquityPct: number;
  ratioToOne: number;
  toCall: number;
  toCallBb: number;
  finalPot: number;
  finalPotBb: number;
  actorSeatNo: number;
  actorPosition: string;
  mode: 'decision' | 'facing';
}

interface SimSeatState {
  seatNo: number;
  position: string;
  stack: number;
  streetBet: number;
  folded: boolean;
  allin: boolean;
}

const EPS = 1e-6;

function cloneSimMap(src: Map<number, SimSeatState>): Map<number, SimSeatState> {
  const copy = new Map<number, SimSeatState>();
  for (const [k, v] of src) {
    copy.set(k, { ...v });
  }
  return copy;
}

function maxOtherBet(state: Map<number, SimSeatState>, excludeSeatNo: number): number {
  let max = 0;
  for (const seat of state.values()) {
    if (seat.seatNo === excludeSeatNo) continue;
    if (seat.streetBet > max) max = seat.streetBet;
  }
  return max;
}

function isVoluntaryDecisionAction(act: string): boolean {
  return act === 'fold' || act === 'call' || act === 'raise' || act === 'bet' || act === 'allin';
}

function isSuppressedActionOrStreet(street: string, act: string): boolean {
  if (street === 'showdown' || street === 'meta') return true;
  if (
    act === 'deal_flop' ||
    act === 'deal_turn' ||
    act === 'deal_river' ||
    act === 'check' ||
    act === 'collect' ||
    act === 'show' ||
    act === 'muck' ||
    act === 'uncalled_return' ||
    act === 'cash_out' ||
    act === 'cashout' ||
    act === 'ante' ||
    act === 'splash_drop' ||
    act === 'unknown' ||
    act.startsWith('post_') ||
    act.startsWith('observer_')
  ) {
    return true;
  }
  return false;
}

function calcOddsForSeat(
  seatNo: number,
  state: Map<number, SimSeatState>,
  potBefore: number,
  bb: number,
  mode: 'decision' | 'facing',
  streetMinBet = 0,
  overrideToCall?: number
): ReplayerPotOdds | null {
  const actor = state.get(seatNo);
  if (!actor || actor.folded || actor.stack <= EPS) return null;

  let toCall = 0;
  if (overrideToCall != null && overrideToCall > EPS) {
    toCall = Math.min(overrideToCall, actor.stack);
  } else {
    const highestOtherBet = Math.max(maxOtherBet(state, seatNo), streetMinBet);
    const rawToCall = highestOtherBet - actor.streetBet;
    if (rawToCall <= EPS) return null;
    toCall = Math.min(rawToCall, actor.stack);
  }
  if (toCall <= EPS) return null;

  // Exclude chips committed by opponents above what this actor can match (unwinnable overbet/side-pot excess).
  const actorCap = actor.streetBet + toCall;
  let unwinnableExcess = 0;
  for (const other of state.values()) {
    if (other.seatNo === seatNo) continue;
    if (other.streetBet > actorCap + EPS) {
      unwinnableExcess += other.streetBet - actorCap;
    }
  }

  const effectivePotBefore = Math.max(0, potBefore - unwinnableExcess);
  if (effectivePotBefore <= EPS) return null;

  const finalPot = effectivePotBefore + toCall;
  const reqEquityPct = (toCall / finalPot) * 100;
  const ratioToOne = effectivePotBefore / toCall;
  const denomBb = bb > EPS ? bb : 0;

  return {
    reqEquityPct,
    ratioToOne,
    toCall,
    toCallBb: denomBb > 0 ? toCall / denomBb : 0,
    finalPot,
    finalPotBb: denomBb > 0 ? finalPot / denomBb : 0,
    actorSeatNo: actor.seatNo,
    actorPosition: actor.position,
    mode,
  };
}

export function computeReplayerPotOdds(
  hand: {
    bb: number;
    seats: ReadonlyArray<Pick<HandSeatDto, 'seat_no' | 'position' | 'starting_stack'>>;
    steps: ReadonlyArray<
      Pick<
        HandStepDto,
        | 'street'
        | 'actor_seat_no'
        | 'action'
        | 'amount'
        | 'total_street_bet'
        | 'pot_before'
        | 'pot_after'
        | 'own_stack_after'
        | 'is_allin'
      >
    >;
  },
  clampedIdx: number
): ReplayerPotOdds | null {
  if (!hand.steps.length || clampedIdx < 0 || clampedIdx >= hand.steps.length) {
    return null;
  }

  const bySeatNo = new Map<number, SimSeatState>();
  for (const s of hand.seats) {
    const startStack = Math.max(0, s.starting_stack);
    bySeatNo.set(s.seat_no, {
      seatNo: s.seat_no,
      position: s.position,
      stack: startStack,
      streetBet: 0,
      folded: false,
      allin: startStack <= EPS,
    });
  }

  let prevStreet = 'preflop';
  let hasVoluntaryBetOnStreet = false;
  let streetMinBet = 0;
  let stateBefore: Map<number, SimSeatState> | null = null;
  let hasVoluntaryBetBeforeCur = false;
  let streetMinBetBeforeCur = 0;

  for (let i = 0; i <= clampedIdx; i++) {
    const st = hand.steps[i];
    const stStreet = st.street.toLowerCase();
    if (stStreet !== prevStreet && stStreet !== 'meta') {
      for (const v of bySeatNo.values()) {
        v.streetBet = 0;
      }
      hasVoluntaryBetOnStreet = false;
      streetMinBet = 0;
      prevStreet = stStreet;
    }

    if (i === clampedIdx) {
      stateBefore = cloneSimMap(bySeatNo);
      hasVoluntaryBetBeforeCur = hasVoluntaryBetOnStreet;
      streetMinBetBeforeCur = streetMinBet;
    }

    const rec = bySeatNo.get(st.actor_seat_no);
    const act = st.action.toLowerCase();
    const isDealStep = act === 'deal_flop' || act === 'deal_turn' || act === 'deal_river';

    if (rec && !isDealStep && stStreet !== 'meta') {
      if (act === 'fold') {
        rec.folded = true;
      } else if (act === 'collect') {
        for (const v of bySeatNo.values()) {
          v.streetBet = 0;
        }
        streetMinBet = 0;
        rec.stack = Math.max(0, st.own_stack_after);
      } else if (act === 'show' || act === 'muck' || act === 'splash_drop' || act.startsWith('observer_')) {
        // no chip stack / street bet change
      } else if (act === 'uncalled_return') {
        rec.stack = Math.max(0, st.own_stack_after);
        rec.streetBet = Math.max(0, rec.streetBet - st.amount);
      } else if (act === 'post_dead' || act === 'post_ante' || act === 'ante') {
        rec.stack = Math.max(0, st.own_stack_after);
      } else if (act === 'cash_out' || act === 'cashout') {
        rec.stack = Math.max(0, st.own_stack_after);
      } else {
        rec.stack = Math.max(0, st.own_stack_after);
        if (st.total_street_bet > 0) {
          rec.streetBet = st.total_street_bet;
        } else if (st.amount > 0 && !act.includes('ante')) {
          rec.streetBet += st.amount;
        }
        if (st.is_allin || rec.stack <= EPS) {
          rec.allin = true;
        }
        // Mirror pd-model canonicalize.rs: short all-in BB on preflop sets nominal BB as the call floor.
        if (
          stStreet === 'preflop' &&
          act === 'post_bb' &&
          hand.bb > EPS &&
          (rec.stack <= EPS || st.is_allin) &&
          rec.streetBet < hand.bb - EPS
        ) {
          streetMinBet = Math.max(streetMinBet, hand.bb);
        }
        if (act === 'bet' || act === 'raise' || act === 'allin') {
          hasVoluntaryBetOnStreet = true;
        }
      }
    }
  }

  if (!stateBefore) return null;

  const cur = hand.steps[clampedIdx];
  const curStreet = cur.street.toLowerCase();
  const curAct = cur.action.toLowerCase();
  if (isSuppressedActionOrStreet(curStreet, curAct)) {
    return null;
  }

  const callOverride = cur.amount > EPS ? cur.amount : undefined;

  if (curAct === 'call') {
    return calcOddsForSeat(
      cur.actor_seat_no,
      stateBefore,
      cur.pot_before,
      hand.bb,
      'decision',
      streetMinBetBeforeCur,
      callOverride
    );
  }

  if (curAct === 'fold') {
    if (curStreet === 'preflop' && !hasVoluntaryBetBeforeCur) {
      return null;
    }
    return calcOddsForSeat(
      cur.actor_seat_no,
      stateBefore,
      cur.pot_before,
      hand.bb,
      'decision',
      streetMinBetBeforeCur
    );
  }

  const actorBefore = stateBefore.get(cur.actor_seat_no);
  const maxOtherBefore = Math.max(maxOtherBet(stateBefore, cur.actor_seat_no), streetMinBetBeforeCur);
  const actorStreetBetBefore = actorBefore?.streetBet ?? 0;
  const actorStreetBetAfter =
    cur.total_street_bet > 0 ? cur.total_street_bet : actorStreetBetBefore + Math.max(0, cur.amount);

  if (
    curAct === 'allin' &&
    maxOtherBefore > actorStreetBetBefore + EPS &&
    actorStreetBetAfter <= maxOtherBefore + EPS
  ) {
    return calcOddsForSeat(
      cur.actor_seat_no,
      stateBefore,
      cur.pot_before,
      hand.bb,
      'decision',
      streetMinBetBeforeCur,
      callOverride
    );
  }

  if (curAct === 'bet' || curAct === 'raise' || curAct === 'allin') {
    for (let j = clampedIdx + 1; j < hand.steps.length; j++) {
      const next = hand.steps[j];
      const nextStreet = next.street.toLowerCase();
      if (nextStreet === 'meta') continue;
      if (nextStreet !== curStreet) break;
      const nextAct = next.action.toLowerCase();
      if (!isVoluntaryDecisionAction(nextAct)) continue;
      if (next.actor_seat_no === cur.actor_seat_no) continue;
      return calcOddsForSeat(next.actor_seat_no, bySeatNo, cur.pot_after, hand.bb, 'facing', streetMinBet);
    }
  }

  return null;
}

export type ReplayerPotOddsHand = HandDetailResponse;
