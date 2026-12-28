import { useQuery } from "@tanstack/react-query"
import { useEffect, useRef, useState } from "react"
import { Ago } from "@/components/ago"
import { Bars, methodBars } from "@/components/charts"
import { Dialog } from "@/components/dialog"
import { Field } from "@/components/field"
import { Figures, Loaded, PageHeader, Section, TableScroll } from "@/components/page"
import { Status } from "@/components/status"
import { api, ApiError } from "@/lib/api"
import { count, date, plural } from "@/lib/format"
import { useAction } from "@/lib/queries"
import { methodChoices } from "@/lib/methods"
import type { ApiKey, CreatedKey } from "@/lib/types"

const REFRESH = [["keys"]]

function MethodPicker({ selected }: { selected: string[] }) {
  const [isLimited, setLimited] = useState(selected.length > 0)
  return (
    <fieldset className="grid gap-3">
      <legend className="mb-1.5 font-semibold">Methods</legend>
      <label className="flex items-center gap-2.5">
        <input type="radio" name="methodMode" value="all" checked={!isLimited} onChange={() => setLimited(false)} className="size-4.5 accent-link" />
        All that Prism supports
      </label>
      <label className="flex items-center gap-2.5">
        <input type="radio" name="methodMode" value="some" checked={isLimited} onChange={() => setLimited(true)} className="size-4.5 accent-link" />
        Only these
      </label>
      {/* Stays there, so that the choice is not lost. Fields that are disabled are not sent. */}
      <fieldset disabled={!isLimited} hidden={!isLimited} aria-label="Allowed methods" className="grid gap-x-4 gap-y-2 pl-7 sm:grid-cols-2">
        {methodChoices(selected).map((method) => (
          <label key={method} className="flex items-center gap-2.5">
            <input type="checkbox" name="method" value={method} defaultChecked={selected.includes(method)} className="size-4.5 shrink-0 accent-link" />
            <span className="code">{method}</span>
          </label>
        ))}
      </fieldset>
    </fieldset>
  )
}

/** No method at all would mean "all methods" to Prism, the opposite of what someone wants here. */
function readMethods(form: FormData) {
  const methods = form.getAll("method").map(String)
  if (form.get("methodMode") === "some" && !methods.length) throw new Error("Choose at least one method, or allow all of them.")
  return methods
}

function CreateKey({ onCreated, onClose }: { onCreated: (key: CreatedKey) => void; onClose: () => void }) {
  const create = useAction({ run: api.createKey, refresh: REFRESH, quiet: true })
  return (
    <Dialog
      title="Create API key"
      action="Create key"
      onClose={onClose}
      onSubmit={async (form) => {
        const daily = Number(form.get("daily"))
        const key = await create.mutateAsync({
          name: String(form.get("name")).trim(),
          allowedMethods: readMethods(form),
          rateLimitMaxTokens: Number(form.get("burst")),
          rateLimitRefillRate: Number(form.get("rate")),
          dailyRequestLimit: daily || undefined,
        })
        onCreated(key)
      }}
    >
      <Field label="Name" name="name" required maxLength={128} autoComplete="off" hint="For example the app that uses it. Letters, digits, spaces, - and _." />
      <div className="grid gap-6 sm:grid-cols-2">
        <Field label="Requests per second" name="rate" type="number" min={1} required defaultValue={10} />
        <Field label="At once, for a short time" name="burst" type="number" min={1} required defaultValue={100} />
      </div>
      <Field label="Requests per day (optional)" name="daily" type="number" min={1} hint="Empty means no limit. The limits of a key cannot be changed later." />
      <MethodPicker selected={[]} />
    </Dialog>
  )
}

