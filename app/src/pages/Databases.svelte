<script lang="ts">
  import { Database, ExternalLink, KeyRound, Plus, RefreshCw } from "@lucide/svelte";
  import ServiceActions from "../lib/components/ServiceActions.svelte";
  import Secret from "../lib/components/Secret.svelte";
  import StatusDot from "../lib/components/StatusDot.svelte";
  import { daemon } from "../lib/daemon";
  import { serviceLabel } from "../lib/format";
  import { app, errorText, toast } from "../lib/state.svelte";
  import type { DbCredentials } from "../lib/types";

  /** Services that hold databases, in the order shown. */
  const DB_SERVICES = ["mariadb", "postgresql"];
  /** What `db.create` accepts as a name. */
  const DB_NAME = /^[a-z_][a-z0-9_]{0,62}$/;
  /** What `db.set_password` accepts: printable ASCII, no spaces. */
  const PASSWORD = /^[!-~]{1,128}$/;

  const servers = $derived(
    app.services.filter((s) => DB_SERVICES.includes(s.name) && s.module_enabled),
  );
  const phpMyAdmin = $derived(app.sites.find((s) => s.module === "ge.javal.env.phpmyadmin"));

  let creds = $state<Record<string, DbCredentials | { error: string }>>({});
  /** Open form per service: "password" or "create". */
  let open = $state<Record<string, "password" | "create" | undefined>>({});
  let working = $state<Record<string, boolean>>({});
  let formError = $state<Record<string, string | null>>({});
  /** Details of the last database created, shown once. */
  let created = $state<Record<string, DbCredentials | undefined>>({});
  const pw = $state<Record<string, { user: string; password: string }>>({});
  const db = $state<Record<string, { name: string; user: string; password: string }>>({});

  async function loadCreds(service: string) {
    try {
      const d = await daemon();
      creds[service] = await d.call<DbCredentials>("db.credentials", { service });
    } catch (e) {
      creds[service] = { error: errorText(e) };
    }
  }

  /** Status each server had when its details were loaded (not reactive). */
  const loadedAt: Record<string, string> = {};

  // Load details once, and again when a server starts or stops: its first
  // start creates the password.
  $effect(() => {
    for (const s of servers) {
      if (loadedAt[s.name] === s.status) continue;
      loadedAt[s.name] = s.status;
      void loadCreds(s.name);
    }
  });

  /** 20 random letters and digits, the same alphabet the daemon uses. */
  function generate(): string {
    const abc = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    const bytes = crypto.getRandomValues(new Uint8Array(20));
    return Array.from(bytes, (b) => abc[b % abc.length]).join("");
  }

  function show(service: string, form: "password" | "create") {
    formError[service] = null;
    if (open[service] === form) {
      open[service] = undefined;
      return;
    }
    open[service] = form;
    if (form === "password") pw[service] = { user: "", password: generate() };
    else db[service] = { name: "", user: "", password: generate() };
  }

  async function setPassword(e: SubmitEvent, service: string) {
    e.preventDefault();
    const f = pw[service];
    if (!f) return;
    working[service] = true;
    formError[service] = null;
    try {
      const d = await daemon();
      const r = await d.call<DbCredentials>("db.set_password", {
        service,
        user: f.user.trim() || undefined,
        password: f.password,
      });
      if (!f.user.trim()) creds[service] = r;
      toast("ok", `Password for ${r.user} changed`);
      if (r.note) toast("ok", r.note);
      open[service] = undefined;
    } catch (err) {
      formError[service] = errorText(err);
    } finally {
      working[service] = false;
    }
  }

  async function createDb(e: SubmitEvent, service: string) {
    e.preventDefault();
    const f = db[service];
    if (!f) return;
    working[service] = true;
    formError[service] = null;
    try {
      const d = await daemon();
      const user = f.user.trim();
      const r = await d.call<DbCredentials>("db.create", {
        service,
        database: f.name,
        user: user || undefined,
        password: user ? f.password : undefined,
      });
      created[service] = r;
      toast("ok", `Database ${f.name} created`);
      open[service] = undefined;
    } catch (err) {
      formError[service] = errorText(err);
    } finally {
      working[service] = false;
    }
  }
</script>

