import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { createServer, type AddressInfo } from 'node:net'
import { join } from 'node:path'
import { test } from 'node:test'
import { pairingLink } from '../src/devices.ts'
import { Opcode, type TerminalFrame } from '../src/terminal-frames.ts'
import { destroyProfile, Frontend, makeProfile, sleep, until } from './harness.ts'
import { connectWithGrant, parsePairingLink, RuntimeClient } from './runtime-client.ts'

type Rpc = (method: string, params?: Record<string, unknown>) => Promise<any>

/** The sessions `rpc`'s runtime lists across the group, by name, with their host and whether it is reachable. */
async function listed(rpc: Rpc): Promise<Record<string, { host: string; online: boolean }>> {
  const { terminals } = await rpc('terminal.list', { hosts: true })
  return Object.fromEntries(terminals.map((row: any) => [row.title, { host: row.host, online: row.hostOnline }]))
}

/** The text on a session's screen; each cell of `slim.screen`'s lines is its character, \u0001 and its attributes. */
async function screenOf(rpc: Rpc, name: string): Promise<string> {
  const { state } = await rpc('slim.screen', { terminal: name })
  return state.normal.map((line: string) => line.slice(1).split(';').map((cell) => cell.split('\u0001')[0]).join('')).join('\n')
}

test('runtimes in a group list each other\'s sessions, forward requests by host, and queue messages for a host that is away', async (t) => {
  const profiles = await Promise.all([makeProfile(), makeProfile(), makeProfile()])
  t.after(() => Promise.all(profiles.map(destroyProfile)))
  const [primaryProfile, laptopProfile, deskProfile] = profiles
  const primary = await Frontend.start(primaryProfile)
  const laptop = await Frontend.start(laptopProfile)
  let desk = await Frontend.start(deskProfile)
  t.after(() => Promise.all([primary, laptop, desk].map((frontend) => frontend.kill('SIGKILL'))))
  const P: Rpc = primary.rpc.bind(primary), L: Rpc = laptop.rpc.bind(laptop)
  let D: Rpc = desk.rpc.bind(desk)

  // Alone, a runtime lists only its own sessions, untagged.
  await P('terminal.create', { name: 'alpha', command: 'cat' })
  assert.deepEqual((await P('terminal.list', { hosts: true })).terminals.map((row: any) => [row.title, row.host]), [['alpha', undefined]])
  assert.equal((await P('host.list')).role, 'alone')

  let home = (await P('host.list')).name
  for (const [rpc, name] of [[L, 'laptop'], [D, 'desk']] as const) {
    const { link, primary: invitedBy } = await P('host.invite', { name, address: '127.0.0.1' })
    assert.equal(invitedBy, home)
    const joined = await rpc('host.join', { link, name })
    assert.deepEqual([joined.role, joined.primary, joined.connected], ['member', home, true])
  }
  await assert.rejects(P('host.invite', { name: 'laptop', address: '127.0.0.1' }), { code: 'in_use' })
  // The primary takes another name, which its members learn; a member keeps the name it was given.
  const renamed = await P('host.rename', { name: 'home' })
  assert.equal(renamed.name, 'home')
  await until(async () => (await L('host.list')).primary === 'home' ? true : null, 10_000, 'the laptop learning the primary\'s new name')
  await assert.rejects(L('host.rename', { name: 'other' }), { code: 'forbidden' })
  home = 'home'
  await assert.rejects(L('host.invite', { name: 'other', address: '127.0.0.1' }), { code: 'forbidden' })

  await L('terminal.create', { name: 'beta', command: 'cat' })
  await D('terminal.create', { name: 'gamma', command: 'cat' })
  await D('terminal.create', { name: 'epsilon', command: 'cat' })
  await P('terminal.create', { name: 'delta', command: 'cat' })
  await D('terminal.create', { name: 'delta', command: 'cat' })

  // Every runtime lists every host's sessions, each tagged with its host.
  const everywhere = { alpha: home, beta: 'laptop', gamma: 'desk', epsilon: 'desk' }
  for (const rpc of [P, L, D]) {
    await until(async () => {
      const rows = await listed(rpc)
      return Object.entries(everywhere).every(([name, host]) => rows[name]?.host === host && rows[name]?.online) ? rows : null
    }, 15_000, 'every host listing every session')
  }
  // Each names its own host, so a client tells its own sessions from the others'.
  assert.deepEqual(await Promise.all([P, L, D].map(async (rpc) => (await rpc('terminal.list', { hosts: true })).host)), [home, 'laptop', 'desk'])
  // Without asking for hosts, a runtime lists only its own, as clients that know nothing of groups expect.
  assert.deepEqual((await L('terminal.list')).terminals.map((row: any) => row.title), ['beta'])

  // A member reaches the primary's session by a name only it has, and the primary reaches a member's.
  await L('terminal.send', { terminal: 'alpha', text: 'typed-from-laptop', enter: true })
  await until(async () => (await screenOf(P, 'alpha')).includes('typed-from-laptop'), 10_000, 'the laptop typing into alpha')
  await P('terminal.send', { terminal: 'beta@laptop', text: 'typed-from-primary', enter: true })
  await until(async () => (await screenOf(L, 'beta')).includes('typed-from-primary'), 10_000, 'the primary typing into beta')
  // One member reaches another through the primary.
  await L('terminal.send', { terminal: 'gamma@desk', text: 'typed-across', enter: true })
  await until(async () => (await screenOf(D, 'gamma')).includes('typed-across'), 10_000, 'the laptop typing into gamma on the desk')
  // A name two other hosts have must say which; a name this runtime has is its own.
  await assert.rejects(L('terminal.send', { terminal: 'delta', text: 'x' }), { code: 'ambiguous' })
  assert.equal((await D('terminal.send', { terminal: 'delta', text: 'local' })).send.accepted, true)
  // A notification a session asks for is shown on every host, under SESSION@HOST.
  await D('notify.post', { name: 'gamma', message: 'desk finished' })
  for (const [rpc, label] of [[L, 'laptop'], [P, 'primary']] as const) {
    await until(async () => (await rpc('notify.since', {})).notifications.some((note: any) => note.session === 'gamma@desk' && note.message === 'desk finished') ? true : null,
      10_000, `the ${label} showing the desk's notification`)
  }
  // A member says where it reaches the primary; of another host, only that the group has it.
  const direct = await L('host.connection', { host: home })
  assert.deepEqual([direct.known, typeof direct.endpoint, typeof direct.deviceToken], [true, 'string', 'string'])
  assert.deepEqual(await L('host.connection', { host: 'desk' }), { known: true, name: 'desk' })
  assert.deepEqual(await P('host.connection', { host: 'laptop' }), { known: true, name: 'laptop' })
  assert.deepEqual(await L('host.connection', { host: 'nowhere' }), { known: false })
  // Closing by host ends the session there, and the asker's next list no longer has it.
  await P('terminal.close', { terminal: 'beta@laptop' })
  assert.equal((await listed(P)).beta, undefined)
  await until(async () => (await L('terminal.list')).terminals.length === 0, 10_000, 'beta closed on the laptop')
  await L('terminal.close', { terminal: `delta@${home}` })
  assert.deepEqual((await L('terminal.list', { hosts: true })).terminals.filter((row: any) => row.title === 'delta').map((row: any) => row.host), ['desk'])
  // An agent's status names its host, here and from another host.
  await L('agent.spawn', { agent: 'durable', name: 'worker', cwd: laptopProfile, args: ['--faux'] })
  assert.equal((await L('agent.status', { name: 'worker' })).host, 'laptop')
  assert.equal((await P('agent.status', { name: 'worker@laptop' })).host, 'laptop')
  await L('terminal.close', { terminal: 'worker' })
  await assert.rejects(L('terminal.send', { terminal: 'alpha@nowhere', text: 'x' }), /no session|not found|unknown/i)

  // A host that goes away keeps its sessions in the others' lists, offline, and a message to it waits.
  await desk.kill('SIGKILL')
  await until(async () => (await listed(L)).gamma?.online === false ? true : null, 15_000, 'the laptop seeing the desk go offline')
  const queued = await L('agent.send', { to: 'epsilon@desk', text: 'while you were away' })
  assert.deepEqual([queued.queued, queued.host], [true, 'desk'])
  assert.equal((await L('host.list')).queued.length, 1)
  await P('notify.post', { name: 'alpha', message: 'while the desk was away' })
  desk = await Frontend.start(deskProfile)
  D = desk.rpc.bind(desk)
  // Back, the desk shows what it missed.
  await until(async () => (await D('notify.since', {})).notifications.some((note: any) => note.session === `alpha@${home}`) ? true : null,
    15_000, 'the desk showing the notification it missed')
  // Back, the desk is told the message; epsilon is a shell, so it reaches the desk's agents and is refused there.
  const delivered = await until(async () => {
    const state = await L('host.list')
    return state.queued.length === 0 && state.failures.length === 1 ? state.failures[0] : null
  }, 20_000, 'the queued message delivered once the desk is back')
  assert.deepEqual([delivered.host, delivered.target], ['desk', 'epsilon'])
  assert.match(delivered.error, /epsilon is not an agent session/)
  await until(async () => (await listed(L)).gamma?.online ? true : null, 15_000, 'the laptop seeing the desk back')

  // When the primary is away, a member still lists the others' sessions as last seen.
  await primary.kill('SIGKILL')
  await until(async () => (await listed(L)).alpha?.online === false ? true : null, 15_000, 'the laptop seeing the primary go offline')
  assert.equal((await L('host.list')).connected, false)
})

