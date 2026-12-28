import { Link } from "react-router"
import { Ago } from "@/components/ago"
import { Bars, CacheBand, CacheShare, methodBars } from "@/components/charts"
import { HistoryHint } from "@/components/history-hint"
import { Figures, Loaded, PageHeader, Section } from "@/components/page"
import { ProviderTable } from "@/components/provider-table"
import { RangePicker } from "@/components/range-picker"
import { SeverityStatus } from "@/components/status"
import { api } from "@/lib/api"
import { count, milliseconds, RANGE_NAMES, uptime } from "@/lib/format"
import { describeCalls, summarize } from "@/lib/providers"
import { useAlerts, useHistory, useKpis, useProviders, useStatus, useTimeRange } from "@/lib/queries"
import type { Kpi } from "@/lib/types"

const figure = (kpis: Kpi[], id: string) => Number(kpis.find((kpi) => kpi.id === id)?.value ?? 0)

export function Overview() {
  const [range, setRange] = useTimeRange()
  const status = useStatus()
  const kpis = useKpis()
  const providers = useProviders()
  const alerts = useAlerts()
  const hitRate = useHistory("hit-rate", api.cacheHitRate, range)
  const methods = useHistory("methods", api.methods, range)

  // In a time without requests that the cache could answer, Prometheus still knows the others
  const hasHistory = hitRate.data?.source === "prometheus"
  const hasMethodHistory = methods.data?.source === "prometheus"
  const hasRequests = kpis.data ? figure(kpis.data, "total-requests") > 0 : true
  const open = alerts.data?.filter((alert) => alert.status !== "resolved") ?? []

  return (
    <>
      <PageHeader
        title={providers.data ? summarize(providers.data) : "Overview"}
        actions={(hasHistory || hasMethodHistory) && <RangePicker value={range} onChange={setRange} />}
      >
        {status.data && (
          <p>
            Block {status.data.chainTip.toLocaleString("en-US")}, seen {status.data.chainTipAge}. Prism {status.data.version.replace("v", "")}{" "}
            has been running for {uptime(status.data.uptime)}.
          </p>
        )}
      </PageHeader>

      <section aria-label="Cache">
        {hitRate.data === undefined || !hasRequests ? (
          <div className="px-gutter">
            <Loaded query={hitRate}>{() => <p>No requests yet. Point an app at Prism, and this shows how much the cache answers.</p>}</Loaded>
          </div>
        ) : hasHistory ? (
          <CacheBand points={hitRate.data.data} range={range} />
        ) : (
          <CacheShare point={hitRate.data.data[0]}>
            of the requests for blocks, transactions, receipts and logs since Prism started. <HistoryHint metrics={hitRate.data} />
          </CacheShare>
        )}
      </section>

      <Section title="Since Prism started">
        <Loaded query={kpis}>
          {(data) => (
            <Figures
              items={[
                { label: "Requests received", value: count(figure(data, "total-requests")), note: "Without rejected ones" },
                {
                  label: "Calls sent to providers",
                  value: count(figure(data, "upstream-calls")),
                  note: describeCalls({ client: figure(data, "upstream-calls-client"), internal: figure(data, "upstream-calls-internal") }),
                },
                { label: "Average time to answer", value: milliseconds(figure(data, "avg-latency")) },
                { label: "Failed calls to providers", value: count(figure(data, "error-rate")) },
                { label: "Entries in the cache", value: count(figure(data, "cache-entries")) },
              ]}
            />
          )}
        </Loaded>
      </Section>

      <Section title="Providers">
        <Loaded query={providers}>{(data) => <ProviderTable providers={data} />}</Loaded>
      </Section>

      <div className="grid lg:grid-cols-2">
        <Section title="Requested methods" intro={hasMethodHistory ? `In the last ${range === "1h" ? "hour" : RANGE_NAMES[range]}` : "Since Prism started"}>
          <Loaded query={methods}>{(data) => <Bars isCode items={methodBars(data.data)} empty="No requests in this time." />}</Loaded>
        </Section>
        <Section
          title="Open alerts"
          actions={
            <Link to="/alerts" className="row-action">
              All alerts and rules
            </Link>
          }
        >
          <Loaded query={alerts}>
            {() =>
              open.length ? (
                <ul className="border-t-2 border-foreground">
                  {open.slice(0, 6).map((alert) => (
                    <li key={alert.id} className="grid gap-x-6 border-b py-3 sm:grid-cols-[6.5rem_1fr_auto]">
                      <SeverityStatus severity={alert.severity} />
                      <span className="wrap-anywhere">{alert.message}</span>
                      <span className="text-muted"><Ago time={alert.created_at} /></span>
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="text-muted">Nothing needs your attention.</p>
              )
            }
          </Loaded>
        </Section>
      </div>
    </>
  )
}
