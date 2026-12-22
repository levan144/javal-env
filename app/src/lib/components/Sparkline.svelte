<script lang="ts">
  import { sparkline } from "../format";

  /** The shape of recent use. The value itself stands beside it. */
  let {
    values,
    color,
    width = 120,
    height = 26,
  }: { values: number[]; color: string; width?: number; height?: number } = $props();

  const points = $derived(sparkline(values, width, height));
</script>

<svg {width} {height} viewBox="0 0 {width} {height}" aria-hidden="true" class="overflow-visible">
  {#if values.length > 1}
    <polyline {points} fill="none" stroke={color} stroke-width="1.75" stroke-linejoin="round" />
  {:else}
    <line x1="0" y1={height} x2={width} y2={height} stroke="var(--border-2)" stroke-width="1.5" />
  {/if}
</svg>
