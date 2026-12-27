import { useSyncExternalStore } from "react"
import { api, ApiError, setSignedOutHandler } from "@/lib/api"
import { queryClient } from "@/lib/queries"
import { credentialsFor, loadCredential, saveCredential } from "@/lib/session"

export type Access =
  | { state: "checking" }
  | { state: "unreachable"; message: string }
  | { state: "signed-out"; wasSignedIn: boolean }
  | { state: "signed-in" }
  /** Prism has neither an admin token nor API keys, so everyone gets in. */
  | { state: "open" }

let access: Access = { state: "checking" }
const listeners = new Set<() => void>()

function setAccess(next: Access) {
  access = next
  listeners.forEach((listener) => listener())
}

const subscribe = (listener: () => void) => {
  listeners.add(listener)
  return () => listeners.delete(listener)
}

export const useAccess = () => useSyncExternalStore(subscribe, () => access)

export async function checkAccess() {
  setAccess({ state: "checking" })
  const credential = loadCredential()
  try {
    await api.status(credential)
    setAccess({ state: credential ? "signed-in" : "open" })
  } catch (error) {
    if (error instanceof ApiError && [401, 403].includes(error.status)) {
      saveCredential(null)
      setAccess({ state: "signed-out", wasSignedIn: credential !== null })
    } else {
      setAccess({ state: "unreachable", message: (error as Error).message })
    }
  }
}

/** Throws an error whose message can be shown if Prism does not accept `input`. */
export async function signIn(input: string) {
  let failure = new ApiError("Prism did not accept this token or key.", 401)
  for (const credential of credentialsFor(input)) {
    try {
      await api.status(credential)
      saveCredential(credential)
      setAccess({ state: "signed-in" })
      return
    } catch (error) {
      if (!(error instanceof ApiError)) throw error
      // "Not allowed" says more than "unknown", which the other header may answer afterwards
      if (error.status !== 401) failure = error
      if (error.status === 0) break
    }
  }
  throw failure
}

export function signOut(wasSignedIn = false) {
  saveCredential(null)
  queryClient.clear()
  setAccess({ state: "signed-out", wasSignedIn })
}

setSignedOutHandler(() => signOut(true))
