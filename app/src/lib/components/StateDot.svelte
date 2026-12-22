<script lang="ts">
  import type { Tone } from "../services";

  /** A state as a coloured dot. The words must stand next to it. */
  let { tone }: { tone: Tone } = $props();
  const look: Record<Tone, string> = {
    running: "bg-ok ring-3 ring-ok/15",
    asleep: "bg-nap",
    attention: "bg-warn ring-3 ring-warn/20",
    off: "bg-off",
  };
</script>

<span class="size-2 shrink-0 rounded-full {look[tone]}" aria-hidden="true"></span>
