#!/usr/bin/env node
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { parseArgs } from 'node:util'
import { buildIsolatedEnv, cleanupActiveDrives, driveScenarios, prepareScenarioFixture } from './drive.mjs'
import { evidenceRefName, uploadEvidenceToRef } from './evidence-ref.mjs'
import {
  CONTROLS,
  SCENARIOS,
  UPLOAD_MODES,
  buildEvidenceComment,
  chooseUploadMode,
  ghCommentArgs,
  inlineAppendedVideos,
} from './pure.mjs'
import { resolveWtermAssets, startSimServer } from './sim-server.mjs'
import { fillVerificationEvidence } from './verification-block.mjs'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(HERE, '../..')
const DEFAULT_BINARY = path.join(REPO_ROOT, 'target/debug/rsim')
const BUILD_STAMP = path.join(REPO_ROOT, 'target/.cli-sim-build-stamp')
const DEFAULT_EVIDENCE_ROOT = path.join(REPO_ROOT, 'target/verify-rsim-cli')

const HELP = `cli-sim: drive the rsim CLI in a browser wterm terminal simulator and capture PR visual evidence.

Usage: node scripts/cli-sim/cli.mjs <command> [options]

Commands:
  build                                       Build debug rsim via rustup cargo, stamp freshness, and run doctor.
  doctor [--binary PATH]                      Read-only checks: node, rustup toolchain, rsim binary, python3 pty, wterm, Chromium, ffmpeg, gh.
  scenarios                                   List built-in scenarios and known-bad controls.
  serve [--scenario ID | --args "..."] [--port N] [--cols N] [--rows N] [--binary PATH]
                                              Start the interactive wterm browser simulator to inspect or interact live.
                                              Custom previews manage their own outputs; live proxying is not supported.
  drive <scenario|all|a,b> [options]          Drive scenarios headlessly in Chromium + wterm and write evidence.
  publish-evidence DIR [options]              Post before/after PNGs, MP4s, and verification block to a PR.

Drive options:
  --label NAME                                Label for this run (default: after; use before/after for pairs).
  --out DIR                                   Output directory for manifests, screenshots, and videos.
  --video                                     Record Playwright walkthrough video (.mp4 via ffmpeg, else .webm).
  --headed                                    Show the Chromium window while driving.
  --binary PATH                               Drive another built rsim binary (e.g. from a merge-base worktree).
  --sha SHA                                   Override manifest gitSha when --binary comes from another commit.
  --base SHA                                  Override manifest gitBase.
  --branch NAME                               Override manifest gitBranch.
  --allow-stale                               Drive even if the binary is older than crates/ sources.
  --control NAME                              Run a known-bad control (${Object.keys(CONTROLS).join('|')}); must exit 1.
  --block                                     Print the rsim-verification v1 block after driving.

Publish options:
  --pr N                                      Target pull request number (default: current branch PR).
  --labels before,after                       Manifest labels to include (default: before then after, or all).
  --intended-change TEXT                      One-sentence summary of the intended CLI change.
  --upload auto|attach|ref                    Upload transport (default: auto: attach on gh >= 2.99, else refs/evidence/pr-N).
  --dry-run                                   Write comment markdown locally without posting to GitHub.

Common options:
  --json                                      Machine-readable JSON stdout.
  -h, --help                                  Show this help.

Scenarios: ${Object.keys(SCENARIOS).join(', ')}
Exit codes: 0 pass, 1 failed assertion, 2 blocked (usage, stale build, missing prerequisite).`

function git(args, cwd = REPO_ROOT) {
  const res = spawnSync('git', ['-C', cwd, ...args], { encoding: 'utf8' })
  return res.status === 0 ? res.stdout.trim() : ''
}

function sha256File(filePath) {
  return createHash('sha256').update(readFileSync(filePath)).digest('hex')
}

function pinnedRustVersion(root = REPO_ROOT) {
  const toolchainFile = path.join(root, 'rust-toolchain.toml')
  if (!existsSync(toolchainFile)) return null
  const match = /channel\s*=\s*"([^"]+)"/.exec(readFileSync(toolchainFile, 'utf8'))
  return match?.[1] ?? null
}

