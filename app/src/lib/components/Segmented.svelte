<script lang="ts" generics="T extends string">
  /** A few choices side by side, one of them on. */
  let {
    options,
    value,
    label,
    onchange,
    disabled = false,
  }: { options: { id: T; label: string }[]; value: T; label: string; onchange: (id: T) => void; disabled?: boolean } = $props();
</script>

<div class="inline-flex rounded-[9px] border border-line bg-bg p-[3px]" role="group" aria-label={label}>
  {#each options as o (o.id)}
    <button
      type="button"
      {disabled}
      class="h-[30px] rounded-md px-3 text-sm font-medium disabled:cursor-not-allowed disabled:opacity-60 {value === o.id ? 'bg-lift text-fg' : 'text-muted hover:text-fg'}"
      aria-pressed={value === o.id}
      onclick={() => onchange(o.id)}>{o.label}</button
    >
  {/each}
</div>