test('a primary refuses a host on another version of the group protocol, and a computer\'s grant as a host', async (t) => {
  const profile = await makeProfile()
  t.after(() => destroyProfile(profile))
  const primary = await Frontend.start(profile)
  t.after(() => primary.kill('SIGKILL'))
  const rpc: Rpc = primary.rpc.bind(primary)
  const link = async (client: RuntimeClient, protocol: number) => new Promise<any>((resolve) => {
    client.subscribe('host.link', { name: 'old', protocol }, (_event, envelope) => resolve(envelope))
  })
  const { link: invitation } = await rpc('host.invite', { name: 'old', address: '127.0.0.1' })
  const old = await RuntimeClient.connect(parsePairingLink(invitation))
  t.after(() => old.close())
  const refused = await link(old, 99)
  assert.deepEqual([refused.ok, refused.error.code], [false, 'incompatible'])
  const computer = await connectWithGrant(rpc, 'runtime')
  t.after(() => computer.close())
  const notHost = await link(computer, 1)
  assert.deepEqual([notHost.ok, notHost.error.code], [false, 'forbidden'])
  await assert.rejects(rpc('host.invite', { name: 'bad name!', address: '127.0.0.1' }), { code: 'invalid_argument' })
})

test('hosts tell the group their versions and what their agents have, and a primary removes a host', async (t) => {
  const profiles = await Promise.all([makeProfile(), makeProfile()])
  t.after(() => Promise.all(profiles.map(destroyProfile)))
  const primary = await Frontend.start(profiles[0])
  const laptop = await Frontend.start(profiles[1])
  t.after(() => Promise.all([primary, laptop].map((frontend) => frontend.kill('SIGKILL'))))
  const P: Rpc = primary.rpc.bind(primary), L: Rpc = laptop.rpc.bind(laptop)
  const home = (await P('host.list')).name
  const version = (await P('status.get')).appVersion
  const { link } = await P('host.invite', { name: 'laptop', address: '127.0.0.1' })
  await L('host.join', { link, name: 'laptop' })
  const seen = await until(async () => (await P('host.list')).hosts.find((host: any) => host.name === 'laptop' && host.online), 15_000, 'the laptop joining')
  assert.equal(seen.version, version)
  assert.equal((await until(async () => (await L('host.list')).hosts.find((host: any) => host.name === home && host.version), 15_000, 'the laptop learning the primary\'s version')).version, version)

  // What agents need on a host, asked of that host or of another.
  const names = ['Claude', 'Codex', 'Pi', 'Agy', 'GitHub CLI', 'Commit signing']
  const here = await L('host.readiness')
  assert.deepEqual([here.host, here.items.map((item: any) => item.name)], ['laptop', names])
  const there = await L('host.readiness', { host: home })
  assert.deepEqual([there.host, there.items.map((item: any) => item.name)], [home, names])
  for (const item of there.items) assert.equal(typeof item.installed, 'boolean')

  // Only the primary removes hosts; the removed host is cut off and forgotten, and its grant no longer works.
  await assert.rejects(L('host.remove', { name: home }), { code: 'forbidden' })
  await assert.rejects(P('host.remove', { name: 'nowhere' }), { code: 'not_found' })
  const after = await P('host.remove', { name: 'laptop' })
  assert.deepEqual(after.hosts, [])
  assert.equal((await P('slim.pairing.list')).devices.some((device: any) => device.name === 'laptop'), false)
  await until(async () => (await L('host.list')).connected === false ? true : null, 15_000, 'the laptop cut off')
  await sleep(2500)
  assert.deepEqual((await P('host.list')).hosts, [], 'the removed host does not reconnect')
})

