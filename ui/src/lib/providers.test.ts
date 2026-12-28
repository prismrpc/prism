import { expect, test } from "vitest"
import { describeCalls, isFromConfigFile, summarize, unsavedWarning } from "@/lib/providers"
import type { Provider } from "@/lib/types"

const provider = (name: string, changes: Partial<Provider> = {}) => ({ id: name, name, enabled: true, status: "healthy", ...changes }) as Provider
const down = (name: string) => provider(name, { status: "unhealthy" })

test("the overview says in one sentence how the providers are", () => {
  expect(summarize([])).toBe("Prism has no provider to ask.")
  expect(summarize([provider("a")])).toBe("Your provider is healthy.")
  expect(summarize([provider("a"), provider("b")])).toBe("All 2 providers are healthy.")
  expect(summarize([down("a")])).toBe("a, your only provider, is down.")
  expect(summarize([down("a"), down("b")])).toBe("Every provider is down.")
  expect(summarize([down("a"), provider("b")])).toBe("a is down. The other one is healthy.")
  expect(summarize([down("a"), down("b"), provider("c"), provider("d")])).toBe("a and b are down. The other 2 are healthy.")
  expect(summarize([..."abcd"].map(down).concat(provider("e")))).toBe("4 providers are down. The other one is healthy.")
})

test("providers without requests because of their errors are not healthy", () => {
  expect(summarize([provider("a", { status: "degraded", circuitBreakerState: "open" })])).toBe("a, your only provider, is down.")
})

test("changes that could not be saved have a warning", () => {
  expect(unsavedWarning({ id: "1", unsavedChanges: true })).toContain("could not save")
  for (const result of [undefined, null, [], { id: "1", unsavedChanges: false }]) expect(unsavedWarning(result)).toBeUndefined()
})

test("providers that are turned off do not count", () => {
  expect(summarize([provider("a"), provider("b"), provider("c", { enabled: false, status: "unhealthy" })])).toBe("All 2 providers are healthy.")
})

test("calls are split into those for clients and those of Prism", () => {
  expect(describeCalls({ client: 1200, internal: 0 })).toBe("1,200 for clients, 0 for Prism itself")
})

test("only providers from the config file use their name as ID", () => {
  expect(isFromConfigFile(provider("drpc"))).toBe(true)
  expect(isFromConfigFile(provider("drpc", { id: "87308743-5b8e-4e04-b9fd-ad80612b5b5c" }))).toBe(false)
})
