import { randomBytes, randomUUID } from 'node:crypto'
import { mkdir, open, readFile, rename, unlink, writeFile } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { resumedConversation } from './agent-hooks.ts'
import { AgentDirectory } from './agents.ts'
import { Devices, pairingLink, type DeviceKind } from './devices.ts'
import { durableChatMethods } from './durable/chat-relay.ts'
import { ChatServer } from './durable/chat-server.ts'
import { durableSocket } from './durable/paths.ts'
import { DurableUpgrades } from './durable/upgrades.ts'
import { loadOrCreateKeypair } from './e2ee.ts'
import { BriefEvaluations } from './brief/evals.ts'
import { BriefService } from './brief/service.ts'
import { briefSources } from './brief/sources.ts'
import { briefModels, writeBrief } from './brief/writer.ts'
import { Catalog } from './catalog.ts'
import { clientEventMethods } from './client-events.ts'
import { CommandQueue, HostCommands } from './exec.ts'
import { Group } from './group.ts'
import { readiness } from './readiness.ts'
import { addressedHandlers, groupAdminHandlers, groupHandlers } from './group-methods.ts'
import { createHandlers, createSessionStreams } from './methods.ts'
import { MOBILE_METHODS } from './mobile-methods.ts'
import { mobileTerminalMethods } from './mobile-terminal.ts'
import { terminalMultiplex } from './multiplex.ts'
import { rexHandlers, RexSync } from './rex.ts'
import { orderHandlers, SessionOrder } from './session-order.ts'
import { PhonePage } from './phone-page.ts'
import { TerminalSizes } from './terminal-sizes.ts'
import { nativeChatMethods } from './native-chat/methods.ts'
import { phonePairingHandlers } from './phone-pairing.ts'
import { desktopPairingHandlers } from './desktop-pairing.ts'
import { hostDataHandlers } from './host-data.ts'
import { ConversationIndex } from './conversations.ts'
import { restartSession, SessionHistory } from './history.ts'
import { loginEnvironment, resolveExecutable } from './login-environment.ts'
import { Projects } from './projects.ts'
import { BootRecord, restoreSessions } from './restore.ts'
import { RpcError, UnixRpcServer, type Handlers } from './rpc-server.ts'
import { sandboxHandlers } from './sandbox/methods.ts'
import { Sandboxes } from './sandbox/sandboxes.ts'
import { sandboxService } from './sandbox/serve.ts'
import { SessionStore } from './session-store.ts'
import { PullRequestWatch } from './pull-requests/watch.ts'
import { fetchAgyUsage } from './usage/agy.ts'
import { fetchClaudeUsage } from './usage/claude.ts'
import { fetchCodexUsage } from './usage/codex.ts'
import { UsageService, type UsageRefresh } from './usage/service.ts'
import { WakeDirectory } from './wakes.ts'
import { NotificationQueue } from './notifications.ts'
import { ConnectionSubscriptions } from './subscriptions.ts'
import { WebSocketRpcServer } from './websocket-server.ts'
import { sourceDigest } from './version.ts'

/** Orc's version, and which build of its runtime: hosts in a group running the same Orc report the same version. */
const VERSION = `0.1.0+${await sourceDigest(import.meta.dirname)}`
// Orca's port: paired phones keep the endpoint they were given.
const DEFAULT_PORT = 6768
const here = dirname(fileURLToPath(import.meta.url))

