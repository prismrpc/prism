import { loadCredential, type Credential } from "@/lib/session"
import type * as T from "@/lib/types"

export class ApiError extends Error {
  /** HTTP status, or 0 if Prism could not be reached. */
  readonly status: number

  constructor(message: string, status: number) {
    super(message)
    this.name = "ApiError"
    this.status = status
  }
}

export const isUnreachable = (error: unknown) => error instanceof ApiError && error.status === 0

let onSignedOut = () => {}

/** Called when Prism rejects a request because of missing or wrong credentials. */
export function setSignedOutHandler(handler: () => void) {
  onSignedOut = handler
}

const FALLBACK_MESSAGES: Record<number, string> = {
  401: "Prism did not accept this token or key.",
  403: "This key has no access to the admin API. It needs the scope admin or full.",
  429: "Too many requests to the admin API. Wait a few seconds and try again.",
}

async function errorFrom(response: Response) {
  const text = (await response.text()).trim()
  // The proxy in front of Prism answers like this if Prism itself is not running
  const isFromProxy = [502, 503, 504].includes(response.status) || (response.status === 500 && !text)
  if (isFromProxy) return new ApiError("Prism is not answering.", 0)

  let message = text
  try {
    message = JSON.parse(text).message ?? text
  } catch {
    // Most endpoints answer with plain text
  }
  if (!message || message.startsWith("<")) message = ""
  return new ApiError(message || FALLBACK_MESSAGES[response.status] || `Prism answered with HTTP ${response.status}.`, response.status)
}

/** `credential` is only set to try one out. Otherwise the one of this session is used. */
type Options = { method?: string; body?: unknown; credential?: Credential | null }