function rustupEnv() {
  const cargoBin = path.join(os.homedir(), '.cargo', 'bin')
  const currentPath = process.env.PATH ?? ''
  if (existsSync(path.join(cargoBin, 'cargo')) && !currentPath.startsWith(`${cargoBin}${path.delimiter}`)) {
    return { ...process.env, PATH: `${cargoBin}${path.delimiter}${currentPath}` }
  }
  return { ...process.env }
}

function activeRustcVersion(env) {
  const res = spawnSync('rustc', ['--version'], { cwd: REPO_ROOT, env, encoding: 'utf8' })
  if (res.status !== 0) return null
  return res.stdout.trim().split(/\s+/)[1] ?? null
}

function newestMtime(targetPath) {
  let newest = 0
  if (!existsSync(targetPath)) return newest
  const stat = statSync(targetPath)
  if (!stat.isDirectory()) return stat.mtimeMs
  const walk = (current) => {
    for (const entry of readdirSync(current, { withFileTypes: true })) {
      if (entry.name === 'target' || entry.name === 'node_modules' || entry.name.startsWith('.')) continue
      const full = path.join(current, entry.name)
      if (entry.isDirectory()) walk(full)
      else newest = Math.max(newest, statSync(full).mtimeMs)
    }
  }
  walk(targetPath)
  return newest
}

function binaryCheckoutRoot(binaryPath) {
  const resolved = path.resolve(binaryPath)
  const parent = path.dirname(resolved)
  const grandParent = path.dirname(parent)
  if (path.basename(grandParent) === 'target') {
    const candidate = path.dirname(grandParent)
    if (existsSync(path.join(candidate, 'Cargo.toml')) && existsSync(path.join(candidate, 'crates'))) {
      return candidate
    }
  }
  return null
}

function checkBinaryFresh(binaryPath) {
  if (!existsSync(binaryPath)) {
    return { present: false, fresh: false, detail: `${binaryPath} not found` }
  }
  const checkoutRoot = binaryCheckoutRoot(binaryPath)
  if (!checkoutRoot) {
    return {
      present: true,
      fresh: false,
      detail: 'Cannot verify binary freshness outside a target/<profile>/rsim checkout',
    }
  }
  const stamp = path.join(checkoutRoot, 'target/.cli-sim-build-stamp')
  const binMtime = Math.max(statSync(binaryPath).mtimeMs, existsSync(stamp) ? statSync(stamp).mtimeMs : 0)
  const srcMtime = Math.max(
    newestMtime(path.join(checkoutRoot, 'crates')),
    newestMtime(path.join(checkoutRoot, 'Cargo.toml')),
    newestMtime(path.join(checkoutRoot, 'Cargo.lock'))
  )
  const fresh = binMtime >= srcMtime
  return {
    present: true,
    fresh,
    detail: fresh
      ? `${path.relative(checkoutRoot, binaryPath)} is up to date with crates/`
      : `crates/ or Cargo manifests are newer than ${path.relative(checkoutRoot, binaryPath)}`,
  }
}

function resolveDriveGitProvenance(binaryPath, explicitBinary, overrides) {
  const binaryDir = path.dirname(path.resolve(binaryPath))
  const worktreeRoot = explicitBinary ? git(['rev-parse', '--show-toplevel'], binaryDir) : REPO_ROOT
  if (worktreeRoot) {
    const worktreeHead = git(['rev-parse', 'HEAD'], worktreeRoot)
    const sha = overrides.sha || worktreeHead
    const base =
      overrides.base ||
      git(['merge-base', 'HEAD', 'origin/main'], worktreeRoot) ||
      git(['merge-base', 'HEAD', 'origin/main'])
    const branch = overrides.branch || git(['rev-parse', '--abbrev-ref', 'HEAD'], worktreeRoot)
    const worktreeDirty = git(['status', '--porcelain'], worktreeRoot).length > 0
    const shaMatchesWorktree = Boolean(worktreeHead && sha === worktreeHead)
    return { sha, base, branch, dirty: worktreeDirty || !shaMatchesWorktree }
  }
  if (!overrides.sha) {
    fail(
      `--binary "${binaryPath}" is outside any git worktree, so its commit cannot be verified automatically`,
      'Pass --sha <40-hex-commit> explicitly or point --binary into a git worktree'
    )
  }
  return {
    sha: overrides.sha,
    base: overrides.base || git(['merge-base', 'HEAD', 'origin/main']),
    branch: overrides.branch || 'detached',
    dirty: true,
  }
}

