import assert from 'node:assert/strict'
import { once } from 'node:events'
import type { AddressInfo } from 'node:net'
import { test } from 'node:test'
import { setTimeout as sleep } from 'node:timers/promises'
import nacl from 'tweetnacl'
import { WebSocketServer } from 'ws'
import { E2EEChannel } from '../src/e2ee.ts'
import { PeerClient } from '../src/peer-client.ts'

/**
 * A runtime's WebSocket that completes the E2EE handshake and then sends a message every 50 ms. With `answers` false
 * it never answers pings, as when what the other side sends stops reaching it.
 */
async function talkingRuntime(answers: boolean) {
  const keys = nacl.box.keyPair()
  const server = new WebSocketServer({ host: '127.0.0.1', port: 0, autoPong: answers })
  server.on('connection', (socket) => {
    let channel: E2EEChannel | null = null
    let authenticated = false
    socket.on('message', (data) => {
      if (!channel) {
        const hello = JSON.parse(data.toString())
        channel = new E2EEChannel(Buffer.from(hello.publicKeyB64, 'base64'), keys.secretKey)
        socket.send(JSON.stringify({ type: 'e2ee_ready' }))
        return
      }
      if (authenticated) return
      authenticated = true
      const sealed = (value: unknown) => channel!.seal(Buffer.from(JSON.stringify(value))).toString('base64')
      socket.send(sealed({ type: 'e2ee_authenticated' }))
      const talking = setInterval(() => socket.send(sealed({ id: 'another-request', ok: true, result: {} })), 50)
      socket.on('close', () => clearInterval(talking))
    })
  })
  await once(server, 'listening')
  const offer = { endpoint: `ws://127.0.0.1:${(server.address() as AddressInfo).port}`, deviceToken: 'grant', publicKeyB64: Buffer.from(keys.publicKey).toString('base64') }
  const stop = () => { for (const socket of server.clients) socket.terminate(); server.close() }
  return { offer, stop }
}

test('a connection closes when the other runtime stops answering its pings, though its messages still arrive', async (t) => {
  const liveness = { pingMs: 100, silentMs: 500 }
  const answering = await talkingRuntime(true)
  const silent = await talkingRuntime(false)
  t.after(() => { answering.stop(); silent.stop() })
  const healthy = await PeerClient.connect(answering.offer, liveness)
  const stuck = await PeerClient.connect(silent.offer, liveness)
  t.after(() => { healthy.close(); stuck.close() })

  const started = Date.now()
  const closed = new Promise<number>((resolve) => stuck.onClose(() => resolve(Date.now() - started)))
  await assert.rejects(stuck.request('host.list', {}, 10_000), { code: 'offline' })
  assert.ok(await closed < 2_000, 'the connection closed soon after its pings went unanswered')
  await sleep(1_000)
  assert.equal(healthy.closed, false, 'a runtime that answers its pings keeps its connection')
})
