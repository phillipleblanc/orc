import { execFile } from 'node:child_process'
import { access, readFile } from 'node:fs/promises'
import { join } from 'node:path'
import { promisify } from 'node:util'
import { piAgentDir } from './durable/credentials.ts'
import { resolveExecutable } from './login-environment.ts'
import { codexHome } from './usage/codex.ts'
import { readClaudeCredentials } from './usage/claude.ts'

const run = promisify(execFile)
const CHECK_TIMEOUT_MS = 10_000

/**
 * Whether one of what agents on a host use is ready. `signedIn` is null where signing in does not apply or Orc cannot
 * tell; `signIn` is the command a session runs to sign in, and `fix` says what to do when it is not ready.
 */
export type ReadinessItem = { name: string; command: string | null; installed: boolean; signedIn: boolean | null; detail: string; fix: string | null; signIn: string | null }

type Tool = { name: string; command: string; install: string; signIn: string | null; signedIn: (env: Record<string, string>, executable: string) => Promise<boolean | null> }

const exists = (path: string) => access(path).then(() => true, () => false)
const succeeds = (executable: string, args: string[], env: Record<string, string>) =>
  run(executable, args, { env, timeout: CHECK_TIMEOUT_MS }).then(() => true, () => false)

const TOOLS: Tool[] = [
  {
    name: 'Claude', command: 'claude', install: 'install Claude Code: curl -fsSL https://claude.ai/install.sh | bash',
    signIn: 'claude', signedIn: async (env) => Boolean(env.ANTHROPIC_API_KEY || env.CLAUDE_CODE_OAUTH_TOKEN || await readClaudeCredentials(env))
  },
  {
    name: 'Codex', command: 'codex', install: 'install Codex: npm install -g @openai/codex',
    signIn: 'codex login', signedIn: async (env) => Boolean(env.OPENAI_API_KEY) || exists(join(codexHome(env), 'auth.json'))
  },
  {
    name: 'Pi', command: 'pi', install: 'install Pi: npm install -g @earendil-works/pi-coding-agent',
    signIn: 'pi', signedIn: async () => {
      const auth = await readFile(join(piAgentDir(), 'auth.json'), 'utf8').then(JSON.parse, () => null)
      return Boolean(auth && typeof auth === 'object' && Object.keys(auth).length)
    }
  },
  { name: 'Agy', command: 'agy', install: 'install Antigravity\'s agy', signIn: 'agy', signedIn: async () => null },
  {
    name: 'GitHub CLI', command: 'gh', install: 'install the GitHub CLI: https://cli.github.com',
    signIn: 'gh auth login', signedIn: (env, gh) => succeeds(gh, ['auth', 'status'], env)
  }
]

/** What agents on this host use, in the environment they run in: each agent and `gh`, and commit signing. */
export async function readiness(env: Record<string, string>): Promise<ReadinessItem[]> {
  const items = await Promise.all(TOOLS.map(async (tool): Promise<ReadinessItem> => {
    const executable = resolveExecutable(tool.command, env)
    if (!executable) return { name: tool.name, command: tool.command, installed: false, signedIn: null, detail: 'not installed', fix: tool.install, signIn: null }
    const signedIn = await tool.signedIn(env, executable).catch(() => null)
    return {
      name: tool.name, command: tool.command, installed: true, signedIn,
      detail: signedIn === true ? 'signed in' : signedIn === false ? 'not signed in' : 'installed',
      fix: signedIn === false ? `sign in: ${tool.signIn}` : null,
      signIn: signedIn === true ? null : tool.signIn
    }
  }))
  return [...items, await signing(env)]
}

/** Whether git signs commits, and with a key it can find. */
async function signing(env: Record<string, string>): Promise<ReadinessItem> {
  const git = resolveExecutable('git', env)
  const item = (installed: boolean, signedIn: boolean | null, detail: string, fix: string | null): ReadinessItem =>
    ({ name: 'Commit signing', command: null, installed, signedIn, detail, fix, signIn: null })
  if (!git) return item(false, null, 'git is not installed', 'install git')
  const config = async (key: string) => (await run(git, ['config', '--global', '--get', key], { env, timeout: CHECK_TIMEOUT_MS }).catch(() => ({ stdout: '' }))).stdout.trim()
  const [sign, key, format] = await Promise.all([config('commit.gpgsign'), config('user.signingkey'), config('gpg.format')])
  if (sign !== 'true') return item(true, false, 'commits are not signed', 'git config --global commit.gpgsign true, with user.signingkey set')
  if (!key) return item(true, false, 'signing is on, but no key is set', 'git config --global user.signingkey KEY')
  if (format === 'ssh' && !key.startsWith('key::') && !key.startsWith('ssh-') && !(await exists(key.replace(/^~(?=\/)/, env.HOME ?? '')))) {
    return item(true, false, `the signing key ${key} is missing`, `put the key at ${key}, or point user.signingkey at one`)
  }
  return item(true, true, `signed with ${format === 'ssh' ? 'an SSH' : format === 'x509' ? 'an X.509' : 'a GPG'} key`, null)
}
