import { beforeEach, expect, test, vi } from "vitest"
import { api } from "@/lib/api"
import { signIn } from "@/lib/auth"
import { credentialsFor, loadCredential, saveCredential } from "@/lib/session"

const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } })

/** Prism with the admin token "secret", the admin key "rpc_admin" and "rpc_app", a key for apps. */
const prism = vi.fn(async (_url: string, init?: RequestInit) => {
  const headers = new Headers(init?.headers)
  if (headers.get("X-Admin-Token") === "secret" || headers.get("X-API-Key") === "rpc_admin") return json({ version: "v0.1.1" })
  return new Response("", { status: headers.get("X-API-Key") === "rpc_app" ? 403 : 401 })
})

beforeEach(() => {
  const stored = new Map<string, string>()
  vi.stubGlobal("sessionStorage", {
    getItem: (key: string) => stored.get(key) ?? null,
    setItem: (key: string, value: string) => stored.set(key, value),
    removeItem: (key: string) => stored.delete(key),
  })
  prism.mockClear()
  vi.stubGlobal("fetch", prism)
})

test("the header that fits better is tried first", () => {
  expect(credentialsFor(" rpc_abc \n").map(({ header }) => header)).toEqual(["X-API-Key", "X-Admin-Token"])
  expect(credentialsFor("secret").map(({ header }) => header)).toEqual(["X-Admin-Token", "X-API-Key"])
  expect(credentialsFor("two words")).toEqual([])
  expect(credentialsFor("schlüssel")).toEqual([])
})

test("both the admin token and an admin key sign in", async () => {
  await signIn("secret")
  expect(loadCredential()).toEqual({ header: "X-Admin-Token", value: "secret" })
  await signIn("rpc_admin")
  expect(loadCredential()).toEqual({ header: "X-API-Key", value: "rpc_admin" })
})

test("a rejected sign-in says why and stores nothing", async () => {
  await expect(signIn("wrong")).rejects.toThrow("Prism did not accept this token or key.")
  await expect(signIn("rpc_app")).rejects.toThrow("It needs the scope admin or full.")
  expect(loadCredential()).toBeNull()
})

test("a credential that stops working is forgotten", async () => {
  saveCredential({ header: "X-Admin-Token", value: "old" })
  await expect(api.providers()).rejects.toThrow()
  expect(loadCredential()).toBeNull()
})

test("errors say what is wrong, in the words of Prism if it has any", async () => {
  const answer = (response: Response) => prism.mockResolvedValueOnce(response)
  answer(new Response("An upstream with the name 'a' already exists", { status: 409 }))
  await expect(api.providers()).rejects.toThrow("already exists")
  answer(new Response("<html>Bad Gateway</html>", { status: 502 }))
  await expect(api.providers()).rejects.toMatchObject({ status: 0, message: "Prism is not answering." })
  answer(new Response("<html></html>", { headers: { "Content-Type": "text/html" } }))
  await expect(api.providers()).rejects.toThrow("/admin is forwarded")
  prism.mockRejectedValueOnce(new TypeError("Failed to fetch"))
  await expect(api.providers()).rejects.toMatchObject({ status: 0 })
})