const { values } = parseArgs({
  options: {
    profile: { type: 'string' },
    holder: { type: 'string', default: resolve(here, '../../holder/.build/release/orc-holder') },
    // `orc` for Linux on this Mac's architecture, which sandbox machines run.
    'guest-orc': { type: 'string', default: resolve(here, `../../../cli/target/${process.arch === 'arm64' ? 'aarch64' : 'x86_64'}-unknown-linux-musl/release/orc`) },
    json: { type: 'boolean', default: false },
    port: { type: 'string' },
    'checkpoint-quiet-ms': { type: 'string' },
    'checkpoint-max-ms': { type: 'string' },
    'checkpoint-max-bytes': { type: 'string' },
    // Orc's page for the Orca phone app, built by scripts/build-phone.mjs.
    'phone-page': { type: 'string', default: resolve(here, '../build/phone') }
  }
})
const policy = {
  ...(values['checkpoint-quiet-ms'] ? { quietMs: Number(values['checkpoint-quiet-ms']) } : {}),
  ...(values['checkpoint-max-ms'] ? { maxDelayMs: Number(values['checkpoint-max-ms']) } : {}),
  ...(values['checkpoint-max-bytes'] ? { maxUntrimmedBytes: Number(values['checkpoint-max-bytes']) } : {})
}
if (!values.profile) {
  process.stderr.write('usage: node src/main.ts --profile DIR [--holder PATH] [--port PORT] [--json]\n')
  process.exit(2)
}
const profile = resolve(values.profile)
const started = performance.now()
await mkdir(profile, { recursive: true, mode: 0o700 })
await acquireLock(join(profile, 'frontend.lock'))
const bootRecord = await BootRecord.load(profile)

const runtimeId = randomUUID()
const authToken = randomBytes(32).toString('hex')
const store = new SessionStore({ profile, holderSource: resolve(values.holder!), policy })
const projects = new Projects(profile)
await projects.load()
const devices = new Devices(profile)
await devices.load()
const keypair = await loadOrCreateKeypair(profile)
const log = (line: string) => process.stderr.write(`orc-frontend: ${line}\n`)
// Machines for sandboxed agents, one per session.
const sandboxes = new Sandboxes({ profile, store, log, guestOrc: resolve(values['guest-orc']!) })
const agents = new AgentDirectory(store, projects, profile, sandboxes)
const wakes = new WakeDirectory(store, agents, profile, sandboxes)
const history = new SessionHistory({ store, agents, projects }, new ConversationIndex(profile))
const discovered = await store.discover()
// Durable agents left on older code by an update restart on this frontend's code.
new DurableUpgrades(store, agents, async (session) => { await restartSession({ store, agents, projects }, session) },
  (line) => process.stderr.write(`orc-frontend: ${line}\n`))
