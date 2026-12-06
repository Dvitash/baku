// Runs a code-mode script outside OpenCode, the way OpenCode code mode runs it:
// `tools.ba.<tool>(args)` resolves to the call's structuredContent and throws an
// Error whose message is the error text when the result has isError. The script
// body runs as an async function, so it may `return` its result.
//
//   node docs/examples/run-code-mode.mjs SCRIPT.js [ba mcp args...]
//
// BA (default "ba") names the binary; the result is printed as JSON on stdout.
import { spawn } from "node:child_process"
import { readFileSync } from "node:fs"
import { createInterface } from "node:readline"

const [script, ...mcpArgs] = process.argv.slice(2)
const server = spawn(process.env.BA ?? "ba", ["mcp", ...mcpArgs], { stdio: ["pipe", "pipe", "inherit"] })
const pending = new Map()
let nextId = 1
createInterface({ input: server.stdout }).on("line", (line) => {
  const message = JSON.parse(line)
  const waiter = pending.get(message.id)
  if (!waiter) return
  pending.delete(message.id)
  if (message.error) waiter.reject(new Error(message.error.message))
  else waiter.resolve(message.result)
})
const rpc = (method, params) =>
  new Promise((resolve, reject) => {
    const id = nextId++
    pending.set(id, { resolve, reject })
    server.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n")
  })

await rpc("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "run-code-mode", version: "1" } })
server.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n")
const ba = new Proxy({}, {
  get: (_, name) => async (args = {}) => {
    const result = await rpc("tools/call", { name, arguments: args })
    if (result.isError) throw new Error(result.content.map((block) => block.text ?? "").join("\n"))
    return result.structuredContent
  },
})
const body = readFileSync(script, "utf8")
const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor
let code = 0
try {
  console.log(JSON.stringify(await new AsyncFunction("tools", body)({ ba }), null, 2))
} catch (error) {
  console.error(error.message)
  code = 1
}
server.stdin.end()
server.kill()
process.exit(code)
