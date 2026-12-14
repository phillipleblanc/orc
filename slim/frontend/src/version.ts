import { createHash } from 'node:crypto'
import { readdir, readFile } from 'node:fs/promises'
import { join, relative } from 'node:path'

/** A digest of the runtime's source in `directory`: runtimes with the same source report the same version. */
export async function sourceDigest(directory: string): Promise<string> {
  const entries = await readdir(directory, { recursive: true, withFileTypes: true })
  const files = entries.filter((entry) => entry.isFile()).map((entry) => join(entry.parentPath, entry.name)).sort()
  const hash = createHash('sha256')
  for (const file of files) hash.update(relative(directory, file)).update('\0').update(await readFile(file)).update('\0')
  return hash.digest('hex').slice(0, 10)
}
