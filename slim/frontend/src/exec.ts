import { spawn, type ChildProcess } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { readFile, stat } from 'node:fs/promises'
import { constants, homedir } from 'node:os'
import { isAbsolute, join } from 'node:path'
import type { Readable } from 'node:stream'
import { deviceKind } from './devices.ts'
import { writeJsonFile } from './json-file.ts'
import { loginEnvironment } from './login-environment.ts'
import type { Project } from './projects.ts'
import { RpcError, type CallContext, type Handler } from './rpc-server.ts'
import { commandEnvironment } from './session-environment.ts'
import type { StreamContext } from './websocket-server.ts'

/** What this host does with what another host of its group asks it to start. */
export type Policy = 'allowed' | 'ask' | 'off'
const POLICIES: Policy[] = ['allowed', 'ask', 'off']
const DEFAULT_TIMEOUT_MS = 120_000
const MAX_TIMEOUT_MS = 3_600_000
// Output a reader has not taken yet; past this the command waits for the reader.
const HIGH_WATER = 8 << 20
const READ_BYTES = 1 << 20
const MAX_WAIT_MS = 20_000
// A command whose output nobody asks for this long has lost its caller, and is stopped.
const ABANDONED_MS = 60_000
const FINISHED_KEPT_MS = 10 * 60_000
const APPROVAL_MS = 60 * 60_000
const LOG_KEPT = 200
const SWEEP_MS = 5000
const KILL_GRACE_MS = 2000

/** The host of this runtime's group a request came from, or undefined when this host's owner made it. */
export function originOf(context: CallContext): string | undefined {
  if (context.origin) return context.origin
  const device = (context as Partial<StreamContext>).device
  return device && deviceKind(device) === 'host' ? device.name : undefined
}

/** One entry of the log of what other hosts asked this one to start. */
export type LogEntry = { id: string; at: number; from: string; session: string | null; summary: string; cwd: string | null; result: string; finishedAt: number | null }
type Approval = { id: string; key: string; from: string; session: string | null; summary: string; askedAt: number; approvedAt: number | null }
type Exit = { exitCode: number; signal: string | null; timedOut: boolean }
type Run = {
  child: ChildProcess | null
  stdout: Output
  stderr: Output
  exit: Exit | null
  timedOut: boolean
  timer: NodeJS.Timeout | null
  waiters: Set<() => void>
  readAt: number
  finishedAt: number | null
  entry: LogEntry | null
}

export type HostCommandsOptions = {
  profile: string
  /** This host's name in its group. */
  name: () => string
  /** The other hosts of the group. */
  hosts: () => string[]
  projects: () => Project[]
  /** Tells this host's owner that another host asks to start something here. */
  ask: (text: string) => void
  log: (line: string) => void
}

/**
 * Commands run here without a terminal (`orc exec`), and the owner's say over what other hosts of the group start
 * here: commands and sessions are Allowed, need approval each time (Ask), or are refused (Off), per host. What other
 * hosts start is logged with who asked.
 */
export class HostCommands {
  private readonly options: HostCommandsOptions
  private policies: Record<string, Policy> = {}
  private approvals: Approval[] = []
  private entries: LogEntry[] = []
  private readonly runs = new Map<string, Run>()
  private sweeper: NodeJS.Timeout | null = null

  constructor(options: HostCommandsOptions) {
    this.options = options
  }

  private get settingsPath() { return join(this.options.profile, 'host-commands.json') }
  private get logPath() { return join(this.options.profile, 'host-commands-log.json') }

  async load(): Promise<void> {
    const read = async (path: string) => JSON.parse(await readFile(path, 'utf8').catch(() => 'null'))
    const settings = await read(this.settingsPath)
    for (const [host, policy] of Object.entries(settings?.hosts ?? {})) {
      if (POLICIES.includes(policy as Policy)) this.policies[host] = policy as Policy
    }
    const log = await read(this.logPath)
    // A command still running when the last frontend stopped ended with it.
    this.entries = (Array.isArray(log?.entries) ? log.entries : []).map((entry: LogEntry) =>
      entry.result === 'running' ? { ...entry, result: 'stopped when Orc restarted', finishedAt: entry.finishedAt ?? entry.at } : entry)
    this.sweeper = setInterval(() => this.sweep(), SWEEP_MS)
    this.sweeper.unref()
  }

