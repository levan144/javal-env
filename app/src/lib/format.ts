/** `1536` -> `1.5 KiB` (same units as `jve top`). */
export function bytes(n: number): string {
  const units = ["B", "KiB", "MiB", "GiB"];
  let v = n;
  let unit = 0;
  while (v >= 1024 && unit < units.length - 1) {
    v /= 1024;
    unit += 1;
  }
  return unit === 0 ? `${n} B` : `${v.toFixed(1)} ${units[unit]}`;
}

/** `0.0%`, one decimal. */
export function percent(n: number): string {
  return `${n.toFixed(1)}%`;
}

/** Seconds as `45s`, `12m`, `3h 5m` or `2d 4h`. */
export function duration(secs: number): string {
  const s = Math.max(0, Math.floor(secs));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m`;
  const h = Math.floor(m / 60);
  if (h < 24) return m % 60 ? `${h}h ${m % 60}m` : `${h}h`;
  const d = Math.floor(h / 24);
  return h % 24 ? `${d}d ${h % 24}h` : `${d}d`;
}

/** Points for an SVG polyline of `values` in a `width` x `height` box. */
export function sparkline(values: number[], width: number, height: number, max?: number): string {
  if (values.length === 0) return "";
  const top = Math.max(max ?? Math.max(...values), 1e-9);
  const step = values.length > 1 ? width / (values.length - 1) : 0;
  return values
    .map((v, i) => {
      const x = values.length > 1 ? i * step : width;
      const y = height - (Math.min(Math.max(v, 0), top) / top) * height;
      return `${round(x)},${round(y)}`;
    })
    .join(" ");
}

function round(n: number): number {
  return Math.round(n * 10) / 10;
}

/** `php-8.3` -> `PHP 8.3`, `mariadb` -> `MariaDB`. */
export function serviceLabel(name: string): string {
  const known: Record<string, string> = {
    nginx: "Nginx",
    apache: "Apache",
    mariadb: "MariaDB",
    postgresql: "PostgreSQL",
  };
  if (known[name]) return known[name];
  const pool = /^php-(\d+\.\d+)$/.exec(name);
  if (pool) return `PHP ${pool[1]}`;
  return name;
}
