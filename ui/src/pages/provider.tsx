import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import { Link, useParams } from "react-router"
import { Ago } from "@/components/ago"
import { Bars, LineChart, methodBars } from "@/components/charts"
import { Facts, Figures, Loaded, PageHeader, Section, TableScroll } from "@/components/page"
import { DeleteProvider, EditProvider } from "@/components/provider-dialogs"
import { RangePicker } from "@/components/range-picker"
import { ProviderStatus } from "@/components/status"
import { api, ApiError } from "@/lib/api"
import { clock, count, duration, milliseconds, percent } from "@/lib/format"
import { PERCENTILES } from "@/lib/percentiles"
import { isFromConfigFile } from "@/lib/providers"
import { useAction, useHistory, useTimeRange } from "@/lib/queries"
import type { HealthEntry, Provider, ProviderMetrics } from "@/lib/types"

function Checks({ entries }: { entries: HealthEntry[] }) {
  if (!entries.length) return <p className="text-muted">Prism has not checked this provider yet.</p>
  const slowest = Math.max(...entries.map((entry) => (entry.healthy ? (entry.latencyMs ?? 0) : 0)), 1)
  const lastFailure = entries.find((entry) => !entry.healthy)
  const failed = entries.filter((entry) => !entry.healthy).length
  return (
    <>
      <p className="mb-4">
        {failed ? `${count(failed)} of the last ${count(entries.length)} failed.` : `The last ${count(entries.length)} all succeeded.`}
        {lastFailure && (
          <>
            {" "}
            <Ago time={lastFailure.timestamp} />: {lastFailure.error ?? "no reason given"}.
          </>
        )}
      </p>
      <ol aria-label="Checks, oldest first" className="flex h-24 max-w-2xl items-end gap-0.5">
        {[...entries].reverse().map((entry) => {
          const label = `${clock(entry.timestamp, true)}: ${entry.healthy ? milliseconds(entry.latencyMs ?? 0) : (entry.error ?? "failed")}`
          const height = entry.healthy ? Math.max(4, ((entry.latencyMs ?? 0) / slowest) * 100) : 100
          return (
            <li key={entry.timestamp} title={label} className="flex h-full max-w-5 min-w-0 flex-1 items-end">
              <span className="sr-only">{label}</span>
              <span className={`block w-full rounded-t-sm ${entry.healthy ? "bg-link" : "bg-bad"}`} style={{ height: `${height}%` }} />
            </li>
          )
        })}
      </ol>
      <p className="mt-2 text-sm text-muted">The higher the bar, the slower the answer. A full red bar is a failed check.</p>
    </>
  )
}

const BREAKER = {
  closed: "Requests go through",
  open: "Paused after too many failures",
  "half-open": "Trying again with a few requests",
}

function Breaker({ breaker }: { breaker: ProviderMetrics["circuitBreaker"] }) {
  return (
    <Facts
      items={[
        ["State", BREAKER[breaker.state]],
        ["Failures in a row", `${breaker.currentFailures}. Prism pauses the provider at ${breaker.failureThreshold}`],
        ...(breaker.timeRemaining ? [["Next try", `in ${duration(breaker.timeRemaining)}`] as [string, string]] : []),
      ]}
    />
  )
}

const FACTOR_NAMES: Record<string, string> = {
  "Error Rate": "Errors",
  "Throttle Rate": "Rate limits",
  "Block Lag": "Blocks behind",
}

