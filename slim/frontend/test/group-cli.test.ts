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
const ORC = process.env.ORC_CLI ?? resolve(here, '../../../cli/target/debug/orc')
const run = promisify(execFile)
// Drives `orc attach TARGET` in a PTY: waits for it to attach, types a line, detaches with Ctrl-], and reports.
const ATTACH = `
import fcntl, json, os, pty, select, struct, sys, termios, time
orc, target = sys.argv[1], sys.argv[2]
pid, fd = pty.fork()
if pid == 0:
    os.execv(orc, [orc, 'attach', target, '--no-session-switch'])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 100, 0, 0))
def drain(seconds):
    out, end = b'', time.time() + seconds
    while time.time() < end:
        ready, _, _ = select.select([fd], [], [], 0.1)
        if ready:
            try:
                out += os.read(fd, 65536)
            except OSError:
                break
    return out
out = drain(4)
os.write(fd, b'typed-through-attach\\r')
out += drain(2)
os.write(fd, b'\\x1d')
out += drain(3)
os.waitpid(pid, 0)
print(json.dumps({'attached': b'Attaching to' in out, 'output': out[-1500:].decode('utf8', 'replace')}))
`
const skip = !existsSync(ORC) && `build the orc CLI (${ORC})`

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
    // A command that reads no input may exit before it is written; its exit status and output still decide.
    child.stdin.on('error', () => {})
    child.stdin.end(input ?? '')
  })
  return { profile, env, frontend, orc, rpc: frontend.rpc.bind(frontend) }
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
  // The primary learns the laptop's sessions over the group's link, after the laptop lists them.
  const membership = new RegExp(`${home}: the primary of a group\\n  laptop\\tmember\\tonline\\t1 sessions`)
  let hostList = ''
  await until(async () => membership.test(hostList = await primary.orc(['host', 'list'])), 15_000, 'the primary counting the laptop\'s session', () => hostList)

  // Projects and sessions on the primary, made from the laptop, and attaching to one there.
  const remoteProject = join(primary.profile, 'remote-project')
  await mkdir(remoteProject)
  assert.match(await laptop.orc(['projects', 'add', remoteProject, '--host', home]), /Registered remote-project/)
  assert.match(await laptop.orc(['projects', '--host', home]), /remote-project/)
  const created = JSON.parse(await laptop.orc(['new', 'terminal', '--host', home, '--project', 'remote-project', '--name', 'remote-shell', '--json']))
  assert.equal(created.attachCommand, `orc attach 'remote-shell@${home}'`)
  await until(async () => (await laptop.orc(['list'])).includes(`remote-shell\t${home}\trunning`), 15_000, 'the laptop listing the new session on the primary')
  const attached = JSON.parse(await new Promise<string>((resolveRun, reject) => {
    const driver = spawn('/usr/bin/python3', ['-c', ATTACH, ORC, `remote-shell@${home}`], { env: laptop.env })
    let out = '', errors = ''
    driver.stdout.on('data', (chunk) => { out += chunk })
    driver.stderr.on('data', (chunk) => { errors += chunk })
    driver.on('close', (code) => code === 0 ? resolveRun(out) : reject(new Error(`attach driver exited ${code}: ${errors}`)))
  }))
  assert.equal(attached.attached, true, `orc attach reached the primary's session: ${attached.output}`)
  let lastScreen = ''
  await until(async () => {
    const { state } = await primary.rpc('slim.screen', { terminal: 'remote-shell' })
    // Each cell of a screen line is its character, \u0001 and its attributes.
    lastScreen = state.normal.map((line: string) => line.slice(1).split(';').map((cell) => cell.split('\u0001')[0]).join('')).join('\n')
    return lastScreen.includes('typed-through-attach')
  }, 10_000, 'the text typed through orc attach on the primary\'s screen', () => lastScreen)

  // A shell is not an agent: the message reaches the primary, whose agents refuse it.
  await assert.rejects(laptop.orc(['agent', 'send', `alpha@${home}`], 'hello'), /alpha is not an agent session/)
  await primary.frontend.kill('SIGKILL')
  await until(async () => (await laptop.orc(['list'])).includes(`${home} offline`), 15_000, 'the laptop seeing the primary go offline')
  assert.equal((await laptop.orc(['agent', 'send', `alpha@${home}`], 'hello')).trim(),
    `${home} is offline; the message waits and goes to alpha@${home} when ${home} is back.`)
  assert.match(await laptop.orc(['host', 'list']), /laptop: a member of .*, not connected[\s\S]*1 message waiting for hosts that are offline/)
})