test('a host that joins again while it still tries the link before answers for the new link', async (t) => {
  const silent = createServer(() => {})
  await new Promise<void>((resolve) => silent.listen(0, '127.0.0.1', resolve))
  t.after(() => silent.close())
  const profiles = await Promise.all([makeProfile(), makeProfile()])
  t.after(() => Promise.all(profiles.map(destroyProfile)))
  const [primary, laptop] = await Promise.all(profiles.map((profile) => Frontend.start(profile)))
  t.after(() => Promise.all([primary, laptop].map((frontend) => frontend.kill('SIGKILL'))))
  const { link } = await primary.rpc('host.invite', { name: 'laptop', address: '127.0.0.1' })
  // A primary that accepts connections and never answers, as one behind a firewall can.
  const unanswered = pairingLink({ ...parsePairingLink(link), endpoint: `ws://127.0.0.1:${(silent.address() as AddressInfo).port}`, scope: 'runtime' })
  await assert.rejects(laptop.rpc('host.join', { link: unanswered, name: 'laptop' }), { code: 'refused' })
  // Its next try at that link starts a second later and waits for an answer.
  await sleep(1500)
  const joined = await laptop.rpc('host.join', { link, name: 'laptop' })
  assert.deepEqual([joined.connected, joined.error, joined.primary], [true, null, (await primary.rpc('host.list')).name])
})

