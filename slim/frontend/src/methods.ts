import { homedir } from 'node:os'
import type { AgentMonitor, AgentState } from './agent-monitor.ts'
import { isAgentKind, type AgentKind } from './agent-hooks.ts'
import type { AgentDirectory } from './agents.ts'
import type { Catalog } from './catalog.ts'
import type { RexSync } from './rex.ts'
import { moveNotes } from './host-data.ts'
import type { SessionOrder } from './session-order.ts'
import { MOBILE_WEB_BUNDLE_CAPABILITY, type PhonePage } from './phone-page.ts'
import { restartSession, type SessionHistory } from './history.ts'
import { holdStream, type ConnectionSubscriptions } from './subscriptions.ts'
import type { StreamContext, StreamingHandler } from './websocket-server.ts'
import { rowText } from './emulator.ts'
import { loginEnvironment, userShell } from './login-environment.ts'
import { RpcError, type CallContext, type Handlers } from './rpc-server.ts'
import type { Projects } from './projects.ts'
import { sessionEnvironment } from './session-environment.ts'
import type { SessionStore } from './session-store.ts'
import { checkpointSamples, type TerminalSession } from './terminal-session.ts'
import { overallState, type ProgramState } from './program-status.ts'
import type { PullRequestWatch } from './pull-requests/watch.ts'
import { phoneViewer, type TerminalSizes } from './terminal-sizes.ts'
import { LOCAL_DEVICE, viewportSize } from './multiplex.ts'
import { onlyTerminalReplies } from './terminal-replies.ts'
import type { WakeDirectory } from './wakes.ts'
import type { NotificationQueue } from './notifications.ts'
import { listMcpConfigs } from './mcp-configs.ts'

export const RUNTIME_PROTOCOL_VERSION = 3
export const CAPABILITIES = ['terminal.binary-stream.v1', 'terminal.multiplex.v1', 'orc.agents.v1', 'orc.viewport-ownership.v1', 'orc.desktop-pairing.v1', 'orc.owner-methods.v1', 'orc.notify-cursor.v1', 'orc.host-data.v1', 'orc.exec.v1', 'orc.hosts.v1']

export type Runtime = {
  runtimeId: string
  version: string
  store: SessionStore
  /** The owner's order of the sessions. */
  order?: SessionOrder
  projects: Projects
  agents: AgentDirectory
  wakes: WakeDirectory
  /** Notifications sessions ask Orc.app to show (`orc notify`). */
  notifications: NotificationQueue
  pullRequests: PullRequestWatch
  /** Who sizes each session's PTY: phones viewing it ahead of desktops. */
  sizes: TerminalSizes
  history: SessionHistory
  catalog: Catalog
  subscriptions: ConnectionSubscriptions
  /** The Rex server `orc rex start` linked, kept in sync with the sessions. */
  rex?: RexSync
  /** Orc's page for the Orca phone app. */
  phonePage?: PhonePage
}

// Orca waits this long after typing a message before pressing Enter, so the program has read the text.
const ENTER_DELAY_MS = 500

const MAX_WAIT_MS = 10 * 60_000

