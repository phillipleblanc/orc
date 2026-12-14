import assert from 'node:assert/strict'
import { execFile, spawn } from 'node:child_process'
import { existsSync } from 'node:fs'
import { chmod, mkdir, writeFile } from 'node:fs/promises'
import { test } from 'node:test'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { destroyProfile, FRONTEND, Frontend, HOLDER, isolatedEnvironment, makeProfile, until } from './harness.ts'

const here = dirname(fileURLToPath(import.meta.url))
const ORC = process.env.ORC_CLI ?? resolve(here, '../../../.build/debug/orc')
const run = promisify(execFile)
// The Swift CLI runs on macOS; a Linux machine that can see the Mac's folders could otherwise find the Mac's.
const skip = process.platform !== 'darwin' ? 'the Orc CLI runs on macOS' : !existsSync(ORC) && `build the orc CLI (${ORC})`

/** A runtime of the test's own and the CLI that uses it, with standard input when given. */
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
  const orc = (args: string[], input?: string) => new Promise<string>((resolveRun, reject) => {
    const child = spawn(ORC, args, { env })
    let stdout = '', stderr = ''
    child.stdout.on('data', (chunk) => { stdout += chunk })
    child.stderr.on('data', (chunk) => { stderr += chunk })
    child.on('close', (code) => code === 0 ? resolveRun(stdout) : reject(new Error(`orc ${args.join(' ')} exited ${code}: ${stderr}`)))
    child.stdin.end(input ?? '')
  })
  return { profile, frontend, orc, rpc: frontend.rpc.bind(frontend) }
}

test('the orc CLI joins a group, lists every host\'s sessions by host, and says when a message waits for a host', { skip }, async (t) => {
  const primary = await runtime(t)
  const laptop = await runtime(t)
  const home = (await primary.rpc('host.list')).name
  const link = (await primary.orc(['host', 'invite', 'laptop', '--address', '127.0.0.1'])).trim()
  assert.match(link, /^orca:\/\/pair\?code=/)
  // The link comes on standard input, so it stays out of the shell's history.
  assert.match(await laptop.orc(['host', 'join', '--name', 'laptop'], link + '\n'), new RegExp(`laptop: a member of ${home}'s group, connected`))
  await primary.rpc('terminal.create', { name: 'alpha', command: 'cat' })
  await laptop.rpc('terminal.create', { name: 'beta', command: 'cat' })

  const rows = await until(async () => {
    const out = await laptop.orc(['list'])
    return out.includes('alpha') && out.includes('beta') ? out : null
  }, 15_000, 'the laptop listing both hosts\' sessions')
  const lines = rows.trim().split('\n').map((line) => line.split('\t'))
  assert.deepEqual(lines[0], ['SESSION', 'HOST', 'STATE', 'PROJECT'])
  assert.deepEqual(lines.slice(1).map(([name, host, state]) => [name, host, state]).sort(), [['alpha', home, 'running'], ['beta', 'laptop', 'running']])
  assert.match(await primary.orc(['host', 'list']), new RegExp(`${home}: the primary of a group\\n  laptop\\tmember\\tonline\\t1 sessions`))

  // A shell is not an agent: the message reaches the primary, whose agents refuse it.
  await assert.rejects(laptop.orc(['agent', 'send', `alpha@${home}`], 'hello'), /alpha is not an agent session/)
  await primary.frontend.kill('SIGKILL')
  await until(async () => (await laptop.orc(['list'])).includes(`${home} offline`), 15_000, 'the laptop seeing the primary go offline')
  assert.equal((await laptop.orc(['agent', 'send', `alpha@${home}`], 'hello')).trim(),
    `${home} is offline; the message waits and goes to alpha@${home} when ${home} is back.`)
  assert.match(await laptop.orc(['host', 'list']), /laptop: a member of .*, not connected[\s\S]*1 message waiting for hosts that are offline/)
})
