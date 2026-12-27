import { useEffect, useId, useRef, useState, type FormEvent, type ReactNode } from "react"

type Props = {
  title: string
  children: ReactNode
  /** The label of the button that does it. */
  action: string
  tone?: "ink" | "danger"
  /** Closes the dialog if it succeeds, and shows the message of the error if it throws. */
  onSubmit: (form: FormData) => Promise<unknown>
  onClose: () => void
}

/** Exists only while it is open: render it conditionally. */
export function Dialog({ title, children, action, tone = "ink", onSubmit, onClose }: Props) {
  const ref = useRef<HTMLDialogElement>(null)
  const titleId = useId()
  const [error, setError] = useState<string | null>(null)
  const [isBusy, setBusy] = useState(false)

  useEffect(() => {
    const dialog = ref.current
    const opener = document.activeElement
    dialog?.showModal()
    return () => {
      dialog?.close()
      if (opener instanceof HTMLElement) opener.focus()
    }
  }, [])

  const submit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault()
    setBusy(true)
    setError(null)
    try {
      await onSubmit(new FormData(event.currentTarget))
      onClose()
    } catch (reason) {
      setError((reason as Error).message)
      setBusy(false)
    }
  }

  return (
    <dialog
      ref={ref}
      aria-labelledby={titleId}
      onCancel={(event) => {
        event.preventDefault()
        onClose()
      }}
    >
      <form onSubmit={submit} className="grid gap-6 p-6 sm:p-8">
        <h2 id={titleId} className="subheading text-2xl">
          {title}
        </h2>
        {children}
        {error && (
          <p role="alert" className="font-medium text-bad">
            {error}
          </p>
        )}
        <div className="flex flex-wrap justify-end gap-3">
          <button type="button" className="button" onClick={onClose}>
            Cancel
          </button>
          <button type="submit" className={`button ${tone === "danger" ? "button-danger" : "button-ink"}`} disabled={isBusy}>
            {action}
          </button>
        </div>
      </form>
    </dialog>
  )
}
