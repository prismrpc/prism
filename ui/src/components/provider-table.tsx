import { Link } from "react-router"
import { TableScroll } from "@/components/page"
import { ProviderStatus } from "@/components/status"
import { count, milliseconds, percent } from "@/lib/format"
import { describeCalls } from "@/lib/providers"
import type { Provider } from "@/lib/types"

const NONE = <span className="text-muted">–</span>

export function ProviderTable({ providers }: { providers: Provider[] }) {
  if (!providers.length) return <p className="text-muted">No providers yet. Add one, and Prism starts to use it right away.</p>
  const total = providers.reduce((sum, provider) => sum + provider.requestsHandled, 0)
  return (
    <>
      <TableScroll label="Providers">
        <table className="table">
          <thead>
            <tr>
              <th>Provider</th>
              <th>Status</th>
              <th className="number">Requests</th>
              <th>
                <span className="sr-only">Share of requests</span>
              </th>
              <th className="number">Calls sent</th>
              <th className="number">90% answer within</th>
              <th className="number">Errors</th>
              <th className="number">Rate-limited</th>
              <th className="number">Blocks behind</th>
              <th className="number">Weight</th>
            </tr>
          </thead>
          <tbody>
            {providers.map((provider) => {
              const share = total ? (provider.requestsHandled / total) * 100 : 0
              const isAsked = provider.requestsHandled > 0
              return (
                <tr key={provider.id}>
                  <td className="min-w-56">
                    <Link to={`/providers/${encodeURIComponent(provider.id)}`} className="text-link font-semibold">
                      {provider.name}
                    </Link>
                    <span className="code block max-w-[34ch] text-muted">{provider.url.replace(/^https?:\/\//, "").replace(/\/$/, "")}</span>
                  </td>
                  <td>
                    <ProviderStatus provider={provider} />
                  </td>
                  <td className="number">{count(provider.requestsHandled)}</td>
                  <td className="w-40 min-w-28">
                    <span className="flex items-center gap-3">
                      <span aria-hidden="true" className="h-2 flex-1">
                        <span className="block h-full rounded-r bg-link" style={{ width: `${share}%` }} />
                      </span>
                      <span className="w-10 text-right text-muted">{percent(share)}</span>
                    </span>
                  </td>
                  <td className="number">
                    {count(provider.calls.client + provider.calls.internal)}
                    <span className="block text-sm text-muted">{describeCalls(provider.calls)}</span>
                  </td>
                  <td className="number">{provider.latencyP90 ? milliseconds(provider.latencyP90) : NONE}</td>
                  <td className="number">{isAsked ? percent(provider.errorRate * 100) : NONE}</td>
                  <td className="number">{isAsked ? percent(provider.throttleRate * 100) : NONE}</td>
                  <td className="number">{provider.enabled && provider.status !== "unhealthy" ? count(provider.blockLag) : NONE}</td>
                  <td className="number">{provider.weight}</td>
                </tr>
              )
            })}
          </tbody>
        </table>
      </TableScroll>
      <p className="mt-3 max-w-[70ch] text-sm text-muted">
        Calls sent are counted since Prism started, with every retry, health check and new block that Prism loads for its cache. The other counts start
        over every 30 minutes, unless <span className="code">window_seconds</span> under <span className="code">[scoring]</span> says otherwise.
      </p>
    </>
  )
}
