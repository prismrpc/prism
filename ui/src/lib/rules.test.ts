import { expect, test } from "vitest"
import { readCondition, thresholdOf } from "@/lib/rules"

function form(fields: Record<string, string>) {
  const data = new FormData()
  for (const [name, value] of Object.entries(fields)) data.set(name, value)
  return data
}

test("percentages are typed as such and sent as a share", () => {
  expect(readCondition(form({ type: "high_error_rate", threshold: "7" }))).toEqual({ type: "high_error_rate", threshold: 0.07 })
  expect(readCondition(form({ type: "cache_hit_rate_low", threshold: "99.5" }))).toEqual({ type: "cache_hit_rate_low", threshold: 0.995 })
})

test("each condition has only the fields that Prism expects", () => {
  expect(readCondition(form({ type: "upstream_unhealthy", provider: "drpc" }))).toEqual({ type: "upstream_unhealthy", upstream_id: "drpc" })
  expect(readCondition(form({ type: "high_latency", threshold: "500" }))).toEqual({ type: "high_latency", threshold_ms: 500 })
  expect(readCondition(form({ type: "all_upstreams_down" }))).toEqual({ type: "all_upstreams_down" })
})

test("editing a rule shows what was typed when it was made", () => {
  for (const threshold of ["0.1", "7", "57", "99.5", "99.9"]) {
    expect(thresholdOf(readCondition(form({ type: "high_error_rate", threshold })))).toBe(Number(threshold))
  }
  expect(thresholdOf({ type: "high_latency", threshold_ms: 900 })).toBe(900)
  expect(thresholdOf({ type: "all_upstreams_down" })).toBeUndefined()
})
