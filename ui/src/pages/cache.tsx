import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import { Dialog } from "@/components/dialog"
import { Facts, Loaded, PageHeader, Section, TableScroll } from "@/components/page"
import { api } from "@/lib/api"
import { bytes, count, duration, percent } from "@/lib/format"
import { useAction } from "@/lib/queries"
import type { CacheMemory, CacheSettings, CacheStats, CacheType } from "@/lib/types"

type Row = { type: CacheType; name: string; holds: string; rate: string; memory?: number; limit: string }

function toRows(stats: CacheStats, memory: CacheMemory[], settings?: CacheSettings): Row[] {
  const used = (label: string) => memory.find((entry) => entry.label === label)?.value
  const { blockCache, logCache, transactionCache } = stats
  return [
    {
      type: "block",
      name: "Blocks",
      holds: `${count(blockCache.lruEntries)} headers and bodies, the newest ${count(blockCache.hotWindowSize)} blocks ready at once`,
      rate: `${percent(blockCache.hitRate)} from the cache`,
      memory: used("Block Cache"),
      limit: settings?.blockCacheMaxSize ?? "–",
    },
    {
      type: "logs",
      name: "Logs",
      holds: `${count(logCache.indexedBlocks)} logs, ${count(logCache.chunkCount)} complete answers`,
      rate: `${percent(logCache.partialFulfillment)} partly from the cache`,
      memory: used("Log Cache"),
      limit: settings?.logCacheMaxSize ?? "–",
    },
    {
      type: "transaction",
      name: "Transactions and receipts",
      holds: `${count(transactionCache.entries)} transactions, ${count(transactionCache.receiptEntries)} receipts`,
      rate: `${percent(transactionCache.hitRate)} from the cache`,
      memory: used("Transaction Cache"),
      limit: settings?.transactionCacheMaxSize ?? "–",
    },
  ]
}

export function Cache() {
  const stats = useQuery({ queryKey: ["cache", "stats"], queryFn: api.cacheStats, refetchInterval: 10_000 })
  const memory = useQuery({ queryKey: ["cache", "memory"], queryFn: api.cacheMemory, refetchInterval: 10_000 })
  const settings = useQuery({ queryKey: ["cache", "settings"], queryFn: api.cacheSettings })
  const [clearing, setClearing] = useState<{ type: CacheType; name: string } | null>(null)
  const clear = useAction({ run: api.clearCache, done: "Cache cleared", refresh: [["cache"], ["kpis"]], quiet: true })

  return (
    <>
      <PageHeader
        title="Cache"
        actions={
          <button type="button" className="button" onClick={() => setClearing({ type: "all", name: "everything" })}>
            Clear everything
          </button>
        }
      >
        <p>What Prism has already fetched and can answer without asking a provider. It is kept in memory and starts empty after a restart.</p>
      </PageHeader>

      <Section title="Contents">
        <Loaded query={stats}>
          {(data) => (
            <TableScroll label="Contents of the cache">
              <table className="table">
                <thead>
                  <tr>
                    <th>Kind</th>
                    <th>Holds now</th>
                    <th>Lookups</th>
                    <th className="number">Memory, about</th>
                    <th className="number">At most, about</th>
                    <th>
                      <span className="sr-only">Actions</span>
                    </th>
                  </tr>
                </thead>
                <tbody>
                  {toRows(data, memory.data ?? [], settings.data).map((row) => (
                    <tr key={row.type}>
                      <td className="font-semibold">{row.name}</td>
                      <td className="min-w-64">{row.holds}</td>
                      <td className="whitespace-nowrap">{row.rate}</td>
                      <td className="number">{row.memory === undefined ? "–" : bytes(row.memory)}</td>
                      <td className="number">{row.limit}</td>
                      <td className="number">
                        <button type="button" className="row-action" aria-label={`Clear ${row.name.toLowerCase()}`} onClick={() => setClearing({ type: row.type, name: row.name.toLowerCase() })}>
                          Clear
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </TableScroll>
          )}
        </Loaded>
      </Section>

      <Section title="Limits" intro={
          <>
            Set in Prism’s config file, under <span className="code">[cache]</span>. Changes there apply after a restart.
          </>
        }>
        <Loaded query={settings}>
          {(data) => (
            <Facts
              items={[
                ["Kept blocks", `The newest ${count(data.retainBlocks)}, with all their logs. Fewer blocks need less memory for logs`],
                ["Old entries are removed", `Every ${duration(data.cleanupInterval)}`],
              ]}
            />
          )}
        </Loaded>
      </Section>

      {clearing && (
        <Dialog
          title={clearing.type === "all" ? "Clear the whole cache?" : `Clear ${clearing.name}?`}
          action="Clear cache"
          tone="danger"
          onClose={() => setClearing(null)}
          onSubmit={() => clear.mutateAsync(clearing.type)}
        >
          <p>Until it has filled up again, Prism asks your providers for this data. Expect more calls to them and slower answers.</p>
        </Dialog>
      )}
    </>
  )
}
