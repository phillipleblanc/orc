import type { Group, HostRows } from './group.ts'
import { RpcError, type CallContext, type Handlers } from './rpc-server.ts'
import type { StreamingHandler } from './websocket-server.ts'

/** Methods about one session, and the parameter that names it. */
const ADDRESSED: Record<string, string> = {
  'terminal.close': 'terminal', 'terminal.send': 'terminal', 'terminal.rename': 'terminal', 'terminal.restart': 'terminal',
  'terminal.markWaiting': 'terminal', 'terminal.agentStatus': 'terminal', 'slim.screen': 'terminal',
  'agent.send': 'to', 'agent.status': 'name', 'agent.wait': 'name',
  'brief.refresh': 'name', 'brief.dismiss': 'name', 'pr.watch': 'name', 'pr.unwatch': 'name'
}
/** Methods that make something on the host their `host` parameter names. */
const ON_HOST = ['terminal.create', 'agent.spawn', 'repo.add', 'mcp.list']
/** Lists that include every host's rows when asked with `hosts: true`. */
const LISTS: Record<string, keyof HostRows> = { 'terminal.list': 'terminals', 'agent.list': 'agents', 'brief.list': 'briefs', 'repo.list': 'repos' }

/**
 * Wraps `raw` so that requests reach the host they are about. A session is named `NAME@HOST`, or by a name only
 * one host has; a name this runtime has means its own session. A message to a host that is offline waits until
 * it is back.
 */
export function addressedHandlers(group: Group, raw: Handlers, isLocal: (target: string) => boolean): Handlers {
  const send = async (host: string, method: string, params: Record<string, any>) => {
    // A message says where its sender runs, so the agent can answer it.
    const forwarded = method === 'agent.send' ? { ...params, from: senderHere(group, params.from) } : params
    try {
      return await group.forward(host, method, forwarded)
    } catch (error) {
      if (method === 'agent.send' && (error as RpcError).code === 'offline') return group.enqueue(host, method, forwarded)
      throw error
    }
  }
  const wrapped: Handlers = {}
  for (const [method, key] of Object.entries(ADDRESSED)) {
    const handler = raw[method]
    if (!handler) continue
    wrapped[method] = (params, context) => {
      const value = params[key]
      if (!group.active || typeof value !== 'string') return handler(params, context)
      const at = value.lastIndexOf('@')
      if (at > 0 && group.knows(value.slice(at + 1))) {
        const host = value.slice(at + 1)
        const named = { ...params, [key]: value.slice(0, at) }
        return host === group.name ? handler(named, context) : send(host, method, named)
      }
      if (isLocal(value)) return handler(params, context)
      const hosts = group.hostsWith(value)
      if (hosts.length === 1) return send(hosts[0], method, params)
      if (hosts.length > 1) throw new RpcError('ambiguous', `${value} runs on more than one host; name one of ${hosts.map((host) => `${value}@${host}`).join(', ')}`)
      return handler(params, context)
    }
  }
  for (const method of ON_HOST) {
    const handler = raw[method]
    if (!handler) continue
    wrapped[method] = (params, context) => {
      const { host, ...rest } = params
      if (typeof host !== 'string' || !host || host === group.name) return handler(rest, context)
      if (!group.knows(host)) throw new RpcError('unknown_host', `there is no host ${host} in this group`)
      return group.forward(host, method, rest)
    }
  }
  // A notification a session here asks for is shown on every host.
  if (raw['notify.post']) {
    const post = raw['notify.post']
    wrapped['notify.post'] = async (params, context) => {
      const result = await post(params, context) as { notification?: { session: string | null; message: string; at: number } }
      if (result?.notification) group.share({ session: result.notification.session, message: result.notification.message, at: result.notification.at })
      return result
    }
  }
  for (const [method, kind] of Object.entries(LISTS)) {
    const handler = raw[method]
    if (!handler) continue
    wrapped[method] = async (params, context) => {
      const { hosts, ...rest } = params
      const result = await handler(rest, context) as Record<string, any>
      if (hosts !== true || !group.active) return result
      const rows = group.merged(kind, Array.isArray(result[kind]) ? result[kind] : [])
      return { ...result, [kind]: rows, ...(typeof result.totalCount === 'number' ? { totalCount: rows.length } : {}) }
    }
  }
  return { ...raw, ...wrapped }
}

/** `host.*` for the owner, on the local socket: inviting and joining. */
export function groupAdminHandlers(group: Group, port: () => number): Handlers {
  return {
    'host.invite': (params) => group.invite(String(params.name ?? ''), String(params.address ?? ''), port()),
    'host.join': (params) => group.join(String(params.link ?? ''), String(params.name ?? '')),
    'host.rename': (params) => group.rename(String(params.name ?? '')),
    'host.connection': (params) => group.connection(String(params.host ?? '')),
    'host.list': () => group.list()
  }
}

/** `host.*` for a group's members, over the WebSocket. */
export function groupHandlers(group: Group): { handlers: Handlers; streaming: Record<string, StreamingHandler> } {
  return {
    handlers: {
      'host.list': () => group.list(),
      'host.publish': (params, context: CallContext) => group.publish(params, context),
      'host.reply': (params, context: CallContext) => group.reply(params, context),
      'host.forward': (params, context: CallContext) => group.relay(params, context),
      'host.notify': (params, context: CallContext) => group.notify(params, context)
    },
    streaming: {
      'host.link': (params, context, emit) => group.link(params, context, emit)
    }
  }
}

function senderHere(group: Group, from: unknown): string {
  const name = typeof from === 'string' && from ? from : 'orc'
  return name.includes('@') ? name : `${name}@${group.name}`
}
