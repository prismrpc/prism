import { useSyncExternalStore } from "react"

type Toast = { id: number; message: string; tone: "done" | "error" }

let toasts: Toast[] = []
let nextId = 0
const listeners = new Set<() => void>()

function update(next: Toast[]) {
  toasts = next
  listeners.forEach((listener) => listener())
}

export const dismiss = (id: number) => update(toasts.filter((toast) => toast.id !== id))

/** Errors stay until they are closed, because they often say what to do. */
export function notify(message: string, tone: Toast["tone"] = "done") {
  const id = nextId++
  update([...toasts.filter((toast) => toast.message !== message).slice(-2), { id, message, tone }])
  if (tone === "done") setTimeout(() => dismiss(id), 5_000)
}

const subscribe = (listener: () => void) => {
  listeners.add(listener)
  return () => listeners.delete(listener)
}

export const useToasts = () => useSyncExternalStore(subscribe, () => toasts)
