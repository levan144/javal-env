// The usage chart as numbers: samples grouped per service kind into equal
// time steps, stacked, and turned into SVG paths. No DOM, so it is testable.

import type { Model } from "./model";
import { kindOf, KINDS, type Kind } from "./services";

export type Metric = "memory" | "cpu";

/** Points along the chart. */
const STEPS = 60;
const MINUTE = 60_000;
/** Lengths the chart grows through while history builds up, in minutes. */
const SPANS = [5, 15, 30, 60];
/** Newest sample this recent counts as "now". */
const FRESH = 10_000;

export interface Usage {
  /** Minutes the chart covers. */
  minutes: number;
  /** Minutes before now, per point; the last is 0. */
  ago: number[];
  /** Kinds with any use, in stacking order. */
  series: { kind: Kind; values: number[] }[];
  totals: number[];
  /** Points with readings. There are none while the window is closed. */
  known: boolean[];
}

/** Memory in bytes or CPU in percent over the last hour, or less when less is known. */
export function usage(m: Model, metric: Metric, now: number): Usage {
  const all = Object.values(m.metrics).filter((h) => h.length > 0);
  const newest = Math.max(0, ...all.map((h) => h[h.length - 1]!.at));
  const end = newest > now - FRESH ? newest : now;
  const oldest = Math.min(end, ...all.map((h) => h[0]!.at));
  const minutes = SPANS.find((s) => end - oldest <= s * MINUTE) ?? SPANS[SPANS.length - 1]!;
  const size = (minutes * MINUTE) / STEPS;

  const sums = new Map<Kind, number[]>();
  const known = Array<boolean>(STEPS).fill(false);
  // Several services can be one kind (a pool per PHP version), so average
  // each service first and then add those up.
  for (const [name, history] of Object.entries(m.metrics)) {
    const total = Array<number>(STEPS).fill(0);
    const count = Array<number>(STEPS).fill(0);
    for (const s of history) {
      const i = STEPS - 1 - Math.floor((end - s.at) / size);
      if (i < 0 || i >= STEPS) continue;
      total[i]! += metric === "memory" ? s.memory_bytes : s.cpu_percent;
      count[i]! += 1;
      known[i] = true;
    }
    if (!count.some((c) => c > 0)) continue;
    const kind = kindOf(name);
    const sum = sums.get(kind) ?? Array<number>(STEPS).fill(0);
    sums.set(kind, sum);
    for (let i = 0; i < STEPS; i++) if (count[i]) sum[i]! += total[i]! / count[i]!;
  }
  const series = KINDS.flatMap((kind) => {
    const values = sums.get(kind);
    return values ? [{ kind, values }] : [];
  });
  return {
    minutes,
    ago: known.map((_, i) => ((STEPS - 1 - i) * minutes) / STEPS),
    series,
    totals: known.map((_, i) => series.reduce((sum, s) => sum + s.values[i]!, 0)),
    known,
  };
}

/** Top of the scale and its gridlines: at most four, at round numbers. */
export function scale(totals: number[], metric: Metric): { top: number; lines: number[] } {
  const unit = metric === "memory" ? 2 ** 20 : 1;
  const top = Math.max(...totals.map((t) => t / unit), metric === "memory" ? 20 : 1) * 1.1;
  let step = 0.5;
  for (let i = 0; top / step > 4; i++) step *= [2, 2, 2.5][i % 3]!;
  const lines: number[] = [];
  for (let v = step; v <= top; v += step) lines.push(v * unit);
  return { top: top * unit, lines };
}

export interface Shape {
  kind: Kind;
  /** The filled band. */
  area: string;
  /** Its upper edge, only where the service ran. */
  line: string;
}

/** SVG paths for a chart of `width` x `height`. */
export function shapes(u: Usage, top: number, width: number, height: number): Shape[] {
  const n = u.known.length;
  const point = (i: number, v: number) => `${round((i / (n - 1)) * width)},${round(height - (v / top) * height)}`;
  const base = Array<number>(n).fill(0);
  return u.series.map(({ kind, values }) => {
    const upper = base.map((b, i) => b + values[i]!);
    const area = runs(u.known)
      .map(([from, to]) => {
        const at = range(from, to);
        return `M${at.map((i) => point(i, upper[i]!)).join("L")}L${at.reverse().map((i) => point(i, base[i]!)).join("L")}Z`;
      })
      .join("");
    // One step past each end, so the edge meets the band's slope.
    const ran = values.map((v, i) => u.known[i]! && (v > 0 || !!values[i - 1] || !!values[i + 1]));
    const line = runs(ran)
      .map(([from, to]) => `M${range(from, to).map((i) => point(i, upper[i]!)).join("L")}`)
      .join("");
    upper.forEach((v, i) => (base[i] = v));
    return { kind, area, line };
  });
}

/** Stretches of two or more `true`, as first and last index. */
function runs(on: boolean[]): [number, number][] {
  const found: [number, number][] = [];
  let from = -1;
  for (let i = 0; i <= on.length; i++) {
    if (on[i]) {
      if (from < 0) from = i;
    } else {
      if (from >= 0 && i - from > 1) found.push([from, i - 1]);
      from = -1;
    }
  }
  return found;
}

function range(from: number, to: number): number[] {
  return Array.from({ length: to - from + 1 }, (_, i) => from + i);
}

function round(n: number): number {
  return Math.round(n * 10) / 10;
}
