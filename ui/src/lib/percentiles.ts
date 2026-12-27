/** One hue, because these are steps of the same thing. Darker means a slower part of the requests. */
export const PERCENTILES = [
  { key: "p99" as const, name: "99% within", color: "var(--series-3)" },
  { key: "p95" as const, name: "95% within", color: "var(--series-2)" },
  { key: "p50" as const, name: "Half within", color: "var(--series-1)" },
]
