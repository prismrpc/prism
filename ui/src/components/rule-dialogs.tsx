import { useState } from "react"
import { Dialog } from "@/components/dialog"
import { Field, SelectField } from "@/components/field"
import { api } from "@/lib/api"
import { useAction, useProviders } from "@/lib/queries"
import { readCondition, thresholdOf } from "@/lib/rules"
import type { AlertCondition, AlertRule, RuleBody, Severity } from "@/lib/types"

const CONDITIONS: Record<AlertCondition["type"], string> = {
  upstream_unhealthy: "A provider is down",
  all_upstreams_down: "Every provider is down",
  high_error_rate: "Too many requests fail",
  high_latency: "Answers take too long",
  cache_hit_rate_low: "The cache answers too little",
}

export function RuleDialog({ rule, onClose }: { rule?: AlertRule; onClose: () => void }) {
  const [type, setType] = useState<AlertCondition["type"]>(rule?.condition.type ?? "upstream_unhealthy")
  const providers = useProviders()
  const save = useAction({
    run: (body: RuleBody) => (rule ? api.updateRule(rule.id, body) : api.createRule(body)),
    done: (_, { name }) => (rule ? "Changes saved" : `${name} added`),
    refresh: [["rules"]],
    quiet: true,
  })
  const saved = rule?.condition.type === type ? rule.condition : undefined
  const savedProvider = saved?.type === "upstream_unhealthy" ? saved.upstream_id : undefined
  const names = [...new Set([...(savedProvider ? [savedProvider] : []), ...(providers.data ?? []).map((provider) => provider.name)])]

  return (
    <Dialog
      title={rule ? `Edit ${rule.name}` : "Add rule"}
      action={rule ? "Save changes" : "Add rule"}
      onClose={onClose}
      onSubmit={(form) =>
        save.mutateAsync({
          name: String(form.get("name")).trim(),
          condition: readCondition(form),
          severity: form.get("severity") as Severity,
          enabled: rule?.enabled ?? true,
          cooldownSeconds: Math.round(Number(form.get("cooldown")) * 60),
        })
      }
    >
      <SelectField label="Alert when" name="type" value={type} onChange={(event) => setType(event.target.value as AlertCondition["type"])}>
        {Object.entries(CONDITIONS).map(([value, label]) => (
          <option key={value} value={value}>
            {label}
          </option>
        ))}
      </SelectField>
      {type === "upstream_unhealthy" && (
        <SelectField label="Provider" name="provider" required defaultValue={savedProvider}>
          {names.map((name) => (
            <option key={name}>{name}</option>
          ))}
        </SelectField>
      )}
      {type === "high_latency" && (
        <Field key={type} label="Average longer than, in milliseconds" name="threshold" type="number" min={1} required defaultValue={thresholdOf(saved) ?? 500} />
      )}
      {type === "high_error_rate" && (
        <Field
          key={type}
          label="Failed requests above, in percent"
          name="threshold"
          type="number"
          min={0}
          max={100}
          step="any"
          required
          defaultValue={thresholdOf(saved) ?? 5}
          hint="Checked only if there were at least 10 requests since the last check."
        />
      )}
      {type === "cache_hit_rate_low" && (
        <Field key={type} label="Answered from the cache below, in percent" name="threshold" type="number" min={0} max={100} step="any" required defaultValue={thresholdOf(saved) ?? 50} />
      )}
      <Field label="Name" name="name" required maxLength={256} autoComplete="off" defaultValue={rule?.name} />
      <div className="grid gap-6 sm:grid-cols-2">
        <SelectField label="Severity" name="severity" defaultValue={rule?.severity ?? "warning"}>
          <option value="critical">Critical</option>
          <option value="warning">Warning</option>
          <option value="info">Info</option>
        </SelectField>
        <Field
          label="Minutes between two alerts"
          name="cooldown"
          type="number"
          min={0}
          max={1440}
          step="any"
          required
          defaultValue={(rule?.cooldown_seconds ?? 300) / 60}
        />
      </div>
    </Dialog>
  )
}

export function DeleteRule({ rule, onClose }: { rule: AlertRule; onClose: () => void }) {
  const remove = useAction({ run: () => api.deleteRule(rule.id), done: `${rule.name} deleted`, refresh: [["rules"], ["alerts"]], quiet: true })
  return (
    <Dialog title={`Delete ${rule.name}?`} action="Delete rule" tone="danger" onClose={onClose} onSubmit={() => remove.mutateAsync()}>
      <p>Prism stops alerting about this. If you only want a break, turn the rule off instead.</p>
    </Dialog>
  )
}
