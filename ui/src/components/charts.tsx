import { useEffect, useRef, useState, type KeyboardEvent, type PointerEvent, type ReactNode } from "react"
import { TableScroll } from "@/components/page"
import { clock, count, dateTime, percent, RANGE_MS } from "@/lib/format"
import { SPECTRUM } from "@/lib/spectrum"
import type { HitRatePoint, MethodCount, TimeRange } from "@/lib/types"

/** The reading under the pointer. Arrow keys move it, and leaving goes back to the latest one. */
function useCursor(times: number[], start: number, end: number) {
  const [index, setIndex] = useState<number | null>(null)
  const last = times.length - 1
  const selected = index === null ? null : Math.min(index, last)

  const onPointerMove = (event: PointerEvent<HTMLElement>) => {
    const box = event.currentTarget.getBoundingClientRect()
    const time = start + ((event.clientX - box.left) / box.width) * (end - start)
    let nearest = 0
    times.forEach((candidate, i) => {
      if (Math.abs(candidate - time) < Math.abs(times[nearest] - time)) nearest = i
    })
    setIndex(nearest)
  }
  const onKeyDown = (event: KeyboardEvent) => {
    const step = { ArrowLeft: -1, ArrowDown: -1, ArrowRight: 1, ArrowUp: 1, Home: -last, End: last }[event.key]
    if (step === undefined) return
    event.preventDefault()
    setIndex(Math.max(0, Math.min(last, (selected ?? last) + step)))
  }
  const clear = () => setIndex(null)
  // Screen readers say the text of a slider whenever its value changes
  const slider = (label: string, textOf: (index: number) => string) => ({
    role: "slider",
    "aria-label": label,
    "aria-valuemin": 0,
    "aria-valuemax": last,
    "aria-valuenow": selected ?? last,
    "aria-valuetext": textOf(selected ?? last),
  })
  return { selected, slider, handlers: { onPointerMove, onPointerLeave: clear, onKeyDown, onBlur: clear, tabIndex: 0 } }
}

const timesOf = (points: { timestamp: string }[]) => points.map((point) => new Date(point.timestamp).getTime())

/** The time between two readings. Longer breaks mean that there was nothing to measure. */
function stepOf(times: number[]) {
  const steps = times.slice(1).map((time, i) => time - times[i])
  return steps.length ? Math.min(...steps) : 60_000
}

/** `inset` moves only the outer labels, so that the others stay at their exact time. */
function TimeAxis({ start, end, range, inset = "" }: { start: number; end: number; range: TimeRange; inset?: string }) {
  const at = [0, 0.25, 0.5, 0.75].map((share) => start + (end - start) * share)
  const label = (time: number) =>
    range === "7d" ? new Date(time).toLocaleDateString("en-US", { month: "short", day: "numeric" }) : clock(time)
  return (
    <div aria-hidden="true" className="relative mt-1.5 h-5 text-sm text-muted tabular-nums">
      {at.map((time, i) => (
        <span key={time} className={`absolute ${i ? "-translate-x-1/2" : inset}`} style={{ left: `${i * 25}%` }}>
          {label(time)}
        </span>
      ))}
      <span className={`absolute right-0 ${inset}`}>Now</span>
    </div>
  )
}

