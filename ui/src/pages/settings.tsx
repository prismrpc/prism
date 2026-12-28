import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import { Facts, Loaded, PageHeader, Section } from "@/components/page"
import { api } from "@/lib/api"
import { useAccess } from "@/lib/auth"
import { count, duration, plural } from "@/lib/format"
import { useAction } from "@/lib/queries"

const FEATURES: [id: string, name: string][] = [
  ["cache", "Cache"],
  ["scoring", "Provider choice by score"],
  ["hedging", "Second provider for slow requests"],
  ["consensus", "Comparing the answers of several providers"],
  ["verification", "Checking answers against the block hash"],
  ["light-client", "Proving which blocks are part of the chain"],
]

const known = (value: string) => (value === "unknown" ? "Not recorded in this build" : value)

export function Settings() {
  const access = useAccess()
  const info = useQuery({ queryKey: ["info"], queryFn: api.info })
  const server = useQuery({ queryKey: ["server-settings"], queryFn: api.serverSettings })
  const [config, setConfig] = useState<string | null>(null)
  const showConfig = useAction({
    run: api.config,
    done: (text) => {
      setConfig(text)
      return "Config loaded"
    },
    refresh: [],
  })
  const persist = useAction({
    run: api.persistProviders,
    done: ({ upstreamsPersisted, path }) => `${plural(upstreamsPersisted, "added provider")} saved to ${path}`,
    refresh: [],
  })

  return (
    <>
      <PageHeader title="Settings">
        <p>Prism reads these from its config file when it starts. To change one, edit the file and restart Prism.</p>
      </PageHeader>

      <div className="grid lg:grid-cols-2">
        <Section title="Requests">
          <Loaded query={server}>
            {(data) => (
              <Facts
                items={[
                  ["Address", <span className="code">{`${data.bindAddress}:${data.port}`}</span>],
                  ["Requests at the same time", `Up to ${count(data.maxConcurrentRequests)}`],
                  ["Timeout", duration(data.requestTimeout / 1000)],
                  ["Requests in one batch", info.data ? `Up to ${count(info.data.capabilities.maxBatchSize)}` : "–"],
                ]}
              />
            )}
          </Loaded>
        </Section>
        <Section title="Features">
          <Loaded query={info}>
            {(data) => <Facts items={FEATURES.map(([id, name]) => [name, data.features.includes(id) ? "On" : "Off"])} />}
          </Loaded>
        </Section>
        <Section title="Access to this console">
          {access.state === "open" ? (
            <p className="max-w-[60ch]">
              <strong className="font-semibold">Anyone who can reach the admin port can use it, without signing in.</strong> That is fine as long as
              only this machine can. Otherwise, set <span className="code">admin_token</span> under <span className="code">[admin]</span> and restart
              Prism.
            </p>
          ) : (
            <p className="max-w-[60ch]">You need the admin token or an API key with the scope admin. You are signed in until you close this tab.</p>
          )}
        </Section>
        <Section title="Version">
          <Loaded query={info}>
            {(data) => (
              <Facts
                items={[
                  ["Prism", data.version.replace("v", "")],
                  ["Built", known(data.buildDate)],
                  ["Commit", known(data.gitCommit)],
                  ["Environment", data.environment],
                ]}
              />
            )}
          </Loaded>
        </Section>
      </div>

      <Section
        title="Config file"
        intro="The settings in use, together with the providers you added here, unless they are turned off. API keys and tokens are masked."
        actions={
          <>
            <button type="button" className="row-action" disabled={showConfig.isPending} onClick={() => (config === null ? showConfig.mutate() : setConfig(null))}>
              {config === null ? "Show" : "Hide"}
            </button>
            <button type="button" className="row-action" disabled={persist.isPending} onClick={() => persist.mutate()}>
              Save added providers now
            </button>
          </>
        }
      >
        {config !== null && (
          <pre tabIndex={0} aria-label="Config file" className="code max-h-[36rem] overflow-auto rounded bg-surface p-5 leading-6 whitespace-pre">
            {config}
          </pre>
        )}
      </Section>
    </>
  )
}
