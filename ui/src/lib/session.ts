/** How this browser tab proves to Prism that it may use the admin API. */
export type Credential = { header: "X-Admin-Token" | "X-API-Key"; value: string }

const STORAGE_KEY = "prism-credential"

// Not localStorage: the token gives full control over Prism, so it is gone when the tab closes.
export function loadCredential(): Credential | null {
  try {
    const stored = JSON.parse(sessionStorage.getItem(STORAGE_KEY) ?? "null")
    return stored?.header && stored?.value ? stored : null
  } catch {
    return null
  }
}

export function saveCredential(credential: Credential | null) {
  if (credential) sessionStorage.setItem(STORAGE_KEY, JSON.stringify(credential))
  else sessionStorage.removeItem(STORAGE_KEY)
}

/**
 * The headers to try for something typed into the sign-in form. The admin token and API keys go
 * into different headers, and someone who signs in should not have to know which one they have.
 */
export function credentialsFor(input: string): Credential[] {
  const value = input.trim()
  // Anything else cannot be sent as a header, so it cannot be right either
  if (!/^[\x21-\x7e]+$/.test(value)) return []
  const token: Credential = { header: "X-Admin-Token", value }
  const key: Credential = { header: "X-API-Key", value }
  return value.startsWith("rpc_") ? [key, token] : [token, key]
}
