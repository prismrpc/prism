import type { AlertCondition, TimeRange } from "@/lib/types"

const LOCALE = "en-US"
const integer = new Intl.NumberFormat(LOCALE, { maximumFractionDigits: 0 })
const compact = new Intl.NumberFormat(LOCALE, { notation: "compact", maximumFractionDigits: 1 })
const list = new Intl.ListFormat(LOCALE)

export const count = (value: number) => (value < 1_000_000 ? integer : compact).format(value)

export const plural = (value: number, one: string, many = `${one}s`) => `${count(value)} ${value === 1 ? one : many}`

export const listOf = (names: string[]) => list.format(names)

/** A percentage between 0 and 100. Small shares never look like nothing, almost all never like all. */
export function percent(value: number) {
  if (value > 0 && value < 0.1) return "<0.1%"
  if (value < 100 && value > 99.9) return ">99.9%"
  const isNearEdge = value < 10 || (value > 99 && value < 100)
  return `${new Intl.NumberFormat(LOCALE, { maximumFractionDigits: isNearEdge ? 1 : 0 }).format(value)}%`
}

export function milliseconds(value: number) {
  if (value >= 1000) return `${Number((value / 1000).toFixed(value >= 10_000 ? 0 : 1))} s`
  return `${value < 10 && value % 1 ? value.toFixed(1) : Math.round(value)} ms`
}

/** Small rates keep two digits that are not zero, because one request per hour is not nothing. */
export function perSecond(value: number) {
  if (value >= 100) return `${count(value)}/s`
  return `${Number(value < 1 ? value.toPrecision(2) : value.toFixed(value >= 10 ? 1 : 2))}/s`
}

export function bytes(value: number) {
  if (value < 1024) return `${value} B`
  if (value < 1024 ** 2) return `${Math.round(value / 1024)} KB`
  return `${(value / 1024 ** 2).toFixed(value < 10 * 1024 ** 2 ? 1 : 0)} MB`
}

/** "2d 0h 14m", as Prism sends it, becomes "2 days". */
export function uptime(value: string) {
  const [days = 0, hours = 0, minutes = 0] = value.match(/\d+/g)?.map(Number) ?? []
  if (days) return plural(days, "day")
  if (hours) return plural(hours, "hour")
  return minutes ? plural(minutes, "minute") : "less than a minute"
}

const UNITS = [
  [86_400, "day"],
  [3600, "hour"],
  [60, "minute"],
  [1, "second"],
] as const

/** A time that someone has set, such as a timeout. Exact, because 90 seconds are not 2 minutes. */
export function duration(seconds: number) {
  let rest = Math.round(seconds)
  const parts: string[] = []
  for (const [size, name] of UNITS) {
    const value = Math.floor(rest / size)
    if (value > 0) parts.push(plural(value, name))
    rest -= value * size
  }
  return parts.join(" ") || plural(0, "second")
}

export function ago(timestamp: string | number, now = Date.now()) {
  const seconds = (now - new Date(timestamp).getTime()) / 1000
  if (seconds < 5) return "just now"
  const [size, name] = UNITS.find(([size]) => seconds >= size)!
  return `${plural(Math.round(seconds / size), name)} ago`
}

export const dateTime = (timestamp: string | number) =>
  new Date(timestamp).toLocaleString(LOCALE, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23" })

export const date = (timestamp: string) =>
  new Date(timestamp).toLocaleDateString(LOCALE, { year: "numeric", month: "short", day: "numeric" })

export const clock = (timestamp: string | number, withSeconds = false) =>
  new Date(timestamp).toLocaleTimeString(LOCALE, {
    hour: "2-digit",
    minute: "2-digit",
    second: withSeconds ? "2-digit" : undefined,
    hourCycle: "h23",
  })

export const RANGE_NAMES: Record<TimeRange, string> = { "1h": "1 hour", "24h": "24 hours", "7d": "7 days" }
export const RANGE_MS: Record<TimeRange, number> = { "1h": 3_600_000, "24h": 86_400_000, "7d": 604_800_000 }

/** The condition of an alert rule as the rest of a sentence that starts with "When". */
export function describeCondition(condition: AlertCondition) {
  switch (condition.type) {
    case "upstream_unhealthy":
      return `${condition.upstream_id} is down`
    case "all_upstreams_down":
      return "every provider is down"
    case "high_error_rate":
      return `more than ${percent(condition.threshold * 100)} of requests fail`
    case "high_latency":
      return `the average answer takes longer than ${milliseconds(condition.threshold_ms)}`
    case "cache_hit_rate_low":
      return `less than ${percent(condition.threshold * 100)} of requests are answered from the cache`
  }
}
