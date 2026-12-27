import { RANGE_NAMES } from "@/lib/format"
import type { TimeRange } from "@/lib/types"

export function RangePicker({ value, onChange }: { value: TimeRange; onChange: (range: TimeRange) => void }) {
  return (
    <div role="group" aria-label="Time range" className="flex">
      {(Object.keys(RANGE_NAMES) as TimeRange[]).map((range) => (
        <button
          key={range}
          type="button"
          aria-pressed={range === value}
          onClick={() => onChange(range)}
          className="min-h-11 border-2 border-foreground px-3 font-semibold whitespace-nowrap -ml-0.5 first:ml-0 first:rounded-l last:rounded-r hover:bg-surface aria-pressed:bg-foreground aria-pressed:text-surface sm:px-4"
        >
          {RANGE_NAMES[range]}
        </button>
      ))}
    </div>
  )
}