  close(): void {
    if (this.sweeper) clearInterval(this.sweeper)
    for (const run of this.runs.values()) if (!run.exit) kill(run, true)
  }

  /** `exec.settings`: each other host's policy, the approvals waiting for the owner, and the log. */
  settings(): Record<string, unknown> {
    const hosts = [...new Set([...this.options.hosts(), ...Object.keys(this.policies)])].sort()
    return {
      hosts: hosts.map((name) => ({ name, policy: this.policy(name) })),
      approvals: this.approvals.map(({ id, from, session, summary, askedAt, approvedAt }) => ({ id, from, session, summary, askedAt, approved: approvedAt !== null })),
      log: [...this.entries].reverse()
    }
  }

  /** `exec.configure`: the owner's policy for `host`. */
  async configure(params: Record<string, any>, context: CallContext): Promise<Record<string, unknown>> {
    this.ownerOnly(context)
    const host = String(params.host ?? '')
    if (!host) throw new RpcError('invalid_argument', 'host is required')
    if (!POLICIES.includes(params.policy)) throw new RpcError('invalid_argument', 'policy must be allowed, ask or off')
    this.policies = { ...this.policies, [host]: params.policy }
    // A change of policy settles what was asked under the old one.
    this.approvals = this.approvals.filter((approval) => approval.from !== host)
    await writeJsonFile(this.settingsPath, { hosts: this.policies })
    return this.settings()
  }

  /** `exec.approve`: the owner's answer to an approval waiting; an approved request runs once if asked again. */
  async approve(params: Record<string, any>, context: CallContext): Promise<Record<string, unknown>> {
    this.ownerOnly(context)
    const id = String(params.id ?? '')
    const approval = this.approvals.find((each) => each.id === id || each.id.startsWith(id))
    if (!id || !approval) throw new RpcError('not_found', `no request ${id} is waiting for approval`)
    if (params.allow === true) {
      approval.approvedAt = Date.now()
    } else {
      this.approvals = this.approvals.filter((each) => each !== approval)
      this.record(approval.from, approval.session, approval.summary, null, 'refused by the owner')
    }
    return this.settings()
  }

  /**
   * Refuses what another host asks under this host's policy for it, and logs what it lets through. Returns the log
   * entry, or null for this host's owner, whose requests are neither governed nor logged.
   */
  admit(context: CallContext, method: string, params: Record<string, any>, summary: string, cwd: string | null): LogEntry | null {
    const from = originOf(context)
    if (!from) return null
    const session = typeof params.session === 'string' && params.session ? params.session : typeof params.parent === 'string' && params.parent ? params.parent : null
    const policy = this.policy(from)
    const name = this.options.name()
    if (policy === 'off') {
      this.record(from, session, summary, cwd, 'refused')
      throw new RpcError('denied', `${name} does not run commands or start sessions for ${from}`)
    }
    if (policy === 'ask') {
      const { session: _session, parent: _parent, ...rest } = params
      const key = JSON.stringify([from, method, sorted(rest)])
      const approved = this.approvals.find((approval) => approval.key === key && approval.approvedAt !== null)
      if (approved) {
        this.approvals = this.approvals.filter((approval) => approval !== approved)
      } else {
        let waiting = this.approvals.find((approval) => approval.key === key)
        if (!waiting) {
          waiting = { id: randomUUID().slice(0, 8), key, from, session, summary, askedAt: Date.now(), approvedAt: null }
          this.approvals = [...this.approvals, waiting]
          this.options.ask(`${who(from, session)} asks to run ${clip(summary, 400)} on ${name}. Allow it in Orc's Devices on ${name}, or there with: orc host approve ${waiting.id}`)
        }
        this.record(from, session, summary, cwd, 'waiting for approval')
        throw new RpcError('needs_approval', `${name} asked its owner to approve this (request ${waiting.id}); run it again once they have`)
      }
    }
    return this.record(from, session, summary, cwd, 'running')
  }

