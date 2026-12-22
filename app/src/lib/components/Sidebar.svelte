<script lang="ts">
  import { Blocks, Database, Globe, House, Puzzle, SlidersHorizontal } from "@lucide/svelte";
  import { hasDatabase } from "../commands";
  import { memory, serviceLabel } from "../format";
  import { latest } from "../model";
  import { href, type Route } from "../route";
  import { ownSites, shownServices, stateText, tone } from "../services";
  import { app } from "../state.svelte";
  import Logo from "./Logo.svelte";
  import StateDot from "./StateDot.svelte";

  let { route }: { route: Route } = $props();
  const items = $derived([
    { id: "overview", label: "Overview", icon: House },
    { id: "sites", label: "Sites", icon: Globe, count: ownSites(app).length },
    ...(hasDatabase(app) ? [{ id: "databases", label: "Databases", icon: Database } as const] : []),
    { id: "modules", label: "Modules", icon: Blocks },
    { id: "plugins", label: "Plugins", icon: Puzzle },
  ] as const);
  const services = $derived(shownServices(app));

  const item = "flex h-9 items-center gap-3 rounded-lg px-2.5 text-[15px] font-medium transition-colors ";
  const look = (on: boolean) => item + (on ? "bg-accent-soft text-fg" : "text-soft hover:bg-panel hover:text-fg");
</script>

<nav class="flex w-52 shrink-0 flex-col overflow-y-auto border-r border-line bg-side px-3 pt-4 pb-3 lg:w-60" aria-label="Main">
  <div class="flex items-center gap-2.5 px-2.5 pb-5 font-semibold tracking-tight"><Logo /> Javal Env</div>
  <ul class="flex flex-col gap-0.5">
    {#each items as i (i.id)}
      <li>
        <a href={href(i.id)} class={look(route.page === i.id)} aria-current={route.page === i.id ? "page" : undefined}>
          <i.icon class="size-[18px]" strokeWidth={1.75} />
          {i.label}
          {#if "count" in i && i.count}<span class="ml-auto text-[13px] font-normal text-muted tabular-nums">{i.count}</span>{/if}
        </a>
      </li>
    {/each}
  </ul>

  <a
    href={href("services")}
    class="mt-5 mb-1 rounded-lg px-2.5 py-1 text-[13px] {route.page === 'services' && !route.detail
      ? 'bg-accent-soft text-fg'
      : 'text-muted hover:text-fg'}"
    aria-current={route.page === "services" && !route.detail ? "page" : undefined}>Services</a
  >
  <ul class="flex flex-col gap-0.5">
    {#each services as s (s.name)}
      {@const on = route.page === "services" && route.detail === s.name}
      {@const use = s.status === "running" ? latest(app, s.name) : undefined}
      <li>
        <a href={href("services", s.name)} class={look(on)} aria-current={on ? "page" : undefined} title={stateText(app, s)}>
          <span class="grid w-[18px] shrink-0 place-items-center"><StateDot tone={tone(app, s)} /></span>
          <span class="truncate">{serviceLabel(s.name)}</span>
          <span class="sr-only">{stateText(app, s)}</span>
          {#if use}<span class="ml-auto shrink-0 text-[13px] font-normal text-muted tabular-nums">{memory(use.memory_bytes)}</span>{/if}
        </a>
      </li>
    {:else}
      <li class="px-2.5 py-1 text-[13px] text-muted">{app.connected ? "None yet" : ""}</li>
    {/each}
  </ul>

  <div class="mt-auto pt-4">
    <a href={href("settings")} class={look(route.page === "settings")} aria-current={route.page === "settings" ? "page" : undefined}>
      <SlidersHorizontal class="size-[18px]" strokeWidth={1.75} /> Settings
    </a>
  </div>
</nav>
