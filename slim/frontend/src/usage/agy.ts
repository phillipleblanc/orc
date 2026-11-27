import { execFile } from 'node:child_process'
import { tmpdir } from 'node:os'
import { clampPercent, resetTime, UsageError, UsageUnavailable, type ProviderUsage, type UsageWindow } from './types.ts'

// Antigravity's account quota, as `agy usage --json` reports it: groups of models that each share a five-hour and a
// weekly limit. Its log goes to /dev/null, since each run otherwise adds a log file and points `cli.log` at it.

const ARGS = ['--log-file', '/dev/null', 'usage', '--json']
const TIMEOUT_MS = 30_000

const WINDOWS: Record<string, Pick<UsageWindow, 'kind' | 'label' | 'windowMinutes'>> = {
  '5h': { kind: 'session', label: 'Session', windowMinutes: 300 },
  weekly: { kind: 'weekly', label: 'Weekly', windowMinutes: 10080 }
}

/**
 * The windows of each group of models, named by the group. A group none of whose limits has started (nothing used
 * and no reset time) has not been used and is left out.
 */
export function parseAgyUsage(output: any): UsageWindow[] {
  const groups = output?.command?.data?.groups
  if (output?.status !== 'SUCCESS' || !Array.isArray(groups)) throw new UsageError('Antigravity’s usage could not be read')
  return groups.flatMap((group: any): UsageWindow[] => {
    const name = typeof group?.name === 'string' && group.name ? { group: group.name } : {}
    const windows: UsageWindow[] = (Array.isArray(group?.buckets) ? group.buckets : []).flatMap((bucket: any): UsageWindow[] => {
      const window = WINDOWS[bucket?.window]
      const remaining = clampPercent(typeof bucket?.remaining_fraction === 'number' ? bucket.remaining_fraction * 100 : null)
      if (!window || remaining === null) return []
      // An unstarted limit resets at the Unix epoch.
      const resets = resetTime(bucket.reset_time)
      return [{ ...window, ...name, usedPercent: 100 - remaining, resetsAt: resets || null }]
    })
    windows.sort((left, right) => (left.windowMinutes ?? 0) - (right.windowMinutes ?? 0))
    return windows.some((window) => window.usedPercent > 0 || window.resetsAt !== null) ? windows : []
  })
}

function runAgy(executable: string, env: Record<string, string>): Promise<unknown> {
  return new Promise((resolve, reject) => {
    execFile(executable, ARGS, { cwd: tmpdir(), env, timeout: TIMEOUT_MS }, (error, stdout, stderr) => {
      try {
        return resolve(JSON.parse(stdout))
      } catch {}
      const reason = stderr.trim().split('\n').at(-1)?.replace(/^Error:\s*/, '')
      reject(new UsageError(reason ? `Antigravity could not read its usage: ${reason}` : error?.killed ? 'Antigravity did not report its usage in time' : 'Antigravity’s usage could not be read'))
    })
  })
}

export async function fetchAgyUsage(env: Record<string, string>, executable: string | null, { now = Date.now } = {}): Promise<ProviderUsage> {
  if (!executable) throw new UsageUnavailable('Antigravity is not installed')
  return { provider: 'agy', name: 'Antigravity', plan: null, windows: parseAgyUsage(await runAgy(executable, env)), status: 'ok', error: null, updatedAt: now() }
}
