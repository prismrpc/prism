import type { ReactNode } from "react"
import { Bars, LineChart, methodBars } from "@/components/charts"
import { HistoryHint } from "@/components/history-hint"
import { Figures, Loaded, PageHeader, Section } from "@/components/page"
import { RangePicker } from "@/components/range-picker"
import { api } from "@/lib/api"
import { count, milliseconds, percent, perSecond } from "@/lib/format"
import { PERCENTILES } from "@/lib/percentiles"
import { useHistory, useTimeRange } from "@/lib/queries"

const REQUESTS = [{ key: "value" as const, name: "Requests", color: "var(--series-2)" }]

const ERROR_NAMES: Record<string, string> = {
  timeout: "No answer in time",
  connection_failed: "No connection",
  network_error: "Connection broke off",
  http_error: "HTTP error",
  invalid_response: "Unreadable answer",
  response_too_large: "Answer too large",
  circuit_breaker_open: "Not asked, because it was paused",
  concurrency_limit: "Too many requests at once",
  rpc_rate_limit: "Rate limit reached",
  rpc_provider_error: "Error at the provider",
  rpc_client_error: "Invalid request",
  rpc_request_error: "Request refused",
  rpc_parse_error: "Request not understood",
  rpc_execution_error: "Contract call failed",
}

/** Without Prometheus, Prism sends the names of providers here. They stay as they are. */
const errorName = (type: string) => ERROR_NAMES[type] ?? type

const NeedsPrometheus = ({ children }: { children: ReactNode }) => <p className="mt-4 max-w-[70ch] text-muted">{children}</p>

export function Traffic() {
  const [range, setRange] = useTimeRange()
  const volume = useHistory("volume", api.requestVolume, range)
  const latency = useHistory("latency", api.latency, range)
  const methods = useHistory("methods", api.methods, range)
  const errors = useHistory("errors", api.errors, range)
  const hedging = useHistory("hedging", api.hedging, range)
  const hasHistory = volume.data?.source === "prometheus"

  return (
    <>
      <PageHeader title="Traffic" actions={hasHistory && <RangePicker value={range} onChange={setRange} />}>
        {volume.data && !hasHistory && (
          <p>
            These are totals since Prism started. <HistoryHint metrics={volume.data} />
          </p>
        )}
      </PageHeader>

      <div className="grid xl:grid-cols-2">
        <Section title="Requests">
          <Loaded query={volume}>
            {({ data, source }) =>
              source === "prometheus" ? (
                <LineChart label="Requests per second" points={data} series={REQUESTS} format={perSecond} range={range} />
              ) : (
                <Figures items={[{ label: "Requests since the start", value: count(data[0]?.value ?? 0) }]} />
              )
            }
          </Loaded>
        </Section>
        <Section title="Time to answer">
          <Loaded query={latency}>
            {({ data, source }) =>
              source === "prometheus" ? (
                <LineChart label="Time to answer" points={data} series={PERCENTILES} format={milliseconds} range={range} />
              ) : (
                <Figures items={[{ label: "Average since the start", value: milliseconds(data[0]?.p50 ?? 0) }]} />
              )
            }
          </Loaded>
        </Section>
      </div>

      <div className="grid lg:grid-cols-2">
        <Section title="Requested methods">
          <Loaded query={methods}>{({ data }) => <Bars isCode items={methodBars(data)} empty="No requests in this time." />}</Loaded>
        </Section>
        <Section title="Failed calls to providers">
          <Loaded query={errors}>
            {({ data, source }) => (
              <>
                <Bars items={data.map(({ type, ...rest }) => ({ name: errorName(type), ...rest }))} empty="None." />
                {source !== "prometheus" && data.length > 0 && <NeedsPrometheus>By provider, since Prism started.</NeedsPrometheus>}
              </>
            )}
          </Loaded>
        </Section>
      </div>

      <Section title="Second provider for slow requests" intro="With hedging on, Prism asks another provider when the first one takes too long, and uses whichever answers first.">
        <Loaded query={hedging}>
          {({ data, source }) =>
            source !== "prometheus" ? (
              <p className="text-muted">Prism only counts this together with Prometheus.</p>
            ) : data.hedgedRequests < 0.5 ? (
              <p className="text-muted">No request needed a second provider in this time, or hedging is off.</p>
            ) : (
              <Figures
                items={[
                  { label: "Requests sent to a second provider", value: count(Math.round(data.hedgedRequests)) },
                  { label: "Second one was faster", value: percent(data.winnerDistribution.hedged) },
                ]}
              />
            )
          }
        </Loaded>
      </Section>
    </>
  )
}
