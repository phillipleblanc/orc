import { randomUUID } from 'node:crypto'
import { EventEmitter } from 'node:events'
import { readFile } from 'node:fs/promises'
import { hostname } from 'node:os'
import { join } from 'node:path'
import { deviceKind, pairingLink, type Devices } from './devices.ts'
import { writeJsonFile } from './json-file.ts'
import { parsePairingLink, PeerClient } from './peer-client.ts'
import { RpcError, type CallContext } from './rpc-server.ts'
import { FORWARD_STREAMS, RelayChannel, REVERSE_STREAMS, type RelaySink, type RelayStream, type TerminalRelay } from './terminal-relay.ts'
import type { StreamContext, StreamingHandler } from './websocket-server.ts'

/** The version of the conversation between a group's primary and its members. Both sides must speak the same. */
export const GROUP_PROTOCOL = 1
const PUBLISH_MS = 3000
/**
 * Requests that change the rows a host publishes. A host runs one forwarded to it and publishes before it answers,
 * so the asker's next list already shows the change.
 */
const CHANGES_ROWS = new Set(['terminal.create', 'terminal.close', 'terminal.rename', 'terminal.restart', 'agent.spawn', 'repo.add'])
const RECONNECT_MIN_MS = 1000
const RECONNECT_MAX_MS = 30_000
const FORWARD_TIMEOUT_MS = 60_000
const FAILURES_KEPT = 20
const NOTES_KEPT = 50
const HOST_NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/

/** What a host shows of itself: the rows its `terminal.list`, `agent.list`, `brief.list` and `repo.list` give. */
/** A host's lists, and `screens`: each terminal's visible rows (`terminal`, `rows`, `at`), shown while the host is away. */
export type HostRows = { terminals: any[]; agents: any[]; briefs: any[]; repos: any[]; screens: any[] }
/** Another host's last known state, and whether it is reachable now. */
export type HostRecord = HostRows & { name: string; role: 'primary' | 'member'; online: boolean; lastSeenAt: number | null; version?: string }
type Config = { name: string; primary?: { name: string | null; link: string } }
type Queued = { id: string; host: string; method: string; params: Record<string, any>; queuedAt: number }
/** A notification a session asked for (`orc notify`), shared with the group. */
export type SharedNote = { session: string | null; message: string; at: number }
type Note = { seq: number; from: string; note: SharedNote }
type Failure = { host: string; method: string; target: string; error: string; at: number }
type Pending = { resolve: (value: any) => void; reject: (error: Error) => void; timer: NodeJS.Timeout }
type Member = {
  emit: (event: Record<string, unknown>) => void; pending: Map<string, Pending>; end: () => void
  context: StreamContext
  /** The primary's subscriptions to the member's terminals, over the member's connection. */
  terminals: RelayChannel | null
}

export type GroupOptions = {
  profile: string
  devices: Devices
  publicKeyB64: string
  /** This runtime's version, which the other hosts are told. */
  version: string
  /** Ends a revoked grant's connections. */
  disconnect: (deviceId: string) => void
  /** Runs a request on this runtime alone, never forwarding it; `origin` names the host that asked, when another did. */
  local: (method: string, params: Record<string, any>, origin?: string) => Promise<any>
  /** This runtime's own rows. */
  snapshot: () => Promise<HostRows>
  /** Shows a notification another host's session asked for. */
  inject: (host: string, note: SharedNote) => void
  log: (line: string) => void
  /** A member's `terminal.multiplex` for its primary, which never relays on: the primary's way to this host's terminals. */
  terminals?: StreamingHandler
}

const EMPTY_ROWS: HostRows = { terminals: [], agents: [], briefs: [], repos: [], screens: [] }

/**
 * The runtimes this one shares sessions with. One of them, the primary, holds the group's state; each member
 * keeps one connection open to it and the primary reaches the member only over that connection. Every runtime
 * keeps the last known state of the others in its profile, so its clients list every host's sessions and see
 * an unreachable host's as they were. Requests addressed to another host are forwarded; messages to a host
 * that is away wait in `group-outbox.json` until it is back.
 */
