// On-demand services: choices for the idle time.

/** Idle minutes offered in the list. */
export const IDLE_CHOICES = [5, 15, 30, 60, 120, 480] as const;

/** The offered idle minutes plus `current` when it is not one of them, sorted. */
export function idleChoices(current?: number): number[] {
  const out: number[] = [...IDLE_CHOICES];
  if (current !== undefined && !out.includes(current)) out.push(current);
  return out.sort((a, b) => a - b);
}

/** `90` -> `1 h 30 min`. */
export function idleLabel(minutes: number): string {
  const h = Math.floor(minutes / 60);
  const m = minutes % 60;
  if (h === 0) return `${m} min`;
  return m === 0 ? `${h} h` : `${h} h ${m} min`;
}
