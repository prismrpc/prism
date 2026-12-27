import { useState } from "react"
import { Loaded, PageHeader, Section } from "@/components/page"
import { AddProvider } from "@/components/provider-dialogs"
import { ProviderTable } from "@/components/provider-table"
import { api } from "@/lib/api"
import { plural } from "@/lib/format"
import { useAction, useProviders } from "@/lib/queries"

export function Providers() {
  const providers = useProviders()
  const [isAdding, setAdding] = useState(false)
  const checkAll = useAction({
    run: api.checkAllProviders,
    done: ({ results }) => {
      const failed = results.filter((result) => !result.success).length
      return failed ? `${plural(results.length, "provider")} checked, ${failed} did not answer` : `${plural(results.length, "provider")} checked, all answered`
    },
    refresh: [["providers"], ["provider"], ["status"]],
  })

  return (
    <>
      <PageHeader
        title="Providers"
        actions={
          <>
            <button type="button" className="button" disabled={checkAll.isPending} onClick={() => checkAll.mutate()}>
              {checkAll.isPending ? "Checking…" : "Check all now"}
            </button>
            <button type="button" className="button button-ink" onClick={() => setAdding(true)}>
              Add provider
            </button>
          </>
        }
      >
        <p>Prism asks these for whatever is not in its cache. It leaves out those that are down and tries them again on its own.</p>
      </PageHeader>
      <Section title="In use">
        <Loaded query={providers}>{(data) => <ProviderTable providers={data} />}</Loaded>
      </Section>
      {isAdding && <AddProvider onClose={() => setAdding(false)} />}
    </>
  )
}
