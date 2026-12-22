<script lang="ts">
  import { kindColor, kindOf, monogram } from "../services";

  /** A service's monogram in its colour; grey while it does not run. */
  let { name, lit = true }: { name: string; lit?: boolean } = $props();
</script>

<span
  class="grid size-[34px] shrink-0 place-items-center rounded-[9px] font-mono text-[13px] font-medium
    {lit
    ? 'bg-[color-mix(in_srgb,var(--c)_18%,var(--panel))] text-[color-mix(in_srgb,var(--c)_60%,var(--text))]'
    : 'bg-panel-2 text-muted'}"
  style:--c={kindColor(kindOf(name))}
  aria-hidden="true"
>
  {monogram(name)}
</span>