function emit(json, payload, human) {
  if (json || !human) process.stdout.write(`${JSON.stringify(payload, null, 2)}\n`)
  else process.stdout.write(`${human.trimEnd()}\n`)
}

function fail(message, remedy, code = 2) {
  process.stderr.write(`${JSON.stringify({ outcome: 'blocked', error: message, remedy })}\n`)
  process.exit(code)
}

function runDoctor(binaryPath = DEFAULT_BINARY) {
  const checks = []
  const add = (id, ok, detail, remedy) => {
    checks.push({ id, ok, detail, ...(ok || !remedy ? {} : { remedy }) })
  }

  const [major, minor] = process.versions.node.split('.').map(Number)
  add('node', major > 22 || (major === 22 && minor >= 12), `Node ${process.versions.node}`, 'Use Node >= 22.12')

  const env = rustupEnv()
  const pinned = pinnedRustVersion()
  const active = activeRustcVersion(env)
  add(
    'rust-toolchain',
    Boolean(active && (!pinned || active === pinned)),
    active ? `rustc ${active}${pinned ? ` (pinned ${pinned})` : ''}` : 'rustc not found',
    `Put ~/.cargo/bin ahead of other cargo binaries on PATH and install toolchain ${pinned ?? ''}`.trim()
  )

  const binState = checkBinaryFresh(binaryPath)
  add('rsim-binary', binState.present && binState.fresh, binState.detail, 'Run node scripts/cli-sim/cli.mjs build')

  const py = spawnSync('python3', ['-c', 'import pty, termios, fcntl, select; print("ok")'], { encoding: 'utf8' })
  add(
    'python3-pty',
    py.status === 0 && py.stdout.includes('ok'),
    py.status === 0 ? 'python3 stdlib pty available' : 'python3 pty check failed',
    'Install python3 with stdlib pty support'
  )

  let wtermOk = false
  let wtermDetail = ''
  try {
    const assets = resolveWtermAssets()
    wtermOk = existsSync(path.join(assets.domDistDir, 'index.js')) && existsSync(assets.domCssPath)
    wtermDetail = wtermOk ? `@wterm/dom resolved (${assets.domDistDir})` : 'Missing @wterm/dom dist files'
  } catch (error) {
    wtermDetail = error instanceof Error ? error.message : String(error)
  }
  add('wterm', wtermOk, wtermDetail, 'Run npm --prefix scripts/cli-sim ci')

  const pw = spawnSync(
    process.execPath,
    ['-e', "import('playwright-core').then(({chromium}) => console.log(chromium.executablePath()))"],
    { cwd: HERE, encoding: 'utf8' }
  )
  const chromiumPath = pw.stdout?.trim() ?? ''
  const playwrightLoaded = pw.status === 0
  add(
    'playwright-chromium',
    playwrightLoaded && Boolean(chromiumPath) && existsSync(chromiumPath),
    playwrightLoaded ? chromiumPath || 'Chromium executable not found' : 'playwright-core could not load',
    playwrightLoaded
      ? 'Run ./scripts/cli-sim/node_modules/.bin/playwright-core install chromium'
      : 'Run npm --prefix scripts/cli-sim ci'
  )

  const ffmpeg = spawnSync('ffmpeg', ['-version'], { encoding: 'utf8' })
  add(
    'ffmpeg (optional)',
    true,
    ffmpeg.status === 0 ? 'present: videos transcode to .mp4' : 'absent: videos remain .webm'
  )

  const gh = spawnSync('gh', ['--version'], { encoding: 'utf8' })
  const upload = chooseUploadMode('auto', gh.stdout ?? '')
  add('gh-publish (optional)', true, upload.reason)

  return { ok: checks.every((item) => item.ok), checks }
}

