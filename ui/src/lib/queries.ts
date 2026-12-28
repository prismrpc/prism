import { keepPreviousData, QueryClient, useMutation, useQuery, useQueryClient, type QueryKey } from "@tanstack/react-query"
import { useSearchParams } from "react-router"
import { api, ApiError } from "@/lib/api"
import { unsavedWarning } from "@/lib/providers"
import { notify } from "@/lib/toasts"
import type { TimeRange } from "@/lib/types"

export const queryClient = new QueryClient({
  defaultOptions: {
    // Prism can be on this machine or in this network, so it does not matter if the browser is
    // offline. By default, everything would wait without a message, and an action that someone has
    // cancelled in the meantime would still be sent later
    mutations: { networkMode: "always" },
    queries: {
      networkMode: "always",
      staleTime: 5_000,
      // An answer such as "not found" stays the same if Prism is asked again
      retry: (failures, error) => failures < 1 && !(error instanceof ApiError && error.status > 0),
      // Changing the time range or a filter keeps the old content until the new one is there
      placeholderData: keepPreviousData,
    },
  },
})

const LIVE = 10_000
const HISTORY = 30_000

export const useStatus = () => useQuery({ queryKey: ["status"], queryFn: () => api.status(), refetchInterval: LIVE })
export const useKpis = () => useQuery({ queryKey: ["kpis"], queryFn: api.kpis, refetchInterval: LIVE })
export const useProviders = () => useQuery({ queryKey: ["providers"], queryFn: api.providers, refetchInterval: LIVE })
export const useAlerts = () => useQuery({ queryKey: ["alerts"], queryFn: api.alerts, refetchInterval: LIVE })
export const useRules = () => useQuery({ queryKey: ["rules"], queryFn: api.rules })

export function useHistory<R>(name: string, fetcher: (range: TimeRange) => Promise<R>, range: TimeRange, enabled = true) {
  return useQuery({ queryKey: ["history", name, range], queryFn: () => fetcher(range), refetchInterval: HISTORY, enabled })
}

const isTimeRange = (value: string | null): value is TimeRange => value === "1h" || value === "24h" || value === "7d"

/** The time range is part of the address, so a link shows what its sender saw. */
export function useTimeRange() {
  const [params, setParams] = useSearchParams()
  const value = params.get("range")
  const range: TimeRange = isTimeRange(value) ? value : "1h"
  const setRange = (next: TimeRange) => setParams({ range: next }, { replace: true })
  return [range, setRange] as const
}

type Action<V, R> = {
  run: (variables: V) => Promise<R>
  /** The message after it worked. */
  done?: string | ((result: R, variables: V) => string)
  /** What has to be loaded again. */
  refresh: QueryKey[]
  /** The caller shows errors itself, for example in a dialog. */
  quiet?: boolean
}

export function useAction<V = void, R = unknown>({ run, done, refresh, quiet }: Action<V, R>) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: run,
    onSuccess: async (result, variables) => {
      if (done) notify(typeof done === "string" ? done : done(result, variables))
      const warning = unsavedWarning(result)
      if (warning) notify(warning, "error")
      await Promise.all(refresh.map((queryKey) => client.invalidateQueries({ queryKey })))
    },
    onError: (error) => {
      if (!quiet) notify(error.message, "error")
    },
  })
}