  /** `handler`, which starts something here, run for another host only under this host's policy for it, and logged. */
  governed(method: string, handler: Handler, summary: (params: Record<string, any>) => string): Handler {
    return async (params, context) => {
      const entry = this.admit(context, method, params, summary(params), typeof params.cwd === 'string' ? params.cwd : null)
      try {
        const result = await handler(params, context)
        if (entry) this.finish(entry, 'started')
        return result
      } catch (error) {
        if (entry) this.finish(entry, `failed: ${(error as Error).message}`)
        throw error
      }
    }
  }

  /** `exec.start`: starts a command here, and returns the id its input and output go by. */
  async start(params: Record<string, any>, context: CallContext): Promise<Record<string, unknown>> {
    const argv = params.argv
    if (!Array.isArray(argv) || !argv.length || !argv.every((word) => typeof word === 'string') || !argv[0]) {
      throw new RpcError('invalid_argument', 'argv must be a command and its arguments')
    }
    const timeoutMs = params.timeoutMs === undefined ? DEFAULT_TIMEOUT_MS : Number(params.timeoutMs)
    if (!Number.isInteger(timeoutMs) || timeoutMs < 1000 || timeoutMs > MAX_TIMEOUT_MS) {
      throw new RpcError('invalid_argument', `timeoutMs must be a whole number from 1000 to ${MAX_TIMEOUT_MS}`)
    }
    const requested = typeof params.cwd === 'string' && params.cwd ? params.cwd : null
    const entry = this.admit(context, 'exec.start', { argv, cwd: requested, project: params.project ?? null, timeoutMs, stdin: params.stdin !== false, session: params.session }, argv.map(quote).join(' '), requested)
    let cwd: string
    try {
      cwd = await this.folder(requested, params.project)
    } catch (error) {
      if (entry) this.finish(entry, (error as Error).message)
      throw error
    }
    if (entry) entry.cwd = cwd
    const env = commandEnvironment(await loginEnvironment(), { ORC_RUNTIME_DIR: this.options.profile })
    const id = randomUUID()
    const run: Run = { child: null, stdout: new Output(), stderr: new Output(), exit: null, timedOut: false, timer: null, waiters: new Set(), readAt: Date.now(), finishedAt: null, entry }
    const changed = () => { for (const wake of [...run.waiters]) wake() }
    try {
      const child = spawn(argv[0], argv.slice(1), { cwd, env, detached: true, stdio: [params.stdin === false ? 'ignore' : 'pipe', 'pipe', 'pipe'] })
      await new Promise((resolve, reject) => { child.once('spawn', resolve); child.once('error', reject) })
      run.child = child
      child.stdin?.on('error', () => {})
      run.stdout.attach(child.stdout!, changed)
      run.stderr.attach(child.stderr!, changed)
      run.timer = setTimeout(() => {
        run.timer = null
        run.timedOut = true
        kill(run, false)
      }, timeoutMs)
      child.once('close', (code, signal) => {
        if (run.timer) clearTimeout(run.timer)
        const timedOut = run.timedOut
        run.exit = { exitCode: code ?? 128 + (signal ? constants.signals[signal] ?? 0 : 0), signal: signal ?? null, timedOut }
        run.finishedAt = Date.now()
        child.stdin?.destroy()
        if (entry?.result === 'running') this.finish(entry, timedOut ? 'timed out' : signal ? `stopped by ${signal}` : `exit ${code}`)
        changed()
      })
    } catch (error) {
      // As a shell reports a command it cannot run.
      const code = (error as NodeJS.ErrnoException).code
      run.stderr.push(Buffer.from(`orc exec: ${argv[0]}: ${code === 'ENOENT' ? 'command not found' : (error as Error).message}\n`))
      run.exit = { exitCode: code === 'ENOENT' ? 127 : 126, signal: null, timedOut: false }
      run.finishedAt = Date.now()
      if (entry) this.finish(entry, code === 'ENOENT' ? 'command not found' : 'could not start')
    }
    this.runs.set(id, run)
    return { id, cwd }
  }

  /** `exec.write`: passes input to a command; `end` closes its standard input. */
  async write(params: Record<string, any>): Promise<Record<string, unknown>> {
    const run = this.run(params.id)
    const stdin = run.child?.stdin
    if (run.exit || !stdin || stdin.destroyed || stdin.writableEnded) return { open: false }
    if (typeof params.data === 'string' && params.data) {
      const ok = await new Promise<boolean>((resolve) => stdin.write(Buffer.from(params.data, 'base64'), (error) => resolve(!error)))
      if (!ok) return { open: false }
    }
    if (params.end === true) stdin.end()
    return { open: !stdin.writableEnded }
  }

