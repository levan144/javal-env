<script lang="ts">
  import type { ServiceStatus } from "../types";

  let { status }: { status: ServiceStatus } = $props();
  const color: Record<ServiceStatus, string> = {
    running: "bg-ok",
    stopped: "bg-muted/40",
    stopping: "bg-warn",
    restarting: "bg-warn",
    failed: "bg-err",
    sleeping: "bg-accent/50",
  };
</script>

<span class="inline-flex items-center gap-1.5 text-xs text-muted">
  <span
    class="size-2 rounded-full {color[status]}"
    class:animate-pulse={status === "restarting" || status === "stopping"}
  ></span>
  {status}
</span>
