import { useInfiniteQuery, useQuery } from "@tanstack/react-query"
import { useDeferredValue, useState } from "react"
import { Field, SelectField } from "@/components/field"
import { Loaded, PageHeader } from "@/components/page"
import { Status, type Tone } from "@/components/status"
import { api } from "@/lib/api"
import { clock, count, date, plural } from "@/lib/format"
import { useAction } from "@/lib/queries"
import type { LogEntry, LogFilter, LogPosition } from "@/lib/types"

const PAGE_SIZE = 100
const TONES: Record<string, Tone> = { error: "bad", warn: "warn" }
const LEVELS: Record<string, string> = { error: "Error", warn: "Warning", info: "Info", debug: "Debug", trace: "Trace" }

const isToday = (timestamp: string) => new Date(timestamp).toDateString() === new Date().toDateString()

function Entry({ entry }: { entry: LogEntry }) {
  const fields = Object.entries(entry.fields ?? {}).filter(([name]) => name !== "message")
  return (
    <li className="grid gap-x-6 gap-y-1 border-b py-3 md:grid-cols-[6.5rem_6rem_1fr]">
      <time dateTime={entry.timestamp} className="text-muted tabular-nums">
        {!isToday(entry.timestamp) && `${date(entry.timestamp)} `}
        {clock(entry.timestamp, true)}
      </time>
      <span>{TONES[entry.level] ? <Status tone={TONES[entry.level]}>{LEVELS[entry.level]}</Status> : (LEVELS[entry.level] ?? entry.level)}</span>
      <div className="grid min-w-0 gap-1">
        <p className="wrap-anywhere">{entry.message}</p>
        <p className="code flex flex-wrap gap-x-4 leading-5 text-muted">
          <span>{entry.target}</span>
          {fields.map(([name, value]) => (
            <span key={name}>
              {name}=<span className="text-foreground">{typeof value === "string" ? value : JSON.stringify(value)}</span>
            </span>
          ))}
        </p>
      </div>
    </li>
  )
}

export function Logs() {
  const [filter, setFilter] = useState<LogFilter>({})
  const [isLive, setLive] = useState(true)
  // Typing stays smooth, and Prism is not asked for every letter
  const deferred = useDeferredValue(filter)
  const sources = useQuery({ queryKey: ["log-sources"], queryFn: api.logSources })
  const logs = useInfiniteQuery({
    queryKey: ["logs", deferred],
    queryFn: ({ pageParam }) => api.logs(deferred, pageParam, PAGE_SIZE),
    initialPageParam: { offset: 0 } as LogPosition,
    getNextPageParam: (last, pages) => (last.hasMore ? { offset: pages.length * PAGE_SIZE, to: pages[0].entries[0]?.timestamp } : undefined),
    refetchInterval: isLive ? 5_000 : false,
    refetchOnWindowFocus: isLive,
    refetchOnReconnect: isLive,
  })
  const download = useAction({
    run: () => api.exportLogs(filter),
    done: (blob) => {
      const link = document.createElement("a")
      link.href = URL.createObjectURL(blob)
      link.download = `prism-logs-${new Date().toISOString().slice(0, 19).replaceAll(":", "-")}.json`
      link.click()
      setTimeout(() => URL.revokeObjectURL(link.href), 1_000)
      return "Logs downloaded"
    },
    refresh: [],
  })
  const change = (changes: LogFilter) => setFilter({ ...filter, ...changes })
  const entries = logs.data?.pages.flatMap((page) => page.entries) ?? []
  const total = logs.data?.pages[0].total ?? 0
  const isFiltered = Boolean(deferred.level || deferred.target || deferred.search)

  return (
    <>
      <PageHeader
        title="Logs"
        actions={
          <>
            <button type="button" className="button" aria-pressed={isLive} onClick={() => setLive(!isLive)}>
              {isLive ? "Pause updates" : "Resume updates"}
            </button>
            <button type="button" className="button" disabled={download.isPending} onClick={() => download.mutate()}>
              Download as JSON
            </button>
          </>
        }
      >
        <p>The newest entries, from Prism’s memory. Older ones are in the log of the service or container.</p>
      </PageHeader>

      <div className="grid gap-5 px-gutter pb-6 sm:grid-cols-2 lg:grid-cols-[2fr_1fr_2fr]">
        <Field label="Message contains" type="search" value={filter.search ?? ""} onChange={(event) => change({ search: event.target.value })} />
        <SelectField label="Level" value={filter.level ?? ""} onChange={(event) => change({ level: event.target.value })}>
          <option value="">All levels</option>
          {["error", "warn", "info", "debug"].map((level) => (
            <option key={level} value={level}>
              {LEVELS[level]}
            </option>
          ))}
        </SelectField>
        <SelectField label="Part of Prism" value={filter.target ?? ""} onChange={(event) => change({ target: event.target.value })}>
          <option value="">All parts</option>
          {sources.data?.services.map((name) => <option key={name}>{name}</option>)}
        </SelectField>
      </div>

      <section aria-label="Entries" className="px-gutter">
        <Loaded query={logs}>
          {() =>
            entries.length ? (
              <>
                <p className="mb-3 text-muted">
                  {plural(total, "entry", "entries")}
                  {isFiltered && " match"}
                </p>
                <ol className="border-t-2 border-foreground">
                  {entries.map((entry, i) => (
                    <Entry key={`${entry.timestamp}-${i}`} entry={entry} />
                  ))}
                </ol>
                {logs.hasNextPage && (
                  <button type="button" className="button mt-6" disabled={logs.isFetchingNextPage} onClick={() => logs.fetchNextPage()}>
                    Show {count(Math.min(PAGE_SIZE, total - entries.length))} more
                  </button>
                )}
              </>
            ) : (
              <p className="text-muted">{isFiltered ? "No entry matches these filters." : "No entries yet."}</p>
            )
          }
        </Loaded>
      </section>
    </>
  )
}
