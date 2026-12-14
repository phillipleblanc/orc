import { StringDecoder } from 'node:string_decoder'
import { RpcError, type Handlers } from './rpc-server.ts'
import type { SessionStore } from './session-store.ts'
import { holdStream, type ConnectionSubscriptions } from './subscriptions.ts'
import { encodeFrame, jsonPayload, Opcode, textPayloads } from './terminal-frames.ts'
import type { RelayStream, TerminalRelay } from './terminal-relay.ts'
import { phoneViewer, type Size, type TerminalSizes } from './terminal-sizes.ts'
import type { Subscriber, TerminalSession } from './terminal-session.ts'
import type { StreamingHandler } from './websocket-server.ts'

// Phones decode each frame on its own, so frames end on character boundaries and stay small.
const FRAME_TEXT_LIMIT = 48 * 1024
const PHONE_SCROLLBACK_ROWS = 1000
// First stream id handed out per connection; `terminal.multiplex` clients choose small ids themselves.
const FIRST_STREAM_ID = 1000
/** A phone's viewport, clamped to the sizes a PTY can usefully take. */
export function phoneViewport(viewport: unknown): { cols: number; rows: number } | null {
  const value = viewport as { cols?: unknown; rows?: unknown } | null
  const cols = Number(value?.cols)
  const rows = Number(value?.rows)
  if (!Number.isFinite(cols) || !Number.isFinite(rows)) return null
  return { cols: Math.min(240, Math.max(20, Math.round(cols))), rows: Math.min(120, Math.max(8, Math.round(rows))) }
}

/**
 * A phone's view of `session`, as the Orca mobile app's frames: a snapshot with scrollback, then output on character
 * boundaries, and size and display-mode changes. A `viewport` fits the PTY to the phone first (see `TerminalSizes`).
 * `subscribed` is told the size once the snapshot is taken, and `finish` when the session exits. Returns the stop.
 */
export function phoneStream(session: TerminalSession, sizes: TerminalSizes, viewer: string, viewport: Size | null,
  send: (opcode: number, seq: number, payload?: Uint8Array) => void, subscribed: (event: Record<string, unknown>) => void, finish: () => void): () => void {
  const decoder = new StringDecoder('utf8')
  let started = false
  let active = true
  const subscriber: Subscriber = {
    snapshot: (screen) => {
      if (!started) {
        started = true
        subscribed({ type: 'subscribed', lines: [], truncated: false, cols: screen.cols, rows: screen.rows, displayMode: sizes.displayMode(session), seq: screen.offset })
      }
      send(Opcode.SnapshotStart, screen.offset, jsonPayload({
        kind: 'scrollback', cols: screen.cols, rows: screen.rows, displayMode: sizes.displayMode(session), seq: screen.offset, truncated: false, truncatedByByteBudget: false
      }))
      for (const chunk of textPayloads(screen.data, FRAME_TEXT_LIMIT)) send(Opcode.SnapshotChunk, screen.offset, chunk)
      send(Opcode.SnapshotEnd, screen.offset)
    },
    output: (bytes, offset) => {
      const text = decoder.write(bytes)
      if (text) for (const chunk of textPayloads(text, FRAME_TEXT_LIMIT)) send(Opcode.Output, offset, chunk)
    },
    resized: (cols, rows) => send(Opcode.Resized, session.appliedOffset,
      jsonPayload({ cols, rows, displayMode: sizes.displayMode(session), reason: 'resize', seq: session.appliedOffset })),
    exited: () => finish()
  }
  // The menu's label follows the mode, which changes without a resize when the sizes match.
  const modeChanged = (changed: unknown) => {
    if (changed !== session || !started) return
    send(Opcode.Resized, session.appliedOffset, jsonPayload({
      cols: session.cols, rows: session.rows, displayMode: sizes.displayMode(session), reason: 'mode-change', seq: session.appliedOffset
    }))
  }
  sizes.on('mode', modeChanged)
  void (async () => {
    if (viewport) {
      await sizes.phoneFit(session, viewer, viewport).catch(() => {})
      if (!active) return
    }
    if (active) await session.subscribe(subscriber, PHONE_SCROLLBACK_ROWS)
  })()
  return () => {
    active = false
    sizes.off('mode', modeChanged)
    session.unsubscribe(subscriber)
    sizes.phoneLeft(session, viewer)
  }
}

/**
 * `terminal.subscribe`, the per-terminal stream the Orca mobile app uses: `subscribed`, a binary
 * snapshot, then binary output. A phone's viewport resizes the PTY to fit it, ahead of any desktop (see `TerminalSizes`). A subscription with
 * `mobileInputLeaseOnly` carries no output; it only holds the chat composer's input lease open.
 *
 * With `relay`, a subscription to another host's terminal is served by that host (a phone subscription of its
 * `terminal.multiplex`), and the phone's viewport updates follow it there.
 */
