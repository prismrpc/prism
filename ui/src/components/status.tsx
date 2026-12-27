import type { ReactNode } from "react"
import type { Provider, Severity } from "@/lib/types"

export type Tone = "good" | "warn" | "bad" | "off"

const SHAPES: Record<Tone, ReactNode> = {
  good: <circle cx="8" cy="8" r="6" fill="currentColor" />,
  warn: <path d="M8 1.5 15.5 14.5H.5Z" fill="currentColor" />,
  bad: <path d="M3 3l10 10M13 3 3 13" stroke="currentColor" strokeWidth="3.5" />,
  off: <circle cx="8" cy="8" r="5" fill="none" stroke="currentColor" strokeWidth="2" />,
}
const COLORS: Record<Tone, string> = { good: "text-good", warn: "text-warn", bad: "text-bad", off: "text-muted" }

/** Shape, colour and word together, so none of them has to be recognized on its own. */
export function Status({ tone, children }: { tone: Tone; children: ReactNode }) {
  return (
    <span className="inline-flex items-baseline gap-2 whitespace-nowrap">
      <svg viewBox="0 0 16 16" aria-hidden="true" className={`size-3 shrink-0 translate-y-px ${COLORS[tone]}`}>
        {SHAPES[tone]}
      </svg>
      {children}
    </span>
  )
}

export function ProviderStatus({ provider }: { provider: Provider }) {
  if (!provider.enabled) return <Status tone="off">Off</Status>
  if (provider.status === "unhealthy") return <Status tone="bad">Down</Status>
  if (provider.circuitBreakerState !== "closed") return <Status tone="warn">Paused</Status>
  if (provider.status === "degraded") return <Status tone="warn">Degraded</Status>
  return <Status tone="good">Healthy</Status>
}

const SEVERITIES: Record<Severity, [Tone, string]> = {
  critical: ["bad", "Critical"],
  warning: ["warn", "Warning"],
  info: ["off", "Info"],
}

export function SeverityStatus({ severity }: { severity: Severity }) {
  const [tone, label] = SEVERITIES[severity]
  return <Status tone={tone}>{label}</Status>
}
