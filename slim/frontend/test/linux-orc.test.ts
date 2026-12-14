import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { existsSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { destroyProfile, Frontend, isolatedEnvironment, makeProfile } from './harness.ts'

const ORC = process.env.ORC_CLI ?? resolve(fileURLToPath(new URL('.', import.meta.url)), '../../../cli/target/debug/orc')

test('orc on a host talks to its runtime as the session it runs in', { skip: !existsSync(ORC) && `build the orc CLI (${ORC})` }, async (t) => {
  const profile = await makeProfile()
  t.after(() => destroyProfile(profile))
  const frontend = await Frontend.start(profile)
  t.after(() => frontend.kill('SIGKILL'))
  await frontend.rpc('terminal.create', { name: 'probe', command: 'sleep 60' })
  const base = { ...isolatedEnvironment(), ORC_CONFIG_DIR: join(profile, 'orc-config') }
  const orc = async (args: string[], session?: string) => {
    const env = { ...base, ORC_RUNTIME_DIR: profile, ...(session ? { ORC_SESSION_NAME: session } : {}) }
    return (await promisify(execFile)(ORC, args, { env, timeout: 30_000 })).stdout
  }

  // No sandbox bridge here, so it reaches the runtime's own socket with the token from the profile.
  const listed = JSON.parse(await orc(['list', '--json']))
  assert.deepEqual(listed.map((entry: any) => [entry.title, entry.connected]), [['probe', true]])

  // What it asks as an agent carries the session's name, as the sandbox bridge adds it.
  await orc(['notify', 'tests', 'pass'], 'probe')
  const taken = (await frontend.rpc('notify.take')).notifications
  assert.deepEqual(taken.map((each: any) => [each.session, each.message]), [['probe', 'tests pass']])
  await assert.rejects(orc(['wake', 'list'], 'probe'), /probe is not an agent session/)

  // On a group's primary, it invites a host and lists the group.
  assert.match(await orc(['host']), /is not in a group/)
  const link = (await orc(['host', 'invite', 'laptop', '--address', '127.0.0.1'])).trim()
  assert.match(link, /^orca:\/\/pair\?code=/)
  assert.match(await orc(['host', 'list']), /: the primary of a group\n  laptop\tmember\toffline\t0 sessions/)
  assert.match(await orc(['host', 'name', 'zephyrus']), /^zephyrus: the primary of a group/)
  assert.match(await orc(['host', 'list']), /^zephyrus: the primary of a group/)

  // Without a runtime, Linux says how to start one; a Mac starts Orc.app's own, which a build outside it lacks.
  await assert.rejects(promisify(execFile)(ORC, ['list'], { env: { ...base, ORC_RUNTIME_DIR: join(profile, 'missing') } }),
    process.platform === 'linux' ? /Orc's runtime is not running here/ : /The bundled runtime is unavailable/)
})