  /**
   * `exec.read`: a command's output after the offsets given, waiting up to `waitMs` for some, and its exit status
   * once all of it has been read. Asking from an offset gives up what comes before it.
   */
  async read(params: Record<string, any>): Promise<Record<string, unknown>> {
    const run = this.run(params.id)
    const offsets = [Number(params.stdout ?? 0), Number(params.stderr ?? 0)]
    if (!offsets.every((offset) => Number.isInteger(offset) && offset >= 0)) throw new RpcError('invalid_argument', 'stdout and stderr must be byte offsets')
    run.readAt = Date.now()
    const ready = () => run.exit !== null || run.stdout.end > offsets[0] || run.stderr.end > offsets[1]
    if (!ready()) {
      const waitMs = Math.min(Math.max(Number(params.waitMs) || 0, 0), MAX_WAIT_MS)
      await new Promise<void>((resolve) => {
        const wake = () => { clearTimeout(timer); run.waiters.delete(wake); resolve() }
        const timer = setTimeout(wake, waitMs)
        run.waiters.add(wake)
      })
    }
    run.readAt = Date.now()
    const stdout = run.stdout.take(offsets[0], READ_BYTES)
    const stderr = run.stderr.take(offsets[1], READ_BYTES)
    const done = run.exit !== null && run.stdout.end === offsets[0] + stdout.length && run.stderr.end === offsets[1] + stderr.length
    if (done) this.runs.delete(String(params.id))
    return { stdout: stdout.toString('base64'), stderr: stderr.toString('base64'), done, ...(done ? run.exit : {}) }
  }

  private run(id: unknown): Run {
    const run = this.runs.get(String(id ?? ''))
    if (!run) throw new RpcError('not_found', `no command ${id} is running on ${this.options.name()}`)
    return run
  }

  private policy(host: string): Policy {
    return this.policies[host] ?? 'allowed'
  }

  private ownerOnly(context: CallContext): void {
    const from = originOf(context)
    if (from) throw new RpcError('forbidden', `only ${this.options.name()}'s owner decides what other hosts start on it, not ${from}`)
  }

  /** Where a command starts: the folder asked for, else the project of that name here, else the home folder. */
  private async folder(cwd: string | null, project: unknown): Promise<string> {
    const isFolder = (path: string) => stat(path).then((info) => info.isDirectory(), () => false)
    if (cwd) {
      const path = cwd === '~' ? homedir() : cwd.startsWith('~/') ? join(homedir(), cwd.slice(2)) : cwd
      if (!isAbsolute(path) || !(await isFolder(path))) throw new RpcError('invalid_argument', `there is no folder ${cwd} on ${this.options.name()}`)
      return path
    }
    const match = typeof project === 'string' && project ? this.options.projects().find((each) => each.displayName === project) : undefined
    return match && (await isFolder(match.path)) ? match.path : homedir()
  }

  private record(from: string, session: string | null, summary: string, cwd: string | null, result: string): LogEntry {
    const entry: LogEntry = { id: randomUUID(), at: Date.now(), from, session, summary, cwd, result, finishedAt: result === 'running' ? null : Date.now() }
    this.entries = [...this.entries, entry].slice(-LOG_KEPT)
    this.options.log(`${who(from, session)} ${result === 'running' ? 'started' : `asked for (${result})`} ${summary}`)
    this.saveLog()
    return entry
  }

  private finish(entry: LogEntry, result: string): void {
    entry.result = result
    entry.finishedAt = Date.now()
    this.saveLog()
  }

  private saveLog(): void {
    void writeJsonFile(this.logPath, { entries: this.entries }).catch(() => {})
  }

  private sweep(): void {
    const now = Date.now()
    for (const [id, run] of this.runs) {
      if (!run.exit && now - run.readAt > ABANDONED_MS) {
        if (run.entry) this.finish(run.entry, 'stopped: its caller went away')
        kill(run, true)
      } else if (run.finishedAt !== null && now - Math.max(run.finishedAt, run.readAt) > FINISHED_KEPT_MS) {
        this.runs.delete(id)
      }
    }
    this.approvals = this.approvals.filter((approval) => now - (approval.approvedAt ?? approval.askedAt) < APPROVAL_MS)
  }
}