// Agents' pull requests, which their briefs' model links to them, watched on GitHub for what the agents must fix.
const pullRequests = new PullRequestWatch({
  profile,
  agents: () => store.list().filter((session) => agents.isAgent(session)).map((session) => ({ name: session.meta.name, dir: session.dir, parent: session.meta.parent })),
  status: (name) => {
    const session = store.get(name)
    const monitor = session && agents.monitor(session)
    if (!monitor) return null
    const status = agents.status(name)
    return { state: String(status.state), since: Number(status.since), queued: Number(status.queued), delivering: status.delivering === true }
  },
  send: (name, text) => agents.send(name, text, { from: 'orc', whenIdle: true })
})
await pullRequests.start()
// Status briefs of agent sessions, written by the model chosen in Orc's Settings from the agents' transcripts.
const briefs = new BriefService({ profile, sessions: briefSources(store, agents), write: (request) => writeBrief(request), pullRequests })
agents.on('change', (session) => briefs.observe(session.meta.name))
await briefs.start()
// Evals of a status model, run when one is chosen, so Orc can warn when it cannot write statuses well.
const evaluations = new BriefEvaluations({ profile, write: (request) => writeBrief(request) })
const catalog = new Catalog(store, projects, agents, runtimeId)
const subscriptions = new ConnectionSubscriptions()
const sizes = new TerminalSizes(log)
const notifications = new NotificationQueue()
// The owner's order of the sessions, which Orc.app's sidebar and Rex's tabs show.
const order = new SessionOrder(profile)
await order.load()
// The Rex server `orc rex start` linked, kept in sync with these sessions.
const rex = new RexSync({ profile, store, catalog, order, log })
await rex.load()
const phonePage = await PhonePage.load(values['phone-page']!, VERSION)
const runtime = { runtimeId, version: VERSION, store, order, projects, agents, wakes, notifications, pullRequests, sizes, history, catalog, subscriptions, rex, phonePage }
// A phone asks for a durable agent's chat by the conversation its tab reports (see catalog.ts).
const nativeChat = nativeChatMethods(subscriptions, (sessionId, transcriptPath) => {
  for (const session of store.list()) {
    if (session.meta.agent !== 'durable') continue
    const conversation = resumedConversation('durable', session.meta.argv)
    if (conversation.transcriptPath && (conversation.transcriptPath === transcriptPath || conversation.id === sessionId)) return durableSocket(conversation.transcriptPath)
  }
  return null
})
// The agents' subscription usage, for the app's sidebar. It reads the agents' own sign-ins, so only the owner's devices ask.
const usage = new UsageService({
  claude: async () => fetchClaudeUsage(await loginEnvironment()),
  codex: async () => {
    const env = await loginEnvironment()
    return fetchCodexUsage(env, resolveExecutable('codex', env))
  },
  agy: async () => {
    const env = await loginEnvironment()
    return fetchAgyUsage(env, resolveExecutable('agy', env))
  }
})
// Commands run here for `orc exec`, and the owner's say over what other hosts of the group start here.
const hostCommands = new HostCommands({
  profile, log,
  name: () => group.name,
  hosts: () => group.others(),
  projects: () => projects.list(),
  // Shown here and on the other hosts, since a host without a desktop has nobody to show it to.
  ask: (text) => {
    const { notification } = notifications.post(null, text)
    group.share({ session: null, message: notification.message, at: notification.at })
  }
})
await hostCommands.load()
// Briefs, pull requests, usage and the host's files are for the owner: served on the local socket and to runtime-scope
// devices. Phones get only what `mobileHandlers` lists.
const ownerHandlers: Handlers = {
  'exec.start': (params, context) => hostCommands.start(params, context),
  'exec.write': (params) => hostCommands.write(params),
  'exec.read': (params) => hostCommands.read(params),
  'exec.settings': () => hostCommands.settings(),
  'exec.configure': (params, context) => hostCommands.configure(params, context),
  'exec.approve': (params, context) => hostCommands.approve(params, context),
  'host.readiness': async () => ({ host: group.name, items: await readiness(await loginEnvironment()) }),
  ...hostDataHandlers({ store, catalog, projects }),
  ...orderHandlers(order),
  'brief.list': () => ({ briefs: briefs.list() }),
  'brief.refresh': async (params) => briefs.refresh(String(params.name ?? ''), { wait: params.wait === true }),
  'brief.dismiss': async (params) => briefs.dismiss(String(params.name ?? ''), String(params.question ?? '')),
  'brief.settings': async () => {
    const { model } = briefs.settings
    return { model, models: await briefModels(), ...(model ? await evaluations.status(model) : { evaluation: null, evaluating: false }) }
  },
  'brief.configure': async (params) => {
    const model = typeof params.model === 'string' && params.model ? params.model : null
    if (model && !(await briefModels()).some((candidate) => candidate.model === model)) throw new RpcError('invalid_argument', `${model} is not one of Pi's models`)
    const previous = briefs.settings.model
    await briefs.configure(model)
    // A newly chosen model is evaluated; Settings shows the outcome.
    if (model && model !== previous) void evaluations.run(model).catch(() => {})
    return { model, ...(model ? await evaluations.status(model) : { evaluation: null, evaluating: false }) }
  },
  'brief.evaluate': async (params) => {
    const model = typeof params.model === 'string' && params.model ? params.model : briefs.settings.model
    if (!model) throw new RpcError('invalid_argument', 'No status model is chosen. Choose one in Orc’s Settings, or name one.')
    if (!(await briefModels()).some((candidate) => candidate.model === model)) throw new RpcError('invalid_argument', `${model} is not one of Pi's models`)
    if (params.wait === true) return { model, evaluation: await evaluations.run(model), evaluating: false }
    void evaluations.run(model).catch(() => {})
    return { model, ...(await evaluations.status(model)) }
  },
  'pr.list': async (params) => ({ agents: await pullRequests.list(typeof params.name === 'string' ? params.name : undefined) }),
  'pr.watch': async (params) => ({ message: await rpcError(() => pullRequests.watch(String(params.name ?? ''), String(params.url ?? ''))) }),
  'pr.unwatch': async (params) => ({ removed: await rpcError(() => pullRequests.unwatch(String(params.name ?? ''), String(params.url ?? ''))) }),
  'pr.resolve': async (params) => {
    if (params.choice !== 'ignore' && params.choice !== 'keep') throw new RpcError('invalid_argument', 'choice must be ignore or keep')
    await rpcError(() => pullRequests.resolve(String(params.name ?? ''), String(params.url ?? ''), String(params.check ?? ''), params.choice as 'ignore' | 'keep'))
    return {}
  },
  'pr.settings': () => pullRequests.settings,
  'pr.configure': async (params) => {
    if (!Array.isArray(params.ignoredChecks)) throw new RpcError('invalid_argument', 'ignoredChecks must be a list of check names')
    await pullRequests.configure(params.ignoredChecks.map(String))
    return pullRequests.settings
  },
  'usage.read': async (params) => {
    const refresh: UsageRefresh = params.refresh === 'force' || params.refresh === 'none' ? params.refresh : 'stale'
    return { providers: await usage.read(refresh) }
  }
}
// Created before the group, which relays phones' subscriptions to other hosts' terminals once it is.
const mobileTerminal = mobileTerminalMethods(store, subscriptions, sizes, () => group.terminalRoutes)
const clientEvents = clientEventMethods(catalog, subscriptions)
// A durable agent session's worker socket, which chat views reach through the chat server or the WebSocket.
const durableSocketOf = (name: string) => {
  const session = store.get(name)
  const storage = session?.meta.agent === 'durable' ? resumedConversation('durable', session.meta.argv).transcriptPath : undefined
  return storage ? durableSocket(storage) : null
}
const durableChat = durableChatMethods(durableSocketOf, subscriptions)
const rawHandlers = { ...createHandlers(runtime), ...mobileTerminal.handlers, ...clientEvents.handlers, ...phonePage.handlers(), ...durableChat.handlers }
rawHandlers['terminal.create'] = hostCommands.governed('terminal.create', rawHandlers['terminal.create'],
  (params) => `a session${params.name ? ` ${params.name}` : ''}${typeof params.command === 'string' && params.command ? ` running ${params.command}` : ''}`)
