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
