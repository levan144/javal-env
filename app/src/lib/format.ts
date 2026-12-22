/** Memory as a number and its unit, such as `185` `MB` or `1.2` `GB`. */
export function memoryParts(bytes: number): [string, string] {
  const mb = bytes / 2 ** 20;
  if (mb >= 1000) return [(mb / 1024).toFixed(1), "GB"];
  return [mb > 0 && mb < 1 ? "<1" : mb.toFixed(0), "MB"];
}

export function memory(bytes: number): string {
  return memoryParts(bytes).join(" ");
}

/** Name offered for a database's dump: `shop-2026-12-22.sql`. */
export function dumpName(database: string, day: Date): string {
  const two = (n: number) => `${n}`.padStart(2, "0");
  return `${database}-${day.getFullYear()}-${two(day.getMonth() + 1)}-${two(day.getDate())}.sql`;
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

/**
 * Points for an SVG polyline of `values` in a `width` x `height` box. The
 * scale starts a little below the lowest value: a sparkline shows the
 * shape, and the number stands beside it.
 */
export function sparkline(values: number[], width: number, height: number): string {
  if (values.length === 0) return "";
  const low = Math.min(...values) * 0.9;
  const span = Math.max(Math.max(...values) - low, 1e-9);
  const step = values.length > 1 ? width / (values.length - 1) : 0;
  return values
    .map((v, i) => {
      const x = values.length > 1 ? i * step : width;
      const y = height - ((v - low) / span) * height;
      return `${round(x)},${round(y)}`;
    })
    .join(" ");
}

function round(n: number): number {
  return Math.round(n * 10) / 10;
}

/** `php-8.3` -> `PHP 8.3`, `mariadb` -> `MariaDB`, `mailpit` -> `Mailpit`. */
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
  return name.charAt(0).toUpperCase() + name.slice(1);
}