rawHandlers['agent.spawn'] = hostCommands.governed('agent.spawn', rawHandlers['agent.spawn'],
  (params) => `a ${params.agent ?? ''} agent${params.name ? ` ${params.name}` : ''}`)
// A sandboxed agent's `orc` reaches a few of these, always as itself.
sandboxes.serve(sandboxService({ store, projects, sandboxes, handlers: { ...rawHandlers, ...ownerHandlers }, profile, log }))
// The runtimes this one shares sessions with (see group.ts): requests about another host's sessions go there.
const groupContext = { connectionId: 'group', scope: 'local' as const, onClose: () => {} }
const local = async (method: string, params: Record<string, any>, origin?: string): Promise<any> => {
  const handler = rawHandlers[method] ?? ownerHandlers[method]
  if (!handler) throw new RpcError('method_not_found', `Unknown method: ${method}`)
  return handler(params, origin ? { ...groupContext, origin } : groupContext)
}
// Each session's visible rows, which the group shows while this host is away. Taken at most every 30 s, since
// a program's screen changes far more often than the rest of what a host shares.
let screens: { at: number; rows: Record<string, unknown>[] } = { at: 0, rows: [] }
async function groupScreens(): Promise<Record<string, unknown>[]> {
  if (Date.now() - screens.at < 30_000) return screens.rows
  const at = Date.now()
  const rows = await Promise.all(store.list().map(async (session) => {
    const text = await session.screenText().catch(() => [] as string[])
    while (text.length && !text[text.length - 1].trim()) text.pop()
    return { terminal: session.handle, rows: text, at }
  }))
  screens = { at, rows }
  return rows
}
const group = new Group({
  profile, devices, publicKeyB64: Buffer.from(keypair.publicKey).toString('base64'), local, log, version: VERSION,
  terminals: terminalMultiplex(store, sizes, agents),
  disconnect: (deviceId) => websocket.disconnectDevice(deviceId),
  // Another host's session's notification, shown here as SESSION@HOST.
  inject: (host, note) => {
    try {
      notifications.post({ name: note.session ? `${note.session}@${host}` : host, handle: null }, note.message, note.at)
    } catch (error) {
      log(`could not show a notification from ${host}: ${(error as Error).message}`)
    }
  },
  snapshot: async () => ({
    terminals: (await local('terminal.list', {})).terminals,
    agents: (await local('agent.list', {})).agents,
    briefs: (await local('brief.list', {})).briefs,
    repos: (await local('repo.list', {})).repos,
    screens: await groupScreens()
  })
})
await group.load()
// `orc exec --when-online`: commands waiting for their host, whose results go back to the agents that asked.
const commandQueue = new CommandQueue({
  profile, log,
  reachable: (host) => group.reachable(host),
  call: (host, method, params) => group.forward(host, method, params),
  isAgent: (name) => {
    const session = store.get(name)
    return Boolean(session && agents.isAgent(session))
  },
  deliver: async (name, text) => {
    const session = store.get(name)
    if (!session) throw new Error(`${name} has ended`)
    await agents.deliver(session, text, 'orc')
  }
})
await commandQueue.load()
group.on('change', () => void commandQueue.flush())
const isLocal = (target: string) => store.get(target) !== undefined
const handlers = addressedHandlers(group, rawHandlers, isLocal)
const addressedOwnerHandlers = addressedHandlers(group, ownerHandlers, isLocal, (host, params) => commandQueue.add(host, params))
const groupMethods = groupHandlers(group)
const streaming = {
  ...groupMethods.streaming,
  'terminal.multiplex': terminalMultiplex(store, sizes, agents, group.terminalRoutes),
  ...createSessionStreams(runtime),
  ...mobileTerminal.streaming,
  ...clientEvents.streaming,
  ...durableChat.streaming
}
const websocket = new WebSocketRpcServer({
  port: Number(values.port ?? DEFAULT_PORT), keypair, devices, runtimeId, handlers: { ...handlers, ...groupMethods.handlers }, streaming,
  ownerHandlers: addressedOwnerHandlers,
  mobileMethods: MOBILE_METHODS,
  // Only the Orca mobile app has a chat view; its page shows agents' status briefs and clears the questions they ask.
  mobileHandlers: { ...nativeChat.handlers, 'brief.list': addressedOwnerHandlers['brief.list'], 'brief.dismiss': addressedOwnerHandlers['brief.dismiss'] },
  mobileStreaming: nativeChat.streaming,
  log
})
try {
  await websocket.listen()
} catch (error) {
  if ((error as NodeJS.ErrnoException).code !== 'EADDRINUSE') throw error
  process.stderr.write(`orc-frontend: port ${websocket.port} is in use; stop whatever holds it (paired phones expect this port)\n`)
  process.exit(1)
}
const websocketEndpoint = `ws://127.0.0.1:${websocket.port}`
const chat = new ChatServer(durableSocketOf)
const chatPort = join(profile, 'chat-port')
await chat.listen(Number(await readFile(chatPort, 'utf8').catch(() => '')) || 0)
await writeFile(chatPort, String(chat.port), { mode: 0o600 })
const rpcPath = join(profile, 'rpc.sock')
await unlink(rpcPath).catch(() => {})
// Pairing is administered only over the owner-authenticated local socket, never over the WebSocket.
const rpc = new UnixRpcServer(rpcPath, authToken, runtimeId, {
  ...handlers,
  ...addressedOwnerHandlers,
  ...groupAdminHandlers(group, () => websocket.port),
  'slim.pairing.create': async (params) => {
    const scope = params.scope === 'mobile' ? 'mobile' : params.scope === 'runtime' ? 'runtime' : null
    if (!scope) throw new RpcError('invalid_argument', 'scope must be runtime or mobile')
    const kinds: Record<typeof scope, DeviceKind[]> = { runtime: ['app', 'desktop'], mobile: ['phone'] }
    if (params.kind !== undefined && !kinds[scope].includes(params.kind)) throw new RpcError('invalid_argument', `kind must be ${kinds[scope].join(' or ')} for ${scope} scope`)
    const endpoint = typeof params.endpoint === 'string' ? params.endpoint : websocketEndpoint
    const device = await devices.create(scope, typeof params.name === 'string' ? params.name : scope, params.kind)
    const publicKeyB64 = Buffer.from(keypair.publicKey).toString('base64')
    return { deviceId: device.deviceId, scope, link: pairingLink({ endpoint, deviceToken: device.token, publicKeyB64, scope, pairedDeviceId: device.deviceId }) }
  },
  ...phonePairingHandlers({ runtimeId, devices, keypair, websocket }),
  ...desktopPairingHandlers({ runtimeId, devices, keypair, websocket }),
  ...rexHandlers(rex),
  ...sandboxHandlers({ store, agents, projects, sandboxes, log }),
  'slim.pairing.list': () => ({ devices: devices.list() }),
  'durable.chat': async (params) => {
    const name = String(params.name ?? '')
    if (store.get(name)?.meta.agent !== 'durable') throw new RpcError('not_found', `${name} is not a durable agent session`)
    return { url: chat.url(name) }
  },
  'slim.pairing.revoke': async (params) => {
    const revoked = await devices.revoke(String(params.deviceId))
    if (revoked) websocket.disconnectDevice(String(params.deviceId))
    return { revoked }
  }
})
await rpc.listen()
const metadataPath = join(profile, 'orca-runtime.json')
await writeFile(`${metadataPath}.tmp`, JSON.stringify({
  runtimeId, pid: process.pid, authToken,
  transports: [{ kind: 'unix', endpoint: rpcPath }, { kind: 'websocket', endpoint: websocketEndpoint }],
  startedAt: new Date().toISOString()
}), { mode: 0o600 })
await rename(`${metadataPath}.tmp`, metadataPath)
group.start()

