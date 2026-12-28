import { expect, test } from "vitest"
import { ago, bytes, count, describeCondition, duration, milliseconds, percent, perSecond, uptime } from "@/lib/format"

test("percent never makes a small share look like nothing, or almost all like all", () => {
  expect([0, 0.04, 4.56, 47.4, 99.7, 99.95, 100].map(percent)).toEqual(["0%", "<0.1%", "4.6%", "47%", "99.7%", ">99.9%", "100%"])
})

test("numbers get a unit that fits their size", () => {
  expect([0, 4.25, 151.4, 1000, 8240, 13_600].map(milliseconds)).toEqual(["0 ms", "4.3 ms", "151 ms", "1 s", "8.2 s", "14 s"])
  expect([0, 1.5, 1.876, 24.36, 1234].map(perSecond)).toEqual(["0/s", "1.5/s", "1.88/s", "24.4/s", "1,234/s"])
  expect([0.0033, 0.005, 0.01, 0.015, 0.0167, 0.02].map(perSecond)).toEqual(["0.0033/s", "0.005/s", "0.01/s", "0.015/s", "0.017/s", "0.02/s"])
  expect([12, 2048, 1.5 * 1024 ** 2, 24 * 1024 ** 2].map(bytes)).toEqual(["12 B", "2 KB", "1.5 MB", "24 MB"])
  expect([892, 1722, 2_400_000].map(count)).toEqual(["892", "1,722", "2.4M"])
})

test("times are written as words", () => {
  expect([1, 30, 300, 7200, 172_800].map(duration)).toEqual(["1 second", "30 seconds", "5 minutes", "2 hours", "2 days"])
  expect([0, 90, 5400, 90_061].map(duration)).toEqual(["0 seconds", "1 minute 30 seconds", "1 hour 30 minutes", "1 day 1 hour 1 minute 1 second"])
  expect(["0d 0h 0m", "0d 0h 1m", "0d 3h 14m", "2d 0h 14m"].map(uptime)).toEqual(["less than a minute", "1 minute", "3 hours", "2 days"])
  const now = Date.parse("2026-01-01T12:00:00Z")
  expect(ago("2026-01-01T11:59:58Z", now)).toBe("just now")
  expect(ago("2026-01-01T11:51:00Z", now)).toBe("9 minutes ago")
  expect(ago("2026-01-01T11:58:15Z", now)).toBe("2 minutes ago")
})

test("every condition of a rule can be read as a sentence", () => {
  expect(describeCondition({ type: "upstream_unhealthy", upstream_id: "drpc" })).toBe("drpc is down")
  expect(describeCondition({ type: "high_error_rate", threshold: 0.05 })).toBe("more than 5% of requests fail")
  expect(describeCondition({ type: "high_latency", threshold_ms: 500 })).toBe("the average answer takes longer than 500 ms")
  expect(describeCondition({ type: "cache_hit_rate_low", threshold: 0.5 })).toBe("less than 50% of requests are answered from the cache")
})
