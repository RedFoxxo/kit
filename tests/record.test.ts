// Records what the TypeScript kit answers, for the Rust port to replay byte for byte.
// Run with KIT_RECORD=1: writes tests/golden/{tools,transcripts,sample-file}.json.
import { mkdtemp, readFile, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { Client } from '@modelcontextprotocol/sdk/client/index.js'
import { InMemoryTransport } from '@modelcontextprotocol/sdk/inMemory.js'
import { describe, it } from 'vitest'
import { Bridge, type PluginInfo } from '../src/bridge/bridge.js'
import { FileStore } from '../src/figma/store.js'
import type { FileResponse } from '../src/figma/types.js'
import { createServer } from '../src/server.js'
import { authLogin } from '../src/tools/auth.js'
import { allTools } from '../src/tools/index.js'
import { fakeHttp, sampleFile } from './fixture.js'

const GOLDEN = join(import.meta.dirname, 'golden')
const PORT = 47390

interface Step {
  call?: string
  args?: Record<string, unknown>
  routes?: Record<string, unknown>
}
interface Scenario {
  name: string
  file?: 'rich'
  routes?: Record<string, unknown>
  plugin?: { fileKey: string | null; fileName: string; protocol: number | null }
  files?: Record<string, string>
  steps: Step[]
}

/** The fake plugin's answers; the Rust replay keeps the same rules (src/replay.rs). */
export function pluginAnswer(info: Scenario['plugin'] & object, method: string, params: Record<string, unknown>): { result?: unknown; error?: string } {
  if (method === 'info') {
    return {
      result: {
        fileKey: info.fileKey,
        fileName: info.fileName,
        page: { id: '0:1', name: 'WebApp' },
        user: 'Ada',
        selection: 3,
        selected: [{ id: '2:5', type: 'FRAME', name: 'Card', width: 400, height: 300 }],
        pluginVersion: '0.1.0',
        ...(info.protocol === null ? {} : { protocol: info.protocol }),
      },
    }
  }
  if (method === 'variables') return { result: [{ name: 'Theme', modes: ['Light', 'Dark'], variables: [{ name: 'brand', type: 'COLOR', values: ['#73FB9F', '#31D8F5'] }] }] }
  if (method === 'props') return { result: { changed: [{ id: '2:3', type: 'TEXT', name: 'Società' }], errors: ['9:9: no node 9:9'] } }
  if (method === 'create') return { result: { changed: [{ id: '5:1', type: 'FRAME', name: 'Card', depth: 0 }, { id: '5:2', type: 'TEXT', name: 'Title', depth: 1 }], errors: [] } }
  if (method === 'delete') {
    const ids = params.ids as string[]
    return ids.includes('9:9') ? { result: { changed: [], errors: ['9:9: no node 9:9'] } } : { result: { changed: ids.map((id) => ({ id, type: 'TEXT', name: 'Gone' })), errors: [] } }
  }
  if (method === 'render') return params.id === '7:7' ? { error: 'no node 7:7' } : { result: { data: Buffer.from('LIVE').toString('base64'), width: 400, height: 300, name: ' Card ' } }
  if (method === 'exec') {
    if (params.code === 'return boom') return { error: 'boom is not defined' }
    if (params.code === 'return {ok: 1}') return { result: { value: { ok: 1, list: [1.5, 'two', null] } } }
    if (params.code === "return 'big'") return { result: { value: 'x'.repeat(25_000) } }
    if (params.code === 'return') return { result: {} }
    return { result: { value: 1 } }
  }
  return { error: `unknown method "${method}"` }
}

async function fileFixture(scenario: Scenario): Promise<FileResponse> {
  return scenario.file === 'rich' ? JSON.parse(await readFile(join(GOLDEN, 'rich-file.json'), 'utf8')) : sampleFile()
}

/** `{ "$error": msg }` fails with status 500, `{ "$file": "v2" }` is the sample file at that version, `null` removes the route. */
function applyRoutes(routes: Record<string, unknown>, changes: Record<string, unknown>): void {
  for (const [path, value] of Object.entries(changes)) {
    if (value === null) delete routes[path]
    else if (typeof value === 'object' && '$error' in value) routes[path] = new Error(String(value.$error))
    else if (typeof value === 'object' && '$file' in value) routes[path] = sampleFile(String(value.$file))
    else routes[path] = value
  }
}

const swap = (value: unknown, from: string, to: string): unknown => JSON.parse(JSON.stringify(value).split(from).join(to))

async function run(scenario: Scenario) {
  const file = await fileFixture(scenario)
  const key = 'Uf0Jb2M1xIqob6m37jDSrH'
  const routes: Record<string, unknown> = { [`/v1/files/${key}/meta`]: { file: { name: file.name, version: file.version } }, [`/v1/files/${key}`]: file }
  applyRoutes(routes, scenario.routes ?? {})
  const http = fakeHttp(routes)
  const dir = await mkdtemp(join(tmpdir(), 'kit-rec-'))
  for (const [name, b64] of Object.entries(scenario.files ?? {})) await writeFile(join(dir, name), Buffer.from(b64, 'base64'))

  const bridge = new Bridge('test-bridge-key')
  let ws: WebSocket | undefined
  let requests: { method: string; params: unknown }[] = []
  if (scenario.plugin) {
    await bridge.start([PORT])
    const plugin = scenario.plugin
    ws = new WebSocket(`ws://localhost:${PORT}/?key=test-bridge-key`)
    ws.onmessage = (event) => {
      const { id, method, params } = JSON.parse(String(event.data))
      if (method !== 'info') requests.push({ method, params })
      ws!.send(JSON.stringify({ id, ...pluginAnswer(plugin, method, params) }))
    }
    const opened = Promise.withResolvers<void>()
    ws.onopen = () => opened.resolve()
    await opened.promise
    // The bridge accepted the socket before answering the handshake; ask for `info` once so it is known before the first call.
    const connection = [...bridge.connections][0]!
    connection.info = await connection.request<PluginInfo>('info')
  }

  const [serverSide, clientSide] = InMemoryTransport.createLinkedPair()
  const client = new Client({ name: 'record', version: '0' })
  await Promise.all([createServer({ http, files: new FileStore(http, join(dir, 'cache')), bridge }).connect(serverSide), client.connect(clientSide)])

  const steps: unknown[] = []
  for (const step of scenario.steps) {
    if (step.routes) {
      applyRoutes(routes, step.routes)
      steps.push({ routes: step.routes })
      continue
    }
    http.calls.length = 0
    requests = []
    const args = swap(step.args, '$DIR', dir) as Record<string, unknown>
    const result = await client.callTool({ name: step.call!, arguments: args })
    steps.push(
      swap(
        {
          call: step.call,
          args: step.args,
          result: { content: result.content, ...(result.isError ? { isError: true } : {}) },
          http: [...http.calls],
          plugin: requests,
        },
        dir,
        '$DIR',
      ),
    )
  }
  await client.close()
  ws?.close()
  await bridge.stop()
  return { ...scenario, steps }
}

describe.runIf(process.env.KIT_RECORD === '1')('record', () => {
  it('writes the goldens', async () => {
    const scenarios = JSON.parse(await readFile(join(GOLDEN, 'scenarios.json'), 'utf8')) as Scenario[]
    const recorded = []
    for (const s of scenarios) recorded.push(await run(s))
    await writeFile(join(GOLDEN, 'transcripts.json'), `${JSON.stringify(recorded, null, 2)}\n`)
    await writeFile(join(GOLDEN, 'sample-file.json'), `${JSON.stringify(sampleFile(), null, 2)}\n`)

    const tools = [...allTools(), authLogin]
    const [serverSide, clientSide] = InMemoryTransport.createLinkedPair()
    const client = new Client({ name: 'record', version: '0' })
    const http = fakeHttp({})
    await Promise.all([createServer({ http, files: new FileStore(http, tmpdir()), bridge: new Bridge('k') }, tools).connect(serverSide), client.connect(clientSide)])
    await writeFile(join(GOLDEN, 'tools.json'), `${JSON.stringify((await client.listTools()).tools, null, 2)}\n`)
    await client.close()
  }, 60_000)
})