async function send(path: string, { method = "GET", body, credential: tried }: Options = {}) {
  const credential = tried === undefined ? loadCredential() : tried
  let response: Response
  try {
    response = await fetch(`/admin${path}`, {
      method,
      headers: {
        ...(body !== undefined && { "Content-Type": "application/json" }),
        ...(credential && { [credential.header]: credential.value }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    })
  } catch {
    throw new ApiError("Prism is not answering.", 0)
  }
  if (!response.ok) {
    const error = await errorFrom(response)
    if (error.status === 401 && tried === undefined) onSignedOut()
    throw error
  }
  return response
}

async function json<R>(path: string, options?: Options): Promise<R> {
  const response = await send(path, options)
  if (!response.headers.get("Content-Type")?.includes("json")) {
    // For example the index page of a web server that does not forward /admin to Prism
    throw new ApiError("The answer did not come from Prism. Check that /admin is forwarded to its admin port.", 502)
  }
  return response.json()
}

const query = (params: Record<string, string | number | undefined>) => {
  const entries = Object.entries(params).filter(([, value]) => value !== undefined && value !== "")
  return entries.length ? `?${new URLSearchParams(entries.map(([key, value]) => [key, String(value)]))}` : ""
}

const upstream = (id: string) => `/upstreams/${encodeURIComponent(id)}`

export const api = {
  status: (credential?: Credential | null) => json<T.SystemStatus>("/system/status", { credential }),
  info: () => json<T.SystemInfo>("/system/info"),
  serverSettings: () => json<T.ServerSettings>("/system/settings"),
  config: async () => (await send("/config/export?format=toml")).text(),
  persistProviders: () => json<T.PersistResult>("/config/persist", { method: "POST" }),

  kpis: () => json<T.Kpi[]>("/metrics/kpis"),
  latency: (timeRange: T.TimeRange) => json<T.Metrics<T.LatencyPoint[]>>(`/metrics/latency${query({ timeRange })}`),
  requestVolume: (timeRange: T.TimeRange) => json<T.Metrics<T.ValuePoint[]>>(`/metrics/request-volume${query({ timeRange })}`),
  methods: (timeRange: T.TimeRange) => json<T.Metrics<T.MethodCount[]>>(`/metrics/request-methods${query({ timeRange })}`),
  errors: (timeRange: T.TimeRange) => json<T.Metrics<T.ErrorCount[]>>(`/metrics/error-distribution${query({ timeRange })}`),
  hedging: (timeRange: T.TimeRange) => json<T.Metrics<T.HedgingStats>>(`/metrics/hedging-stats${query({ timeRange })}`),

  providers: () => json<T.Provider[]>("/upstreams"),
  provider: (id: string) => json<T.Provider>(upstream(id)),
  providerMetrics: (id: string) => json<T.ProviderMetrics>(`${upstream(id)}/metrics`),
  providerHealth: (id: string) => json<T.HealthEntry[]>(`${upstream(id)}/health-history?limit=60`),
  providerLatency: (id: string, timeRange: T.TimeRange) => json<T.LatencyPoint[]>(`${upstream(id)}/latency-distribution${query({ timeRange })}`),
  providerMethods: (id: string, timeRange: T.TimeRange) => json<T.MethodCount[]>(`${upstream(id)}/request-distribution${query({ timeRange })}`),
  createProvider: (body: T.NewProvider) => json<{ id: string }>("/upstreams", { method: "POST", body }),
  updateProvider: (id: string, body: T.ProviderChanges) => json<{ id: string }>(upstream(id), { method: "PUT", body }),
  setWeight: (id: string, weight: number) => json(`${upstream(id)}/weight`, { method: "PUT", body: { weight } }),
  deleteProvider: (id: string) => json(upstream(id), { method: "DELETE" }),
  checkProvider: (id: string) => json<T.HealthCheckResult>(`${upstream(id)}/health-check`, { method: "POST" }),
  checkAllProviders: () => json<{ results: T.HealthCheckResult[] }>("/upstreams/health-check", { method: "POST" }),
  resetBreaker: (id: string) => json<{ healthy: boolean }>(`${upstream(id)}/circuit-breaker/reset`, { method: "PUT" }),

  cacheStats: () => json<T.CacheStats>("/cache/stats"),
  cacheMemory: () => json<T.CacheMemory[]>("/cache/memory-allocation"),
  cacheSettings: () => json<T.CacheSettings>("/cache/settings"),
  cacheHitRate: (timeRange: T.TimeRange) => json<T.Metrics<T.HitRatePoint[]>>(`/cache/hit-rate${query({ timeRange })}`),
  clearCache: (cache: T.CacheType) => json("/cache/clear", { method: "POST", body: { cacheTypes: [cache] } }),

  alerts: () => json<T.Alert[]>("/alerts"),
  acknowledgeAlert: (id: string) => json(`/alerts/${id}/acknowledge`, { method: "POST" }),
  resolveAlert: (id: string) => json(`/alerts/${id}/resolve`, { method: "POST" }),
  removeAlerts: (ids: string[]) => json("/alerts/bulk-dismiss", { method: "POST", body: { ids } }),
  rules: () => json<T.AlertRule[]>("/alerts/rules"),
  createRule: (body: T.RuleBody) => json("/alerts/rules", { method: "POST", body }),
  updateRule: (id: string, body: T.RuleBody) => json(`/alerts/rules/${id}`, { method: "PUT", body }),
  toggleRule: (id: string) => json(`/alerts/rules/${id}/toggle`, { method: "PUT" }),
  deleteRule: (id: string) => json(`/alerts/rules/${id}`, { method: "DELETE" }),

  logs: (filter: T.LogFilter, page: T.LogPosition, limit: number) => json<T.LogPage>(`/logs${query({ ...filter, ...page, limit })}`),
  logSources: () => json<{ services: string[] }>("/logs/services"),
  exportLogs: async (filter: T.LogFilter) => (await send(`/logs/export${query({ ...filter, limit: 100_000 })}`)).blob(),

  keys: () => json<T.ApiKey[]>("/apikeys"),
  keyUsage: (id: number) => json<T.KeyUsage>(`/apikeys/${id}/usage?timeRange=30d`),
  createKey: (body: T.NewKey) => json<T.CreatedKey>("/apikeys", { method: "POST", body }),
  updateKey: (id: number, body: T.KeyChanges) => json<T.ApiKey>(`/apikeys/${id}`, { method: "PUT", body }),
  revokeKey: async (id: number) => void (await send(`/apikeys/${id}/revoke`, { method: "POST" })),
}
