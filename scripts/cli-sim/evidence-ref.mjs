import fs from 'node:fs'
import path from 'node:path'
import { spawnSync } from 'node:child_process'

/** Per-PR git ref outside refs/heads so uploads do not trigger branch workflows or default fetches. */
export function evidenceRefName(prNumber) {
  return `refs/evidence/pr-${prNumber}`
}

/** Commit-scoped storage path inside the evidence ref. */
export function evidenceRepoPath({ gitSha, file }) {
  return `${gitSha}/${file}`
}

/** Commit-pinned github.com raw blob URL for rendering evidence files in PR comments. */
export function evidenceBlobUrl({ repo, commitSha, path: repoPath }) {
  const encoded = String(repoPath).split('/').map(encodeURIComponent).join('/')
  return `https://github.com/${repo}/blob/${commitSha}/${encoded}?raw=true`
}

/** Git-data tree entries (`POST /git/trees`) for uploaded blobs. */
export function evidenceTreeEntries(blobs) {
  return blobs.map(({ path: blobPath, sha }) => ({ path: blobPath, mode: '100644', type: 'blob', sha }))
}

function ghApi(repo, method, endpoint, body) {
  const args = ['api', '-X', method, `repos/${repo}/${endpoint}`]
  if (body !== undefined) args.push('--input', '-')
  const result = spawnSync('gh', args, {
    input: body === undefined ? undefined : JSON.stringify(body),
    encoding: 'utf8',
    maxBuffer: 64 * 1024 * 1024,
  })
  if (result.status === 0) return { ok: true, data: JSON.parse(result.stdout || 'null') }
  return { ok: false, status: /HTTP (\d{3})/.exec(result.stderr ?? '')?.[1] ?? null, stderr: (result.stderr ?? '').trim() }
}

const TRANSIENT_STATUS = /^(400|408|429|5\d\d)$/
const UPLOAD_ATTEMPTS = 4

function sleepSync(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms)
}

function withTransientRetry(api, sleep) {
  return (method, endpoint, body) => {
    let response = api(method, endpoint, body)
    if (endpoint.startsWith('git/refs')) return response
    for (let attempt = 1; attempt < UPLOAD_ATTEMPTS; attempt += 1) {
      if (response.ok || !(response.status === null || TRANSIENT_STATUS.test(response.status))) break
      sleep(attempt * 2000)
      response = api(method, endpoint, body)
    }
    return response
  }
}

function must(response, what) {
  if (!response.ok) throw new Error(`gh api ${what} failed: ${response.stderr}`)
  return response.data
}

function commitBlobsOnto({ api, prNumber, gitSha, ref, blobs }) {
  const refPath = ref.replace(/^refs\//, '')
  const existing = api('GET', `git/ref/${refPath}`)
  if (!existing.ok && existing.status !== '404') throw new Error(`gh api git/ref failed: ${existing.stderr}`)
  const parent = existing.ok ? existing.data.object.sha : null
  const baseTree = parent ? must(api('GET', `git/commits/${parent}`), 'parent commit').tree.sha : undefined
  const tree = must(
    api('POST', 'git/trees', { ...(baseTree ? { base_tree: baseTree } : {}), tree: evidenceTreeEntries(blobs) }),
    'tree'
  )
  const commit = must(
    api('POST', 'git/commits', {
      message: `evidence: PR #${prNumber} at ${gitSha}`,
      tree: tree.sha,
      parents: parent ? [parent] : [],
    }),
    'commit'
  )
  const moved = parent
    ? api('PATCH', `git/refs/${refPath}`, { sha: commit.sha, force: false })
    : api('POST', 'git/refs', { ref, sha: commit.sha })
  return moved.ok ? { commitSha: commit.sha } : { error: moved.stderr }
}

/** Uploads captures to `refs/evidence/pr-<n>` through the GitHub git-data API and returns commit-pinned URLs. */
export function uploadEvidenceToRef({
  repo,
  prNumber,
  gitSha,
  evidenceDir,
  files,
  api = (method, endpoint, body) => ghApi(repo, method, endpoint, body),
  readFile = (file) => fs.readFileSync(path.join(evidenceDir, file)),
  sleep = sleepSync,
}) {
  const ref = evidenceRefName(prNumber)
  const retrying = withTransientRetry(api, sleep)
  const blobs = files.map((file) => {
    const content = readFile(file).toString('base64')
    const blob = must(retrying('POST', 'git/blobs', { content, encoding: 'base64' }), `blob ${file}`)
    return { file, path: evidenceRepoPath({ gitSha, file }), sha: blob.sha }
  })
  let landed = commitBlobsOnto({ api: retrying, prNumber, gitSha, ref, blobs })
  if (landed.error) landed = commitBlobsOnto({ api: retrying, prNumber, gitSha, ref, blobs })
  if (landed.error) throw new Error(`gh api could not move ${ref}: ${landed.error}`)
  const urls = new Map(
    blobs.map((blob) => [blob.file, evidenceBlobUrl({ repo, commitSha: landed.commitSha, path: blob.path })])
  )
  return { ref, commitSha: landed.commitSha, urls }
}