/** A desktop's `terminal.multiplex` on a runtime: subscribe, type, and read what each stream shows. */
async function multiplexOn(rpc: Rpc) {
  const client = await connectWithGrant(rpc, 'runtime')
  const frames: TerminalFrame[] = []
  client.onFrame = (frame) => frames.push(frame)
  const events = client.stream('terminal.multiplex', {})
  await events.next((event) => event.type === 'ready')
  const text = (streamId: number) => frames.filter((frame) => frame.streamId === streamId && [Opcode.Output, Opcode.SnapshotChunk].includes(frame.opcode as 1 | 3))
    .map((frame) => frame.payload.toString('utf8')).join('')
  const error = (streamId: number) => frames.filter((frame) => frame.streamId === streamId && frame.opcode === Opcode.Error).map((frame) => JSON.parse(frame.payload.toString('utf8')))[0]
  return {
    client, events, text, error,
    subscribe: (streamId: number, terminal: string) => client.sendFrame(Opcode.Subscribe, 0, Buffer.from(JSON.stringify({
      streamId, terminal, client: { id: `viewer-${streamId}`, type: 'desktop' }, viewport: { cols: 80, rows: 24 }
    }))),
    type: (streamId: number, input: string) => client.sendFrame(Opcode.Input, streamId, Buffer.from(input))
  }
}

