import { count, listOf, plural } from "@/lib/format"
import type { Calls, Provider } from "@/lib/types"

/**
 * Providers added through the admin API have a generated ID. Those from the config file use their
 * name as the ID, and Prism refuses to change or delete them.
 */
export const isFromConfigFile = (provider: Provider) => provider.id === provider.name

/** For whom the calls to providers were. */
export const describeCalls = ({ client, internal }: Calls) => `${count(client)} for clients, ${count(internal)} for Prism itself`

/** Providers that get no requests at the moment, because they do not answer or only return errors. */
const isDown = (provider: Provider) => provider.status === "unhealthy" || provider.circuitBreakerState === "open"

/** What to say after a change that is in use, but could not be written to the file of Prism. */
export function unsavedWarning(result: unknown) {
  const isUnsaved = typeof result === "object" && result !== null && "unsavedChanges" in result && result.unsavedChanges === true
  return isUnsaved ? "Prism could not save this change, so a restart will undo it. The log of Prism has the reason." : undefined
}

/** What the overview says first. */
export function summarize(providers: Provider[]) {
  const used = providers.filter((p) => p.enabled)
  const down = used.filter(isDown).map((p) => p.name)
  const up = used.length - down.length

  if (used.length === 0) return "Prism has no provider to ask."
  if (up === 0) return used.length === 1 ? `${down[0]}, your only provider, is down.` : "Every provider is down."
  if (down.length === 0) return used.length === 1 ? "Your provider is healthy." : `All ${count(up)} providers are healthy.`
  const rest = up === 1 ? "The other one is healthy." : `The other ${count(up)} are healthy.`
  return down.length <= 3
    ? `${listOf(down)} ${down.length === 1 ? "is" : "are"} down. ${rest}`
    : `${plural(down.length, "provider")} are down. ${rest}`
}
