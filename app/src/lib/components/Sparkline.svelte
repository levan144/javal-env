<script lang="ts">
  import { sparkline } from "../format";

  let {
    values,
    max,
    color = "var(--chart-cpu)",
    width = 120,
    height = 28,
    label,
  }: {
    values: number[];
    max?: number;
    color?: string;
    width?: number;
    height?: number;
    label: string;
  } = $props();

  const points = $derived(sparkline(values, width, height, max));
  const area = $derived(points ? `0,${height} ${points} ${width},${height}` : "");
</script>

<svg {width} {height} viewBox="0 0 {width} {height}" role="img" aria-label={label} class="overflow-visible">
  {#if points}
    <polygon points={area} fill={color} opacity="0.12" />
    <polyline {points} fill="none" stroke={color} stroke-width="1.5" stroke-linejoin="round" />
  {:else}
    <line x1="0" y1={height - 0.5} x2={width} y2={height - 0.5} stroke="var(--border)" />
  {/if}
</svg>
