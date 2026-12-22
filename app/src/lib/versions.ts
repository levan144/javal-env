// Which version a service runs: choices for the list on the Services page.

export interface VersionChoice {
  /** What `services.set_version` gets; empty follows the newest. */
  value: string;
  label: string;
}

/** Choices for a service, or none when there is nothing to choose from. */
export function versionChoices(installed: string[], chosen?: string, current?: string): VersionChoice[] {
  if (installed.length < 2 && !chosen) return [];
  const versions = chosen && !installed.includes(chosen) ? [chosen, ...installed] : installed;
  return [
    { value: "", label: chosen || !current ? "Automatic" : `${current} (automatic)` },
    ...versions.map((v) => ({ value: v, label: v })),
  ];
}

/** `11.4.4` -> `[11, 4]`: files of a database stay usable within a release. */
function release(version: string): [number, number] {
  const [major = 0, minor = 0] = version.split(".").map((n) => parseInt(n, 10) || 0);
  return [major, minor];
}

/**
 * Whether moving a database from `from` to `to` changes its files for good.
 * PostgreSQL never does that; the daemon keeps it on the major of its data.
 */
export function upgradesData(service: string, category: string | undefined, from: string | undefined, to: string): boolean {
  if (category !== "database" || service === "postgresql" || !from || !to) return false;
  const [a, b] = [release(from), release(to)];
  return b[0] > a[0] || (b[0] === a[0] && b[1] > a[1]);
}
