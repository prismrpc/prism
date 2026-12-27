import { dismiss, useToasts } from "@/lib/toasts"

export function Toasts() {
  const toasts = useToasts()
  return (
    <div aria-live="polite" className="fixed inset-x-4 bottom-4 z-20 grid justify-items-end gap-2 sm:left-auto">
      {toasts.map(({ id, message, tone }) => (
        <div
          key={id}
          role={tone === "error" ? "alert" : undefined}
          className={`flex max-w-md items-baseline gap-4 rounded px-4 py-3 text-surface ${tone === "error" ? "bg-bad" : "bg-foreground"}`}
        >
          <p className="wrap-anywhere">{message}</p>
          <button type="button" className="row-action outline-surface!" onClick={() => dismiss(id)}>
            Close
          </button>
        </div>
      ))}
    </div>
  )
}
