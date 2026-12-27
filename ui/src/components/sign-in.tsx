import { useEffect, useState, type FormEvent } from "react"
import { PrismMark } from "@/components/prism-mark"
import { checkAccess, signIn, type Access } from "@/lib/auth"
import { SPECTRUM } from "@/lib/spectrum"

export function SignIn({ access }: { access: Exclude<Access, { state: "signed-in" } | { state: "open" }> }) {
  const [error, setError] = useState<string | null>(null)
  const [isBusy, setBusy] = useState(false)

  useEffect(() => {
    document.title = "Prism console"
    if (access.state !== "unreachable") return
    const timer = setTimeout(checkAccess, 5_000)
    return () => clearTimeout(timer)
  }, [access])

  const submit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      await signIn(String(new FormData(event.currentTarget).get("credential")))
    } catch (reason) {
      setError((reason as Error).message)
      setBusy(false)
    }
  }

  if (access.state === "checking") return null

  return (
    <main className="grid min-h-dvh lg:grid-cols-[2fr_3fr]">
      <div aria-hidden="true" className="h-24 lg:h-auto" style={{ backgroundImage: SPECTRUM }} />
      <div className="grid w-full max-w-lg content-start gap-8 px-gutter py-12 lg:content-center lg:pl-16">
        <h1 className="heading flex items-center gap-3">
          <PrismMark className="size-10" />
          Prism console
        </h1>
        {access.state === "unreachable" ? (
          <div role="alert" className="grid gap-3">
            <p className="font-semibold">{access.message}</p>
            <p className="text-muted">
              Check that Prism is running and that its config file contains <span className="code">enabled = true</span> under{" "}
              <span className="code">[admin]</span>. This page tries again every few seconds.
            </p>
          </div>
        ) : (
          <form onSubmit={submit} className="grid gap-5">
            {access.wasSignedIn && !error && <p>Prism no longer accepts what you signed in with. Sign in again.</p>}
            <div className="grid gap-1.5">
              <label htmlFor="credential" className="font-semibold">
                Admin token or API key
              </label>
              <input
                id="credential"
                name="credential"
                type="password"
                autoComplete="current-password"
                autoFocus
                required
                aria-invalid={error !== null}
                aria-describedby="credential-hint"
                className="input"
              />
              {error && (
                <p role="alert" className="font-medium text-bad">
                  {error}
                </p>
              )}
              <p id="credential-hint" className="text-sm text-muted">
                The token is <span className="code">admin_token</span> in Prism’s config file. An API key needs the scope admin or full. You
                stay signed in until you close this tab.
              </p>
            </div>
            <button type="submit" className="button button-ink justify-self-start" disabled={isBusy}>
              Sign in
            </button>
          </form>
        )}
      </div>
    </main>
  )
}
