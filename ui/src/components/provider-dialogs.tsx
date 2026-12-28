import { useNavigate } from "react-router"
import { Dialog } from "@/components/dialog"
import { Field } from "@/components/field"
import { api } from "@/lib/api"
import { isFromConfigFile } from "@/lib/providers"
import { useAction } from "@/lib/queries"
import type { Provider } from "@/lib/types"

const text = (form: FormData, name: string) => String(form.get(name) ?? "").trim()

function WeightField({ value }: { value: number }) {
  return (
    <Field
      label="Weight"
      name="weight"
      type="number"
      min={1}
      max={1000}
      required
      defaultValue={value}
      hint="Compared with the other providers. Twice the weight means about twice the requests."
    />
  )
}

export function AddProvider({ onClose }: { onClose: () => void }) {
  const add = useAction({
    run: api.createProvider,
    done: (_, { name }) => `${name} added`,
    refresh: [["providers"], ["status"]],
    quiet: true,
  })
  return (
    <Dialog
      title="Add provider"
      action="Add provider"
      onClose={onClose}
      onSubmit={(form) =>
        add.mutateAsync({
          name: text(form, "name"),
          url: text(form, "url"),
          wsUrl: text(form, "wsUrl") || undefined,
          weight: Number(form.get("weight")),
          chainId: Number(form.get("chainId")),
          timeoutSeconds: Number(form.get("timeoutSeconds")),
        })
      }
    >
      <Field label="Name" name="name" required autoComplete="off" />
      <Field label="URL" name="url" type="url" required autoComplete="off" placeholder="https://" hint="Including your API key, if the provider needs one." />
      <Field label="WebSocket URL (optional)" name="wsUrl" type="url" autoComplete="off" placeholder="wss://" hint="Prism then hears about new blocks sooner." />
      <div className="grid gap-6 sm:grid-cols-2">
        <Field label="Chain ID" name="chainId" type="number" min={1} required defaultValue={1} hint="1 is Ethereum mainnet." />
        <Field label="Timeout in seconds" name="timeoutSeconds" type="number" min={1} max={300} required defaultValue={30} />
      </div>
      <WeightField value={1} />
    </Dialog>
  )
}

export function EditProvider({ provider, onClose }: { provider: Provider; onClose: () => void }) {
  const isFixed = isFromConfigFile(provider)
  const save = useAction({
    run: async (form: FormData) => {
      const weight = Number(form.get("weight"))
      if (isFixed) return api.setWeight(provider.id, weight)
      // The URL shown is masked. Sending it back would replace the real one, so only a new one is sent.
      return api.updateProvider(provider.id, {
        name: text(form, "name"),
        url: text(form, "url") || undefined,
        wsUrl: text(form, "wsUrl") || undefined,
        weight,
      })
    },
    done: "Changes saved",
    refresh: [["providers"], ["provider"], ["rules"]],
    quiet: true,
  })
  return (
    <Dialog title={isFixed ? `Change the weight of ${provider.name}` : `Edit ${provider.name}`} action="Save changes" onClose={onClose} onSubmit={save.mutateAsync}>
      {isFixed ? (
        <p>This provider is in Prism’s config file. The new weight applies until Prism restarts. To keep it, change it in the file as well.</p>
      ) : (
        <>
          <Field label="Name" name="name" required autoComplete="off" defaultValue={provider.name} />
          <Field
            label="New URL"
            name="url"
            type="url"
            autoComplete="off"
            placeholder="https://"
            hint={
              <>
                Leave this empty to keep <span className="code">{provider.url}</span>
              </>
            }
          />
          <Field
            label="New WebSocket URL"
            name="wsUrl"
            type="url"
            autoComplete="off"
            placeholder="wss://"
            hint={
              provider.wsUrl ? (
                <>
                  Leave this empty to keep <span className="code">{provider.wsUrl}</span>. If you enter a new URL above, enter this one again too, because the old one is removed then.
                </>
              ) : (
                "Optional. Prism then hears about new blocks sooner."
              )
            }
          />
        </>
      )}
      <WeightField value={provider.weight} />
    </Dialog>
  )
}

export function DeleteProvider({ provider, onClose }: { provider: Provider; onClose: () => void }) {
  const navigate = useNavigate()
  const remove = useAction({
    run: () => api.deleteProvider(provider.id),
    done: `${provider.name} deleted`,
    refresh: [["providers"], ["status"]],
    quiet: true,
  })
  return (
    <Dialog
      title={`Delete ${provider.name}?`}
      action="Delete provider"
      tone="danger"
      onClose={onClose}
      onSubmit={async () => {
        await remove.mutateAsync()
        navigate("/providers")
      }}
    >
      <p>Prism stops asking it right away. To use it again, you have to add it with its full URL. If you only want a break, turn it off instead.</p>
    </Dialog>
  )
}
