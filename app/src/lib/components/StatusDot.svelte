<script lang="ts">
  import type { ServiceStatus } from "../types";

  let { status }: { status: ServiceStatus } = $props();
  const color: Record<ServiceStatus, string> = {
    running: "bg-ok",
    stopped: "bg-off",
    stopping: "bg-warn",
    restarting: "bg-warn",
    failed: "bg-warn",
    sleeping: "bg-nap",
  };
</script>

<span class="inline-flex items-center gap-1.5 text-[13px] text-muted">
  <span
    class="size-2 rounded-full {color[status]}"
    class:animate-pulse={status === "restarting" || status === "stopping"}
  ></span>
  {status}
</span>