test('a desktop attaches to any host\'s terminal through its own runtime, which relays through the primary', async (t) => {
  const profiles = await Promise.all([makeProfile(), makeProfile(), makeProfile()])
  t.after(() => Promise.all(profiles.map(destroyProfile)))
  const [primary, laptop, desk] = await Promise.all(profiles.map((profile) => Frontend.start(profile, [], { ORC_CONFIG_DIR: join(profile, 'config') })))
  t.after(() => Promise.all([primary, laptop, desk].map((frontend) => frontend.kill('SIGKILL'))))
  const P: Rpc = primary.rpc.bind(primary), L: Rpc = laptop.rpc.bind(laptop), D: Rpc = desk.rpc.bind(desk)
  await P('host.rename', { name: 'home' })
  for (const [rpc, name] of [[L, 'laptop'], [D, 'desk']] as const) {
    const { link } = await P('host.invite', { name, address: '127.0.0.1' })
    assert.equal((await rpc('host.join', { link, name })).connected, true)
  }
  const here = (await P('terminal.create', { name: 'here', argv: ['/bin/sh', '-c', 'exec cat'], cols: 80, rows: 24 })).terminal.handle
  await L('terminal.create', { name: 'near', argv: ['/bin/sh', '-c', 'exec cat'], cols: 80, rows: 24 })
  await D('terminal.create', { name: 'far', argv: ['/bin/sh', '-c', 'exec cat'], cols: 80, rows: 24 })
  await until(async () => {
    const rows = await listed(L)
    return rows.here?.online && rows.far?.online ? rows : null
  }, 15_000, 'the laptop listing the other hosts\' sessions')
  await until(async () => (await listed(P)).near?.online, 15_000, 'the primary listing the laptop\'s session')

  // From a member: another member's terminal by NAME@HOST, through the primary, and the primary's by its handle.
  const onLaptop = await multiplexOn(L)
  t.after(() => onLaptop.client.close())
  onLaptop.subscribe(1, 'far@desk')
  assert.equal((await onLaptop.events.next((event) => event.type === 'subscribed' && event.streamId === 1, 15_000)).streamId, 1)
  onLaptop.type(1, 'over two hops\r')
  await until(async () => onLaptop.text(1).includes('over two hops'), 10_000, 'the desk\'s terminal echoing through the primary', () => onLaptop.text(1))
  onLaptop.subscribe(2, here)
  await onLaptop.events.next((event) => event.type === 'subscribed' && event.streamId === 2, 15_000)
  onLaptop.type(2, 'one hop\r')
  await until(async () => onLaptop.text(2).includes('one hop'), 10_000, 'the primary\'s terminal echoing')
  assert.equal(onLaptop.text(1).includes('one hop'), false, 'each stream shows only its own terminal')

  // A terminal that exits ends its own stream only; the others, and new ones, carry on.
  await P('terminal.create', { name: 'brief', argv: ['/bin/sh', '-c', 'read line'], cols: 80, rows: 24 })
  onLaptop.subscribe(5, 'brief@home')
  await onLaptop.events.next((event) => event.type === 'subscribed' && event.streamId === 5, 15_000)
  onLaptop.type(5, 'bye\r')
  await onLaptop.events.next((event) => event.type === 'end' && event.streamId === 5, 15_000)
  onLaptop.type(2, 'still here\r')
  await until(async () => onLaptop.text(2).includes('still here'), 10_000, 'the primary\'s terminal echoing after another ended', () => onLaptop.text(2))
  onLaptop.subscribe(6, here)
  await onLaptop.events.next((event) => event.type === 'subscribed' && event.streamId === 6, 15_000)
  assert.equal(onLaptop.error(2), undefined)

  // From the primary: a member's terminal, over the member's own connection.
  const onPrimary = await multiplexOn(P)
  t.after(() => onPrimary.client.close())
  onPrimary.subscribe(1, 'near@laptop')
  await onPrimary.events.next((event) => event.type === 'subscribed' && event.streamId === 1, 15_000)
  onPrimary.type(1, 'from home\r')
  await until(async () => onPrimary.text(1).includes('from home'), 10_000, 'the laptop\'s terminal echoing on the primary')

  // A terminal nowhere is refused as before.
  onLaptop.subscribe(3, 'nowhere@desk')
  await until(async () => onLaptop.error(3), 10_000, 'the refusal')
  assert.equal(onLaptop.error(3).code, 'terminal_not_found')

  // A file dropped into another host's session is saved there, through the runtime (`host.call`).
  const dropped = await L('host.call', { host: 'desk', method: 'attachment.save', params: { name: 'drop.txt', data: Buffer.from('dropped').toString('base64') } })
  assert.ok(dropped.path.startsWith(join(profiles[2], 'config') + '/'), dropped.path)
  assert.equal(await readFile(dropped.path, 'utf8'), 'dropped')

  // When its host goes away, an attached stream ends with the reason, and a new one is refused.
  await desk.kill('SIGKILL')
  await until(async () => onLaptop.error(1), 15_000, 'the desk\'s stream ending')
  assert.equal(onLaptop.error(1).code, 'offline')
  await until(async () => (await listed(L)).far?.online === false ? true : null, 15_000, 'the laptop seeing the desk offline')
  onLaptop.subscribe(4, 'far@desk')
  await until(async () => onLaptop.error(4), 10_000, 'the refusal while the desk is away')
  assert.equal(onLaptop.error(4).code, 'offline')
})

