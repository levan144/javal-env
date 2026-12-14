<script lang="ts">
  import { Blocks, Database, Globe, LayoutDashboard, Puzzle, Server, Settings } from "@lucide/svelte";
  import { app } from "../state.svelte";

  let { page }: { page: string } = $props();
  /** Databases shows only while a database module is on. */
  const hasDb = $derived(
    app.services.some((s) => (s.name === "mariadb" || s.name === "postgresql") && s.module_enabled),
  );
  const items = $derived([
    { id: "dashboard", label: "Dashboard", icon: LayoutDashboard },
    { id: "services", label: "Services", icon: Server },
    { id: "sites", label: "Sites", icon: Globe },
    ...(hasDb ? [{ id: "databases", label: "Databases", icon: Database }] : []),
    { id: "modules", label: "Modules", icon: Blocks },
    { id: "plugins", label: "Plugins", icon: Puzzle },
  ]);
</script>

<nav class="flex w-52 shrink-0 flex-col border-r border-line bg-panel" aria-label="Main">
  <div class="flex items-center gap-2 px-4 py-4">
    <div class="flex size-7 items-center justify-center rounded-md bg-accent text-[13px] font-bold text-white">J</div>
    <div class="leading-tight">
      <div class="text-[13px] font-semibold">Javal Env</div>
      <div class="text-[11px] text-muted">Local dev environment</div>
    </div>
  </div>
  <ul class="flex flex-col gap-0.5 px-2">
    {#each items as item (item.id)}
      <li>
        <a
          href="#/{item.id}"
          class="flex items-center gap-2.5 rounded-md px-2.5 py-1.5 text-[13px] transition-colors
            {page === item.id ? 'bg-accent-soft font-medium text-accent' : 'text-muted hover:bg-panel-2 hover:text-fg'}"
          aria-current={page === item.id ? "page" : undefined}
        >
          <item.icon class="size-4" />
          {item.label}
        </a>
      </li>
    {/each}
  </ul>
  <div class="mt-auto px-2 pb-2">
    <a
      href="#/settings"
      class="flex items-center gap-2.5 rounded-md px-2.5 py-1.5 text-[13px] transition-colors
        {page === 'settings' ? 'bg-accent-soft font-medium text-accent' : 'text-muted hover:bg-panel-2 hover:text-fg'}"
      aria-current={page === "settings" ? "page" : undefined}
    >
      <Settings class="size-4" /> Settings
    </a>
  </div>
  <div class="flex items-center gap-2 border-t border-line px-4 py-3 text-xs text-muted">
    <span class="size-2 rounded-full {app.connected ? 'bg-ok' : 'bg-err'}"></span>
    {app.connected ? "Service connected" : "Not connected"}
  </div>
</nav>
