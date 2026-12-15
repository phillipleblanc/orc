import { randomUUID } from 'node:crypto'
import nacl from 'tweetnacl'
import WebSocket from 'ws'
import { E2EEChannel } from './e2ee.ts'
import { RpcError } from './rpc-server.ts'
import { decodeFrame, type TerminalFrame } from './terminal-frames.ts'

/** What a pairing link carries: where the runtime listens, the grant's token and the runtime's public key. */
export type PairingOffer = { endpoint: string; deviceToken: string; publicKeyB64: string; scope?: string; pairedDeviceId?: string }

export function parsePairingLink(link: string): PairingOffer {
  const code = new URL(link).searchParams.get('code')
  if (!code) throw new RpcError('invalid_argument', 'not an Orc pairing link')
  const offer = JSON.parse(Buffer.from(code, 'base64url').toString('utf8'))
  if (typeof offer?.endpoint !== 'string' || typeof offer.deviceToken !== 'string' || typeof offer.publicKeyB64 !== 'string') {
    throw new RpcError('invalid_argument', 'not an Orc pairing link')
  }
  return offer
}

const HANDSHAKE_TIMEOUT_MS = 10_000

/** How often a connection checks that the other runtime still answers, and how long it may go without an answer. */
export type Liveness = { pingMs: number; silentMs: number }
const LIVENESS: Liveness = { pingMs: 15_000, silentMs: 45_000 }

/**
 * A connection to another runtime's WebSocket as one of its devices: the E2EE v1 handshake, JSON requests and
 * streams. Requests in flight fail when the connection closes. A connection whose other runtime stops answering its
 * pings closes, though that runtime's own messages may still arrive.
 */
export class PeerClient {
  private readonly socket: WebSocket
  private readonly channel: E2EEChannel
  private readonly token: string
  private readonly pending = new Map<string, { resolve: (value: any) => void; reject: (error: Error) => void; timer: NodeJS.Timeout }>()
  private readonly streams = new Map<string, (event: any) => void>()
  private readonly frameHandlers = new Map<number, (frame: TerminalFrame) => void>()
  private readonly closeHandlers: (() => void)[] = []
  private closedFlag = false
  private readonly liveness: NodeJS.Timeout

  private constructor(socket: WebSocket, channel: E2EEChannel, token: string, liveness: Liveness) {
    this.socket = socket
    this.channel = channel
    this.token = token
    let answered = Date.now()
    let buffered = 0
    socket.on('pong', () => { answered = Date.now() })
    this.liveness = setInterval(() => {
      // A large message still leaving holds the ping behind it.
      if (socket.bufferedAmount < buffered) answered = Date.now()
      buffered = socket.bufferedAmount
      if (Date.now() - answered > liveness.silentMs) return socket.terminate()
      if (socket.readyState === WebSocket.OPEN) socket.ping()
    }, liveness.pingMs)
    this.liveness.unref()
    socket.on('message', (data: Buffer, isBinary: boolean) => {
      if (isBinary) {
        const frame = decodeFrame(channel.open(data) ?? Buffer.alloc(0))
        if (frame) this.frameHandlers.get(frame.streamId)?.(frame)
        return
      }
      const opened = channel.open(Buffer.from(data.toString('utf8'), 'base64'))
      if (!opened) return
      let message: any
      try { message = JSON.parse(opened.toString('utf8')) } catch { return }
      const stream = this.streams.get(message.id)
      if (stream) {
        if (!message.ok) return stream({ type: 'error', error: message.error })
        // A multiplex's `end` that names a `streamId` ends that subscription only.
        if (message.result?.type === 'end' && message.result.streamId === undefined) this.streams.delete(message.id)
        return stream(message.result)
      }
      const waiter = this.pending.get(message.id)
      if (!waiter) return
      this.pending.delete(message.id)
      clearTimeout(waiter.timer)
      if (message.ok) waiter.resolve(message.result)
      else waiter.reject(new RpcError(message.error?.code ?? 'internal_error', message.error?.message ?? 'the other runtime refused the request'))
    })
    socket.on('close', () => {
      this.closedFlag = true
      clearInterval(this.liveness)
      for (const [id, waiter] of this.pending) {
        clearTimeout(waiter.timer)
        waiter.reject(new RpcError('offline', 'the connection to the other runtime closed'))
        this.pending.delete(id)
      }
      for (const [id, stream] of this.streams) {
        this.streams.delete(id)
        stream({ type: 'end' })
      }
      for (const handler of this.closeHandlers.splice(0)) handler()
    })
  }