export class Group extends EventEmitter {
  private readonly options: GroupOptions
  private config: Config = { name: defaultName() }
  private records = new Map<string, HostRecord>()
  private outbox: Queued[] = []
  private failures: Failure[] = []
  // A primary's recent notifications from every host, and its count of them, which members' cursors follow.
  private notes: Note[] = []
  private noteSeq = 0
  // A member's cursor into the primary's notifications, and its own notifications not sent yet.
  private noteCursor = 0
  private pendingNotes: SharedNote[] = []
  private own: HostRows = EMPTY_ROWS
  private published = ''
  private publishTimer: NodeJS.Timeout | null = null
  private stopped = false
  // A member's connection to its primary.
  private client: PeerClient | null = null
  /** A member's subscriptions to terminals through its primary, over `client`. */
  private terminalsVia: { client: PeerClient; channel: RelayChannel } | null = null
  /** The link a member is connecting with now. */
  private connecting: string | null = null
  private backoff = RECONNECT_MIN_MS
  private reconnectTimer: NodeJS.Timeout | null = null
  private linkError: string | null = null
  // A primary's members connected now.
  private readonly members = new Map<string, Member>()
  private flushing = false

  constructor(options: GroupOptions) {
    super()
    this.options = options
  }

  private get configPath() { return join(this.options.profile, 'group.json') }
  private get statePath() { return join(this.options.profile, 'group-state.json') }
  private get outboxPath() { return join(this.options.profile, 'group-outbox.json') }

  async load(): Promise<void> {
    const read = async (path: string) => JSON.parse(await readFile(path, 'utf8').catch(() => 'null'))
    const config = await read(this.configPath)
    if (config && typeof config.name === 'string') this.config = config
    const state = await read(this.statePath)
    for (const record of Array.isArray(state?.hosts) ? state.hosts : []) {
      // Nothing is reachable until this runtime hears from it again.
      if (record?.name && record.name !== this.name) this.records.set(record.name, { ...EMPTY_ROWS, ...record, online: false })
    }
    const outbox = await read(this.outboxPath)
    this.outbox = Array.isArray(outbox?.queued) ? outbox.queued : []
    this.failures = Array.isArray(outbox?.failures) ? outbox.failures : []
    this.notes = Array.isArray(outbox?.notes) ? outbox.notes : []
    this.noteSeq = Number(outbox?.noteSeq) || 0
    this.noteCursor = Number(outbox?.noteCursor) || 0
    this.pendingNotes = Array.isArray(outbox?.pendingNotes) ? outbox.pendingNotes : []
  }

  start(): void {
    this.stopped = false
    if (this.active) this.startPublishing()
    if (this.config.primary) void this.connect()
  }