function ValueTable({ label, head, rows }: { label: string; head: string[]; rows: string[][] }) {
  return (
    <details className="mt-3">
      <summary className="w-fit text-muted">Show values</summary>
      <div className="mt-2 max-h-72 overflow-y-auto">
        <TableScroll label={label}>
          <table className="table w-auto">
            <thead>
              <tr>
                {head.map((name, i) => (
                  <th key={name} className={i ? "number" : undefined}>{name}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => (
                <tr key={row[0]}>
                  {row.map((value, i) => (
                    <td key={head[i]} className={i ? "number" : undefined}>{value}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </TableScroll>
      </div>
    </details>
  )
}

/** Colour is what the cache answered. Ink is what a provider had to be asked for. */
function BandKey({ point, children }: { point: HitRatePoint; children: ReactNode }) {
  const parts = [
    { name: "From the cache", value: point.hit, swatch: { backgroundImage: SPECTRUM } },
    { name: "Partly from the cache", value: point.partial, swatch: { backgroundImage: `linear-gradient(rgb(27 16 53 / 0.6), rgb(27 16 53 / 0.6)), ${SPECTRUM}` } },
    { name: "From a provider", value: point.miss, swatch: { background: "var(--foreground)" } },
  ]
  return (
    <div className="mt-4 flex flex-wrap items-baseline gap-x-10 gap-y-2 px-gutter">
      {parts.map(({ name, value, swatch }) => (
        <p key={name} className="flex items-baseline gap-2.5">
          <span aria-hidden="true" className="h-3.5 w-7 shrink-0 translate-y-0.5" style={swatch} />
          <span>
            <strong className="text-lg font-semibold">{percent(value)}</strong> <span className="text-muted">{name}</span>
          </span>
        </p>
      ))}
      <p className="text-muted">{children}</p>
    </div>
  )
}

const BAND = "relative h-[clamp(8rem,22vh,14rem)] overflow-hidden"

/** Without history: one picture for everything since Prism started. */
export function CacheShare({ point, children }: { point: HitRatePoint; children: ReactNode }) {
  return (
    <div>
      <div aria-hidden="true" className={`${BAND} flex bg-foreground`}>
        <div className="absolute inset-0" style={{ backgroundImage: SPECTRUM }} />
        <div className="absolute inset-y-0 right-0 bg-foreground/60" style={{ left: `${point.hit}%` }} />
        <div className="absolute inset-y-0 right-0 bg-foreground" style={{ left: `${point.hit + point.partial}%` }} />
        <div className="band-light" />
      </div>
      <BandKey point={point}>{children}</BandKey>
    </div>
  )
}

/** Every reading is a column of the spectrum. The higher the colour reaches, the more the cache answered. */
export function CacheBand({ points, range }: { points: HitRatePoint[]; range: TimeRange }) {
  const times = timesOf(points)
  const end = Math.max(Date.now(), times[times.length - 1])
  const start = end - RANGE_MS[range]
  const step = stepOf(times)
  const { selected, slider, handlers } = useCursor(times, start, end)
  const shown = points[selected ?? points.length - 1]
  const x = (time: number) => ((time - start) / (end - start)) * 1000
  const width = (step / (end - start)) * 1000

  // Everything that is not colour is painted over the spectrum, also the times without a request
  const breaks = [start, ...times, end + step].flatMap((time, i, all) => {
    const from = i === 0 ? start : time
    const next = all[i + 1]
    return next !== undefined && next - step - from > step / 2 ? [[from, next - step]] : []
  })

  return (
    <div>
      <div
        {...slider("Requests for blocks, transactions, receipts and logs, by who answered them", (i) => {
          const { timestamp, hit, partial, miss } = points[i]
          return `${dateTime(timestamp)}: ${percent(hit)} from the cache, ${percent(partial)} partly, ${percent(miss)} from a provider`
        })}
        className={`${BAND} cursor-crosshair -outline-offset-4`}
        style={{ backgroundImage: SPECTRUM }}
        {...handlers}
      >
        <svg viewBox="0 0 1000 100" preserveAspectRatio="none" shapeRendering="crispEdges" className="absolute inset-0 size-full">
          {breaks.map(([from, to]) => (
            <rect key={from} x={x(from)} width={x(to) - x(from)} height="100" className="fill-surface" />
          ))}
          {points.map((point, i) => (
            <g key={point.timestamp} className="fill-foreground">
              <rect x={x(times[i]) - width} width={width + 0.4} height={point.miss} />
              <rect x={x(times[i]) - width} width={width + 0.4} y={point.miss} height={point.partial} fillOpacity="0.6" />
            </g>
          ))}
        </svg>
        {selected !== null && (
          <span
            className="absolute inset-y-0 w-1 -translate-x-1/2 bg-surface shadow-[0_0_0_1.5px_var(--foreground)]"
            style={{ left: `${x(times[selected] - step / 2) / 10}%` }}
          />
        )}
        <div className="band-light" />
      </div>
      <TimeAxis start={start} end={end} range={range} inset="px-gutter" />
      <BandKey point={shown}>
        of the requests for blocks, transactions, receipts and logs{" "}
        {selected === null ? "in the latest reading" : `at ${range === "1h" ? clock(shown.timestamp) : dateTime(shown.timestamp)}`}
      </BandKey>
      <div className="px-gutter">
        <ValueTable
          label="Share of the cache, values"
          head={["Time", "From the cache", "Partly", "From a provider"]}
          rows={points.map((point) => [dateTime(point.timestamp), percent(point.hit), percent(point.partial), percent(point.miss)]).reverse()}
        />
      </div>
    </div>
  )
}

function useWidth() {
  const ref = useRef<HTMLDivElement>(null)
  const [width, setWidth] = useState(600)
  useEffect(() => {
    if (!ref.current) return
    const observer = new ResizeObserver(([entry]) => setWidth(entry.contentRect.width))
    observer.observe(ref.current)
    return () => observer.disconnect()
  }, [])
  return [ref, width] as const
}

/** The smallest of 1, 2 or 5 times a power of ten that needs at most four steps to reach `max`. */
function tickStep(max: number) {
  const rough = max / 4
  const power = 10 ** Math.floor(Math.log10(rough))
  return ([1, 2, 5].find((factor) => factor * power >= rough) ?? 10) * power
}

export type Series<K extends string> = { key: K; name: string; color: string }

type LineChartProps<K extends string> = {
  label: string
  points: ({ timestamp: string } & Record<K, number>)[]
  series: Series<K>[]
  format: (value: number) => string
  range: TimeRange
}

const HEIGHT = 220
const TOP = 8

export function LineChart<K extends string>({ label, points, series, format, range }: LineChartProps<K>) {
  const [ref, width] = useWidth()
  const times = timesOf(points)
  const end = Math.max(Date.now(), times[times.length - 1])
  const start = end - RANGE_MS[range]
  const step = stepOf(times)
  const { selected, slider, handlers } = useCursor(times, start, end)
  const shown = selected ?? points.length - 1

  const max = Math.max(...points.flatMap((point) => series.map(({ key }) => point[key] as number))) || 1
  const tick = tickStep(max)
  const top = Math.ceil(max / tick) * tick
  const ticks = Array.from({ length: Math.round(top / tick) + 1 }, (_, i) => i * tick)
  const x = (time: number) => ((time - start) / (end - start)) * width
  const y = (value: number) => TOP + (1 - value / top) * (HEIGHT - TOP - 1)

  const path = (key: K) =>
    points
      .map((point, i) => `${i && times[i] - times[i - 1] <= step * 1.5 ? "L" : "M"}${x(times[i]).toFixed(1)} ${y(point[key]).toFixed(1)}`)
      .join("")

  return (
    <div>
      <div className="mb-4 flex flex-wrap items-baseline gap-x-8 gap-y-1">
        {series.map(({ key, name, color }) => (
          <p key={key} className="flex items-baseline gap-2">
            <span aria-hidden="true" className="h-[3px] w-5 shrink-0 -translate-y-1" style={{ background: color }} />
            <span>
              <span className="text-muted">{name}</span> <strong className="font-semibold">{format(points[shown][key])}</strong>
            </span>
          </p>
        ))}
        <p className="text-muted">{selected === null ? "in the latest reading" : `at ${range === "1h" ? clock(points[shown].timestamp) : dateTime(points[shown].timestamp)}`}</p>
      </div>
      <div className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3">
        <div aria-hidden="true" className="relative text-right text-sm text-muted tabular-nums" style={{ height: HEIGHT }}>
          {/* Makes the column as wide as the widest label */}
          {ticks.map((value) => (
            <span key={value} className="invisible block h-0 overflow-hidden whitespace-nowrap">
              {format(value)}
            </span>
          ))}
          {ticks.map((value) => (
            <span key={value} className="absolute right-0 -translate-y-1/2 whitespace-nowrap" style={{ top: y(value) }}>
              {format(value)}
            </span>
          ))}
        </div>
        <div
          ref={ref}
          {...slider(label, (i) => `${dateTime(points[i].timestamp)}: ${series.map(({ key, name }) => `${name} ${format(points[i][key])}`).join(", ")}`)}
          className="min-w-0 cursor-crosshair"
          {...handlers}
        >
          <svg width={width} height={HEIGHT} className="block overflow-visible">
            {ticks.map((value) => (
              <line key={value} x2={width} y1={y(value)} y2={y(value)} stroke="var(--border)" shapeRendering="crispEdges" />
            ))}
            {selected !== null && <line x1={x(times[selected])} x2={x(times[selected])} y2={HEIGHT} stroke="var(--foreground)" />}
            {series.map(({ key, color }) => (
              <g key={key}>
                <path d={path(key)} fill="none" stroke={color} strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
                <circle cx={x(times[shown])} cy={y(points[shown][key])} r="4" fill={color} stroke="var(--background)" strokeWidth="2" />
              </g>
            ))}
          </svg>
        </div>
        <span />
        <TimeAxis start={start} end={end} range={range} />
      </div>
      <ValueTable
        label={`${label}, values`}
        head={["Time", ...series.map(({ name }) => name)]}
        rows={points.map((point) => [dateTime(point.timestamp), ...series.map(({ key }) => format(point[key]))]).reverse()}
      />
    </div>
  )
}

/** Longest bar first, each with its name and count. */
export function Bars({ items, isCode, empty }: { items: { name: string; count: number; percentage: number }[]; isCode?: boolean; empty: string }) {
  const shown = items.filter((item) => item.count > 0)
  if (!shown.length) return <p className="text-muted">{empty}</p>
  const longest = Math.max(...shown.map((item) => item.count))
  return (
    <ul className="grid gap-3.5">
      {shown.map((item) => (
        <li key={item.name} className="grid grid-cols-[1fr_auto_3.5rem] gap-x-4">
          <span className={isCode ? "code leading-6" : "wrap-anywhere"}>{item.name}</span>
          <span className="text-right tabular-nums">{count(item.count)}</span>
          <span className="text-right text-muted tabular-nums">{percent(item.percentage)}</span>
          <span aria-hidden="true" className="col-span-3 mt-1 h-2 rounded-r bg-link" style={{ width: `max(2px, ${(item.count / longest) * 100}%)` }} />
        </li>
      ))}
    </ul>
  )
}

export const methodBars = (methods: MethodCount[]) =>
  methods.map(({ method, count, percentage }) => ({ name: method, count, percentage }))
