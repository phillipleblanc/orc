import assert from 'node:assert/strict'
import { createServer, type AddressInfo } from 'node:net'
import { test } from 'node:test'
import { pairingLink } from '../src/devices.ts'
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
  // A member reaches the primary directly; another member only through it.
  const direct = await L('host.connection', { host: home })
  assert.deepEqual([direct.known, typeof direct.endpoint, typeof direct.deviceToken], [true, 'string', 'string'])
  assert.match((await L('host.connection', { host: 'desk' })).error, /reached only through/)
  assert.match((await P('host.connection', { host: 'laptop' })).error, /reached only through/)
  assert.deepEqual(await L('host.connection', { host: 'nowhere' }), { known: false })
  // Closing by host ends the session there.
  await P('terminal.close', { terminal: 'beta@laptop' })
  await until(async () => (await L('terminal.list')).terminals.length === 0, 10_000, 'beta closed on the laptop')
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
