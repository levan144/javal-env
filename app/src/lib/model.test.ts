import { describe, expect, it } from "vitest";
import { dumpName, duration, memory, percent, serviceLabel, sparkline } from "./format";
import { applyEvent, emptyModel, pushSamples, recentMemory, summary, upsertService } from "./model";
import type { MetricSample, ServiceInfo } from "./types";

function svc(name: string, status: ServiceInfo["status"] = "stopped", enabled = true): ServiceInfo {
  return { name, module: `ge.javal.env.${name}`, module_enabled: enabled, status, ports: [], log: "" };
}

function sample(service: string, at: number, cpu = 1, mem = 100): MetricSample {
  return { service, at, cpu_percent: cpu, memory_bytes: mem, processes: 1 };
}

describe("model", () => {
  it("replaces services by name and inserts new ones in order", () => {
    const list = [svc("mariadb"), svc("nginx")];
    upsertService(list, svc("nginx", "running"));
    upsertService(list, svc("apache"));
    upsertService(list, svc("php-8.3"));
    expect(list.map((s) => s.name)).toEqual(["apache", "mariadb", "nginx", "php-8.3"]);
    expect(list[2]?.status).toBe("running");
  });

  it("keeps a capped, ordered history without overlaps", () => {
    const m: Record<string, MetricSample[]> = {};
    pushSamples(m, [sample("nginx", 1), sample("nginx", 2)], 3);
    pushSamples(m, [sample("nginx", 2), sample("nginx", 3), sample("nginx", 4)], 3);
    expect(m.nginx?.map((s) => s.at)).toEqual([2, 3, 4]);
  });

  it("applies events and asks for a refetch after lag", () => {
    const m = emptyModel();
    expect(applyEvent(m, { topic: "service", service: svc("nginx", "running") })).toBeNull();
    expect(m.services[0]?.status).toBe("running");
    expect(applyEvent(m, { topic: "metrics", samples: [sample("nginx", 5, 2.5, 2048)] })).toBeNull();
    expect(m.metrics.nginx).toHaveLength(1);
    expect(applyEvent(m, { topic: "lagged", of: "services" })).toBe("services");
    expect(applyEvent(m, { topic: "lagged", of: "metrics" })).toBe("metrics");
    expect(applyEvent(m, { topic: "lagged", of: "client" })).toBe("services");
  });

  it("averages recent memory into few points", () => {
    const m = emptyModel();
    expect(recentMemory(m, "nginx")).toEqual([]);
    pushSamples(m.metrics, [1, 2, 3, 4, 5].map((v) => sample("nginx", v, 1, v)));
    expect(recentMemory(m, "nginx")).toEqual([1, 2, 3, 4, 5]);
    expect(recentMemory(m, "nginx", 4, 2)).toEqual([2.5, 4.5]);
  });

  it("forgets a refused start once the service runs", () => {
    const m = emptyModel();
    m.startErrors = { nginx: "port 80 is in use" };
    applyEvent(m, { topic: "service", service: svc("nginx", "stopped") });
    expect(m.startErrors.nginx).toBeDefined();
    applyEvent(m, { topic: "service", service: svc("nginx", "running") });
    expect(m.startErrors.nginx).toBeUndefined();
  });

  it("sums running, enabled services for the overview", () => {
    const m = emptyModel();
    m.services = [svc("nginx", "running"), svc("mariadb", "failed"), svc("apache", "running", false)];
    pushSamples(m.metrics, [sample("nginx", 1, 3, 10), sample("apache", 1, 50, 999)]);
    expect(summary(m)).toEqual({ running: 1, total: 2, failed: 1, cpu: 3, memory: 10 });
  });
});

describe("format", () => {
  it("formats sizes, shares and durations", () => {
    expect(memory(0)).toBe("0 MB");
    expect(memory(4096)).toBe("<1 MB");
    expect(memory(185.4 * 2 ** 20)).toBe("185 MB");
    expect(memory(1010 * 2 ** 20)).toBe("1.0 GB");
    expect(memory(3 * 2 ** 30)).toBe("3.0 GB");
    expect(percent(12.345)).toBe("12.3%");
    expect(duration(42)).toBe("42s");
    expect(duration(3600 + 5 * 60)).toBe("1h 5m");
    expect(duration(2 * 86400)).toBe("2d");
  });

  it("names services", () => {
    expect(serviceLabel("php-8.3")).toBe("PHP 8.3");
    expect(serviceLabel("mariadb")).toBe("MariaDB");
    expect(serviceLabel("mailpit")).toBe("Mailpit");
  });

  it("draws sparklines inside the box", () => {
    expect(sparkline([], 100, 20)).toBe("");
    expect(sparkline([0, 10], 100, 20)).toBe("0,20 100,0");
    expect(sparkline([10, 20], 100, 20)).toBe("0,18.2 100,0");
    expect(sparkline([0], 100, 20)).toBe("100,20");
  });
});

it("a dump is named after its database and the day", () => {
  expect(dumpName("shop", new Date(2026, 0, 5))).toBe("shop-2026-01-05.sql");
});