  static connect(offer: PairingOffer, liveness = LIVENESS): Promise<PeerClient> {
    return new Promise((resolve, reject) => {
      const socket = new WebSocket(offer.endpoint, { handshakeTimeout: HANDSHAKE_TIMEOUT_MS })
      const keys = nacl.box.keyPair()
      const channel = new E2EEChannel(Buffer.from(offer.publicKeyB64, 'base64'), keys.secretKey)
      let stage = 0
      const timer = setTimeout(() => { socket.terminate(); reject(new RpcError('offline', 'the other runtime did not answer in time')) }, HANDSHAKE_TIMEOUT_MS)
      const fail = (error: Error) => {
        clearTimeout(timer)
        socket.removeAllListeners()
        socket.on('error', () => {})
        socket.terminate()
        reject(error instanceof RpcError ? error : new RpcError('offline', error.message))
      }
      socket.once('error', fail)
      socket.once('close', (code) => fail(new RpcError(code === 4001 ? 'unauthorized' : 'offline', `the other runtime closed the connection (${code})`)))
      socket.on('open', () => socket.send(JSON.stringify({ type: 'e2ee_hello', publicKeyB64: Buffer.from(keys.publicKey).toString('base64') })))
      const onHandshake = (data: Buffer) => {
        if (stage === 0) {
          let ready: any
          try { ready = JSON.parse(data.toString('utf8')) } catch { ready = null }
          if (ready?.type !== 'e2ee_ready') return fail(new RpcError('offline', 'the other runtime did not start the handshake'))
          stage = 1
          socket.send(channel.seal(Buffer.from(JSON.stringify({ type: 'e2ee_auth', deviceToken: offer.deviceToken }))).toString('base64'))
          return
        }
        const opened = channel.open(Buffer.from(data.toString('utf8'), 'base64'))
        let reply: any = null
        try { reply = opened && JSON.parse(opened.toString('utf8')) } catch { reply = null }
        socket.off('message', onHandshake)
        if (reply?.type !== 'e2ee_authenticated') return fail(new RpcError('unauthorized', 'the other runtime refused this grant'))
        clearTimeout(timer)
        socket.removeAllListeners('close')
        socket.removeAllListeners('error')
        socket.on('error', () => {})
        resolve(new PeerClient(socket, channel, offer.deviceToken, liveness))
      }
      socket.on('message', onHandshake)
    })
  }

  get closed(): boolean {
    return this.closedFlag
  }

  request(method: string, params: Record<string, unknown> = {}, timeoutMs = 60_000): Promise<any> {
    if (this.closedFlag) return Promise.reject(new RpcError('offline', 'the connection to the other runtime is closed'))
    const id = randomUUID()
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id)
        reject(new RpcError('timeout', `the other runtime did not answer ${method} in time`))
      }, timeoutMs)
      this.pending.set(id, { resolve, reject, timer })
      this.send({ id, method, params, deviceToken: this.token })
    })
  }

  /** Delivers a stream's events, then `{type: 'end'}`, or `{type: 'error'}` if it is refused. */
  subscribe(method: string, params: Record<string, unknown>, onEvent: (event: any) => void): void {
    const id = randomUUID()
    this.streams.set(id, onEvent)
    this.send({ id, method, params, deviceToken: this.token })
  }

  onClose(handler: () => void): void {
    if (this.closedFlag) handler()
    else this.closeHandlers.push(handler)
  }

  /** Sends a binary terminal frame. */
  sendBinary(frame: Uint8Array): void {
    if (this.socket.readyState === WebSocket.OPEN) this.socket.send(this.channel.seal(frame), { binary: true })
  }

  /** Receives the binary terminal frames of `streamId` until the returned function is called. */
  onFrames(streamId: number, handler: (frame: TerminalFrame) => void): () => void {
    this.frameHandlers.set(streamId, handler)
    return () => { if (this.frameHandlers.get(streamId) === handler) this.frameHandlers.delete(streamId) }
  }

  close(): void {
    this.socket.close()
  }

  private send(value: unknown): void {
    if (this.socket.readyState === WebSocket.OPEN) this.socket.send(this.channel.seal(Buffer.from(JSON.stringify(value))).toString('base64'))
  }
}
