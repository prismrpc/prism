import { useState } from "react"
import { Ago } from "@/components/ago"
import { Loaded, PageHeader, Section, TableScroll } from "@/components/page"
import { DeleteRule, RuleDialog } from "@/components/rule-dialogs"
import { SeverityStatus, Status } from "@/components/status"
import { api } from "@/lib/api"
import { count, describeCondition, duration, plural } from "@/lib/format"
import { useAction, useAlerts, useRules } from "@/lib/queries"
import type { Alert, AlertRule } from "@/lib/types"

const REFRESH = [["alerts"]]

function AlertTable({ alerts, rules }: { alerts: Alert[]; rules: AlertRule[] }) {
  const acknowledge = useAction({ run: api.acknowledgeAlert, done: "Alert acknowledged", refresh: REFRESH })
  const resolve = useAction({ run: api.resolveAlert, done: "Alert resolved", refresh: REFRESH })
  const ruleName = (id: string) => rules.find((rule) => rule.id === id)?.name ?? "A deleted rule"
  return (
    <TableScroll label="Alerts">
      <table className="table">
        <thead>
          <tr>
            <th>Severity</th>
            <th>What happened</th>
            <th>Rule</th>
            <th>Since</th>
            <th>State</th>
            <th>
              <span className="sr-only">Actions</span>
            </th>
          </tr>
        </thead>
        <tbody>
          {alerts.map((alert) => (
            <tr key={alert.id}>
              <td>
                <SeverityStatus severity={alert.severity} />
              </td>
              <td className="min-w-64">{alert.message}</td>
              <td>{ruleName(alert.rule_id)}</td>
              <td className="whitespace-nowrap"><Ago time={alert.created_at} /></td>
              <td className="whitespace-nowrap">
                {alert.status === "resolved" ? (
                  <>
                    Resolved <Ago time={alert.resolved_at ?? alert.created_at} />
                  </>
                ) : alert.status === "acknowledged" ? (
                  "Acknowledged"
                ) : (
                  "New"
                )}
              </td>
              <td className="number">
                {alert.status !== "resolved" && (
                  <span className="inline-flex gap-6">
                    {alert.status === "active" && (
                      <button type="button" className="row-action" disabled={acknowledge.isPending} onClick={() => acknowledge.mutate(alert.id)}>
                        Acknowledge
                      </button>
                    )}
                    <button type="button" className="row-action" disabled={resolve.isPending} onClick={() => resolve.mutate(alert.id)}>
                      Resolve
                    </button>
                  </span>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </TableScroll>
  )
}

export function Alerts() {
  const alerts = useAlerts()
  const rules = useRules()
  const [dialog, setDialog] = useState<{ kind: "edit"; rule?: AlertRule } | { kind: "delete"; rule: AlertRule } | null>(null)
  const removeResolved = useAction({
    run: api.removeAlerts,
    done: (_, ids: string[]) => `${plural(ids.length, "resolved alert")} removed`,
    refresh: REFRESH,
  })
  const toggle = useAction({
    run: (rule: AlertRule) => api.toggleRule(rule.id),
    done: (_, rule) => `${rule.name} is turned ${rule.enabled ? "off" : "on"}`,
    refresh: [["rules"]],
  })

  const open = alerts.data?.filter((alert) => alert.status !== "resolved") ?? []
  const resolved = alerts.data?.filter((alert) => alert.status === "resolved") ?? []

  return (
    <>
      <PageHeader
        title="Alerts"
        actions={
          <button type="button" className="button button-ink" onClick={() => setDialog({ kind: "edit" })}>
            Add rule
          </button>
        }
      >
        <p>Alerts appear here and in Prism’s log. Prism does not send them anywhere else.</p>
      </PageHeader>

      <Section title={open.length ? `Open (${count(open.length)})` : "Open"}>
        <Loaded query={alerts}>
          {() => (open.length ? <AlertTable alerts={open} rules={rules.data ?? []} /> : <p className="text-muted">Nothing needs your attention.</p>)}
        </Loaded>
      </Section>

      {resolved.length > 0 && (
        <Section
          title={`Resolved (${count(resolved.length)})`}
          actions={
            <button type="button" className="row-action" disabled={removeResolved.isPending} onClick={() => removeResolved.mutate(resolved.map((alert) => alert.id))}>
              Remove all resolved
            </button>
          }
        >
          <AlertTable alerts={resolved} rules={rules.data ?? []} />
        </Section>
      )}

      <Section title="Rules">
        <Loaded query={rules}>
          {(data) =>
            data.length ? (
              <TableScroll label="Rules">
                <table className="table">
                  <thead>
                    <tr>
                      <th>Rule</th>
                      <th>Severity</th>
                      <th>Alerts when</th>
                      <th>Again after</th>
                      <th>State</th>
                      <th>
                        <span className="sr-only">Actions</span>
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {data.map((rule) => (
                      <tr key={rule.id}>
                        <td className="min-w-40 font-semibold">{rule.name}</td>
                        <td>
                          <SeverityStatus severity={rule.severity} />
                        </td>
                        <td className="min-w-64">{describeCondition(rule.condition)}</td>
                        <td className="whitespace-nowrap">{duration(rule.cooldown_seconds)}</td>
                        <td>{rule.enabled ? <Status tone="good">On</Status> : <Status tone="off">Off</Status>}</td>
                        <td className="number">
                          <span className="inline-flex gap-6">
                            <button type="button" className="row-action" disabled={toggle.isPending} onClick={() => toggle.mutate(rule)}>
                              Turn {rule.enabled ? "off" : "on"}
                            </button>
                            <button type="button" className="row-action" onClick={() => setDialog({ kind: "edit", rule })}>
                              Edit
                            </button>
                            <button type="button" className="row-action" onClick={() => setDialog({ kind: "delete", rule })}>
                              Delete
                            </button>
                          </span>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </TableScroll>
            ) : (
              <p className="text-muted">No rules yet, so Prism never alerts. A good first one is “A provider is down”.</p>
            )
          }
        </Loaded>
      </Section>

      {dialog?.kind === "edit" && <RuleDialog rule={dialog.rule} onClose={() => setDialog(null)} />}
      {dialog?.kind === "delete" && <DeleteRule rule={dialog.rule} onClose={() => setDialog(null)} />}
    </>
  )
}
