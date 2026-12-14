import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'
import { destroyProfile, Frontend, isolatedEnvironment, makeProfile } from './harness.ts'

const ORC = fileURLToPath(new URL('../src/sandbox/guest/orc', import.meta.url))

test('orc for agents on a Linux host talks to its runtime as the session it runs in', async (t) => {
  const profile = await makeProfile()
  t.after(() => destroyProfile(profile))
  const frontend = await Frontend.start(profile)
  t.after(() => frontend.kill('SIGKILL'))
  await frontend.rpc('terminal.create', { name: 'probe', command: 'sleep 60' })
  const orc = async (args: string[], session?: string) => {
    const env = { ...isolatedEnvironment(), ORC_RUNTIME_DIR: profile, ...(session ? { ORC_SESSION_NAME: session } : {}) }
    return (await promisify(execFile)('python3', [ORC, ...args], { env, timeout: 30_000 })).stdout
  }

  // No sandbox bridge here, so it reads the runtime's socket and token from the profile.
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
  assert.equal((await orc(['host', 'name', 'zephyrus'])).trim(), 'This host is zephyrus in its group.')
  assert.match(await orc(['host', 'list']), /^zephyrus: the primary of a group/)

  // Without a runtime it says so.
  await assert.rejects(promisify(execFile)('python3', [ORC, 'list'], { env: { ...isolatedEnvironment(), ORC_RUNTIME_DIR: join(profile, 'missing') } }),
    /Orc's runtime is not running here/)
})
