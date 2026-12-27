import { readFileSync } from "node:fs"
import { expect, test } from "vitest"
import { methodChoices, METHODS } from "./methods"

test("offers all methods that Prism supports", () => {
  const source = readFileSync(`${import.meta.dirname}/../../../crates/prism-core/src/types.rs`, "utf8")
  const list = source.match(/ALLOWED_METHODS: &\[&str\] = &\[(.*?)\];/s)![1]
  const supported = [...list.matchAll(/"(\w+)"/g)].map(([, method]) => method)
  expect([...METHODS].sort()).toEqual(supported.sort())
})

test("offers methods of the key that are not in the list", () => {
  const choices = methodChoices(["eth_call", "eth_newMethod"])
  expect(choices).toContain("eth_newMethod")
  expect(choices.filter((method) => method === "eth_call")).toHaveLength(1)
})