function Score({ metrics }: { metrics: ProviderMetrics }) {
  return (
    <TableScroll label="Score">
      <table className="table">
        <thead>
          <tr>
            <th>Factor</th>
            <th>Measured</th>
            <th className="number">Weight</th>
            <th className="number">Result</th>
          </tr>
        </thead>
        <tbody>
          {metrics.scoringBreakdown.map(({ factor, value, weight, score }) => (
            <tr key={factor}>
              <td>{FACTOR_NAMES[factor] ?? factor}</td>
              <td className="text-muted">{value.replace("insufficient data", "too few requests")}</td>
              <td className="number">{weight}</td>
              <td className="number">{percent(score * 100)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </TableScroll>
  )
}

function Actions({ provider, breakerIsClosed }: { provider: Provider; breakerIsClosed: boolean }) {
  const [dialog, setDialog] = useState<"edit" | "delete" | null>(null)
  const refresh = [["provider", provider.id], ["providers"], ["status"]]
  const check = useAction({
    run: () => api.checkProvider(provider.id),
    done: (result) => (result.success ? `${provider.name} answered in ${milliseconds(result.latency ?? 0)}` : `${provider.name} did not answer`),
    refresh,
  })
  const reset = useAction({
    run: () => api.resetBreaker(provider.id),
    done: ({ healthy }) => (healthy ? `${provider.name} gets requests again` : `${provider.name} still does not answer, so it gets no requests`),
    refresh,
  })
  const toggle = useAction({
    run: () => api.updateProvider(provider.id, { enabled: !provider.enabled }),
    done: `${provider.name} is turned ${provider.enabled ? "off" : "on"}`,
    refresh,
  })
  const isFixed = isFromConfigFile(provider)

  return (
    <>
      {provider.enabled && (
        <button type="button" className="button" disabled={check.isPending} onClick={() => check.mutate()}>
          {check.isPending ? "Checking…" : "Check now"}
        </button>
      )}
      {provider.enabled && !breakerIsClosed && (
        <button type="button" className="button" disabled={reset.isPending} onClick={() => reset.mutate()}>
          End the pause
        </button>
      )}
      <button type="button" className="button" onClick={() => setDialog("edit")}>
        {isFixed ? "Change weight" : "Edit"}
      </button>
      {!isFixed && (
        <>
          <button type="button" className="button" disabled={toggle.isPending} onClick={() => toggle.mutate()}>
            {provider.enabled ? "Turn off" : "Turn on"}
          </button>
          <button type="button" className="button" onClick={() => setDialog("delete")}>
            Delete
          </button>
        </>
      )}
      {dialog === "edit" && <EditProvider provider={provider} onClose={() => setDialog(null)} />}
      {dialog === "delete" && <DeleteProvider provider={provider} onClose={() => setDialog(null)} />}
    </>
  )
}

export function ProviderPage() {
  const { id = "" } = useParams()
  const [range, setRange] = useTimeRange()
  const live = { refetchInterval: 10_000, placeholderData: undefined }
  const query = useQuery({ queryKey: ["provider", id], queryFn: () => api.provider(id), ...live })
  const provider = query.data
  const isUsed = provider?.enabled ?? false
  const metrics = useQuery({ queryKey: ["provider", id, "metrics"], queryFn: () => api.providerMetrics(id), enabled: isUsed, ...live })
  const health = useQuery({ queryKey: ["provider", id, "health"], queryFn: () => api.providerHealth(id), enabled: isUsed, ...live })
  const latency = useHistory(`latency-${id}`, (r) => api.providerLatency(id, r), range, isUsed)
  const methods = useHistory(`methods-${id}`, (r) => api.providerMethods(id, r), range, isUsed)

  // Someone can delete it while this page is open
  const isGone = query.error instanceof ApiError && query.error.status === 404
  if (isGone) {
    return (
      <PageHeader title="Provider not found">
        It was deleted, or this address is wrong.{" "}
        <Link to="/providers" className="text-link">
          All providers
        </Link>
      </PageHeader>
    )
  }
  if (!provider) {
    return (
      <PageHeader title="Provider">
        <Loaded query={query}>{() => null}</Loaded>{" "}
        <Link to="/providers" className="text-link">
          All providers
        </Link>
      </PageHeader>
    )
  }

  const calls = (
    <Section title="Calls sent since Prism started" intro="Every attempt counts, also if the provider did not answer or Prism did not need the answer anymore.">
      <Figures
        items={[
          { label: "For clients", value: count(provider.calls.client), note: "With retries, hedging and consensus" },
          { label: "For Prism itself", value: count(provider.calls.internal), note: "Health checks and new blocks" },
        ]}
      />
    </Section>
  )

  return (
    <>
      <PageHeader title={provider.name} actions={<Actions provider={provider} breakerIsClosed={provider.circuitBreakerState === "closed"} />}>
        <div className="flex flex-wrap items-baseline gap-x-6 gap-y-1">
          <span className="text-foreground">
            <ProviderStatus provider={provider} />
          </span>
          <span className="code">{provider.url}</span>
          {provider.wsUrl && <span className="code">{provider.wsUrl}</span>}
          {isFromConfigFile(provider) && <span>From the config file</span>}
        </div>
      </PageHeader>

      {query.error && (
        <div className="px-gutter">
          <Loaded query={query}>{() => null}</Loaded>
        </div>
      )}

      {!provider.enabled ? (
        <>
          <p className="px-gutter">Prism does not ask this provider while it is turned off, so there are no current readings.</p>
          {calls}
        </>
      ) : (
        <>
          <div className="grid lg:grid-cols-2">
            <Section title="Health checks">
              <Loaded query={health}>{(data) => <Checks entries={data} />}</Loaded>
            </Section>
            <Section title="Pause after failures">
              <Loaded query={metrics}>{(data) => <Breaker breaker={data.circuitBreaker} />}</Loaded>
            </Section>
          </div>

          {calls}

          <Section title="Time to answer" actions={<RangePicker value={range} onChange={setRange} />}>
            <Loaded query={latency}>
              {(data) =>
                data.length ? (
                  <LineChart label={`Time ${provider.name} takes to answer`} points={data} series={PERCENTILES} format={milliseconds} range={range} />
                ) : (
                  <p className="max-w-[70ch] text-muted">
                    No readings. Either {provider.name} was not asked in this time, or Prism has no Prometheus to store them (
                    <span className="code">prometheus_url</span> under <span className="code">[admin]</span>).
                  </p>
                )
              }
            </Loaded>
          </Section>

          <div className="grid lg:grid-cols-2">
            <Section title="Score" intro="If scoring is on, the provider with the best results gets the next request.">
              <Loaded query={metrics}>{(data) => <Score metrics={data} />}</Loaded>
            </Section>
            <Section title="Requested methods" intro="Calls to answer requests, in the time range chosen above">
              <Loaded query={methods}>
                {(data) => <Bars isCode items={methodBars(data)} empty={`No readings for ${provider.name} in this time.`} />}
              </Loaded>
            </Section>
          </div>
        </>
      )}
    </>
  )
}