function formatDoctor(checks) {
  return checks
    .map((item) => `${item.ok ? '✓' : '✗'} ${item.id}: ${item.detail}${item.remedy ? ` -> ${item.remedy}` : ''}`)
    .join('\n')
}

function parseScenarioList(raw) {
  if (raw === 'all') return Object.keys(SCENARIOS)
  const ids = raw
    .split(',')
    .map((item) => item.trim())
    .filter(Boolean)
  for (const id of ids) {
    if (!Object.hasOwn(SCENARIOS, id)) {
      fail(`Unknown scenario "${id}"`, `Choose from: ${Object.keys(SCENARIOS).join(', ')}, or all`)
    }
  }
  if (ids.length === 0) fail('No scenario specified', 'Pass a scenario name or "all"')
  return ids
}

function readManifests(dir, labelFilter) {
  const candidates = readdirSync(dir)
    .filter((name) => name.endsWith('.json') && !name.endsWith('-observations.json'))
    .map((name) => JSON.parse(readFileSync(path.join(dir, name), 'utf8')))
  if (
    candidates.some(
      (manifest) =>
        !manifest.scenarios?.length || !manifest.scenarios.every((run) => Object.hasOwn(SCENARIOS, run.scenario))
    )
  ) {
    fail('Not an rsim CLI evidence manifest', 'Publish a directory produced by node scripts/cli-sim/cli.mjs drive')
  }
  if (candidates.some((manifest) => manifest.control)) {
    fail('Directory contains a known-bad control run', 'Publish a directory without --control runs')
  }
  if (labelFilter?.length) {
    const foundLabels = new Set(candidates.map((item) => item.label))
    const missingLabels = labelFilter.filter((label) => !foundLabels.has(label))
    if (missingLabels.length > 0) {
      fail(
        `Requested label(s) not found in ${dir}: ${missingLabels.join(', ')}`,
        'Check --labels or re-run drive with those labels'
      )
    }
  }
  const filtered = labelFilter?.length ? candidates.filter((item) => labelFilter.includes(item.label)) : candidates
  if (filtered.length === 0) fail(`No evidence manifests found in ${dir}`, 'Run node scripts/cli-sim/cli.mjs drive first')
  filtered.sort((a, b) => {
    if (a.label === 'before' && b.label !== 'before') return -1
    if (b.label === 'before' && a.label !== 'before') return 1
    return a.capturedAt.localeCompare(b.capturedAt)
  })
  return filtered
}

function splitSimpleArgs(raw) {
  const args = []
  let current = ''
  let quote = null
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i]
    if (quote) {
      if (ch === quote) quote = null
      else current += ch
    } else if (ch === '"' || ch === "'") {
      quote = ch
    } else if (/\s/.test(ch)) {
      if (current) {
        args.push(current)
        current = ''
      }
    } else {
      current += ch
    }
  }
  if (quote) fail(`Unclosed quote in --args "${raw}"`, 'Close the quote or pass a --scenario ID')
  if (current) args.push(current)
  return args
}

const CUSTOM_PREVIEW_COMMANDS = new Set([
  'calibrate', 'diagnose', 'diff', 'fork', 'guards', 'help', 'import', 'regrade', 'report', 'run', 'step-replay',
  '--help', '-h', '--version', '-V',
])

const CUSTOM_DEFAULT_OUTPUTS = {
  import: ['--out', 'seeds.jsonl'],
  report: ['--out', 'report.html'],
  run: ['--out-dir', 'out'],
}

function prepareCustomPreview(args) {
  const [command, ...options] = args
  if (!CUSTOM_PREVIEW_COMMANDS.has(command)) {
    throw new Error(`Custom previews do not support ${JSON.stringify(command ?? '(empty command)')}; run rsim directly instead`)
  }
  const hasOutput = options.some((arg) => /^(--out|--out-dir|--spec-out)(=|$)/.test(arg))
  if (hasOutput) {
    throw new Error('Custom previews manage their own outputs; omit --out, --out-dir, and --spec-out or run rsim directly')
  }

  const scratchDir = mkdtempSync(path.join(os.tmpdir(), 'rsim-cli-serve-'))
  const cleanup = () => rmSync(scratchDir, { recursive: true, force: true })
  try {
    const managedArgs = []
    const output = CUSTOM_DEFAULT_OUTPUTS[command]
    if (output) managedArgs.push(output[0], path.join(scratchDir, output[1]))
    const endOfOptions = options.indexOf('--')
    const flags = endOfOptions < 0 ? options : options.slice(0, endOfOptions)
    if ((command === 'run' || command === 'regrade') && !flags.includes('--no-cache')) managedArgs.push('--no-cache')
    return { cliArgs: [command, ...managedArgs, ...options], env: buildIsolatedEnv(scratchDir), cleanup }
  } catch (error) {
    cleanup()
    throw error
  }
}

