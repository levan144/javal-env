// Pages live in the URL hash: `#/services/nginx` is page `services` with
// `nginx` as its detail.

export const PAGES = ["overview", "services", "sites", "databases", "modules", "plugins", "settings"] as const;
export type Page = (typeof PAGES)[number];

export interface Route {
  page: Page;
  /** What the page shows: a service on `services`, a site or [`NEW`] on `sites`. */
  detail: string | null;
}

/** Detail of `sites` that opens the New site dialog. No site can have this name. */
export const NEW = "+";

/** Unknown pages open the overview. */
export function parseRoute(hash: string): Route {
  const [id = "", ...rest] = hash.replace(/^#\/?/, "").split("/");
  const page = PAGES.find((p) => p === id);
  if (!page) return { page: "overview", detail: null };
  let detail = rest.join("/");
  try {
    detail = decodeURIComponent(detail);
  } catch {
    // Not written by us; show it as it is.
  }
  return { page, detail: detail || null };
}

export function href(page: Page, detail?: string): string {
  return detail ? `#/${page}/${encodeURIComponent(detail)}` : `#/${page}`;
}