<div class="flex flex-col gap-4 p-6">
  <header class="flex items-start justify-between gap-4">
    <div>
      <h1 class="text-lg font-semibold">Databases</h1>
      <p class="text-[13px] text-muted">Connection details, passwords and new databases.</p>
    </div>
    {#if phpMyAdmin}
      <a href={phpMyAdmin.url} target="_blank" rel="noreferrer" class="btn">
        <ExternalLink class="size-4" /> phpMyAdmin
      </a>
    {/if}
  </header>

  {#each servers as s (s.name)}
    {@const c = creds[s.name]}
    {@const label = serviceLabel(s.name)}
    <section class="card flex flex-col" aria-label={label}>
      <header class="flex items-center gap-3 border-b border-line px-4 py-3">
        <Database class="size-4 text-muted" />
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2 text-[13px]">
            <span class="font-semibold">{label}</span>
            {#if s.version}<span class="text-xs text-muted">{s.version}</span>{/if}
          </div>
          <div class="flex items-center gap-1.5 text-xs text-muted"><StatusDot status={s.status} /></div>
        </div>
        <ServiceActions service={s} />
      </header>

      <div class="grid grid-cols-[7rem_1fr] items-center gap-x-4 gap-y-2 px-4 py-3 text-[13px]">
        {#if !c}
          <span class="col-span-2 text-xs text-muted">Loading…</span>
        {:else if "error" in c}
          <span class="selectable col-span-2 text-xs text-err">{c.error}</span>
        {:else}
          <span class="text-muted">Host</span><Secret value="{c.host}:{c.port}" label="Address" hidden={false} />
          <span class="text-muted">User</span><Secret value={c.user} label="User name" hidden={false} />
          <span class="text-muted">Password</span>
          {#if c.password}<Secret value={c.password} label="Password" />{:else}<span class="text-xs text-muted">Not known</span>{/if}
          <span class="text-muted">URL</span><Secret value={c.url} label="Connection URL" />
          {#if c.note}<p class="col-span-2 text-xs text-muted">{c.note}</p>{/if}
        {/if}
      </div>

      {#if created[s.name]}
        {@const n = created[s.name]!}
        <div class="mx-4 mb-3 rounded-md border border-line bg-panel-2 px-3 py-2 text-[13px]">
          <p class="mb-2 text-xs text-muted">
            Database <strong class="text-fg">{n.database}</strong> is ready. Copy the password now; it is not
            shown again.
          </p>
          <div class="grid grid-cols-[7rem_1fr] items-center gap-x-4 gap-y-1.5">
            <span class="text-muted">User</span><Secret value={n.user} label="User name" hidden={false} />
            {#if n.password}<span class="text-muted">Password</span><Secret value={n.password} label="Password" />{/if}
            <span class="text-muted">URL</span><Secret value={n.url} label="Connection URL" />
          </div>
        </div>
      {/if}

      {#if open[s.name] === "password" && pw[s.name]}
        {@const f = pw[s.name]!}
        <form class="grid grid-cols-1 gap-3 border-t border-line px-4 py-3 md:grid-cols-2" onsubmit={(e) => setPassword(e, s.name)}>
          <div>
            <label class="label" for="pw-user-{s.name}">User</label>
            <input id="pw-user-{s.name}" class="field" bind:value={f.user} placeholder={c && !("error" in c) ? c.user : "superuser"} />
          </div>
          <div>
            <label class="label" for="pw-pass-{s.name}">New password</label>
            <div class="flex gap-2">
              <input id="pw-pass-{s.name}" class="field font-mono" bind:value={f.password} required aria-invalid={!PASSWORD.test(f.password)} />
              <button type="button" class="btn-icon shrink-0" title="New random password" aria-label="New random password" onclick={() => (f.password = generate())}>
                <RefreshCw class="size-4" />
              </button>
            </div>
            {#if f.password && !PASSWORD.test(f.password)}
              <p class="mt-1 text-xs text-err">Up to 128 characters, no spaces</p>
            {/if}
          </div>
          {#if formError[s.name]}<p class="selectable text-[13px] text-err md:col-span-2" role="alert">{formError[s.name]}</p>{/if}
          <div class="flex justify-end gap-2 md:col-span-2">
            <button type="button" class="btn" onclick={() => (open[s.name] = undefined)}>Cancel</button>
            <button class="btn btn-primary" disabled={working[s.name] || !PASSWORD.test(f.password)}>
              {working[s.name] ? "Saving…" : "Change password"}
            </button>
          </div>
        </form>
      {:else if open[s.name] === "create" && db[s.name]}
        {@const f = db[s.name]!}
        {@const nameOk = f.name === "" || DB_NAME.test(f.name)}
        <form class="grid grid-cols-1 gap-3 border-t border-line px-4 py-3 md:grid-cols-3" onsubmit={(e) => createDb(e, s.name)}>
          <div>
            <label class="label" for="db-name-{s.name}">Database name</label>
            <input id="db-name-{s.name}" class="field" bind:value={f.name} placeholder="shop" required aria-invalid={!nameOk} />
            {#if !nameOk}<p class="mt-1 text-xs text-err">Lowercase letters, digits and _</p>{/if}
          </div>
          <div>
            <label class="label" for="db-user-{s.name}">Own user (optional)</label>
            <input id="db-user-{s.name}" class="field" bind:value={f.user} placeholder="shop_user" />
          </div>
          <div>
            <label class="label" for="db-pass-{s.name}">Its password</label>
            <div class="flex gap-2">
              <input id="db-pass-{s.name}" class="field font-mono" bind:value={f.password} disabled={!f.user.trim()} />
              <button type="button" class="btn-icon shrink-0" title="New random password" aria-label="New random password" disabled={!f.user.trim()} onclick={() => (f.password = generate())}>
                <RefreshCw class="size-4" />
              </button>
            </div>
          </div>
          <p class="text-xs text-muted md:col-span-3">
            With a user, it gets all rights on this database only. Without one, use the superuser.
          </p>
          {#if formError[s.name]}<p class="selectable text-[13px] text-err md:col-span-3" role="alert">{formError[s.name]}</p>{/if}
          <div class="flex justify-end gap-2 md:col-span-3">
            <button type="button" class="btn" onclick={() => (open[s.name] = undefined)}>Cancel</button>
            <button
              class="btn btn-primary"
              disabled={working[s.name] || !f.name || !nameOk || (!!f.user.trim() && !PASSWORD.test(f.password))}
            >
              {working[s.name] ? "Creating…" : "Create database"}
            </button>
          </div>
        </form>
      {/if}

      <footer class="flex gap-2 border-t border-line px-4 py-2.5">
        <button class="btn" onclick={() => show(s.name, "create")} disabled={s.status !== "running"} title={s.status !== "running" ? `Start ${label} first` : undefined}>
          <Plus class="size-4" /> New database
        </button>
        <button class="btn" onclick={() => show(s.name, "password")}><KeyRound class="size-4" /> Change password</button>
      </footer>
    </section>
  {:else}
    <p class="card px-4 py-8 text-center text-[13px] text-muted">
      No database module is on. Turn on MariaDB or PostgreSQL in <a class="text-accent hover:underline" href="#/modules">Modules</a>.
    </p>
  {/each}
</div>