test('an offline host\'s sessions keep the last screen the group saw of them', async (t) => {
  const profiles = await Promise.all([makeProfile(), makeProfile()])
  t.after(() => Promise.all(profiles.map(destroyProfile)))
  const [primary, desk] = await Promise.all(profiles.map((profile) => Frontend.start(profile)))
  t.after(() => Promise.all([primary, desk].map((frontend) => frontend.kill('SIGKILL'))))
  const P: Rpc = primary.rpc.bind(primary), D: Rpc = desk.rpc.bind(desk)
  await D('terminal.create', { name: 'far', argv: ['/bin/sh', '-c', 'printf "last words\\n"; exec cat'], cols: 80, rows: 24 })
  await until(async () => (await D('terminal.read', { terminal: 'far' })).read.lines.some((line: string) => line.includes('last words')), 10_000, 'far printing')
  const { link } = await P('host.invite', { name: 'desk', address: '127.0.0.1' })
  await D('host.join', { link, name: 'desk' })
  await until(async () => (await listed(P)).far?.online, 15_000, 'the primary listing the desk\'s session')
  const seen = await until(async () => P('terminal.lastScreen', { terminal: 'far@desk' }).catch(() => null), 10_000, 'the desk\'s screen')
  assert.equal(seen.host, 'desk')
  assert.deepEqual(seen.rows, ['last words'])
  assert.equal(typeof seen.at, 'number')

  await desk.kill('SIGKILL')
  await until(async () => (await listed(P)).far?.online === false ? true : null, 15_000, 'the primary seeing the desk offline')
  assert.deepEqual(await P('terminal.lastScreen', { terminal: 'far' }), seen)
  await assert.rejects(P('terminal.lastScreen', { terminal: 'nowhere@desk' }), /no screen of nowhere@desk/)
})

test('a phone paired with the primary lists every host\'s sessions and views a member\'s terminal, sized for the phone', async (t) => {
  const profiles = await Promise.all([makeProfile(), makeProfile()])
  t.after(() => Promise.all(profiles.map(destroyProfile)))
  const [primary, laptop] = await Promise.all(profiles.map((profile) => Frontend.start(profile)))
  t.after(() => Promise.all([primary, laptop].map((frontend) => frontend.kill('SIGKILL'))))
  const P: Rpc = primary.rpc.bind(primary), L: Rpc = laptop.rpc.bind(laptop)
  await P('host.rename', { name: 'home' })
  const { link } = await P('host.invite', { name: 'laptop', address: '127.0.0.1' })
  assert.equal((await L('host.join', { link, name: 'laptop' })).connected, true)
  await L('terminal.create', { name: 'phoned', argv: ['/bin/sh', '-c', 'while read -r line; do stty size; done'], cols: 80, rows: 24 })
  await until(async () => (await listed(P)).phoned?.online, 15_000, 'the primary listing the laptop\'s session')

  const phone = await connectWithGrant(P, 'mobile')
  t.after(() => phone.close())
  const frames: TerminalFrame[] = []
  phone.onFrame = (frame) => frames.push(frame)
  const { terminals } = await phone.request('terminal.list', { hosts: true })
  const row = terminals.find((terminal: any) => terminal.title === 'phoned')
  assert.equal(row.host, 'laptop')

  const client = { id: 'phone-1', type: 'mobile' }
  const view = phone.stream('terminal.subscribe', { terminal: row.handle, client, viewport: { cols: 46, rows: 30 }, capabilities: { terminalBinaryStream: 1 } })
  const subscribed = await view.next((event) => event.type === 'subscribed', 15_000)
  assert.equal(typeof subscribed.streamId, 'number')
  assert.deepEqual([subscribed.cols, subscribed.rows], [46, 30])
  const streamFrames = () => frames.filter((frame) => frame.streamId === subscribed.streamId)
  await until(async () => streamFrames().some((frame) => frame.opcode === Opcode.SnapshotEnd), 10_000, 'the snapshot')
  assert.equal(JSON.parse(streamFrames()[0].payload.toString('utf8')).kind, 'scrollback')
  const output = () => streamFrames().filter((frame) => frame.opcode === Opcode.Output).map((frame) => frame.payload.toString('utf8')).join('')
  await phone.request('terminal.send', { terminal: row.handle, text: 'size', enter: true, client })
  await until(async () => output().includes('30 46'), 10_000, 'the laptop\'s PTY at the phone\'s size', output)

  // The phone's new size follows it to the laptop.
  assert.equal((await phone.request('terminal.updateViewport', { terminal: row.handle, client, viewport: { cols: 60, rows: 20 } })).updated, true)
  await until(async () => streamFrames().some((frame) => frame.opcode === Opcode.Resized && JSON.parse(frame.payload.toString('utf8')).cols === 60), 10_000, 'a resized frame')
  await phone.request('terminal.send', { terminal: row.handle, text: 'size', enter: true, client })
  await until(async () => output().includes('20 60'), 10_000, 'the laptop\'s PTY after refitting', output)

  // Leaving ends the relayed view.
  assert.equal((await phone.request('terminal.unsubscribe', { subscriptionId: `${row.handle}:phone-1` })).unsubscribed, true)
  await assert.rejects(phone.request('terminal.updateViewport', { terminal: row.handle, client, viewport: { cols: 50, rows: 20 } }), /no terminal/)
})
