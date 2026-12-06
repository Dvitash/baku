// Runs a code-mode script outside OpenCode, the way OpenCode code mode runs it. The script
// body runs as an async function, so it may `return` its result; the result is printed as
// JSON on stdout.
//
//   node run-code-mode.mjs SCRIPT.js [ba mcp args...]   tools.ba.<tool>(args) over ba mcp stdio
//   node run-code-mode.mjs --shell SCRIPT.js            tools.shell({command}) only
//
// tools.ba.<tool>(args) resolves to the call's structuredContent and throws an Error whose
// message is the error text when the result has isError. tools.shell runs the command with
// bash and resolves to {exitCode, output} (stdout and stderr combined); output over 50 KB
// keeps its last 50 KB and adds outputPath, a file with all of it, like OpenCode's shell
// tool. BA (default "ba") names the binary for ba mcp.
import { spawn, spawnSync } from "node:child_process"
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { createInterface } from "node:readline"

const args = process.argv.slice(2)
const shellOnly = args[0] === "--shell"
const [script, ...mcpArgs] = shellOnly ? args.slice(1) : args
const LIMIT = 50 * 1024
const shell = async ({ command, workdir }) => {
  const run = spawnSync("bash", ["-c", "exec 2>&1\n" + command], { cwd: workdir, encoding: "utf8", maxBuffer: 1 << 30 })
  if (Buffer.byteLength(run.stdout) <= LIMIT) return { exitCode: run.status, output: run.stdout }
  const outputPath = join(mkdtempSync(join(tmpdir(), "run-code-mode-")), "output.txt")
  writeFileSync(outputPath, run.stdout)
  return { exitCode: run.status, output: Buffer.from(run.stdout).subarray(-LIMIT).toString(), outputPath }
}

let server = null
let ba = null
if (!shellOnly) {
  server = spawn(process.env.BA ?? "ba", ["mcp", ...mcpArgs], { stdio: ["pipe", "pipe", "inherit"] })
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
  ba = new Proxy({}, {
    get: (_, name) => async (args = {}) => {
      const result = await rpc("tools/call", { name, arguments: args })
      if (result.isError) throw new Error(result.content.map((block) => block.text ?? "").join("\n"))
      return result.structuredContent
    },
  })
}
const body = readFileSync(script, "utf8")
const AsyncFunction = Object.getPrototypeOf(async () => {}).constructor
let code = 0
try {
  console.log(JSON.stringify(await new AsyncFunction("tools", body)(shellOnly ? { shell } : { ba, shell }), null, 2))
} catch (error) {
  console.error(error.message)
  code = 1
}
if (server) {
  server.stdin.end()
  server.kill()
}
process.exit(code)
