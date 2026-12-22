<script lang="ts">
  import type { Attachment } from "svelte/attachments";
  import { memory, percent } from "../format";
  import { KIND_LABEL, kindColor } from "../services";
  import { scale, shapes, type Metric, type Usage } from "../usage";

  /** Use over time, one band per service, with the values under the pointer. */
  let { data, metric }: { data: Usage; metric: Metric } = $props();

  const HEIGHT = 200;
  /** Right of the plot, for the scale. */
  const SCALE = 58;
  const TIP = 190;
  let width = $state(0);
  let at = $state<number | null>(null);

  const inner = $derived(Math.max(width - SCALE, 1));
  const axis = $derived(scale(data.totals, metric));
  const bands = $derived(shapes(data, axis.top, inner, HEIGHT));
  const last = $derived(data.ago.length - 1);
  const x = $derived(at === null ? 0 : (at / last) * inner);
  const show = $derived(metric === "memory" ? memory : percent);

  function when(minutes: number): string {
    if (minutes === 0) return "Now";
    return minutes < 1 ? `${Math.round(minutes * 60)} s ago` : `${Math.round(minutes)} min ago`;
  }

  const follow: Attachment<SVGSVGElement> = (svg) => {
    const move = (e: PointerEvent) => {
      const i = Math.round(((e.clientX - svg.getBoundingClientRect().left) / inner) * last);
      at = i >= 0 && i <= last ? i : null;
    };
    const leave = () => (at = null);
    svg.addEventListener("pointermove", move);
    svg.addEventListener("pointerleave", leave);
    return () => {
      svg.removeEventListener("pointermove", move);
      svg.removeEventListener("pointerleave", leave);
    };
  };
</script>

<div class="relative" bind:clientWidth={width}>
  <svg
    {@attach follow}
    width="100%"
    height={HEIGHT + 24}
    role="img"
    aria-label="{metric === 'memory' ? 'Memory' : 'CPU'} per service over the last {data.minutes} minutes, now {show(data.totals[last] ?? 0)}"
    class="block overflow-visible text-[12.5px]"
  >
    {#each axis.lines as v (v)}
      {@const y = HEIGHT - (v / axis.top) * HEIGHT}
      <line x1="0" x2={inner} y1={y} y2={y} stroke="var(--border)" />
      <text x={width} y={y + 4} text-anchor="end" fill="var(--muted)">{metric === "memory" ? memory(v) : `${v}%`}</text>
    {/each}
    {#each bands as b (b.kind)}
      <path d={b.area} fill={kindColor(b.kind)} fill-opacity="0.32" />
      <path d={b.line} fill="none" stroke={kindColor(b.kind)} stroke-width="2" stroke-linejoin="round" />
    {/each}
    <line x1="0" x2={inner} y1={HEIGHT} y2={HEIGHT} stroke="var(--border-2)" />
    <g fill="var(--muted)">
      <text x="0" y={HEIGHT + 19}>{data.minutes === 60 ? "1 hour ago" : `${data.minutes} min ago`}</text>
      <text x={inner} y={HEIGHT + 19} text-anchor="end">now</text>
    </g>
    {#if at !== null}
      <line x1={x} x2={x} y1="0" y2={HEIGHT} stroke="var(--soft)" />
    {/if}
  </svg>
  {#if at !== null}
    {@const i = at}
    <div
      class="pointer-events-none absolute top-0 z-10 rounded-[10px] border border-line-2 bg-lift px-3 py-2.5 text-[13px] shadow-xl"
      style:width="{TIP}px"
      style:left="{x > inner / 2 ? x - TIP - 12 : x + 12}px"
    >
      <p class="mb-1 text-soft">{when(data.ago[i] ?? 0)}</p>
      {#if data.known[i]}
        {#each data.series.filter((s) => s.values[i]).reverse() as s (s.kind)}
          <div class="flex items-center gap-2">
            <span class="h-[3px] w-3 rounded-full" style:background={kindColor(s.kind)}></span>
            {KIND_LABEL[s.kind]}<span class="ml-auto font-medium tabular-nums">{show(s.values[i]!)}</span>
          </div>
        {/each}
        <div class="mt-1 flex">Total<span class="ml-auto font-medium tabular-nums">{show(data.totals[i] ?? 0)}</span></div>
      {:else}
        <p>No readings</p>
      {/if}
    </div>
  {/if}
</div>
