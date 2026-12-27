import { QueryClientProvider } from "@tanstack/react-query"
import { StrictMode, useEffect } from "react"
import { createRoot } from "react-dom/client"
import { createBrowserRouter } from "react-router"
import { RouterProvider } from "react-router/dom"
import "@fontsource-variable/anybody/wdth.css"
import "@fontsource-variable/archivo/wght.css"
import "@fontsource-variable/martian-mono/wdth.css"
import "@/index.css"
import { Layout } from "@/components/layout"
import { SignIn } from "@/components/sign-in"
import { Toasts } from "@/components/toasts"
import { checkAccess, useAccess } from "@/lib/auth"
import { queryClient } from "@/lib/queries"
import { Alerts } from "@/pages/alerts"
import { Cache } from "@/pages/cache"
import { Keys } from "@/pages/keys"
import { Logs } from "@/pages/logs"
import { NotFound } from "@/pages/not-found"
import { Overview } from "@/pages/overview"
import { ProviderPage } from "@/pages/provider"
import { Providers } from "@/pages/providers"
import { Settings } from "@/pages/settings"
import { Traffic } from "@/pages/traffic"

const router = createBrowserRouter(
  [
    {
      element: <Layout />,
      errorElement: <NotFound isError />,
      children: [
        { path: "/", element: <Overview /> },
        { path: "/providers", element: <Providers /> },
        { path: "/providers/:id", element: <ProviderPage /> },
        { path: "/cache", element: <Cache /> },
        { path: "/traffic", element: <Traffic /> },
        { path: "/alerts", element: <Alerts /> },
        { path: "/logs", element: <Logs /> },
        { path: "/keys", element: <Keys /> },
        { path: "/settings", element: <Settings /> },
        { path: "*", element: <NotFound /> },
      ],
    },
  ],
  { basename: import.meta.env.BASE_URL },
)

function App() {
  const access = useAccess()
  useEffect(() => void checkAccess(), [])
  if (access.state !== "signed-in" && access.state !== "open") return <SignIn access={access} />
  return (
    <>
      <RouterProvider router={router} />
      <Toasts />
    </>
  )
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <App />
    </QueryClientProvider>
  </StrictMode>,
)
