import type { AlertCondition } from "@/lib/types"

/** The condition from the fields of the form. */
export function readCondition(form: FormData): AlertCondition {
  const type = form.get("type") as AlertCondition["type"]
  const threshold = Number(form.get("threshold"))
  switch (type) {
    case "upstream_unhealthy":
      return { type, upstream_id: String(form.get("provider")) }
    case "high_latency":
      return { type, threshold_ms: threshold }
    case "all_upstreams_down":
      return { type }
    default:
      // Typed as a percentage, sent as a share. Rounded, because 99.9 / 100 is not exactly 0.999.
      return { type, threshold: Number((threshold / 100).toFixed(4)) }
  }
}

/** The threshold as it is typed into the form. */
export function thresholdOf(condition?: AlertCondition) {
  if (!condition) return undefined
  if (condition.type === "high_latency") return condition.threshold_ms
  return "threshold" in condition ? Number((condition.threshold * 100).toFixed(2)) : undefined
}