async function main() {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: {
      help: { type: 'boolean', short: 'h', default: false },
      json: { type: 'boolean', default: false },
      label: { type: 'string' },
      out: { type: 'string' },
      video: { type: 'boolean', default: false },
      headed: { type: 'boolean', default: false },
      binary: { type: 'string' },
      sha: { type: 'string' },
      base: { type: 'string' },
      branch: { type: 'string' },
      'allow-stale': { type: 'boolean', default: false },
      control: { type: 'string' },
      block: { type: 'boolean', default: false },
      scenario: { type: 'string' },
      args: { type: 'string' },
      port: { type: 'string' },
      cols: { type: 'string' },
      rows: { type: 'string' },
      pr: { type: 'string' },
      labels: { type: 'string' },
      'intended-change': { type: 'string' },
      upload: { type: 'string' },
      'dry-run': { type: 'boolean', default: false },
    },
  })

  const command = positionals[0]
  if (values.help || !command) {
    process.stdout.write(`${HELP}\n`)
    return
  }

  const json = Boolean(values.json)

  if (command === 'scenarios') {
    const payload = { scenarios: Object.values(SCENARIOS), controls: Object.values(CONTROLS) }
    const human = [
      'Scenarios:',
      ...Object.values(SCENARIOS).map((item) => `  ${item.id.padEnd(18)} [${item.mode.padEnd(8)}] ${item.summary}`),
      '',
      'Known-bad controls (--control):',
      ...Object.values(CONTROLS).map((item) => `  ${item.id.padEnd(22)} [${item.scenario}] ${item.description}`),
    ].join('\n')
    emit(json, payload, human)
    return
  }

  if (command === 'build') {
    const env = rustupEnv()
    const built = spawnSync('cargo', ['build', '--locked'], {
      cwd: REPO_ROOT,
      env,
      stdio: json ? 'pipe' : 'inherit',
    })
    if (built.status !== 0) {
      fail('cargo build --locked failed', 'Fix Rust compile errors and ensure ~/.cargo/bin rustup toolchain is active')
    }
    writeFileSync(BUILD_STAMP, `${new Date().toISOString()}\n`)
    const doc = runDoctor(DEFAULT_BINARY)
    emit(json, { outcome: doc.ok ? 'ready' : 'blocked', ...doc }, formatDoctor(doc.checks))
    if (!doc.ok) process.exit(2)
    return
  }

  if (command === 'doctor') {
    const binaryPath = values.binary ? path.resolve(values.binary) : DEFAULT_BINARY
    const doc = runDoctor(binaryPath)
    emit(json, { outcome: doc.ok ? 'ready' : 'blocked', ...doc }, formatDoctor(doc.checks))
    if (!doc.ok) process.exit(2)
    return
  }

  if (command === 'serve') {
    const binaryPath = values.binary ? path.resolve(values.binary) : DEFAULT_BINARY
    const binState = checkBinaryFresh(binaryPath)
    if (!binState.present) fail(binState.detail, 'Run node scripts/cli-sim/cli.mjs build first')
    if (!binState.fresh && !values['allow-stale']) {
      fail(binState.detail, 'Run node scripts/cli-sim/cli.mjs build (or pass --allow-stale)')
    }
    const port = values.port ? Number(values.port) : 0
    if (!Number.isInteger(port) || port < 0 || port > 65535) {
      fail(`Invalid --port "${String(values.port)}"`, 'Pass an integer between 0 and 65535')
    }

    let fixture = null
    let title
    let badge
    let commandLine
    let cols
    let rows
    let ptyFactory

    if (values.args) {
      fixture = prepareCustomPreview(splitSimpleArgs(values.args))
      cols = values.cols ? Number(values.cols) : 120
      rows = values.rows ? Number(values.rows) : 32
      title = 'rsim — custom preview'
      badge = 'live · custom'
      commandLine = `rsim ${values.args}`
      ptyFactory = (size) => ({
        command: binaryPath,
        args: fixture.cliArgs,
        cwd: REPO_ROOT,
        env: fixture.env,
        cols: size.cols,
        rows: size.rows,
      })
    } else {
      const scenarioId = values.scenario ?? 'showcase-run'
      if (!Object.hasOwn(SCENARIOS, scenarioId)) {
        fail(`Unknown scenario "${scenarioId}"`, `Choose from: ${Object.keys(SCENARIOS).join(', ')}`)
      }
      const def = SCENARIOS[scenarioId]
      if (def.mode !== 'pty') {
        fail(`Scenario "${scenarioId}" is headless-only`, 'Pick a PTY scenario for serve, e.g. --scenario showcase-run')
      }
      cols = values.cols ? Number(values.cols) : def.cols
      rows = values.rows ? Number(values.rows) : def.rows
      title = `rsim — ${def.title}`
      badge = `live · ${scenarioId}`
      commandLine = def.displayCommand
      fixture = prepareScenarioFixture({
        repoRoot: REPO_ROOT,
        binaryPath,
        scenarioId,
        scratchRoot: os.tmpdir(),
      })
      ptyFactory = (size) => ({
        command: binaryPath,
        args: fixture.cliArgs,
        cwd: fixture.cwd,
        env: fixture.env,
        cols: size.cols,
        rows: size.rows,
      })
    }

    if (!Number.isInteger(cols) || cols < 20 || cols > 300) {
      fixture?.cleanup()
      fail(`Invalid --cols "${String(values.cols)}"`, 'Pass an integer between 20 and 300')
    }
    if (!Number.isInteger(rows) || rows < 6 || rows > 120) {
      fixture?.cleanup()
      fail(`Invalid --rows "${String(values.rows)}"`, 'Pass an integer between 6 and 120')
    }

    const sim = await startSimServer({
      title,
      badge,
      commandLine,
      cols,
      rows,
      port,
      spawnImmediately: false,
      ptyFactory,
    }).catch((error) => {
      fixture?.cleanup()
      throw error
    })

    emit(
      json,
      { outcome: 'ready', url: sim.url, commandLine, cols, rows },
      `rsim CLI simulator ready at ${sim.url}\nCommand: ${commandLine} (${cols}×${rows})\nPress Ctrl-C to stop.`
    )

    const shutdown = async () => {
      await sim.close()
      fixture?.cleanup()
      process.exit(0)
    }
    process.on('SIGINT', () => void shutdown())
    process.on('SIGTERM', () => void shutdown())
    await new Promise(() => undefined)
    return
  }

  if (command === 'drive') {
    const rawTarget = positionals[1]
    if (!rawTarget) {
      fail('drive requires a scenario name or "all"', 'Example: node scripts/cli-sim/cli.mjs drive showcase-run --video')
    }
    const scenarios = parseScenarioList(rawTarget)
    const binaryPath = values.binary ? path.resolve(values.binary) : DEFAULT_BINARY
    const binState = checkBinaryFresh(binaryPath)
    if (!binState.present) fail(binState.detail, 'Run node scripts/cli-sim/cli.mjs build first')
    if (!binState.fresh && !values['allow-stale']) {
      fail(binState.detail, 'Run node scripts/cli-sim/cli.mjs build (or pass --allow-stale)')
    }

    let control
    if (values.control) {
      if (!Object.hasOwn(CONTROLS, values.control)) {
        fail(`Unknown control "${values.control}"`, `Choose from: ${Object.keys(CONTROLS).join(', ')}`)
      }
      control = values.control
      if (!scenarios.includes(CONTROLS[control].scenario)) {
        fail('Control does not target the selected scenarios', `Select ${CONTROLS[control].scenario} or "all"`)
      }
    }

    const label = values.label ?? 'after'
    if (!/^[a-zA-Z0-9][a-zA-Z0-9._-]*$/.test(label)) {
      fail(`Invalid --label "${label}"`, 'Use only letters, numbers, dots, underscores, or hyphens')
    }

    const stamp = new Date().toISOString().replace(/[:.]/g, '-')
    const outDir = values.out ? path.resolve(values.out) : path.join(DEFAULT_EVIDENCE_ROOT, stamp)
    mkdirSync(outDir, { recursive: true })

    const provenance = resolveDriveGitProvenance(binaryPath, Boolean(values.binary), {
      sha: values.sha,
      base: values.base,
      branch: values.branch,
    })

    let stopping = false
    const onSignal = (code) => () => {
      if (stopping) return
      stopping = true
      void cleanupActiveDrives().finally(() => process.exit(code))
    }
    const onSigInt = onSignal(130)
    const onSigTerm = onSignal(143)
    process.on('SIGINT', onSigInt)
    process.on('SIGTERM', onSigTerm)

    let manifest
    try {
      manifest = await driveScenarios({
        repoRoot: REPO_ROOT,
        scenarios,
        binaryPath,
        binarySha256: sha256File(binaryPath),
        outDir,
        label,
        video: Boolean(values.video),
        headed: Boolean(values.headed),
        control,
        git: provenance,
        binaryFresh: binState.fresh,
      })
    } finally {
      process.off('SIGINT', onSigInt)
      process.off('SIGTERM', onSigTerm)
    }

    const allPassed = manifest.scenarios.every((run) => run.passed)
    const blockPreview = values.block ? buildEvidenceComment([manifest]).body : undefined
    const lines = [
      `Evidence written to ${outDir} (label=${manifest.label}, sha=${manifest.gitSha.slice(0, 10)})`,
      ...manifest.scenarios.flatMap((run) => [
        `${run.passed ? '✓' : '✗'} ${run.scenario} (exit ${String(run.exitCode)})`,
        ...run.assertions.map((check) => `    ${check.ok ? '✓' : '✗'} ${check.id}: ${check.detail}`),
      ]),
      ...(manifest.files.length > 0 ? [`Files: ${manifest.files.map((item) => item.file).join(', ')}`] : []),
      ...(blockPreview ? ['', blockPreview] : []),
    ].join('\n')

    emit(json, { outcome: allPassed ? 'passed' : 'failed', outDir, manifest }, lines)
    if (!allPassed) process.exit(1)
    return
  }

  if (command === 'publish-evidence') {
    const dirArg = positionals[1]
    const dir = dirArg ? path.resolve(dirArg) : ''
    if (!dirArg || !existsSync(dir)) {
      fail('publish-evidence needs an existing evidence DIR', 'Pass the DIR printed by node scripts/cli-sim/cli.mjs drive')
    }
    const manifests = readManifests(
      dir,
      values.labels
        ?.split(',')
        .map((item) => item.trim())
        .filter(Boolean)
    )
    const missing = manifests
      .flatMap((item) => item.files)
      .filter(
        (item) =>
          !(
            /^[a-zA-Z0-9][a-zA-Z0-9._-]*\.(png|mp4|webm)$/.test(item.file) &&
            lstatSync(path.join(dir, item.file), { throwIfNoEntry: false })?.isFile()
          )
      )
    if (missing.length > 0) {
      fail(
        `Missing capture files in ${dir}: ${missing.map((item) => item.file).join(', ')}`,
        'Re-run drive into the same directory'
      )
    }

    const requested = values.upload ?? 'auto'
    if (!UPLOAD_MODES.includes(requested)) {
      fail(`Invalid --upload "${requested}"`, `Use one of: ${UPLOAD_MODES.join(', ')}`)
    }

    const gh = (args) => spawnSync('gh', args, { cwd: REPO_ROOT, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })
    const upload = chooseUploadMode(requested, gh(['--version']).stdout ?? '')
    const fallbackBase = git(['merge-base', 'HEAD', 'origin/main'])
    const bodyFile = path.join(dir, 'cli-evidence.comment.md')
    const draft = buildEvidenceComment(manifests, values['intended-change'], {
      fallbackBase,
      uploadMode: upload.mode,
    })
    writeFileSync(bodyFile, draft.body)
    for (const warning of draft.warnings) console.error(`[cli-sim] ${warning}`)

    const pr = values.pr
      ? Number(values.pr)
      : Number(gh(['pr', 'view', '--json', 'number', '--jq', '.number']).stdout.trim())
    if (!Number.isInteger(pr) || pr <= 0) {
      fail('No pull request found for this branch', 'Pass --pr N explicitly')
    }
    const repo = gh(['repo', 'view', '--json', 'nameWithOwner', '--jq', '.nameWithOwner']).stdout.trim()
    if (!/^[^/\s]+\/[^/\s]+$/.test(repo)) {
      fail('Could not resolve GitHub repository', 'Run gh auth status')
    }

    if (upload.mode === 'ref') {
      const files = draft.attachments.map((item) => item.file)
      if (values['dry-run']) {
        emit(json, {
          outcome: 'skipped',
          reason: `dry-run (${upload.reason})`,
          bodyFile,
          pr,
          upload: 'ref',
          ref: evidenceRefName(pr),
          files,
        })
        return
      }
      const uploaded = uploadEvidenceToRef({
        repo,
        prNumber: pr,
        gitSha: manifests.at(-1).gitSha,
        evidenceDir: dir,
        files,
      })
      const comment = buildEvidenceComment(manifests, values['intended-change'], {
        fallbackBase,
        uploadMode: 'ref',
        imageSource: (file) => uploaded.urls.get(file) ?? `./${file}`,
      })
      writeFileSync(bodyFile, comment.body)
      const posted = spawnSync('gh', ['pr', 'comment', String(pr), '--repo', repo, '--body-file', bodyFile], {
        cwd: dir,
        encoding: 'utf8',
      })
      if (posted.status !== 0) fail(`gh pr comment failed: ${posted.stderr.trim()}`, 'Check gh auth status')
      emit(json, {
        outcome: 'passed',
        pr,
        url: posted.stdout.trim().split('\n').pop() ?? '',
        upload: 'ref',
        ref: uploaded.ref,
        commit: uploaded.commitSha,
        attachments: files.length,
      })
      return
    }

    const args = ghCommentArgs(repo, pr, path.basename(bodyFile), draft.attachments)
    if (values['dry-run']) {
      emit(json, {
        outcome: 'skipped',
        reason: `dry-run (${upload.reason})`,
        bodyFile,
        pr,
        upload: 'attach',
        command: `gh ${args.map((arg) => (/[\s#]/.test(arg) ? JSON.stringify(arg) : arg)).join(' ')}`,
      })
      return
    }

    const posted = spawnSync('gh', args, { cwd: dir, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })
    if (posted.status !== 0) {
      fail(`gh pr comment failed: ${posted.stderr.trim()}`, 'Retry with --upload ref or check gh auth status')
    }
    const url = posted.stdout.trim().split('\n').pop() ?? ''
    const commentId = /#issuecomment-(\d+)$/.exec(url)?.[1]
    let videosInline = false
    let evidenceFilled = false
    if (commentId) {
      const current = gh(['api', `repos/${repo}/issues/comments/${commentId}`, '--jq', '.body'])
      const inlined = current.status === 0 ? inlineAppendedVideos(current.stdout) : null
      const filled = fillVerificationEvidence(inlined ?? current.stdout)
      const next = filled ?? inlined
      if (current.status === 0 && next) {
        const patched =
          gh(['api', '-X', 'PATCH', `repos/${repo}/issues/comments/${commentId}`, '-f', `body=${next}`]).status === 0
        videosInline = patched && Boolean(inlined)
        evidenceFilled = patched && Boolean(filled)
      }
    }
    emit(json, {
      outcome: 'passed',
      pr,
      url,
      upload: 'attach',
      attachments: draft.attachments.length,
      videosInline,
      evidenceFilled,
    })
    return
  }

  fail(`Unknown command "${command}"`, 'Run node scripts/cli-sim/cli.mjs --help')
}

main().catch((error) => {
  fail(
    error instanceof Error ? error.message : String(error),
    'Run node scripts/cli-sim/cli.mjs --help or node scripts/cli-sim/cli.mjs doctor'
  )
})
