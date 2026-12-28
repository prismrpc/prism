import { useEffect, useState } from "react"
import { ago } from "@/lib/format"

/** How long ago something was. Stays right while the page is open, also if nothing else changes. */
export function Ago({ time }: { time: string | number }) {
  const [, tick] = useState(0)
  useEffect(() => {
    const timer = setInterval(() => tick((count) => count + 1), 10_000)
    return () => clearInterval(timer)
  }, [])
  return <time dateTime={new Date(time).toISOString()}>{ago(time)}</time>
}
