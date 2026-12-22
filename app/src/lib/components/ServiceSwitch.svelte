<script lang="ts">
  import { serviceLabel } from "../format";
  import { isLive } from "../services";
  import { all, serviceAction } from "../state.svelte";
  import type { ServiceInfo } from "../types";
  import Switch from "./Switch.svelte";

  /** Starts and stops one service. */
  let { service }: { service: ServiceInfo } = $props();
  let busy = $state(false);

  async function set(on: boolean) {
    busy = true;
    try {
      await serviceAction(on ? "start" : "stop", service.name);
    } finally {
      busy = false;
    }
  }
</script>

<Switch
  checked={isLive(service)}
  label="Run {serviceLabel(service.name)}"
  disabled={busy || all.running !== null || service.status === "stopping" || (!isLive(service) && !service.version)}
  title={service.version || isLive(service) ? undefined : "Install a version first"}
  onchange={set}
/>
