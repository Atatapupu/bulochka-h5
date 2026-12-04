/**
 * Mandatory pre-decision table posts (antes, blinds, straddles, dead posts,
 * auto-allins, splash drops, observer setup events) that occur automatically
 * before the first voluntary action in a hand.
 */
export function isOpeningSetupAction(action: string): boolean {
  const a = action.toLowerCase();
  return (
    a.startsWith('post_') ||
    a === 'ante' ||
    a === 'splash_drop' ||
    a === 'observer_enter' ||
    a === 'observer_sit_down' ||
    a === 'observer_buyin'
  );
}

/**
 * Returns the initial step index in `hand.steps` where all leading mandatory
 * opening posts (antes, SB, BB, straddles, dead blinds) have already been
 * placed on the felt and deducted from stacks, ready for the first voluntary decision.
 *
 * Returns `-1` when `steps` is empty or starts directly with a non-setup step.
 */
export function getReplayStartStepIdx(steps: ReadonlyArray<{ action: string }>): number {
  if (steps.length === 0) return -1;
  const firstActionIdx = steps.findIndex((s) => !isOpeningSetupAction(s.action));
  if (firstActionIdx === -1) return steps.length - 1;
  return firstActionIdx - 1;
}

export interface ReplayCollapsedFold {
  seatNo: number;
  name: string;
  position: string;
}

export interface ReplayNavStop {
  stepIdx: number;
  startStepIdx: number;
  collapsedFolds: ReadonlyArray<ReplayCollapsedFold>;
}

/**
 * Builds step stops for replayer navigation, collapsing 2+ consecutive opponent
 * folds on the same street into one click while preserving hero's own fold as
 * an individual stop (so Bulochka/Vychitka `hero_dec_index` jumps stay 1:1).
 */
export function buildReplayNavStops(hand: {
  steps: ReadonlyArray<{
    street: string;
    actor_seat_no: number;
    actor_name: string;
    actor_position: string;
    action: string;
  }>;
  seats: ReadonlyArray<{
    seat_no: number;
    is_target: boolean;
    is_hero: boolean;
  }>;
}): ReplayNavStop[] {
  const steps = hand.steps;
  if (steps.length === 0) return [];
  const minStepIdx = getReplayStartStepIdx(steps);
  const hasTarget = hand.seats.some((s) => s.is_target);
  const focusSeatNo =
    (hasTarget
      ? hand.seats.find((s) => s.is_target)?.seat_no
      : hand.seats.find((s) => s.is_hero)?.seat_no) ?? null;

  const stops: ReplayNavStop[] = [
    { stepIdx: minStepIdx, startStepIdx: minStepIdx, collapsedFolds: [] },
  ];

  let i = minStepIdx + 1;
  while (i < steps.length) {
    const st = steps[i];
    if (st.action.toLowerCase() === 'fold' && st.actor_seat_no !== focusSeatNo) {
      const streetKey = st.street.toLowerCase();
      let j = i + 1;
      while (
        j < steps.length &&
        steps[j].action.toLowerCase() === 'fold' &&
        steps[j].actor_seat_no !== focusSeatNo &&
        steps[j].street.toLowerCase() === streetKey
      ) {
        j += 1;
      }
      if (j - i >= 2) {
        const collapsedFolds: ReplayCollapsedFold[] = [];
        for (let k = i; k < j; k++) {
          collapsedFolds.push({
            seatNo: steps[k].actor_seat_no,
            name: steps[k].actor_name,
            position: steps[k].actor_position,
          });
        }
        stops.push({
          stepIdx: j - 1,
          startStepIdx: i,
          collapsedFolds,
        });
        i = j;
        continue;
      }
    }
    stops.push({
      stepIdx: i,
      startStepIdx: i,
      collapsedFolds: [],
    });
    i += 1;
  }

  return stops;
}

export function findNavStopIndex(
  stops: ReadonlyArray<ReplayNavStop>,
  rawStepIdx: number
): number {
  if (stops.length === 0) return 0;
  if (rawStepIdx <= stops[0].stepIdx) return 0;
  for (let s = 1; s < stops.length; s++) {
    if (rawStepIdx <= stops[s].stepIdx) return s;
  }
  return stops.length - 1;
}

export function stepReplayNav(
  hand: Parameters<typeof buildReplayNavStops>[0] | null | undefined,
  currentStepIdx: number,
  delta: -1 | 1
): number {
  if (!hand || hand.steps.length === 0) return currentStepIdx;
  const stops = buildReplayNavStops(hand);
  if (stops.length === 0) return currentStepIdx;
  const curIdx = findNavStopIndex(stops, currentStepIdx);
  const nextIdx = Math.max(0, Math.min(stops.length - 1, curIdx + delta));
  return stops[nextIdx].stepIdx;
}