export function mobileTerminalMethods(store: SessionStore, subscriptions: ConnectionSubscriptions, sizes: TerminalSizes,
  relay?: () => TerminalRelay | undefined): { handlers: Handlers; streaming: Record<string, StreamingHandler> } {
  const nextStreamId = new Map<string, number>()
  /** Other hosts' terminals that phones here view, by viewer. */
  const relayed = new Map<string, RelayStream>()
  const allocate = (context: { connectionId: string; onClose: (handler: () => void) => void }) => {
    const streamId = nextStreamId.get(context.connectionId) ?? FIRST_STREAM_ID
    nextStreamId.set(context.connectionId, streamId + 1)
    context.onClose(() => nextStreamId.delete(context.connectionId))
    return streamId
  }
  return {
    handlers: {
      'terminal.unsubscribe': (params, context) => {
        const unsubscribed = typeof params.subscriptionId === 'string' && subscriptions.cancel(context.connectionId, `terminal:${params.subscriptionId}`)
        return { unsubscribed }
      },
      'terminal.updateViewport': async (params, context) => {
        const session = typeof params.terminal === 'string' ? store.get(params.terminal) : undefined
        const remote = session ? undefined : relayed.get(phoneViewer(context.connectionId, String(params.terminal), String(params.client?.id ?? context.connectionId)))
        if (!session && !remote) throw new RpcError('not_found', `no terminal ${String(params.terminal)}`)
        const viewport = phoneViewport(params.viewport)
        if (!viewport) throw new RpcError('invalid_argument', 'viewport is required')
        if (remote) {
          remote.frame(Opcode.ClaimViewport, 0, jsonPayload(viewport))
          return { updated: true, applied: true, seq: 0 }
        }
        if (!session) throw new RpcError('not_found', `no terminal ${String(params.terminal)}`)
        // Only a phone already viewing the terminal refits it; others resubscribe with their viewport.
        const viewer = phoneViewer(context.connectionId, session.handle, String(params.client?.id ?? context.connectionId))
        if (!sizes.viewing(session, viewer)) return { updated: false, applied: false, seq: session.appliedOffset }
        await sizes.phoneFit(session, viewer, viewport)
        return { updated: true, applied: sizes.displayMode(session) === 'auto', seq: session.appliedOffset }
      },
      // The terminal menu's Switch to Desktop and Switch to Phone.
      'terminal.setDisplayMode': async (params, context) => {
        const session = typeof params.terminal === 'string' ? store.get(params.terminal) : undefined
        if (!session) throw new RpcError('not_found', `no terminal ${String(params.terminal)}`)
        if (params.mode !== 'auto' && params.mode !== 'desktop') throw new RpcError('invalid_argument', 'mode must be auto or desktop')
        const viewer = params.client?.id ? phoneViewer(context.connectionId, session.handle, String(params.client.id)) : undefined
        await sizes.setDisplayMode(session, params.mode, viewer, phoneViewport(params.viewport) ?? undefined)
        return { mode: sizes.displayMode(session), seq: session.appliedOffset }
      }
    },
    streaming: {
      'terminal.subscribe': (params, context, emit) => {
        const terminal = String(params.terminal ?? '')
        const clientId = String(params.client?.id ?? context.connectionId)
        const key = `terminal:${terminal}:${clientId}`
        const viewport = params.client?.type === 'mobile' ? phoneViewport(params.viewport) : null
        let session = store.get(terminal)
        const routes = session ? undefined : relay?.()
        const route = routes?.route(terminal)
        if (route?.host) {
          const host = route.host
          const streamId = allocate(context)
          const viewer = phoneViewer(context.connectionId, terminal, clientId)
          return holdStream(subscriptions, context, key, (finish) => {
            let remote: RelayStream
            try {
              remote = routes!.open(host, { terminal: route.terminal, client: { id: clientId, type: 'mobile' }, viewport: viewport ?? undefined }, {
                frame: (opcode, seq, payload) => opcode === Opcode.Error ? finish() : context.sendBinary(encodeFrame(opcode, streamId, seq, payload)),
                event: (event) => { if (event.type === 'subscribed') emit({ ...event, streamId }) },
                closed: () => finish()
              })
            } catch {
              // Its host is away; the phone subscribes again.
              return finish()
            }
            relayed.set(viewer, remote)
            return () => {
              if (relayed.get(viewer) === remote) relayed.delete(viewer)
              remote.close()
            }
          })
        }
        if (route) session = store.get(route.terminal)
        if (!session || !session.connected) {
          emit({ type: 'subscribed', streamId: null, lines: [], truncated: false })
          return Promise.resolve()
        }
        const shown = session
        if (params.capabilities?.mobileInputLeaseOnly === 1) {
          return holdStream(subscriptions, context, key, (finish) => {
            emit({ type: 'subscribed', streamId: null, lines: [], truncated: false })
            shown.once('exit', finish)
            return () => shown.off('exit', finish)
          })
        }
        const viewer = phoneViewer(context.connectionId, session.handle, clientId)
        const streamId = allocate(context)
        const send = (opcode: number, seq: number, payload?: Uint8Array) => context.sendBinary(encodeFrame(opcode, streamId, seq, payload))
        return holdStream(subscriptions, context, key, (finish) => phoneStream(shown, sizes, viewer, viewport, send, (event) => emit({ ...event, streamId }), finish))
      }
    }
  }
}
