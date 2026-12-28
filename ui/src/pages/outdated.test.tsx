import { QueryClient, QueryClientProvider } from "@tanstack/react-query"
import type { ReactNode } from "react"
import { renderToStaticMarkup } from "react-dom/server"
import { MemoryRouter, Route, Routes } from "react-router"
import { expect, test } from "vitest"
import { CacheBand } from "@/components/charts"
import { ApiError } from "@/lib/api"
import { queryClient } from "@/lib/queries"
import type { Provider } from "@/lib/types"
import { Overview } from "@/pages/overview"
import { ProviderPage } from "@/pages/provider"

const textOf = (html: string) => html.replace(/<[^>]*>/g, " ").replace(/\s+/g, " ")

const render = (client: QueryClient, page: ReactNode) =>
  renderToStaticMarkup(<QueryClientProvider client={client}>{page}</QueryClientProvider>)

/** The page of a provider that was loaded once. After that, this error happened. */
async function pageAfter(error: ApiError) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const provider = { id: "a", name: "a", url: "https://a.io", enabled: false, calls: { client: 0, internal: 0 } } as Provider
  client.setQueryData(["provider", "a"], provider)
  await client.prefetchQuery({ queryKey: ["provider", "a"], queryFn: () => Promise.reject(error) })
  const page = (
    <MemoryRouter initialEntries={["/providers/a"]}>
      <Routes>
        <Route path="/providers/:id" element={<ProviderPage />} />
      </Routes>
    </MemoryRouter>
  )
  return textOf(render(client, page))
}

test("a provider that was deleted is not shown anymore", async () => {
  const text = await pageAfter(new ApiError("Upstream not found", 404))
  expect(text).toContain("Provider not found")
  expect(text).not.toContain("https://a.io")
})

test("old values are marked if they could not be updated", async () => {
  const text = await pageAfter(new ApiError("Too many requests.", 429))
  expect(text).toContain("https://a.io")
  expect(text).toContain("This could not be updated. Too many requests.")
  // The layout has one message for the whole page then
  expect(await pageAfter(new ApiError("Prism is not answering.", 0))).not.toContain("could not be updated")
})

test("the overview has the history of the methods, also if there is none for the cache", () => {
  const client = new QueryClient()
  const warning = "Prometheus query failed, showing in-memory snapshot"
  client.setQueryData(["kpis"], [{ id: "total-requests", label: "", value: 900 }])
  client.setQueryData(["history", "hit-rate", "1h"], { source: "in_memory", warning, data: [{ timestamp: "", hit: 90, partial: 0, miss: 10 }] })
  client.setQueryData(["history", "methods", "1h"], { source: "prometheus", data: [{ method: "eth_call", count: 900, percentage: 100 }] })
  const text = textOf(
    render(
      client,
      <MemoryRouter>
        <Overview />
      </MemoryRouter>,
    ),
  )
  expect(text).toContain("24 hours")
  expect(text).toContain("Requested methods In the last hour")
  expect(text).toContain("of the requests for blocks, transactions, receipts and logs since Prism started")
})

test("a screen reader can read every value of the cache chart", () => {
  const timestamp = new Date().toISOString()
  const html = renderToStaticMarkup(<CacheBand points={[{ timestamp, hit: 82, partial: 3, miss: 15 }]} range="1h" />)
  expect(html).toContain('role="slider"')
  expect(html).toMatch(/aria-valuetext="[^"]+: 82% from the cache, 3% partly, 15% from a provider"/)
})

test("requests and actions do not wait until the browser is online", () => {
  const { queries, mutations } = queryClient.getDefaultOptions()
  expect([queries?.networkMode, mutations?.networkMode]).toEqual(["always", "always"])
})