  stop(): void {
    this.stopped = true
    if (this.publishTimer) clearInterval(this.publishTimer)
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer)
    this.client?.close()
  }

  /** This runtime's name in the group. */
  get name(): string {
    return this.config.name
  }

  /** Whether this runtime is in a group: a member, or a primary that has invited a host. */
  get active(): boolean {
    return Boolean(this.config.primary) || this.options.devices.all().some((device) => deviceKind(device) === 'host')
  }

  get role(): 'primary' | 'member' | 'alone' {
    return this.config.primary ? 'member' : this.active ? 'primary' : 'alone'
  }

  /** Whether `host` names this runtime or one the group knows, including a host invited that has not joined yet. */
  knows(host: string): boolean {
    return host === this.name || this.records.has(host) || this.invited().includes(host)
  }

  /** On a primary, the hosts it has issued grants to. */
  private invited(): string[] {
    if (this.config.primary) return []
    return this.options.devices.all().filter((device) => deviceKind(device) === 'host').map((device) => device.name)
  }

  /** The other hosts of the group, including any invited that have not joined yet. */
  others(): string[] {
    return [...new Set([...this.records.keys(), ...this.invited()])].filter((name) => name !== this.name)
  }

  /** Whether a request for `host` would be sent now. */
  reachable(host: string): boolean {
    if (host === this.name) return true
    const primary = this.config.primary
    if (!primary) return this.members.has(host)
    return Boolean(this.client && !this.client.closed) && (host === primary.name || this.records.get(host)?.online === true)
  }

  /** The other hosts whose last known sessions include one named or with the handle `target`. */
  hostsWith(target: string): string[] {
    return [...this.records.values()].filter((record) => record.terminals.some((row) => row.title === target || row.handle === target)).map((record) => record.name)
  }

  /** `terminal.lastScreen`: the rows another host's session last showed the group, and when. */
  lastScreen(target: string): Record<string, unknown> {
    const route = this.terminalRoutes.route(target)
    const record = route?.host ? this.records.get(route.host) : undefined
    const row = record?.terminals.find((terminal) => terminal.title === route!.terminal || terminal.handle === route!.terminal)
    const screen = row && record!.screens.find((entry) => entry?.terminal === row.handle)
    if (!screen) throw new RpcError('not_found', `there is no screen of ${target} from another host`)
    return { host: record!.name, name: row.title, handle: row.handle, rows: list(screen.rows), at: Number(screen.at) || null }
  }

  /** How `terminal.multiplex` reaches another host's terminals: a member through its primary, the primary over a member's link. */
  readonly terminalRoutes: TerminalRelay = {
    route: (terminal) => {
      if (!this.active || !terminal) return null
      const at = terminal.lastIndexOf('@')
      if (at > 0 && this.knows(terminal.slice(at + 1))) {
        const host = terminal.slice(at + 1)
        return { host: host === this.name ? undefined : host, terminal: terminal.slice(0, at) }
      }
      const hosts = this.hostsWith(terminal)
      return hosts.length === 1 ? { host: hosts[0], terminal } : null
    },
    open: (host, request, sink) => this.openTerminal(host, request, sink)
  }

  private openTerminal(host: string, request: Record<string, unknown>, sink: RelaySink): RelayStream {
    const primary = this.config.primary
    if (primary) {
      const client = this.client
      if (!client || client.closed) throw new RpcError('offline', `${host} is offline`)
      if (this.terminalsVia?.client !== client) {
        const channel = new RelayChannel((frame) => client.sendBinary(frame), (id, handler) => client.onFrames(id, handler), FORWARD_STREAMS)
        this.terminalsVia = { client, channel }
        client.subscribe('terminal.multiplex', {}, (event) => {
          if (event?.type === 'error' || (event?.type === 'end' && event.streamId === undefined)) channel.close({ code: 'offline', message: `the connection to ${primary.name ?? 'the primary'} closed` })
          else channel.event(event ?? {})
        })
      }
      // The primary passes a terminal of another member on to it.
      const terminal = host === primary.name ? request.terminal : `${String(request.terminal)}@${host}`
      return this.terminalsVia.channel.open({ ...request, terminal }, sink)
    }
    const member = this.members.get(host)
    if (!member) throw new RpcError(this.knows(host) ? 'offline' : 'unknown_host', this.knows(host) ? `${host} is offline` : `there is no host ${host} in this group`)
    member.terminals ??= new RelayChannel((frame) => member.context.sendBinary(frame), (id, handler) => member.context.onFrames(id, handler), REVERSE_STREAMS)
    return member.terminals.open(request, sink)
  }

  /** `host.stream`: an event of a terminal subscription the primary made on the member that sends it. */
  streamEvent(params: Record<string, any>, context: CallContext): Record<string, unknown> {
    const member = this.members.get(this.memberName(context))
    if (params.event && typeof params.event === 'object') member?.terminals?.event(params.event)
    return {}
  }

  /** `own` rows of this runtime with every other host's last known rows, each tagged with its host. */
  merged(kind: keyof HostRows, own: any[]): any[] {
    const mine = own.map((row) => ({ ...row, host: this.name, hostOnline: true, hostLastSeenAt: null }))
    const others = [...this.records.values()].flatMap((record) =>
      record[kind].map((row) => ({ ...row, host: record.name, hostOnline: record.online, hostLastSeenAt: record.lastSeenAt })))
    return [...mine, ...others]
  }

  list(): Record<string, unknown> {
    return {
      name: this.name,
      version: this.options.version,
      role: this.role,
      primary: this.config.primary ? this.config.primary.name : this.active ? this.name : null,
      connected: this.config.primary ? Boolean(this.client && !this.client.closed) : null,
      error: this.linkError,
      hosts: [
        ...[...this.records.values()].map((record) => ({
          name: record.name, role: record.role, online: record.online, lastSeenAt: record.lastSeenAt, version: record.version ?? null,
          sessions: record.terminals.length, agents: record.agents.length
        })),
        // Invited, but not connected yet.
        ...this.invited().filter((name) => !this.records.has(name))
          .map((name) => ({ name, role: 'member', online: false, lastSeenAt: null, version: null, sessions: 0, agents: 0 }))
      ],
      queued: this.outbox.map((entry) => ({ id: entry.id, host: entry.host, method: entry.method, target: target(entry.params), queuedAt: entry.queuedAt })),
      failures: this.failures
    }
  }

  /** Issues a grant for a new member named `name`, which dials this runtime at `address`. Only a primary invites. */
  async invite(name: string, address: string, port: number): Promise<{ link: string; name: string; primary: string }> {
    if (this.config.primary) throw new RpcError('forbidden', `${this.name} is a member of a group; invite hosts on its primary`)
    if (!HOST_NAME.test(name)) throw new RpcError('invalid_argument', 'name a host with letters, digits, dots, dashes or underscores')
    if (name === this.name || this.options.devices.all().some((device) => deviceKind(device) === 'host' && device.name === name)) {
      throw new RpcError('in_use', `the group already has a host named ${name}`)
    }
    if (!address) throw new RpcError('invalid_argument', 'give the address the new host reaches this one at')
    const device = await this.options.devices.create('runtime', name, 'host')
    const endpoint = `ws://${address.includes(':') && !address.startsWith('[') ? `[${address}]` : address}:${port}`
    this.startPublishing()
    this.changed()
    return {
      link: pairingLink({ endpoint, deviceToken: device.token, publicKeyB64: this.options.publicKeyB64, scope: 'runtime', pairedDeviceId: device.deviceId }),
      name, primary: this.name
    }
  }

  /**
   * Takes a host out of the group: revokes its grant, ends its connection and forgets its sessions and what waits for
   * it. Only a primary removes hosts; the host's own runtime and sessions are left as they are.
   */
  async remove(name: string): Promise<Record<string, unknown>> {
    if (this.config.primary) throw new RpcError('forbidden', `${this.name} is a member of a group; remove hosts on its primary`)
    const grants = this.options.devices.all().filter((device) => deviceKind(device) === 'host' && device.name === name)
    if (!grants.length && !this.records.has(name)) throw new RpcError('not_found', `there is no host ${name} in this group`)
    for (const device of grants) {
      await this.options.devices.revoke(device.deviceId)
      this.options.disconnect(device.deviceId)
    }
    this.members.get(name)?.end()
    this.members.delete(name)
    this.records.delete(name)
    this.outbox = this.outbox.filter((entry) => entry.host !== name)
    await this.saveOutbox()
    this.options.log(`removed host ${name} from the group`)
    this.broadcast()
    this.changed()
    return this.list()
  }

  /** Names this runtime in its group. A member keeps the name its primary gave it. */
  async rename(name: string): Promise<Record<string, unknown>> {
    if (this.config.primary) throw new RpcError('forbidden', `${this.name} keeps the name its primary gave it; the primary can invite it again under another`)
    if (!HOST_NAME.test(name)) throw new RpcError('invalid_argument', 'name a host with letters, digits, dots, dashes or underscores')
    if (this.invited().includes(name)) throw new RpcError('in_use', `the group already has a host named ${name}`)
    this.config = { ...this.config, name }
    await writeJsonFile(this.configPath, this.config)
    for (const [member, link] of this.members) link.emit({ type: 'hello', name, member, protocol: GROUP_PROTOCOL })
    this.broadcast()
    this.changed()
    return this.list()
  }

  /** Joins the group whose primary issued `link`, as the host it named `name`. */
  async join(link: string, name: string): Promise<Record<string, unknown>> {
    parsePairingLink(link)
    if (!HOST_NAME.test(name)) throw new RpcError('invalid_argument', 'name a host with letters, digits, dots, dashes or underscores')
    if (this.options.devices.all().some((device) => deviceKind(device) === 'host')) {
      throw new RpcError('in_use', `${this.name} is the primary of a group; a primary does not join another`)
    }
    this.client?.close()
    this.config = { name, primary: { name: null, link } }
    this.records.clear()
    this.linkError = null
    this.backoff = RECONNECT_MIN_MS
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer)
    this.reconnectTimer = null
    await writeJsonFile(this.configPath, this.config)
    this.startPublishing()
    await this.connect()
    // The primary's hello names it; give it a moment so the reply can say whether joining worked.
    for (let waited = 0; waited < 5000 && this.config.primary?.name === null && !this.linkError; waited += 100) await sleep(100)
    if (this.linkError) throw new RpcError('refused', this.linkError)
    return this.list()
  }

  /**
   * Runs `method` on `host`: here, on a member over its connection, or through the primary. Rejects with
   * `offline` when the host cannot be reached now and `unknown_host` when the group has none of that name. The host
   * that runs it is told `origin` asked; a member's requests reach other hosts through the primary, which says which
   * member asked.
   */
  async forward(host: string, method: string, params: Record<string, any>, origin = this.name): Promise<any> {
    if (host === this.name) return this.options.local(method, params)
    const timeout = Math.max(FORWARD_TIMEOUT_MS, Number(params.timeoutMs ?? 0) + 30_000)
    if (this.config.primary) {
      if (!this.client || this.client.closed) throw new RpcError('offline', `${host} is offline`)
      return this.client.request('host.forward', { host, method, params }, timeout)
    }
    if (this.members.has(host)) return this.ask(host, method, params, timeout, origin)
    if (this.records.has(host) || this.invited().includes(host)) throw new RpcError('offline', `${host} is offline`)
    throw new RpcError('unknown_host', `there is no host ${host} in this group`)
  }

  /**
   * Whether the group has a host of that name (`known`), and for a member's primary, where the member reaches it
   * directly, which `orc host add` gives a new host.
   */
  connection(host: string): Record<string, unknown> {
    const primary = this.config.primary
    if (primary && host === primary.name) {
      const offer = parsePairingLink(primary.link)
      return { known: true, name: host, endpoint: offer.endpoint, deviceToken: offer.deviceToken, publicKeyB64: offer.publicKeyB64 }
    }
    return this.knows(host) ? { known: true, name: host } : { known: false }
  }

  /** Shares a notification this runtime's session asked for with every other host. */
  share(note: SharedNote): void {
    if (!this.active) return
    if (!this.config.primary) return this.record(this.name, note)
    if (this.client && !this.client.closed) {
      void this.client.request('host.notify', { note }).catch(() => this.keepNote(note))
    } else {
      this.keepNote(note)
    }
  }

  private keepNote(note: SharedNote): void {
    this.pendingNotes = [...this.pendingNotes, note].slice(-NOTES_KEPT)
    void this.saveOutbox()
  }

  /** On a primary: keeps a host's notification for members that are away, and tells the others now. */
  private record(from: string, note: SharedNote): void {
    const entry: Note = { seq: ++this.noteSeq, from, note }
    this.notes = [...this.notes, entry].slice(-NOTES_KEPT)
    void this.saveOutbox()
    for (const [name, member] of this.members) if (name !== from) member.emit({ type: 'notification', ...entry })
  }

  /** `host.notify`: a member's session asked for a notification. */
  notify(params: Record<string, any>, context: CallContext): Record<string, unknown> {
    const from = this.memberName(context)
    const note = sharedNote(params.note)
    if (!note) throw new RpcError('invalid_argument', 'note needs a message')
    this.options.inject(from, note)
    this.record(from, note)
    return {}
  }

  /** Keeps `method` for `host` until it is reachable; for messages, which wait as messages to a busy agent do. */
  async enqueue(host: string, method: string, params: Record<string, any>): Promise<Record<string, unknown>> {
    const entry: Queued = { id: randomUUID(), host, method, params, queuedAt: Date.now() }
    this.outbox.push(entry)
    await this.saveOutbox()
    return { queued: true, id: entry.id, host }
  }

  // The primary's side of a member's connection.

  /** `host.link`: a member's connection, which carries the group's state and the primary's requests to it. */
  async link(params: Record<string, any>, context: StreamContext, emit: (event: Record<string, unknown>) => void): Promise<void> {
    const name = this.memberName(context)
    if (Number(params.protocol) !== GROUP_PROTOCOL) {
      throw new RpcError('incompatible', `${this.name} speaks host protocol ${GROUP_PROTOCOL} and ${name} speaks ${params.protocol}; run the same Orc on both`)
    }
    this.members.get(name)?.end()
    let end!: () => void
    const ended = new Promise<void>((resolve) => { end = resolve })
    const member: Member = { emit, pending: new Map(), end, context, terminals: null }
    this.members.set(name, member)
    context.onClose(() => {
      end()
      member.terminals?.close({ code: 'offline', message: `${name} went offline` })
      if (this.members.get(name) !== member) return
      this.members.delete(name)
      for (const waiter of member.pending.values()) {
        clearTimeout(waiter.timer)
        waiter.reject(new RpcError('offline', `${name} went offline`))
      }
      const record = this.records.get(name)
      if (record) this.records.set(name, { ...record, online: false, lastSeenAt: Date.now() })
      this.options.log(`host ${name} disconnected`)
      this.broadcast()
      this.changed()
    })
    const previous = this.records.get(name)
    const version = typeof params.version === 'string' && params.version ? params.version : previous?.version
    this.records.set(name, { ...EMPTY_ROWS, ...previous, name, role: 'member', online: true, lastSeenAt: Date.now(), version })
    this.options.log(`host ${name} connected`)
    emit({ type: 'hello', name: this.name, member: name, protocol: GROUP_PROTOCOL })
    emit({ type: 'state', hosts: this.statesFor(name) })
    // What the member missed while away; a cursor from beyond this count is from before a reset, so all of it.
    const since = Number(params.since) || 0
    for (const entry of this.notes) {
      if ((since > this.noteSeq || entry.seq > since) && entry.from !== name) emit({ type: 'notification', ...entry })
    }
    this.broadcast(name)
    this.changed()
    void this.flush(name)
    await ended
  }

  /** `host.publish`: a member's own rows. */
  publish(params: Record<string, any>, context: CallContext): Record<string, unknown> {
    const name = this.memberName(context)
    const rows = params.rows ?? {}
    this.records.set(name, {
      name, role: 'member', online: this.members.has(name), lastSeenAt: Date.now(), version: this.records.get(name)?.version,
      terminals: list(rows.terminals), agents: list(rows.agents), briefs: list(rows.briefs), repos: list(rows.repos), screens: list(rows.screens)
    })
    this.broadcast(name)
    this.changed()
    return {}
  }

  /** `host.reply`: a member's answer to a request the primary forwarded to it. */
  reply(params: Record<string, any>, context: CallContext): Record<string, unknown> {
    const member = this.members.get(this.memberName(context))
    const waiter = member?.pending.get(String(params.id))
    if (!member || !waiter) return {}
    member.pending.delete(String(params.id))
    clearTimeout(waiter.timer)
    if (params.ok) waiter.resolve(params.result ?? {})
    else waiter.reject(new RpcError(String(params.error?.code ?? 'internal_error'), String(params.error?.message ?? 'the host refused the request')))
    return {}
  }

  /** `host.forward`: a member's request for this host or another member. */
  relay(params: Record<string, any>, context: CallContext): Promise<any> {
    const from = this.memberName(context)
    const host = String(params.host ?? '')
    const method = String(params.method ?? '')
    const forwarded = params.params && typeof params.params === 'object' ? params.params : {}
    if (host === this.name) return this.answer(method, forwarded, from)
    return this.forward(host, method, forwarded, from)
  }

  /** Runs a request another host forwarded to this one. */
  private async answer(method: string, params: Record<string, any>, origin: string): Promise<any> {
    const result = await this.options.local(method, params, origin)
    if (CHANGES_ROWS.has(method)) await this.publishOwn(false)
    return result
  }

  private memberName(context: CallContext): string {
    const device = (context as Partial<StreamContext>).device
    if (!device || deviceKind(device) !== 'host') throw new RpcError('forbidden', 'only hosts of this group use host.* methods')
    if (this.config.primary) throw new RpcError('forbidden', `${this.name} is a member of a group, not its primary`)
    return device.name
  }

  private ask(name: string, method: string, params: Record<string, any>, timeout: number, origin: string): Promise<any> {
    const member = this.members.get(name)
    if (!member) return Promise.reject(new RpcError('offline', `${name} is offline`))
    const id = randomUUID()
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        member.pending.delete(id)
        reject(new RpcError('timeout', `${name} did not answer ${method} in time`))
      }, timeout)
      member.pending.set(id, { resolve, reject, timer })
      member.emit({ type: 'request', id, method, params, origin })
    })
  }

  /** What a member is told of the group: the primary itself and every other member. */
  private statesFor(member: string): HostRecord[] {
    const self: HostRecord = { ...this.own, name: this.name, role: 'primary', online: true, lastSeenAt: Date.now(), version: this.options.version }
    return [self, ...[...this.records.values()].filter((record) => record.name !== member)]
  }

  private broadcast(except?: string): void {
    for (const [name, member] of this.members) {
      if (name !== except) member.emit({ type: 'state', hosts: this.statesFor(name) })
    }
  }

  // A member's side of its connection.

  private async connect(): Promise<void> {
    const primary = this.config.primary
    if (this.stopped || !primary || this.connecting === primary.link || (this.client && !this.client.closed)) return
    const link = primary.link
    this.connecting = link
    // A try at a link this runtime has since replaced by joining again comes to nothing.
    const replaced = () => this.config.primary?.link !== link
    try {
      const client = await PeerClient.connect(parsePairingLink(link))
      if (replaced()) {
        client.close()
        return
      }
      this.client = client
      client.onClose(() => {
        if (this.client === client) this.client = null
        for (const [name, record] of this.records) this.records.set(name, { ...record, online: false })
        this.changed()
        this.scheduleReconnect()
      })
      client.subscribe('host.link', { name: this.name, protocol: GROUP_PROTOCOL, since: this.noteCursor, version: this.options.version }, (event) => this.onLinkEvent(client, event))
      this.serveTerminals(client)
    } catch (error) {
      if (replaced()) return
      this.linkError = `cannot reach the primary: ${(error as Error).message}`
      this.scheduleReconnect()
    } finally {
      if (this.connecting === link) this.connecting = null
    }
  }

  /** Serves the primary's subscriptions to this host's terminals over `client`, until it closes. */
  private serveTerminals(client: PeerClient): void {
    const serve = this.options.terminals
    if (!serve) return
    const name = this.config.primary?.name ?? 'primary'
    const device = { deviceId: `host:${name}`, name, token: '', scope: 'runtime', kind: 'host', pairedAt: 0, lastSeenAt: 0 } as const
    const context: StreamContext = {
      connectionId: `host:${name}:${randomUUID()}`, scope: 'runtime', device,
      sendBinary: (frame) => client.sendBinary(frame),
      onFrames: (streamId, handler) => client.onFrames(streamId, handler),
      onClose: (handler) => client.onClose(handler)
    }
    void serve({}, context, (event) => {
      if (event.type !== 'ready') void client.request('host.stream', { event }).catch(() => {})
    }).catch(() => {})
  }

  private onLinkEvent(client: PeerClient, event: Record<string, any>): void {
    switch (event?.type) {
      case 'hello':
        this.linkError = null
        this.backoff = RECONNECT_MIN_MS
        if (this.config.primary && this.config.primary.name !== event.name) {
          this.config.primary.name = String(event.name)
          void writeJsonFile(this.configPath, this.config)
        }
        this.options.log(`connected to the primary ${event.name}`)
        void this.publishOwn(true).then(() => this.flush()).then(() => this.sendPendingNotes(client))
        return
      case 'notification': {
        const note = sharedNote(event.note)
        if (note) this.options.inject(String(event.from), note)
        this.noteCursor = Number(event.seq) || this.noteCursor
        void this.saveOutbox()
        return
      }
      case 'state':
        this.records = new Map(list(event.hosts).filter((record: any) => record?.name && record.name !== this.name)
          .map((record: any) => [record.name, { ...EMPTY_ROWS, ...record }]))
        this.changed()
        if (this.outbox.length) void this.flush()
        return
      case 'request':
        void this.answer(String(event.method), event.params ?? {}, typeof event.origin === 'string' && event.origin ? event.origin : this.config.primary?.name ?? 'primary').then(
          (result) => client.request('host.reply', { id: event.id, ok: true, result }),
          (error) => client.request('host.reply', { id: event.id, ok: false, error: { code: (error as RpcError).code ?? 'internal_error', message: (error as Error).message } })
        ).catch(() => {})
        return
      case 'error':
        this.linkError = String(event.error?.message ?? 'the primary refused this host')
        this.options.log(`the primary refused this host: ${this.linkError}`)
        client.close()
        return
      case 'end':
        client.close()
    }
  }

  private async sendPendingNotes(client: PeerClient): Promise<void> {
    while (this.pendingNotes.length && !client.closed) {
      try {
        await client.request('host.notify', { note: this.pendingNotes[0] })
      } catch {
        return
      }
      this.pendingNotes = this.pendingNotes.slice(1)
      await this.saveOutbox()
    }
  }

  private scheduleReconnect(): void {
    if (this.stopped || !this.config.primary || this.reconnectTimer) return
    const delay = this.backoff
    this.backoff = Math.min(this.backoff * 2, RECONNECT_MAX_MS)
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null
      void this.connect()
    }, delay)
    this.reconnectTimer.unref()
  }

  // Both sides.

  private startPublishing(): void {
    if (this.publishTimer || this.stopped) return
    this.publishTimer = setInterval(() => void this.publishOwn(false), PUBLISH_MS)
    this.publishTimer.unref()
    void this.publishOwn(true)
  }

  /** Tells the group this runtime's rows when they changed, or when `force`. */
  private async publishOwn(force: boolean): Promise<void> {
    const rows = await this.options.snapshot().catch(() => null)
    if (!rows) return
    const text = JSON.stringify(rows)
    if (!force && text === this.published) return
    this.published = text
    this.own = rows
    if (this.config.primary) {
      if (this.client && !this.client.closed) await this.client.request('host.publish', { rows }).catch(() => { this.published = '' })
    } else {
      this.broadcast()
    }
  }

  /** Delivers what waits for hosts reachable now, oldest first; `only` limits it to one host. */
  private async flush(only?: string): Promise<void> {
    if (this.flushing) return
    this.flushing = true
    let changed = false
    try {
      for (const entry of [...this.outbox]) {
        if (only && entry.host !== only) continue
        try {
          await this.forward(entry.host, entry.method, entry.params)
          this.outbox = this.outbox.filter((each) => each.id !== entry.id)
          changed = true
          this.options.log(`delivered a queued ${entry.method} to ${target(entry.params)}@${entry.host}`)
        } catch (error) {
          if ((error as RpcError).code === 'offline') continue
          this.outbox = this.outbox.filter((each) => each.id !== entry.id)
          this.failures = [...this.failures, { host: entry.host, method: entry.method, target: target(entry.params), error: (error as Error).message, at: Date.now() }].slice(-FAILURES_KEPT)
          changed = true
          this.options.log(`a queued ${entry.method} to ${target(entry.params)}@${entry.host} failed: ${(error as Error).message}`)
        }
      }
    } finally {
      this.flushing = false
      if (changed) await this.saveOutbox()
    }
  }

  private changed(): void {
    void writeJsonFile(this.statePath, { hosts: [...this.records.values()] }).catch(() => {})
    this.emit('change')
  }

  private saveOutbox(): Promise<void> {
    return writeJsonFile(this.outboxPath, {
      queued: this.outbox, failures: this.failures, notes: this.notes, noteSeq: this.noteSeq, noteCursor: this.noteCursor, pendingNotes: this.pendingNotes
    })
  }
}

/** The session a request is about. */
function target(params: Record<string, any>): string {
  return String(params.to ?? params.terminal ?? params.name ?? '')
}

function sharedNote(value: any): SharedNote | null {
  if (!value || typeof value.message !== 'string' || !value.message) return null
  return { session: typeof value.session === 'string' ? value.session : null, message: value.message, at: Number(value.at) || Date.now() }
}

function list(value: unknown): any[] {
  return Array.isArray(value) ? value : []
}

function defaultName(): string {
  const name = hostname().replace(/\.local$/, '').split('.')[0]
  return HOST_NAME.test(name) ? name : 'host'
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}