/** A command's output that its reader has not taken yet. */
class Output {
  private chunks: Buffer[] = []
  private start = 0
  private held = 0
  private source: Readable | null = null

  attach(source: Readable, changed: () => void): void {
    this.source = source
    source.on('data', (data: Buffer) => {
      this.push(data)
      if (this.held > HIGH_WATER) source.pause()
      changed()
    })
  }

  push(data: Buffer): void {
    this.chunks.push(data)
    this.held += data.length
  }

  /** The offset after the last byte the command has written. */
  get end(): number {
    return this.start + this.held
  }

  /** Up to `max` bytes from `offset`, dropping what comes before it. */
  take(offset: number, max: number): Buffer {
    if (offset < this.start || offset > this.end) throw new RpcError('invalid_argument', `output from ${offset} is no longer held`)
    let drop = offset - this.start
    while (drop > 0) {
      const first = this.chunks[0]
      const dropped = Math.min(first.length, drop)
      if (dropped === first.length) this.chunks.shift()
      else this.chunks[0] = first.subarray(dropped)
      this.start += dropped
      this.held -= dropped
      drop -= dropped
    }
    const parts: Buffer[] = []
    let length = 0
    for (const chunk of this.chunks) {
      if (length >= max) break
      const part = chunk.subarray(0, max - length)
      parts.push(part)
      length += part.length
    }
    if (this.source?.isPaused() && this.held - length <= HIGH_WATER / 2) this.source.resume()
    return Buffer.concat(parts, length)
  }
}

/** Ends a command and everything it started in its process group; `discard` drops output nobody will read. */
function kill(run: Run, discard: boolean): void {
  const child = run.child
  if (!child?.pid) return
  try { process.kill(-child.pid, 'SIGKILL') } catch {}
  if (discard) {
    // Unread output would otherwise hold its pipes open.
    run.stdout.take(run.stdout.end, 0)
    run.stderr.take(run.stderr.end, 0)
    child.stdout?.resume()
    child.stderr?.resume()
  }
  // A process that left the group, such as a daemon, can keep the pipes open; the command has ended all the same.
  setTimeout(() => {
    if (run.exit) return
    child.stdout?.destroy()
    child.stderr?.destroy()
  }, KILL_GRACE_MS).unref()
}

function clip(text: string, length: number): string {
  return text.length > length ? `${text.slice(0, length - 1)}…` : text
}

function who(host: string, session: string | null): string {
  return session ? `${host} · ${session}` : host
}