/** `codex …`, `claude …`, `pi …`, `durable …` or `agy …` commands start an agent with status reporting. */
function agentCommand(command: string): { agent: AgentKind; args: string[] } | null {
  const words = command.trim().split(/\s+/)
  const agent = words[0]?.split('/').pop()
  if (!isAgentKind(agent) || words.some((word) => /['"\\$`;&|<>()]/.test(word))) return null
  return { agent, args: words.slice(1) }
}

/** Orc's `terminal.agentStatus` vocabulary. */
function terminalStatus(state: AgentState | undefined): string | null {
  return state === 'working' ? 'working' : state === 'permission' ? 'permission' : state === 'idle' ? 'idle' : null
}

/** A program's reported state (OSC 7501) in that vocabulary: blocked and failed programs wait on their person. */
function programStatus(state: ProgramState | null): string | null {
  return state === 'working' ? 'working' : state === 'blocked' || state === 'error' ? 'permission' : state === 'done' || state === 'idle' ? 'idle' : null
}

/** The device grant a call came over, or the local socket's name for this host. */
function deviceName(context: CallContext): string {
  return (context as Partial<StreamContext>).device?.name ?? LOCAL_DEVICE
}

export function createHandlers(runtime: Runtime): Handlers {
  const { store, projects, agents, wakes, notifications, pullRequests, sizes, history, catalog, subscriptions } = runtime
  const mutations = new Map<string, Promise<unknown>>()

  const session = (selector: unknown): TerminalSession => {
    const found = typeof selector === 'string' ? store.get(selector) : undefined
    if (!found) throw new RpcError('not_found', `no session ${String(selector)}`)
    return found
  }

  const worktreeFor = (target: TerminalSession) => catalog.worktreeFor(target)

  const describe = (target: TerminalSession) => {
    const worktree = worktreeFor(target)
    return {
      handle: target.handle,
      title: target.meta.name,
      worktreeId: worktree.id,
      worktreePath: worktree.path,
      cwd: target.meta.cwd,
      connected: target.connected,
      writable: target.connected,
      agentIdentity: target.meta.agent ?? null,
      incarnationId: target.meta.incarnationId,
      ...(agents.isMarkedWaiting(target) ? { markedWaiting: true } : {}),
      ...(target.programStatus.size ? { programStatus: { state: overallState(target.programStatus.list()), records: target.programStatus.list() } } : {}),
      tabId: target.meta.id,
      leafId: target.meta.id,
      executionHostId: 'local',
      orphaned: false
    }
  }

  const create = async (params: Record<string, any>) => {
    const project = params.worktree ? projects.resolve(String(params.worktree)) : undefined
    if (params.worktree && !project) throw new RpcError('not_found', `no project ${params.worktree}`)
    const name = String(params.name ?? params.title ?? '')
    const cwd = typeof params.cwd === 'string' ? params.cwd : project?.path ?? homedir()
    const launch = isAgentKind(params.agent) ? { agent: params.agent as AgentKind, args: [] }
      : typeof params.command === 'string' && !Array.isArray(params.argv) ? agentCommand(params.command) : null
    const mcp = Array.isArray(params.mcp) ? params.mcp.map(String) : []
    if (mcp.length > 0 && !launch) throw new RpcError('invalid_argument', 'MCP configs are for agent sessions')
    if (launch) {
      const created = await agents.launch({ agent: launch.agent, args: launch.args, mcp, name, cwd, project: project ? projects.worktreeId(project) : undefined,
        cols: Number(params.cols ?? 120), rows: Number(params.rows ?? 40) })
      await runtime.rex?.adopt(created, params.rexTab)
      return { terminal: { handle: created.handle, title: created.meta.name, worktreeId: worktreeFor(created).id } }
    }
    const argv: string[] = Array.isArray(params.argv) ? params.argv.map(String)
      : params.command ? [userShell(), '-l', '-c', String(params.command)] : [userShell(), '-l']
    const created = await store.create({
      name,
      cwd,
      argv,
      env: sessionEnvironment(await loginEnvironment(), name, { ORC_RUNTIME_DIR: store.profile }),
      cols: Number(params.cols ?? 120),
      rows: Number(params.rows ?? 40),
      project: (project ?? projects.containing(cwd))?.id,
      parent: typeof params.parent === 'string' ? params.parent : undefined
    })
    await runtime.rex?.adopt(created, params.rexTab)
    return { terminal: { handle: created.handle, title: created.meta.name, worktreeId: worktreeFor(created).id } }
  }

  return {
    'status.get': () => ({
      runtimeId: runtime.runtimeId,
      runtimeProtocolVersion: RUNTIME_PROTOCOL_VERSION,
      minCompatibleRuntimeClientVersion: RUNTIME_PROTOCOL_VERSION,
      protocolVersion: RUNTIME_PROTOCOL_VERSION,
      minCompatibleMobileVersion: 2,
      capabilities: runtime.phonePage?.available ? [...CAPABILITIES, MOBILE_WEB_BUNDLE_CAPABILITY] : CAPABILITIES,
      appVersion: runtime.version,
      desktopWindowStatus: 'unavailable',
      floatingWorkspaceEnabled: false,
      hostPlatform: process.platform
    }),

    'runtime.clientCapabilities.update': (params) => ({ clientCapabilities: Array.isArray(params.clientCapabilities) ? params.clientCapabilities : [] }),

    'worktree.ps': (params) => {
      const worktrees = catalog.worktreeRows()
      if (!('afterSnapshotId' in params)) return { worktrees, totalCount: worktrees.length, truncated: false }
      const snapshotId = catalog.snapshotId(worktrees)
      return params.afterSnapshotId === snapshotId ? { unchanged: true, snapshotId } : { worktrees, totalCount: worktrees.length, truncated: false, snapshotId }
    },

    'worktree.show': (params) => {
      const worktree = catalog.resolveWorktree(String(params.worktree ?? ''))
      if (!worktree) throw new RpcError('selector_not_found', `no workspace ${String(params.worktree)}`)
      return { worktree: { worktreeId: worktree.id, displayName: worktree.name, repo: worktree.project?.displayName ?? worktree.name, path: worktree.path } }
    },

    'worktree.activate': () => ({}),

    'repo.list': () => ({ repos: catalog.repoRows() }),

    'session.tabs.list': (params) => {
      const worktree = catalog.resolveWorktree(String(params.worktree ?? ''))
      if (!worktree) throw new RpcError('selector_not_found', `no workspace ${String(params.worktree)}`)
      return catalog.tabSnapshot(worktree)
    },

    'session.tabs.unsubscribe': (params, context) => {
      const worktree = catalog.resolveWorktree(String(params.worktree ?? ''))
      const unsubscribed = worktree ? subscriptions.cancel(context.connectionId, `tabs:${worktree.id}`) : subscriptions.cancelPrefix(context.connectionId, 'tabs:') > 0
      return { unsubscribed }
    },

    'session.tabs.activate': () => ({}),

    'orchestration.workerTerminalUserInput': () => ({ changed: 0 }),

    'worktree.list': () => {
      const worktrees = projects.list().map((project) => ({ id: projects.worktreeId(project), path: project.path, displayName: project.displayName, hostId: 'local' }))
      return { worktrees, totalCount: worktrees.length, truncated: false }
    },

    'repo.add': async (params) => {
      if (typeof params.path !== 'string') throw new RpcError('invalid_argument', 'path is required')
      const project = await projects.add(params.path)
      catalog.changed()
      return { repo: { id: project.id, path: project.path, displayName: project.displayName } }
    },

    'repo.remove': async (params) => {
      const project = typeof params.repo === 'string' ? projects.resolve(params.repo) : undefined
      if (!project) throw new RpcError('not_found', `no project ${String(params.repo)}`)
      const names = store.list().filter((session) => session.meta.project === project.id).map((session) => session.meta.name)
      if (names.length === 1) throw new RpcError('in_use', `session ${names[0]} still belongs to ${project.displayName}; close it, then remove the project`)
      if (names.length > 1) throw new RpcError('in_use', `sessions ${names.join(', ')} still belong to ${project.displayName}; close them, then remove the project`)
      await projects.remove(project)
      catalog.changed()
      return { repo: { id: project.id, path: project.path, displayName: project.displayName } }
    },

    'terminal.list': (params) => {
      const worktree = typeof params.worktree === 'string' ? catalog.resolveWorktree(params.worktree) : undefined
      const terminals = (worktree ? catalog.sessionsIn(worktree.id) : store.list()).map(describe)
      return { terminals, totalCount: terminals.length, truncated: false, visualLayouts: [] }
    },

    'session.tabs.listAll': () => ({
      snapshots: catalog.worktrees().filter((worktree) => catalog.sessionsIn(worktree.id).length > 0).map((worktree) => catalog.tabSnapshot(worktree))
    }),

    'terminal.create': (params) => {
      const key = typeof params.clientMutationId === 'string' ? params.clientMutationId : null
      if (key && mutations.has(key)) return mutations.get(key)
      const result = create(params)
      if (key) {
        mutations.set(key, result)
        result.catch(() => mutations.delete(key))
      }
      return result
    },

    'terminal.rename': async (params) => {
      const target = session(params.terminal)
      const previous = target.meta.name
      await store.rename(target, String(params.title ?? ''))
      // Notes and the sessions' order are kept by session name.
      await moveNotes(previous, target.meta.name)
      await runtime.order?.rename(previous, target.meta.name)
      return { rename: { handle: target.handle, title: target.meta.name } }
    },

    'terminal.markWaiting': async (params) => {
      const target = session(params.terminal)
      if (typeof params.waiting !== 'boolean') throw new RpcError('invalid_argument', 'waiting must be true or false')
      await agents.markWaiting(target, params.waiting)
      return { markWaiting: { handle: target.handle, waiting: params.waiting } }
    },

    'terminal.send': async (params, context) => {
      const target = session(params.terminal)
      // Typing from a phone that views the session at the desktop's size fits it to the phone again.
      if (params.client?.type === 'mobile' && params.client.id) await sizes.phoneTyped(target, phoneViewer(context.connectionId, target.handle, String(params.client.id)))
      const text = typeof params.text === 'string' ? params.text : ''
      const size = params.claimViewport ? viewportSize(params.viewport) : null
      if (size && params.client?.type === 'mobile') await target.resize(size.cols, size.rows)
      else if (size) {
        // Typing is looking: strong attention to a desktop viewer. A terminal answering a program's query is not.
        const typed = !onlyTerminalReplies(text)
        const viewer = typeof params.client?.id === 'string' && params.client.id ? params.client.id : `send:${context.connectionId}`
        if (sizes.followsOwnership(target, viewer)) {
          await sizes.desktopSize(target, viewer, size)
          if (typed) await sizes.desktopAttention(target, viewer, 'strong')
        } else if (typed) await sizes.legacyClaim(target, viewer, size, deviceName(context))
      }
      if (!target.connected) return { send: { handle: target.handle, accepted: false, bytesWritten: 0 } }
      if (text) target.input(text)
      if (params.enter) {
        if (text) await new Promise((resolve) => setTimeout(resolve, ENTER_DELAY_MS))
        target.input('\r')
      }
      return { send: { handle: target.handle, accepted: true, bytesWritten: Buffer.byteLength(text) + (params.enter ? 1 : 0) } }
    },

    // What a desktop viewer that follows viewport ownership shows: whether it is on screen, and what the person did with it.
    'terminal.view': async (params) => {
      const target = session(params.terminal)
      const viewer = typeof params.client?.id === 'string' && params.client.id ? params.client.id : null
      if (!viewer) throw new RpcError('invalid_argument', 'client.id is required')
      if (params.attention !== undefined && params.attention !== 'strong' && params.attention !== 'presence') throw new RpcError('invalid_argument', 'attention must be strong or presence')
      if (params.shown !== undefined && typeof params.shown !== 'boolean') throw new RpcError('invalid_argument', 'shown must be true or false')
      if (typeof params.shown === 'boolean') await sizes.desktopShown(target, viewer, params.shown)
      if (params.attention) await sizes.desktopAttention(target, viewer, params.attention)
      await target.caughtUp()
      const owner = sizes.owner(target)
      return { owner: owner?.clientId === viewer, cols: target.cols, rows: target.rows, ownerDevice: owner ? owner.device ?? LOCAL_DEVICE : null }
    },

    'terminal.close': async (params) => {
      const target = session(params.terminal)
      await store.end(target)
      return { close: { handle: target.handle } }
    },

    'terminal.restart': async (params) => {
      const restarted = await restartSession({ store, agents, projects }, session(params.terminal))
      return { restart: { handle: restarted.handle, title: restarted.meta.name } }
    },

    'terminal.agentStatus': (params) => {
      // Orc's activity vocabulary: working, permission or idle.
      const target = session(params.terminal)
      const monitor = agents.monitor(target)
      const running = Boolean(monitor && monitor.state !== 'ended' && target.connected)
      if (!running && target.connected && target.programStatus.size) {
        // A program reporting its status (OSC 7501) stands in for an agent.
        return { agentStatus: { handle: target.handle, isRunningAgent: true, status: programStatus(overallState(target.programStatus.list())) } }
      }
      return { agentStatus: { handle: target.handle, isRunningAgent: running, status: running ? terminalStatus(monitor!.effectiveState) : null } }
    },

    'agent.spawn': (params) => {
      if (!isAgentKind(params.agent)) throw new RpcError('invalid_argument', 'agent must be codex, claude, pi, durable or agy')
      if (typeof params.name !== 'string') throw new RpcError('invalid_argument', 'name is required')
      return agents.spawn({
        agent: params.agent, name: params.name,
        project: typeof params.project === 'string' ? params.project : undefined,
        cwd: typeof params.cwd === 'string' ? params.cwd : undefined,
        prompt: typeof params.prompt === 'string' ? params.prompt : undefined,
        parent: typeof params.parent === 'string' ? params.parent : undefined,
        model: typeof params.model === 'string' ? params.model : undefined,
        effort: typeof params.effort === 'string' ? params.effort : undefined,
        args: Array.isArray(params.args) ? params.args.map(String) : undefined,
        mcp: Array.isArray(params.mcp) ? params.mcp.map(String) : undefined,
        timeoutMs: Math.min(MAX_WAIT_MS, Number(params.timeoutMs ?? 90_000))
      })
    },

    'agent.send': (params) => {
      if (typeof params.to !== 'string' || typeof params.text !== 'string') throw new RpcError('invalid_argument', 'to and text are required')
      return agents.send(params.to, params.text, {
        from: typeof params.from === 'string' && params.from ? params.from : undefined,
        whenIdle: params.whenIdle === true
      })
    },

    'agent.list': async () => {
      const linked = await pullRequests.list()
      return {
        agents: await Promise.all(agents.list().map(async (agent) => ({
          ...agent, wakes: await wakes.list(String(agent.name)).catch(() => []), pullRequests: linked[String(agent.name)] ?? []
        })))
      }
    },

    'agent.status': (params) => agents.status(String(params.name)),

    'agent.wait': (params) => agents.wait(String(params.name), Math.min(MAX_WAIT_MS, Number(params.timeoutMs ?? 30_000))),

    'mcp.list': (params) => {
      const project = typeof params.project === 'string' ? projects.resolve(params.project) : undefined
      if (params.project && !project) throw new RpcError('not_found', `no project ${params.project}`)
      const dir = project?.path ?? (typeof params.cwd === 'string' ? params.cwd : undefined)
      if (!dir) throw new RpcError('invalid_argument', 'choose a project or a directory')
      return { configs: listMcpConfigs(dir) }
    },

    'wake.create': (params) => wakes.create(String(params.name ?? ''), params),

    'wake.list': async (params) => ({ wakes: await wakes.list(String(params.name ?? '')) }),

    'wake.cancel': (params) => wakes.cancel(String(params.name ?? ''), String(params.id ?? '')),

    'notify.post': (params) => {
      const name = typeof params.name === 'string' && params.name ? params.name : null
      return notifications.post(name === null ? null : { name, handle: store.get(name)?.handle ?? null }, params.message)
    },

    'notify.take': () => ({ notifications: notifications.take() }),

    'notify.since': (params) => {
      if (params.after !== undefined && !Number.isSafeInteger(params.after)) throw new RpcError('invalid_argument', 'after must be the latest of an earlier reply')
      return { runtimeId: runtime.runtimeId, ...notifications.since(params.after) }
    },

    'history.list': async () => ({ sessions: await history.list() }),

    'history.conversations': async (params) => ({
      conversations: await history.conversations(typeof params.query === 'string' ? params.query : '', params.allProjects === true,
        Math.min(200, Math.max(1, Number(params.limit ?? 50))))
    }),

    'history.reopen': (params) => {
      const text = (value: unknown) => typeof value === 'string' && value ? value : undefined
      return history.reopen({ entry: text(params.entry), name: text(params.name), conversation: text(params.conversation) }, text(params.as))
    },

    'terminal.read': async (params) => {
      const target = session(params.terminal)
      const state = await target.state(Number(params.scrollbackRows ?? 0))
      return { read: { handle: target.handle, lines: (state.alternate ?? state.normal).map(rowText) } }
    },

    'slim.screen': async (params) => {
      const target = session(params.terminal)
      const [state, info] = await Promise.all([target.state(Number(params.scrollbackRows ?? 200)), target.info()])
      return { state, info, receivedOffset: target.receivedOffset, gapBytes: target.gapBytes, replayedBytes: target.replayedBytes, restoredFrom: target.restoredFrom, checkpointsDeferred: target.checkpointsDeferred }
    },

    'slim.checkpoint': async (params) => {
      const target = session(params.terminal)
      await target.checkpoint()
      return { appliedOffset: target.appliedOffset }
    },

    'slim.stats': () => ({ checkpoints: checkpointSamples }),

    'slim.resize': async (params, context) => {
      const size = viewportSize(params)
      if (!size) throw new RpcError('invalid_argument', 'cols and rows must be a size a terminal can take')
      await sizes.legacyClaim(session(params.terminal), 'slim.resize', size, deviceName(context))
      return {}
    },

    'slim.signal': async (params) => {
      await session(params.terminal).signal(String(params.signal), params.target === 'child' ? 'child' : 'foreground')
      return {}
    }
  }
}

/** Streams served over the WebSocket. */
export function createSessionStreams(runtime: Runtime): Record<string, StreamingHandler> {
  const { catalog, subscriptions } = runtime
  return {
    'session.tabs.subscribe': (params, context, emit) => {
      const worktree = catalog.resolveWorktree(String(params.worktree ?? ''))
      if (!worktree) throw new RpcError('selector_not_found', `no workspace ${String(params.worktree)}`)
      return holdStream(subscriptions, context, `tabs:${worktree.id}`, () => {
        let tabs = ''
        const publish = (type: 'snapshot' | 'updated') => {
          const snapshot = catalog.tabSnapshot(worktree)
          const next = JSON.stringify(snapshot.tabs)
          if (type === 'updated' && next === tabs) return
          tabs = next
          emit({ type, ...snapshot })
        }
        const changed = () => publish('updated')
        catalog.on('changed', changed)
        publish('snapshot')
        return () => catalog.off('changed', changed)
      })
    }
  }
}
