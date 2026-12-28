import type { UseQueryResult } from "@tanstack/react-query"
import { useEffect, useId, type ReactNode } from "react"
import { isUnreachable } from "@/lib/api"

export function PageHeader({ title, children, actions }: { title: string; children?: ReactNode; actions?: ReactNode }) {
  useEffect(() => {
    document.title = `${title} | Prism console`
  }, [title])
  return (
    <div className="flex flex-wrap items-end justify-between gap-x-10 gap-y-5 px-gutter pt-10 pb-8">
      <div className="grid gap-3">
        <h1 className="heading wrap-anywhere">{title}</h1>
        {children && <div className="max-w-[70ch] text-muted">{children}</div>}
      </div>
      {actions && <div className="flex flex-wrap gap-3">{actions}</div>}
    </div>
  )
}

type SectionProps = { title: string; intro?: ReactNode; actions?: ReactNode; children: ReactNode; className?: string }

export function Section({ title, intro, actions, children, className = "" }: SectionProps) {
  const id = useId()
  return (
    <section aria-labelledby={id} className={`min-w-0 px-gutter py-8 ${className}`}>
      <div className="mb-4 grid gap-2">
        <div className="flex flex-wrap items-baseline justify-between gap-x-8 gap-y-2">
          <h2 id={id} className="subheading">
            {title}
          </h2>
          {actions && <div className="flex flex-wrap gap-x-6 gap-y-2">{actions}</div>}
        </div>
        {intro && <p className="max-w-[70ch] text-muted">{intro}</p>}
      </div>
      {children}
    </section>
  )
}

/** Shows what a query returned, or why there is nothing or nothing new. */
export function Loaded<T>({ query, children }: { query: UseQueryResult<T>; children: (data: T) => ReactNode }) {
  // Both are read in any case, so that the component is rendered again when one of them changes
  const { data, error } = query
  const again = (
    <button type="button" className="text-link font-semibold" onClick={() => query.refetch()}>
      Try again
    </button>
  )
  if (data !== undefined) {
    // If Prism is not answering at all, the layout says so once for the whole page
    const isOutdated = error !== null && !isUnreachable(error)
    return (
      <>
        {isOutdated && (
          <p role="alert" className="mb-4">
            <strong className="font-semibold">This could not be updated.</strong> {error.message} {again}
          </p>
        )}
        {children(data)}
      </>
    )
  }
  if (error) {
    return (
      <p role="alert">
        {error.message} {again}
      </p>
    )
  }
  return <p className="text-muted">Loading…</p>
}

/** A row of figures, each with its name below. */
export function Figures({ items }: { items: { label: string; value: ReactNode; note?: ReactNode }[] }) {
  return (
    <dl className="grid grid-cols-2 gap-x-8 gap-y-6 md:flex md:flex-wrap md:gap-x-16">
      {items.map(({ label, value, note }) => (
        <div key={label} className="flex flex-col-reverse justify-end">
          <dt className="text-muted">
            {label}
            {note && <span className="block text-sm">{note}</span>}
          </dt>
          <dd className="text-3xl font-semibold tracking-tight">{value}</dd>
        </div>
      ))}
    </dl>
  )
}

/** Names and values, for settings and details. */
export function Facts({ items }: { items: [name: string, value: ReactNode][] }) {
  return (
    <dl className="border-t-2 border-foreground">
      {items.map(([name, value]) => (
        <div key={name} className="grid gap-x-6 border-b py-3 sm:grid-cols-[14rem_1fr]">
          <dt className="text-muted">{name}</dt>
          <dd className="wrap-anywhere">{value}</dd>
        </div>
      ))}
    </dl>
  )
}

/**
 * Wide tables scroll on their own, so that the page itself never does. The space at the sides is
 * at least as wide as the padding of a row action, which would cause a scrollbar otherwise.
 */
export function TableScroll({ children, label }: { children: ReactNode; label: string }) {
  return (
    <div role="region" aria-label={label} tabIndex={0} className="relative -mx-[max(var(--gutter),0.5rem)] overflow-x-auto px-[max(var(--gutter),0.5rem)] pb-1">
      {children}
    </div>
  )
}
