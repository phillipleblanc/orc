import { RpcError } from './rpc-server.ts'
import { encodeFrame, jsonPayload, Opcode, type TerminalFrame } from './terminal-frames.ts'

/**
 * Stream ids on a group link. A member's subscriptions to the primary's `terminal.multiplex` take ids below
 * REVERSE_STREAMS; the primary's subscriptions to the multiplex its member serves over the same connection take ids
 * from it up, so frames in either direction never mistake one for the other.
 */
export const FORWARD_STREAMS = 1
export const REVERSE_STREAMS = 0x80000000
const LAST_STREAM = 0xffffffff

/** Where a relayed stream's frames and events go. */
export type RelaySink = {
  frame(opcode: number, seq: number, payload: Buffer): void
  /** A multiplex event of the stream, such as `subscribed`. */
  event(event: Record<string, unknown>): void
  /** The stream ended: its session exited, or the host became unreachable (`error`). */
  closed(error?: { code: string; message: string }): void
}

/** A subscription to another host's terminal. */
export type RelayStream = {
  /** Sends a client frame (input, a viewport claim, a snapshot request) to the terminal. */
  frame(opcode: number, seq: number, payload: Buffer): void
  close(): void
}

/** Opens subscriptions to terminals on other hosts. */
export type TerminalRelay = {
  /**
   * The host a terminal selector names and the selector there: `NAME@HOST`, or a handle or name only one other host
   * has. `host` is absent for `NAME@` this host.
   */
  route(terminal: string): { host?: string; terminal: string } | null
  /** Throws `offline` or `unknown_host` when the host cannot be reached now. */
  open(host: string, request: Record<string, unknown>, sink: RelaySink): RelayStream
}

/**
 * One direction's relayed subscriptions over one connection to a `terminal.multiplex`: it subscribes on the
 * other side's control stream, passes frames both ways under the ids it chose, and hands the other side's events
 * to the subscription they name.
 */
export class RelayChannel {
  private readonly streams = new Map<number, { sink: RelaySink; unlisten: () => void }>()
  private readonly send: (frame: Uint8Array) => void
  private readonly listen: (streamId: number, handler: (frame: TerminalFrame) => void) => () => void
  private readonly first: number
  private readonly last: number
  private next: number
  private ended: { code: string; message: string } | null = null

  /** `first` is FORWARD_STREAMS or REVERSE_STREAMS, the half of the ids this channel takes. */
  constructor(send: (frame: Uint8Array) => void, listen: (streamId: number, handler: (frame: TerminalFrame) => void) => () => void, first: number) {
    this.send = send
    this.listen = listen
    this.first = first
    this.last = first === REVERSE_STREAMS ? LAST_STREAM : REVERSE_STREAMS - 1
    this.next = first
  }

  open(request: Record<string, unknown>, sink: RelaySink): RelayStream {
    if (this.ended) throw new RpcError(this.ended.code, this.ended.message)
    const id = this.allocate()
    const unlisten = this.listen(id, (frame) => this.receive(id, frame))
    this.streams.set(id, { sink, unlisten })
    this.send(encodeFrame(Opcode.Subscribe, 0, 0, jsonPayload({ ...request, streamId: id })))
    return {
      frame: (opcode, seq, payload) => { if (this.streams.has(id)) this.send(encodeFrame(opcode, id, seq, payload)) },
      close: () => { if (this.drop(id)) this.send(encodeFrame(Opcode.Unsubscribe, id, 0)) }
    }
  }

  /** A multiplex event from the other side, for the subscription its `streamId` names. */
  event(event: Record<string, unknown>): void {
    const id = Number(event.streamId)
    const stream = this.streams.get(id)
    if (!stream) return
    if (event.type === 'end') {
      this.drop(id)
      stream.sink.closed()
    } else {
      stream.sink.event(event)
    }
  }

  /** The connection ended: every subscription on it ends with `error`, and later ones are refused with it. */
  close(error: { code: string; message: string }): void {
    this.ended = error
    for (const [id, stream] of [...this.streams]) {
      this.drop(id)
      stream.sink.closed(error)
    }
  }

  private receive(id: number, frame: TerminalFrame): void {
    const stream = this.streams.get(id)
    if (!stream) return
    // An error is the last frame of a subscription the other side refused.
    if (frame.opcode === Opcode.Error) this.drop(id)
    stream.sink.frame(frame.opcode, frame.seq, frame.payload)
  }

  private drop(id: number): boolean {
    const stream = this.streams.get(id)
    if (!stream) return false
    this.streams.delete(id)
    stream.unlisten()
    return true
  }

  private allocate(): number {
    for (;;) {
      const id = this.next
      this.next = id >= this.last ? this.first : id + 1
      if (!this.streams.has(id)) return id
    }
  }
}
