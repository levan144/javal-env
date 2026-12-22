<script lang="ts">
  import { Copy, Eye, EyeOff } from "@lucide/svelte";
  import { toast } from "../state.svelte";

  /** A value shown as dots until revealed, with a copy button. */
  let { value, label, hidden = true }: { value: string; label: string; hidden?: boolean } = $props();
  let shown = $state(false);

  async function copy() {
    try {
      await navigator.clipboard.writeText(value);
      toast("ok", `${label} copied`);
    } catch {
      toast("error", `Could not copy the ${label.toLowerCase()}`);
    }
  }
</script>

<span class="flex min-w-0 items-center gap-1">
  <code class="selectable min-w-0 truncate rounded bg-panel-2 px-1.5 py-0.5 text-[13px]" title={hidden && !shown ? undefined : value}>
    {hidden && !shown ? "•".repeat(Math.min(value.length, 16)) : value}
  </code>
  {#if hidden}
    <button class="btn-icon size-6" onclick={() => (shown = !shown)} aria-label="{shown ? 'Hide' : 'Show'} {label}">
      {#if shown}<EyeOff class="size-3.5" />{:else}<Eye class="size-3.5" />{/if}
    </button>
  {/if}
  <button class="btn-icon size-6" onclick={copy} aria-label="Copy {label}"><Copy class="size-3.5" /></button>
</span>
