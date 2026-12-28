/** What the admin API sends and accepts, as of Prism 0.1.1 (crates/server/src/admin/types.rs). */

export type Health = "healthy" | "degraded" | "unhealthy"
export type TimeRange = "1h" | "24h" | "7d"

export type SystemStatus = {
  instanceName: string
  health: Health
  uptime: string
  chainTip: number
  chainTipAge: string
  finalizedBlock: number
  version: string
}

export type SystemInfo = {
  version: string
  buildDate: string
  gitCommit: string
  features: string[]
  capabilities: { supportsWebSocket: boolean; supportsBatch: boolean; maxBatchSize: number }
  environment: string
}

export type ServerSettings = {
  bindAddress: string
  port: number
  maxConcurrentRequests: number
  /** Milliseconds. */
  requestTimeout: number
}

export type PersistResult = { upstreamsPersisted: number; path: string }

export type Kpi = { id: string; label: string; value: number | string; unit?: string }

/** Without Prometheus there is no history: `data` is one value for the time since the start. */
export type Metrics<D> = { data: D; source: "prometheus" | "in_memory" | "fallback"; warning?: string }

export type LatencyPoint = { timestamp: string; p50: number; p95: number; p99: number }
export type ValuePoint = { timestamp: string; value: number }
/** Percentages that add up to 100. */
export type HitRatePoint = { timestamp: string; hit: number; partial: number; miss: number }
export type MethodCount = { method: string; count: number; percentage: number }
export type ErrorCount = { type: string; count: number; percentage: number }
export type HedgingStats = {
  hedgedRequests: number
  hedgeTriggers: number
  winnerDistribution: { primary: number; hedged: number }
}

export type BreakerState = "closed" | "half-open" | "open"

/** Sent since Prism started, including every repeated attempt. */
export type Calls = {
  client: number
  /** Health checks, checks of the block height and new blocks for the cache. */
  internal: number
}

export type Provider = {
  id: string
  name: string
  /** Credentials in it are masked, so it must never be sent back. */
  url: string
  /** Masked like `url`. */
  wsUrl?: string
  enabled: boolean
  status: Health
  circuitBreakerState: BreakerState
  compositeScore: number
  latencyP90: number
  /** Between 0 and 1. */
  errorRate: number
  /** Between 0 and 1. */
  throttleRate: number
  blockLag: number
  requestsHandled: number
  calls: Calls
  weight: number
  wsConnected: boolean
}

export type ScoreFactor = { factor: string; weight: number; score: number; value: string }

export type ProviderMetrics = {
  upstream: Provider
  scoringBreakdown: ScoreFactor[]
  circuitBreaker: { state: BreakerState; failureThreshold: number; currentFailures: number; timeRemaining?: number }
}

export type HealthEntry = { timestamp: string; healthy: boolean; latencyMs?: number; error?: string }
export type HealthCheckResult = { upstreamId: string; success: boolean; latency?: number; error?: string }

export type NewProvider = { name: string; url: string; wsUrl?: string; weight: number; chainId: number; timeoutSeconds: number }
/** Without `wsUrl`, a new `url` removes it. */
export type ProviderChanges = { name?: string; url?: string; wsUrl?: string; weight?: number; enabled?: boolean }

export type CacheType = "block" | "logs" | "transaction" | "all"

export type CacheStats = {
  blockCache: { hotWindowSize: number; lruEntries: number; memoryUsage: string; hitRate: number }
  logCache: { chunkCount: number; indexedBlocks: number; memoryUsage: string; partialFulfillment: number }
  transactionCache: { entries: number; receiptEntries: number; memoryUsage: string; hitRate: number }
}

export type CacheMemory = { label: string; value: number }

export type CacheSettings = {
  retainBlocks: number
  blockCacheMaxSize: string
  logCacheMaxSize: string
  transactionCacheMaxSize: string
  /** Seconds. */
  cleanupInterval: number
}

export type Severity = "critical" | "warning" | "info"

export type Alert = {
  id: string
  rule_id: string
  status: "active" | "acknowledged" | "resolved"
  severity: Severity
  message: string
  created_at: string
  resolved_at: string | null
  acknowledged_at: string | null
}

export type AlertCondition =
  | { type: "upstream_unhealthy"; upstream_id: string }
  | { type: "high_error_rate"; threshold: number }
  | { type: "high_latency"; threshold_ms: number }
  | { type: "cache_hit_rate_low"; threshold: number }
  | { type: "all_upstreams_down" }

export type AlertRule = {
  id: string
  name: string
  condition: AlertCondition
  severity: Severity
  enabled: boolean
  cooldown_seconds: number
}

export type RuleBody = {
  name: string
  condition: AlertCondition
  severity: Severity
  enabled: boolean
  cooldownSeconds: number
}

export type LogEntry = {
  timestamp: string
  level: string
  target: string
  message: string
  fields: Record<string, unknown>
}
export type LogPage = { entries: LogEntry[]; total: number; hasMore: boolean }
/** `to` is the time of the newest entry on the first page. Later ones would move the others to the next page. */
export type LogPosition = { offset: number; to?: string }
export type LogFilter = { level?: string; target?: string; search?: string }

export type ApiKey = {
  id: number
  name: string
  keyPrefix: string
  createdAt: string
  lastUsedAt: string | null
  revoked: boolean
  /** Empty means all methods. */
  allowedMethods: string[]
  scope: string
  rateLimitMaxTokens: number
  rateLimitRefillRate: number
  dailyRequestLimit: number | null
}

export type NewKey = {
  name: string
  allowedMethods: string[]
  rateLimitMaxTokens: number
  rateLimitRefillRate: number
  dailyRequestLimit?: number
}
export type KeyChanges = { name: string; allowedMethods: string[] }
export type CreatedKey = { id: number; name: string; key: string }
export type KeyUsage = {
  totalRequests: number
  requestsToday: number
  usageByMethod: MethodCount[]
  dailyUsage: { date: string; requests: number }[]
}
