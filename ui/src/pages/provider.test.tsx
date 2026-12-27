import { QueryClient, QueryClientProvider } from "@tanstack/react-query"
import { renderToStaticMarkup } from "react-dom/server"
import { MemoryRouter, Route, Routes } from "react-router"
import { expect, test } from "vitest"
import { ProviderTable } from "@/components/provider-table"
import type { Provider } from "@/lib/types"
import { ProviderPage } from "@/pages/provider"

const provider: Provider = {
  id: "drpc",
  name: "drpc",
  url: "https://eth.example.com",
  enabled: true,
  status: "healthy",
  circuitBreakerState: "closed",
  compositeScore: 0,
  latencyP90: 0,
  errorRate: 0,
  throttleRate: 0,
  blockLag: 0,
  requestsHandled: 0,
  calls: { client: 1200, internal: 345 },
  weight: 1,
  wsConnected: false,
}

/** What can be read on the page, without attributes such as tooltips. */
const textOf = (html: string) => html.replace(/<[^>]*>/g, " ").replace(/\s+/g, " ")

function page(shown: Provider) {
  const client = new QueryClient()
  client.setQueryData(["provider", shown.id], shown)
  return textOf(
    renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[`/providers/${shown.id}`]}>
          <Routes>
            <Route path="/providers/:id" element={<ProviderPage />} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>,
    ),
  )
}

test("the page of a provider shows its calls, also while it is turned off", () => {
  for (const enabled of [true, false]) {
    const text = page({ ...provider, enabled })
    expect(text).toContain("Calls sent since Prism started")
    expect(text).toContain("For clients With retries, hedging and consensus 1,200")
    expect(text).toContain("For Prism itself Health checks and new blocks 345")
    expect(text.includes("Prism does not ask this provider while it is turned off")).toBe(!enabled)
  }
})

test("the list of providers shows for whom the calls were", () => {
  const html = renderToStaticMarkup(
    <MemoryRouter>
      <ProviderTable providers={[provider]} />
    </MemoryRouter>,
  )
  expect(textOf(html)).toContain("1,545 1,200 for clients, 345 for Prism itself")
})
