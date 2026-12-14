import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { existsSync } from 'node:fs'
import { chmod, mkdir, realpath, writeFile } from 'node:fs/promises'
import { homedir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { CommandQueue } from '../src/exec.ts'
import { destroyProfile, FRONTEND, Frontend, HOLDER, isolatedEnvironment, makeProfile, until } from './harness.ts'
import { parsePairingLink, RuntimeClient } from './runtime-client.ts'

const here = dirname(fileURLToPath(import.meta.url))
const ORC = process.env.ORC_CLI ?? resolve(here, '../../../cli/target/debug/orc')
const skip = !existsSync(ORC) && `build the orc CLI (${ORC})`

type Ran = { code: number | null; stdout: Buffer; stderr: Buffer }

/** A runtime of the test's own, and `orc` run against it with the input and environment given. */
async function runtime(t: { after: (fn: () => unknown) => void }) {
  const profile = await makeProfile()
  t.after(() => destroyProfile(profile))
  const config = join(profile, 'orc-config')
  await mkdir(config, { mode: 0o700 })
  const launcher = join(profile, 'launch-frontend')
  await writeFile(launcher, `#!/bin/sh\nexec "${process.execPath}" "${FRONTEND}" --holder "${HOLDER}" --port 0 "$@"\n`)
  await chmod(launcher, 0o755)
  const env = { ...isolatedEnvironment(), ORC_CONFIG_DIR: config, ORC_RUNTIME_DIR: profile, ORC_RUNTIME_EXECUTABLE: launcher }
  const frontend = await Frontend.start(profile)
  t.after(() => frontend.kill('SIGKILL'))
  const orc = (args: string[], options: { input?: Buffer | string; env?: Record<string, string>; cwd?: string } = {}) => new Promise<Ran>((resolveRun) => {
    const child = spawn(ORC, args, { env: { ...env, ...options.env }, cwd: options.cwd })
    const stdout: Buffer[] = [], stderr: Buffer[] = []
    child.stdout.on('data', (chunk) => stdout.push(chunk))
    child.stderr.on('data', (chunk) => stderr.push(chunk))
    child.on('close', (code) => resolveRun({ code, stdout: Buffer.concat(stdout), stderr: Buffer.concat(stderr) }))
    // A command that reads no input may exit before it is written; its exit status and output still decide.
    child.stdin.on('error', () => {})
    child.stdin.end(options.input ?? '')
  })
  const json = async (args: string[], options: Parameters<typeof orc>[1] = {}) => {
    const ran = await orc(['exec', '--json', ...args], options)
    return { code: ran.code, ...JSON.parse(ran.stdout.toString('utf8')) }
  }
  return { profile, frontend, orc, json, rpc: frontend.rpc.bind(frontend) }
}

test('orc exec runs a command on another host of the group, with its input, output and exit status', { skip, timeout: 120_000 }, async (t) => {
  const primary = await runtime(t)
  const laptop = await runtime(t)
  const home = (await primary.rpc('host.list')).name
  const { link } = await primary.rpc('host.invite', { name: 'laptop', address: '127.0.0.1' })
  await laptop.rpc('host.join', { link, name: 'laptop' })
  await until(async () => (await primary.rpc('host.list')).hosts.some((host: any) => host.name === 'laptop' && host.online) ? true : null, 15_000, 'the laptop joining')

  // Standard output and standard error stay apart, and the command's status is orc exec's.
  const plain = await laptop.orc(['exec', '--host', home, '--', 'sh', '-c', 'echo out; echo err >&2; exit 3'])
  assert.deepEqual([plain.code, plain.stdout.toString(), plain.stderr.toString()], [3, 'out\n', 'err\n'])
  // It runs on the host named: the primary runs a member's command and a member the primary's.
  assert.equal((await laptop.orc(['exec', '--host', home, '--', 'sh', '-c', 'echo $ORC_RUNTIME_DIR'])).stdout.toString().trim(), primary.profile)
  assert.equal((await primary.orc(['exec', '--host', 'laptop', '--', 'sh', '-c', 'echo $ORC_RUNTIME_DIR'])).stdout.toString().trim(), laptop.profile)

  // More than 8 MiB passes each way.
  const size = 9_000_000
  const big = await laptop.orc(['exec', '--host', home, '--', 'sh', '-c', `wc -c | tr -d ' ' >&2; head -c ${size} /dev/zero; head -c ${size} /dev/zero | tr '\\0' e >&2`],
    { input: Buffer.alloc(size, 'a') })
  assert.equal(big.code, 0)
  assert.equal(big.stdout.length, size)
  assert.ok(big.stdout.every((byte) => byte === 0))
  assert.equal(big.stderr.subarray(0, 8).toString(), `${size}\n`)
  assert.equal(big.stderr.length, 8 + size)

  // --json reports a status of 255 as the command's, and Orc's own failures apart from it.
  assert.deepEqual(await laptop.json(['--host', home, '--', 'sh', '-c', 'echo hi; exit 255']), { code: 255, stdout: 'hi\n', stderr: '', exitCode: 255, error: null })
  const unknown = await laptop.json(['--host', 'nowhere', '--', 'true'])
  assert.deepEqual([unknown.code, unknown.exitCode, unknown.error.code], [255, null, 'unknown_host'])
  const missing = await laptop.json(['--host', home, '--', 'no-such-command-for-orc'])
  assert.deepEqual([missing.code, missing.exitCode], [127, 127])
  assert.match(missing.stderr, /no-such-command-for-orc: command not found/)

  // At the time limit the command and what it started are stopped.
  const began = Date.now()
  const slow = await laptop.json(['--host', home, '--timeout', '1', '--', 'sh', '-c', 'sleep 60 & echo $!; wait'])
  assert.deepEqual([slow.code, slow.exitCode, slow.error.code], [255, null, 'timeout'])
  assert.ok(Date.now() - began < 15_000, `the time limit ended it after ${Date.now() - began} ms`)
  const child = Number(slow.stdout.trim())
  await until(async () => { try { process.kill(child, 0); return null } catch { return true } }, 5000, 'the command\'s own child stopped')
  // One that leaves the process group and keeps the output open ends at the limit all the same.
  const daemonBegan = Date.now()
  const daemon = await laptop.json(['--host', home, '--timeout', '1', '--', 'sh', '-c',
    'python3 -c "import os, time; os.setsid(); print(os.getpid(), flush=True); time.sleep(60)" & wait'])
  const escaped = Number(daemon.stdout.trim())
  if (escaped) t.after(() => { try { process.kill(escaped, 'SIGKILL') } catch {} })
  assert.deepEqual([daemon.code, daemon.error.code], [255, 'timeout'])
  assert.ok(Date.now() - daemonBegan < 15_000, `the time limit ended it after ${Date.now() - daemonBegan} ms`)

  // It starts in the folder asked for, else in the host's project of the caller's project's name, else home.
  const shared = { primary: join(primary.profile, 'work', 'shared'), laptop: join(laptop.profile, 'shared') }
  await Promise.all(Object.values(shared).map((path) => mkdir(path, { recursive: true })))
  await primary.rpc('repo.add', { path: shared.primary })
  await laptop.rpc('repo.add', { path: shared.laptop })
  const pwd = async (args: string[], cwd?: string) => (await laptop.orc(['exec', '--host', home, ...args, '--', 'pwd'], { cwd })).stdout.toString().trim()
  assert.equal(await realpath(await pwd([], shared.laptop)), await realpath(shared.primary))
  assert.equal(await realpath(await pwd([], laptop.profile)), await realpath(homedir()))
  assert.equal(await realpath(await pwd(['--cwd', primary.profile])), await realpath(primary.profile))
  const nowhere = await laptop.json(['--host', home, '--cwd', '/no/such/folder', '--', 'pwd'])
  assert.deepEqual([nowhere.code, nowhere.error.code], [255, 'invalid_argument'])

  // A host that is away refuses at once; waiting for it is for agent sessions, which are told the result.
  const asAgent = { ORC_SESSION_NAME: 'lead' }
  await primary.frontend.kill('SIGKILL')
  await until(async () => (await laptop.rpc('host.list')).connected === false ? true : null, 15_000, 'the laptop seeing the primary go')
  const away = await laptop.json(['--host', home, '--', 'true'])
  assert.deepEqual([away.code, away.error.code], [255, 'offline'])
  const notAnAgent = await laptop.json(['--host', home, '--when-online', '--', 'true'], { env: asAgent })
  assert.deepEqual([notAnAgent.code, notAnAgent.error.code], [255, 'invalid_argument'])
  assert.match(notAnAgent.error.message, /agent session/)
})

test('a host runs what another host asks only as its owner allows, and logs who asked', { skip, timeout: 120_000 }, async (t) => {
  const primary = await runtime(t)
  const laptop = await runtime(t)
  const home = (await primary.rpc('host.list')).name
  const { link } = await primary.rpc('host.invite', { name: 'laptop', address: '127.0.0.1' })
  await laptop.rpc('host.join', { link, name: 'laptop' })
  await until(async () => (await primary.rpc('host.list')).hosts.some((host: any) => host.name === 'laptop' && host.online) ? true : null, 15_000, 'the laptop joining')
  const asLead = { env: { ORC_SESSION_NAME: 'lead' } }

  assert.equal((await laptop.orc(['exec', '--host', home, '--', 'echo', 'allowed'], asLead)).stdout.toString(), 'allowed\n')
  // Off: commands and sessions are refused.
  assert.equal((await primary.orc(['host', 'commands', 'laptop', 'off'])).code, 0)
  const refused = await laptop.json(['--host', home, '--', 'echo', 'refused'], asLead)
  assert.deepEqual([refused.code, refused.error.code], [255, 'denied'])
  await assert.rejects(laptop.rpc('terminal.create', { host: home, name: 'started-from-laptop', command: 'cat' }), { code: 'denied' })

  // Ask each time: the call fails at once while the owner is asked; once approved, the same command runs once.
  await primary.orc(['host', 'commands', 'laptop', 'ask'])
  const asked = await laptop.json(['--host', home, '--', 'echo', 'approved'], asLead)
  assert.deepEqual([asked.code, asked.error.code], [255, 'needs_approval'])
  const waiting = (await primary.rpc('exec.settings')).approvals
  assert.deepEqual(waiting.map((approval: any) => [approval.from, approval.session, approval.summary, approval.approved]), [['laptop', 'lead', 'echo approved', false]])
  const note = (await primary.rpc('notify.since', {})).notifications.find((each: any) => /asks to run echo approved/.test(each.message))
  assert.ok(note, 'the owner is asked')
  assert.equal((await laptop.json(['--host', home, '--', 'echo', 'approved'], asLead)).error.code, 'needs_approval')
  assert.equal((await primary.rpc('exec.settings')).approvals.length, 1, 'asking again does not ask the owner twice')
  assert.equal((await primary.orc(['host', 'approve', waiting[0].id])).code, 0)
  assert.equal((await laptop.orc(['exec', '--host', home, '--', 'echo', 'approved'], asLead)).stdout.toString(), 'approved\n')
  assert.equal((await laptop.json(['--host', home, '--', 'echo', 'approved'], asLead)).error.code, 'needs_approval')
  const second = (await primary.rpc('exec.settings')).approvals[0]
  await primary.orc(['host', 'deny', second.id])
  assert.equal((await primary.rpc('exec.settings')).approvals.length, 0)

  // The log says who asked for what, and how it went.
  const log = (await primary.rpc('exec.settings')).log.map((entry: any) => [entry.from, entry.session, entry.summary, entry.result])
  assert.deepEqual(log.reverse(), [
    ['laptop', 'lead', 'echo allowed', 'exit 0'],
    ['laptop', 'lead', 'echo refused', 'refused'],
    ['laptop', null, 'a session started-from-laptop running cat', 'refused'],
    ['laptop', 'lead', 'echo approved', 'waiting for approval'],
    ['laptop', 'lead', 'echo approved', 'waiting for approval'],
    ['laptop', 'lead', 'echo approved', 'exit 0'],
    ['laptop', 'lead', 'echo approved', 'waiting for approval'],
    ['laptop', 'lead', 'echo approved', 'refused by the owner']
  ])
  const listed = (await primary.orc(['host', 'commands'])).stdout.toString()
  assert.match(listed, /laptop\task/)
  assert.match(listed, /laptop · lead\techo approved\trefused by the owner/)

  // Only the owner sets the policy: another host cannot, directly or through the primary.
  const { link: invitation } = await primary.rpc('host.invite', { name: 'intruder', address: '127.0.0.1' })
  const intruder = await RuntimeClient.connect(parsePairingLink(invitation))
  t.after(() => intruder.close())
  await assert.rejects(intruder.request('exec.configure', { host: 'intruder', policy: 'allowed' }), { code: 'forbidden' })
  await assert.rejects(intruder.request('exec.approve', { id: 'x', allow: true }), { code: 'forbidden' })
  await assert.rejects(intruder.request('host.forward', { host: home, method: 'exec.configure', params: { host: 'laptop', policy: 'allowed' } }), { code: 'forbidden' })
  // A host's own grant names it, whatever it says of itself.
  await primary.orc(['host', 'commands', 'intruder', 'off'])
  await assert.rejects(intruder.request('exec.start', { argv: ['true'], session: 'someone' }), { code: 'denied' })
})

test('a command waiting for its host runs once the host is back, once only, and tells the agent that asked', async (t) => {
  const profile = await makeProfile()
  t.after(() => destroyProfile(profile))
  let online = false
  const calls: string[] = []
  const delivered: { name: string; text: string }[] = []
  let reads = 0
  const make = () => new CommandQueue({
    profile, log: () => {},
    reachable: () => online,
    isAgent: (name) => name === 'lead',
    deliver: async (name, text) => { delivered.push({ name, text }) },
    call: async (_host, method, params) => {
      calls.push(method)
      if (method === 'exec.start') {
        assert.equal(params.stdin, false)
        assert.equal(params.session, 'lead')
        return { id: 'run-1' }
      }
      reads++
      return reads === 1 ? { stdout: Buffer.from('x'.repeat(5000) + 'tail\n').toString('base64'), stderr: '', done: false }
        : { stdout: '', stderr: Buffer.from('warning\n').toString('base64'), done: true, exitCode: 2, signal: null, timedOut: false }
    }
  })
  const queue = make()
  await queue.load()
  t.after(() => queue.close())
  await assert.rejects(queue.add('desk', { argv: ['make'], session: 'shell' }), { code: 'invalid_argument' })
  const queued = await queue.add('desk', { argv: ['make', 'test'], session: 'lead' })
  assert.equal(queued.queued, true)
  await queue.flush()
  assert.deepEqual(calls, [])

  // A frontend that starts later keeps what waits, and runs it once the host is reachable.
  queue.close()
  const restarted = make()
  await restarted.load()
  t.after(() => restarted.close())
  online = true
  await Promise.all([restarted.flush(), restarted.flush()])
  assert.deepEqual(calls, ['exec.start', 'exec.read', 'exec.read'])
  assert.equal(delivered.length, 1)
  assert.equal(delivered[0].name, 'lead')
  assert.match(delivered[0].text, /^orc exec ran make test on desk; it exited 2\.\nstdout:\n… x+tail\nstderr:\nwarning$/)
  await restarted.flush()
  assert.equal(calls.length, 3, 'it runs once')

  // Two hours offline, it is given up, and the agent is told.
  online = false
  await restarted.add('desk', { argv: ['late'], session: 'lead' })
  const realNow = Date.now
  Date.now = () => realNow() + 2 * 60 * 60_000 + 1
  try {
    await restarted.flush()
  } finally {
    Date.now = realNow
  }
  assert.equal(calls.length, 3)
  assert.equal(delivered[1].text, 'orc exec did not run late on desk: desk was offline for 2 hours.')
  assert.equal(restarted.list().length, 0)
})
