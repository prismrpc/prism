import { useEffect, useRef } from "react"
import { NavLink, Outlet, useLocation } from "react-router"
import { PrismMark } from "@/components/prism-mark"
import { isUnreachable } from "@/lib/api"
import { signOut, useAccess } from "@/lib/auth"
import { clock } from "@/lib/format"
import { useAlerts, useStatus } from "@/lib/queries"

const PAGES = [
  { to: "/", label: "Overview" },
  { to: "/providers", label: "Providers" },
  { to: "/cache", label: "Cache" },
  { to: "/traffic", label: "Traffic" },
  { to: "/alerts", label: "Alerts" },
  { to: "/logs", label: "Logs" },
  { to: "/keys", label: "API keys" },
  { to: "/settings", label: "Settings" },
]

function Links({ className }: { className: string }) {
  const { data: alerts = [] } = useAlerts()
  const active = alerts.filter((alert) => alert.status === "active").length
  return (
    <>
      {PAGES.map(({ to, label }) => (
        <NavLink
          key={to}
          to={to}
          end={to === "/"}
          className={`${className} group/link flex items-center gap-2 font-medium`}
        >
          <span className="decoration-[3px] underline-offset-[0.4em] group-hover/link:underline group-aria-[current=page]/link:underline">{label}</span>
          {to === "/alerts" && active > 0 && (
            <span className="min-w-5.5 rounded bg-bad px-1.5 text-center text-sm font-semibold text-white">
              {active}
              <span className="sr-only"> not acknowledged</span>
            </span>
          )}
        </NavLink>
      ))}
    </>
  )
}

export function Layout() {
  const status = useStatus()
  const access = useAccess()
  const { pathname } = useLocation()
  const menu = useRef<HTMLDetailsElement>(null)

  useEffect(() => {
    window.scrollTo(0, 0)
    if (menu.current) menu.current.open = false
  }, [pathname])

  const signOutButton = access.state === "signed-in" && (
    <button type="button" className="row-action" onClick={() => signOut()}>
      Sign out
    </button>
  )

  return (
    <div className="page-column flex min-h-dvh flex-col">
      <a href="#content" className="sr-only focus:not-sr-only focus:absolute focus:z-30 focus:bg-foreground focus:p-4 focus:text-surface">
        Skip to content
      </a>
      <header className="flex items-center gap-x-8 px-gutter py-3">
        <NavLink to="/" className="flex min-h-11 min-w-0 items-center gap-2.5 font-display text-xl font-[640] [font-stretch:120%]">
          <PrismMark className="size-7 shrink-0" />
          <span className="truncate">{status.data?.instanceName ?? "Prism"}</span>
        </NavLink>
        <nav aria-label="Main" className="hidden gap-x-6 xl:flex">
          <Links className="min-h-11" />
        </nav>
        <div className="ml-auto hidden xl:block">{signOutButton}</div>
        <details ref={menu} className="group relative ml-auto xl:hidden">
          <summary className="button list-none [&::-webkit-details-marker]:hidden">Menu</summary>
          <nav aria-label="Main" className="absolute right-0 z-10 mt-2 grid w-64 rounded border-2 border-foreground bg-surface px-5 py-3">
            <Links className="min-h-12" />
            {signOutButton && <div className="mt-2 border-t pt-4 pb-3">{signOutButton}</div>}
          </nav>
        </details>
      </header>
      {isUnreachable(status.error) && (
        <p role="alert" className="bg-bad px-gutter py-3 font-medium text-white">
          Prism is not answering.
          {status.dataUpdatedAt > 0 && ` This page shows what was known at ${clock(status.dataUpdatedAt, true)}.`} It is asked again every 10
          seconds.
        </p>
      )}
      <main id="content" className="flex-1 pb-20">
        <Outlet />
      </main>
    </div>
  )
}