function EditKey({ apiKey, onClose }: { apiKey: ApiKey; onClose: () => void }) {
  const save = useAction({
    run: (form: FormData) => api.updateKey(apiKey.id, { name: String(form.get("name")).trim(), allowedMethods: readMethods(form) }),
    done: "Changes saved",
    refresh: REFRESH,
    quiet: true,
  })
  return (
    <Dialog title={`Edit ${apiKey.name}`} action="Save changes" onClose={onClose} onSubmit={save.mutateAsync}>
      <Field label="Name" name="name" required maxLength={128} autoComplete="off" defaultValue={apiKey.name} />
      <MethodPicker selected={apiKey.allowedMethods} />
      <p className="text-sm text-muted">The limits of a key cannot be changed. For other limits, create a new key.</p>
    </Dialog>
  )
}

function RevokeKey({ apiKey, onClose }: { apiKey: ApiKey; onClose: () => void }) {
  const revoke = useAction({ run: () => api.revokeKey(apiKey.id), done: `${apiKey.name} revoked`, refresh: REFRESH, quiet: true })
  return (
    <Dialog title={`Revoke ${apiKey.name}?`} action="Revoke key" tone="danger" onClose={onClose} onSubmit={() => revoke.mutateAsync()}>
      <p>Prism rejects every request with this key from now on. This cannot be undone.</p>
    </Dialog>
  )
}

/** The only time the whole key can be seen, so this stays until it is closed on purpose. */
function NewKey({ created, onClose }: { created: CreatedKey; onClose: () => void }) {
  const [isCopied, setCopied] = useState(false)
  const box = useRef<HTMLDivElement>(null)
  useEffect(() => {
    box.current?.focus()
    box.current?.scrollIntoView({ block: "nearest" })
  }, [])
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(created.key)
      setCopied(true)
    } catch {
      // Not allowed without HTTPS. The key is selected instead, ready for the keyboard.
      const key = box.current?.querySelector("output")
      if (key) getSelection()?.selectAllChildren(key)
    }
  }
  return (
    <div ref={box} tabIndex={-1} role="region" aria-label={`New key ${created.name}`} className="mx-gutter mb-4 grid gap-4 rounded border-2 border-foreground bg-surface p-6">
      <div>
        <h2 className="subheading">Copy the key for {created.name} now</h2>
        <p className="mt-1 text-muted">Prism only stores a hash of it, so it cannot be shown again. Apps send it in the X-API-Key header.</p>
      </div>
      <output className="code rounded bg-background p-4 text-base select-all">{created.key}</output>
      <div className="flex flex-wrap gap-3">
        <button type="button" className="button button-ink" onClick={copy}>
          {isCopied ? "Copied" : "Copy key"}
        </button>
        <button type="button" className="button" onClick={onClose}>
          I have saved it
        </button>
      </div>
    </div>
  )
}

function Usage({ apiKey, onClose }: { apiKey: ApiKey; onClose: () => void }) {
  const usage = useQuery({ queryKey: ["keys", apiKey.id, "usage"], queryFn: () => api.keyUsage(apiKey.id), placeholderData: undefined })
  return (
    <Section
      title={`Usage of ${apiKey.name} in the last 30 days`}
      actions={
        <button type="button" className="row-action" onClick={onClose}>
          Close
        </button>
      }
    >
      <Loaded query={usage}>
        {(data) => (
          <div className="grid gap-10 lg:grid-cols-2">
            <Figures
              items={[
                { label: "Requests", value: count(data.totalRequests) },
                { label: apiKey.dailyRequestLimit ? `Today, of ${count(apiKey.dailyRequestLimit)}` : "Today", value: count(data.requestsToday) },
                { label: "Days in use", value: count(data.dailyUsage.length) },
              ]}
            />
            <Bars isCode items={methodBars(data.usageByMethod)} empty="Not used yet." />
          </div>
        )}
      </Loaded>
    </Section>
  )
}

type Open = { kind: "create" } | { kind: "edit" | "revoke" | "usage"; key: ApiKey } | null

