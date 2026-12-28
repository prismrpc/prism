import type { Metrics } from "@/lib/types"

/** Says why there are only totals: Prism has no Prometheus, or Prometheus has nothing about this server. */
export function HistoryHint({ metrics }: { metrics: Metrics<unknown> }) {
  const url = <span className="code">prometheus_url</span>
  const section = <span className="code">[admin]</span>

  return metrics.warning?.startsWith("Prometheus not configured") ? (
    <>
      For a history, set {url} under {section}.
    </>
  ) : (
    <>
      Prometheus has no readings for this time. If it stays that way although apps send requests, check {url} and <span className="code">prometheus_labels</span> under{" "}
      {section}.
    </>
  )
}