if (values.json) {
  process.stdout.write(JSON.stringify({
    type: 'orca_server_ready', schemaVersion: 1, runtimeId, attached: discovered.attached.length,
    retired: discovered.retired.length, readyMs: Math.round(performance.now() - started)
  }) + '\n')
}

const restartedSince = bootRecord.restartedSince
// Machines whose sessions ended while no frontend ran are deleted once the sessions to restore have started.
const sweepMachines = () => void sandboxes.sweep().then((deleted) => { if (deleted.length) log(`deleted unused machines ${deleted.join(', ')}`) })
if (restartedSince !== null) {
  void restoreSessions({ store, agents, projects }, restartedSince, (line) => process.stderr.write(`orc-frontend: ${line}\n`))
    .catch((error) => process.stderr.write(`orc-frontend: restoring sessions failed: ${(error as Error).message}\n`))
    .then(() => { bootRecord.keep(); sweepMachines() })
} else {
  bootRecord.keep()
  sweepMachines()
}

let stopping = false
async function shutdown(): Promise<void> {
  if (stopping) return
  stopping = true
  group.stop()
  hostCommands.close()
  commandQueue.close()
  await bootRecord.save()
  await rpc.close()
  await websocket.close()
  await chat.close()
  await store.detachAll()
  await unlink(metadataPath).catch(() => {})
  await unlink(join(profile, 'frontend.lock')).catch(() => {})
  process.exit(0)
}
process.on('SIGTERM', () => void shutdown())
process.on('SIGINT', () => void shutdown())

/** Runs a request whose failures are its caller's to fix. */
async function rpcError<T>(request: () => Promise<T>): Promise<T> {
  try {
    return await request()
  } catch (error) {
    throw new RpcError('invalid_argument', (error as Error).message)
  }
}

/** One frontend per profile. A lock left by a dead process is taken over. */
async function acquireLock(path: string): Promise<void> {
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      const handle = await open(path, 'wx', 0o600)
      await handle.write(String(process.pid))
      await handle.close()
      return
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error
      const owner = Number(await readFile(path, 'utf8').catch(() => ''))
      if (owner > 0 && isAlive(owner)) {
        process.stderr.write(`orc-frontend: profile ${profile} is served by process ${owner}\n`)
        process.exit(1)
      }
      await unlink(path).catch(() => {})
    }
  }
  throw new Error(`cannot lock ${path}`)
}

function isAlive(pid: number): boolean {
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === 'EPERM'
  }
}