export function Keys() {
  const keys = useQuery({ queryKey: ["keys"], queryFn: api.keys, refetchInterval: 30_000 })
  const [open, setOpen] = useState<Open>(null)
  // Each one can only be seen here, so a new one must not replace the others
  const [created, setCreated] = useState<CreatedKey[]>([])
  const close = () => setOpen(null)

  // Without [auth], Prism does not have these endpoints at all
  if (keys.error instanceof ApiError && keys.error.status === 404) {
    return (
      <PageHeader title="API keys are turned off">
        <p>
          Everyone who can reach Prism can use it. To require a key, set <span className="code">enabled = true</span> under{" "}
          <span className="code">[auth]</span> in the config file and restart Prism. Apps then need a key for every request, so create theirs right after.
        </p>
      </PageHeader>
    )
  }

  return (
    <>
      <PageHeader
        title="API keys"
        actions={
          <button type="button" className="button button-ink" onClick={() => setOpen({ kind: "create" })}>
            Create API key
          </button>
        }
      >
        <p>
          Every app that uses Prism needs one. Keys for this console need the scope admin and can only be created with{" "}
          <span className="code">prism-cli</span>.
        </p>
      </PageHeader>

      {created.map((key) => (
        <NewKey key={key.id} created={key} onClose={() => setCreated((all) => all.filter(({ id }) => id !== key.id))} />
      ))}

      <Section title="Keys">
        <Loaded query={keys}>
          {(data) =>
            data.length ? (
              <TableScroll label="API keys">
                <table className="table">
                  <thead>
                    <tr>
                      <th>Name</th>
                      <th>State</th>
                      <th>Access</th>
                      <th>Methods</th>
                      <th>Limits</th>
                      <th>Last used</th>
                      <th>Created</th>
                      <th>
                        <span className="sr-only">Actions</span>
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {[...data]
                      .sort((a, b) => Number(a.revoked) - Number(b.revoked))
                      .map((key) => (
                        <tr key={key.id}>
                          <td className="font-semibold">{key.name}</td>
                          <td>{key.revoked ? <Status tone="off">Revoked</Status> : <Status tone="good">Active</Status>}</td>
                          <td>{{ rpc: "Requests", admin: "Admin API", full: "Everything" }[key.scope] ?? key.scope}</td>
                          <td title={key.allowedMethods.join(", ")}>{key.allowedMethods.length ? plural(key.allowedMethods.length, "method") : "All"}</td>
                          <td className="whitespace-nowrap">
                            {count(key.rateLimitRefillRate)} per second
                            {key.dailyRequestLimit !== null && <span className="block text-muted">{count(key.dailyRequestLimit)} per day</span>}
                          </td>
                          <td className="whitespace-nowrap">{key.lastUsedAt ? <Ago time={key.lastUsedAt} /> : "Never"}</td>
                          <td className="whitespace-nowrap">{date(key.createdAt)}</td>
                          <td className="number">
                            <span className="inline-flex gap-6">
                              <button type="button" className="row-action" onClick={() => setOpen({ kind: "usage", key })}>
                                Usage
                              </button>
                              {!key.revoked && (
                                <>
                                  <button type="button" className="row-action" onClick={() => setOpen({ kind: "edit", key })}>
                                    Edit
                                  </button>
                                  <button type="button" className="row-action" onClick={() => setOpen({ kind: "revoke", key })}>
                                    Revoke
                                  </button>
                                </>
                              )}
                            </span>
                          </td>
                        </tr>
                      ))}
                  </tbody>
                </table>
              </TableScroll>
            ) : (
              <p className="text-muted">No keys yet. Until there is one, Prism rejects every request.</p>
            )
          }
        </Loaded>
      </Section>

      {open?.kind === "usage" && <Usage apiKey={open.key} onClose={close} />}
      {open?.kind === "create" && <CreateKey onCreated={(key) => setCreated((all) => [key, ...all])} onClose={close} />}
      {open?.kind === "edit" && <EditKey apiKey={open.key} onClose={close} />}
      {open?.kind === "revoke" && <RevokeKey apiKey={open.key} onClose={close} />}
    </>
  )
}
