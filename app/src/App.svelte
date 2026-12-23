<script lang="ts">
  import { Play, RefreshCw, TriangleAlert } from "@lucide/svelte";
  import { daemon } from "./lib/daemon";
  import Sidebar from "./lib/components/Sidebar.svelte";
  import Toasts from "./lib/components/Toasts.svelte";
  import TopBar from "./lib/components/TopBar.svelte";
  import CommandPalette from "./lib/components/CommandPalette.svelte";
  import { parseRoute, type Route } from "./lib/route";
  import { app, errorText, restartDaemon, start, startDaemon, toast } from "./lib/state.svelte";
  import Overview from "./pages/Overview.svelte";
  import Services from "./pages/Services.svelte";
  import Databases from "./pages/Databases.svelte";
  import Modules from "./pages/Modules.svelte";
  import Plugins from "./pages/Plugins.svelte";
  import Settings from "./pages/Settings.svelte";
  import Sites from "./pages/Sites.svelte";

  /** Services and Sites also show the detail part of the address. */
  const plain = {
    overview: Overview,
    databases: Databases,
    modules: Modules,
    plugins: Plugins,
    settings: Settings,
  } as const;

  let route = $state.raw<Route>(parseRoute(location.hash));
  let searching = $state(false);
  let restarting = $state(false);
  let main: HTMLElement | undefined = $state();

  async function restart() {
    restarting = true;
    await restartDaemon();
    restarting = false;
  }

  /** Links to sites open in the default browser, not inside the app. */
  function onclick(e: MouseEvent) {
    const a = (e.target as Element | null)?.closest?.("a[target=_blank]");
    if (!(a instanceof HTMLAnchorElement)) return;
    e.preventDefault();
    void daemon()
      .then((d) => d.openUrl(a.href))
      .catch((err) => toast("error", errorText(err)));
  }

  function onkeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.key.toLowerCase() === "k") {
      e.preventDefault();
      searching = true;
    }
  }

  $effect(() => {
    const onhash = () => {
      const next = parseRoute(location.hash);
      if (next.page !== route.page) main?.scrollTo(0, 0);
      route = next;
    };
    window.addEventListener("hashchange", onhash);
    void start();
    return () => window.removeEventListener("hashchange", onhash);
  });
</script>

<svelte:document {onclick} />
<svelte:window {onkeydown} />

<div class="flex h-full">
  <Sidebar {route} />
  <div class="flex min-w-0 flex-1 flex-col">
    <TopBar onsearch={() => (searching = true)} />
    {#if app.error && !restarting}
      <div class="flex items-center gap-2.5 border-b border-line bg-panel px-8 py-2.5 text-sm text-err" role="alert">
        <TriangleAlert class="size-4 shrink-0" />
        <span class="selectable min-w-0 flex-1">{app.error}</span>
        {#if !app.connected}
          <button class="btn shrink-0" onclick={startDaemon}><Play class="size-3.5" /> Start service</button>
        {/if}
      </div>
    {/if}
    {#if app.otherVersion || restarting}
      <div class="flex items-center gap-2.5 border-b border-line bg-panel px-8 py-2.5 text-sm" role="status">
        <RefreshCw class="size-4 shrink-0 text-warn {restarting ? 'animate-spin' : ''}" />
        <span class="min-w-0 flex-1">
          {restarting
            ? "Restarting the Javal Env service and what ran. Databases may take a moment to stop."
            : `The Javal Env service still runs version ${app.otherVersion}. Restart it to finish the update; what runs now is started again.`}
        </span>
        <button class="btn shrink-0" disabled={restarting} onclick={restart}>Restart service</button>
      </div>
    {/if}
    <!-- `relative`, or hidden inputs far down the page make the window scroll too. -->
    <main class="relative min-h-0 flex-1 overflow-y-auto" bind:this={main}>
      <!-- While disconnected the figures are stale: dim them and block actions. -->
      <div class="min-h-full {app.connected ? '' : 'opacity-50'}" inert={!app.connected}>
        <!-- Keyed so each visit reloads the page's data. -->
        {#key route.page}
          {#if route.page === "services"}
            <Services {route} />
          {:else if route.page === "sites"}
            <Sites {route} />
          {:else}
            {@const Current = plain[route.page]}
            <Current />
          {/if}
        {/key}
      </div>
    </main>
  </div>
</div>
{#if searching}<CommandPalette onclose={() => (searching = false)} />{/if}
<Toasts />
