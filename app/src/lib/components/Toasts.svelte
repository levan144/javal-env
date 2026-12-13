<script lang="ts">
  import { CircleAlert, CircleCheck } from "@lucide/svelte";
  import { toasts } from "../state.svelte";
</script>

<div class="pointer-events-none fixed right-4 bottom-4 z-50 flex w-80 flex-col gap-2">
  {#each toasts as t (t.id)}
    <div class="card pointer-events-auto flex items-start gap-2 p-3 text-[13px] shadow-lg" role="status">
      {#if t.kind === "error"}
        <CircleAlert class="mt-0.5 size-4 shrink-0 text-err" />
      {:else}
        <CircleCheck class="mt-0.5 size-4 shrink-0 text-ok" />
      {/if}
      <span class="selectable">{t.text}</span>
    </div>
  {/each}
</div>