/** A word of a command as a shell would need it written. */
export function quote(word: string): string {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(word) ? word : `'${word.replace(/'/g, `'\\''`)}'`
}

function sorted(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sorted)
  if (value && typeof value === 'object') return Object.fromEntries(Object.entries(value).sort(([left], [right]) => left.localeCompare(right)).map(([key, each]) => [key, sorted(each)]))
  return value
}

type Queued = { id: string; host: string; params: Record<string, any>; session: string; queuedAt: number }
const QUEUE_EXPIRES_MS = 2 * 60 * 60_000
const QUEUE_CHECK_MS = 30_000
const TAIL_BYTES = 4000

export type CommandQueueOptions = {
  profile: string
  /** Whether a request for `host` would be sent now. */
  reachable: (host: string) => boolean
  /** Runs `exec.*` on another host of the group. */
  call: (host: string, method: string, params: Record<string, any>) => Promise<any>
  /** Whether `name` is an agent session here, which can be sent a message. */
  isAgent: (name: string) => boolean
  /** Sends the agent session `name` a message from Orc. */
  deliver: (name: string, text: string) => Promise<void>
  log: (line: string) => void
}

/**
 * Commands for a host that is away (`orc exec --when-online`), kept in `exec-queue.json` until it is back or for two
 * hours. Each is sent at most once; its exit status and the end of its output come back to the agent that asked, as
 * a message.
 */
export class CommandQueue {
  private readonly options: CommandQueueOptions
  private queued: Queued[] = []
  private timer: NodeJS.Timeout | null = null
  private flushing = false

  constructor(options: CommandQueueOptions) {
    this.options = options
  }

  private get path() { return join(this.options.profile, 'exec-queue.json') }

  async load(): Promise<void> {
    const saved = JSON.parse(await readFile(this.path, 'utf8').catch(() => 'null'))
    this.queued = Array.isArray(saved?.queued) ? saved.queued : []
    this.timer = setInterval(() => void this.flush(), QUEUE_CHECK_MS)
    this.timer.unref()
  }

  close(): void {
    if (this.timer) clearInterval(this.timer)
  }

  /** Keeps a command for `host` until it is reachable. */
  async add(host: string, params: Record<string, any>): Promise<Record<string, unknown>> {
    const session = typeof params.session === 'string' ? params.session : ''
    if (!session || !this.options.isAgent(session)) {
      throw new RpcError('invalid_argument', 'a command that waits for its host sends its result to the agent session that asked; run it in one')
    }
    // Nobody is there to give it input when it runs.
    const entry: Queued = { id: randomUUID(), host, params: { ...params, stdin: false }, session, queuedAt: Date.now() }
    this.queued = [...this.queued, entry]
    await this.save()
    return { queued: true, id: entry.id, host, expiresAt: entry.queuedAt + QUEUE_EXPIRES_MS }
  }

  list(): Queued[] {
    return [...this.queued]
  }

  /** Runs what waits for hosts reachable now, and gives up on what has waited too long. */
  async flush(): Promise<void> {
    if (this.flushing) return
    this.flushing = true
    try {
      for (const entry of [...this.queued]) {
        const expired = Date.now() - entry.queuedAt >= QUEUE_EXPIRES_MS
        if (!expired && !this.options.reachable(entry.host)) continue
        // Taken off the queue before it is sent, so that nothing sends it twice.
        this.queued = this.queued.filter((each) => each.id !== entry.id)
        await this.save()
        const command = (entry.params.argv as string[]).map(quote).join(' ')
        const text = expired
          ? `orc exec did not run ${command} on ${entry.host}: ${entry.host} was offline for 2 hours.`
          : await this.run(entry, command)
        await this.options.deliver(entry.session, text).catch((error) => this.options.log(`could not tell ${entry.session} how ${command} on ${entry.host} went: ${(error as Error).message}`))
      }
    } finally {
      this.flushing = false
    }
  }

  private async run(entry: Queued, command: string): Promise<string> {
    const { host } = entry
    const { session: _session, ...params } = entry.params
    let id: string
    try {
      id = (await this.options.call(host, 'exec.start', { ...params, session: entry.session })).id
    } catch (error) {
      return `orc exec did not run ${command} on ${host}: ${(error as Error).message}`
    }
    const tails = { stdout: Buffer.alloc(0), stderr: Buffer.alloc(0) }
    const offsets = { stdout: 0, stderr: 0 }
    try {
      for (;;) {
        const result = await this.options.call(host, 'exec.read', { id, ...offsets, waitMs: MAX_WAIT_MS })
        for (const stream of ['stdout', 'stderr'] as const) {
          const data = Buffer.from(String(result[stream] ?? ''), 'base64')
          offsets[stream] += data.length
          const joined = Buffer.concat([tails[stream], data])
          tails[stream] = joined.subarray(Math.max(0, joined.length - TAIL_BYTES))
        }
        if (result.done) {
          const status = result.timedOut ? 'timed out, and Orc stopped it' : result.signal ? `was stopped by ${result.signal}` : `exited ${result.exitCode}`
          const output = (['stdout', 'stderr'] as const).filter((stream) => tails[stream].length).map((stream) => {
            const text = tails[stream].toString('utf8').trimEnd()
            return `${stream}:\n${offsets[stream] > tails[stream].length ? '… ' : ''}${text}`
          })
          return [`orc exec ran ${command} on ${host}; it ${status}.`, ...output].join('\n')
        }
      }
    } catch (error) {
      return `orc exec started ${command} on ${host}, but lost track of it: ${(error as Error).message}`
    }
  }

  private save(): Promise<void> {
    return writeJsonFile(this.path, { queued: this.queued })
  }
}
