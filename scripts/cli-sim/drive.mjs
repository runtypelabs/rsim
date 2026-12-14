import { spawn, spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { SCENARIOS, applyControl, evaluateScenario } from './pure.mjs'
import { startSimServer } from './sim-server.mjs'

const activeCleanups = new Set()

/** Stops any in-flight drive processes, browsers, servers, and scratch directories on signal interruption. */
export async function cleanupActiveDrives() {
  const tasks = [...activeCleanups]
  activeCleanups.clear()
  await Promise.allSettled(tasks.map((fn) => fn()))
}

function toMp4(webmPath) {
  const mp4Path = webmPath.replace(/\.webm$/, '.mp4')
  const result = spawnSync('ffmpeg', [
    '-y',
    '-loglevel',
    'error',
    '-i',
    webmPath,
    '-movflags',
    '+faststart',
    '-pix_fmt',
    'yuv420p',
    mp4Path,
  ])
  if (result.status !== 0) return webmPath
  rmSync(webmPath, { force: true })
  return mp4Path
}

export function buildIsolatedEnv(scratchDir) {
  const home = path.join(scratchDir, 'home')
  const temp = path.join(scratchDir, 'tmp')
  mkdirSync(home, { recursive: true })
  mkdirSync(temp, { recursive: true })
  return {
    ...process.env,
    HOME: home,
    TMPDIR: temp,
    XDG_CACHE_HOME: path.join(home, '.cache'),
    XDG_CONFIG_HOME: path.join(home, '.config'),
    RSIM_PRICING_CACHE_PATH: path.join(home, '.cache', 'pricing.json'),
    TERM: 'xterm-256color',
    COLORTERM: 'truecolor',
    RSIM_OFFLINE: '1',
    RSIM_PRICING_SOURCE: 'none',
  }
}

/** Prepares an isolated scratch workspace and argv for a scenario, seeding prior runs when needed. */
export function prepareScenarioFixture({ repoRoot, binaryPath, scenarioId, scratchRoot }) {
  const scratchDir = mkdtempSync(path.join(scratchRoot, `rsim-cli-sim-${scenarioId}-`))
  const env = buildIsolatedEnv(scratchDir)
  const outDir = path.join(scratchDir, 'out')
  const seedRunDir = path.join(scratchDir, 'seed-run')
  const specPath = path.join(repoRoot, 'examples/showcase.toml')

  const cleanup = () => {
    rmSync(scratchDir, { recursive: true, force: true })
  }

  let cliArgs
  let cwd = repoRoot
  if (scenarioId === 'showcase-run' || scenarioId === 'narrow-run') {
    cliArgs = ['run', specPath, '--pricing-source', 'none', '--no-cache', '--out-dir', outDir]
  } else if (scenarioId === 'run-plan') {
    mkdirSync(outDir, { recursive: true })
    cliArgs = ['run', specPath, '--plan', '--pricing-source', 'none', '--no-cache', '--out-dir', outDir]
  } else if (scenarioId === 'headless-json') {
    cliArgs = ['run', specPath, '--pricing-source', 'none', '--no-cache', '--json', '--out-dir', outDir]
  } else if (scenarioId === 'saved-diff' || scenarioId === 'diagnose-pack') {
    const seed = spawnSync(
      binaryPath,
      ['run', specPath, '--pricing-source', 'none', '--no-cache', '--quiet', '--out-dir', seedRunDir],
      { cwd: repoRoot, env, encoding: 'utf8' }
    )
    if (seed.status !== 0) {
      cleanup()
      throw new Error(`Failed to seed showcase run for ${scenarioId} (exit ${String(seed.status)}): ${seed.stderr.trim()}`)
    }
    cwd = scratchDir
    if (scenarioId === 'saved-diff') {
      cliArgs = ['diff', 'seed-run', 'seed-run', '--baseline-variant', 'baseline', '--candidate-variant', 'policy_checked']
    } else {
      cliArgs = ['diagnose', 'seed-run/packs/policy_checked_eligible_refund_t0.simpack.json']
    }
  } else {
    cleanup()
    throw new Error(`Unsupported scenario "${scenarioId}"`)
  }

  const readSideEffects = () => {
    if (scenarioId === 'run-plan') {
      return {
        outDirEntries: existsSync(outDir) ? readdirSync(outDir) : [],
      }
    }
    if (scenarioId === 'showcase-run' || scenarioId === 'narrow-run' || scenarioId === 'headless-json') {
      const reportPath = path.join(outDir, 'report.json')
      const episodesPath = path.join(outDir, 'episodes.jsonl')
      const htmlPath = path.join(outDir, 'report.html')
      const packPath = path.join(outDir, 'packs', 'policy_checked_eligible_refund_t0.simpack.json')
      let reportJson = null
      if (existsSync(reportPath)) {
        try {
          reportJson = JSON.parse(readFileSync(reportPath, 'utf8'))
        } catch {
          reportJson = null
        }
      }
      const episodeCount = existsSync(episodesPath)
        ? readFileSync(episodesPath, 'utf8').split('\n').filter((line) => line.trim().length > 0).length
        : 0
      return {
        reportJson,
        episodeCount,
        reportHtmlPresent: existsSync(htmlPath),
        packPresent: existsSync(packPath),
      }
    }
    return {}
  }

  return { scratchDir, cwd, env, cliArgs, readSideEffects, cleanup }
}

async function readScreen(page) {
  return page.evaluate(async () => globalThis.__rsimSim.readText())
}

async function readSimStatus(page) {
  return page.evaluate(() => globalThis.__rsimSim.getStatus())
}

async function waitForExit(page, timeoutMs = 30_000) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    const status = await readSimStatus(page)
    if (status.exited) return true
    await page.waitForTimeout(100)
  }
  return false
}

async function runHeadlessScenario(options, scenarioId) {
  const fixture = prepareScenarioFixture({
    repoRoot: options.repoRoot,
    binaryPath: options.binaryPath,
    scenarioId,
    scratchRoot: options.scratchRoot,
  })
  let activeChild = null
  const killChildGroup = () => {
    if (!activeChild?.pid) return
    try {
      process.kill(-activeChild.pid, 'SIGKILL')
    } catch (error) {
      if (error.code !== 'ESRCH') throw error
    }
  }
  const teardown = async () => {
    killChildGroup()
    fixture.cleanup()
  }
  activeCleanups.add(teardown)
  try {
    const result = await new Promise((resolve, reject) => {
      const child = spawn(options.binaryPath, fixture.cliArgs, {
        cwd: fixture.cwd,
        env: fixture.env,
        detached: true,
        stdio: ['ignore', 'pipe', 'pipe'],
      })
      activeChild = child
      const out = []
      const err = []
      let timedOut = false
      const timer = setTimeout(() => {
        timedOut = true
        killChildGroup()
      }, 30_000)
      child.on('error', reject)
      child.stdout.on('data', (chunk) => out.push(chunk))
      child.stderr.on('data', (chunk) => err.push(chunk))
      child.on('close', (code) => {
        activeChild = null
        clearTimeout(timer)
        resolve({
          stdout: Buffer.concat(out).toString('utf8'),
          stderr: Buffer.concat(err).toString('utf8'),
          exitCode: code,
          timedOut,
        })
      })
    })
    return {
      scenario: scenarioId,
      mode: 'headless',
      exitCode: result.exitCode,
      screenText: result.stdout,
      rawTranscript: result.stdout,
      stderr: result.stderr,
      sideEffects: fixture.readSideEffects(),
      stepErrors: result.timedOut ? ['Headless CLI command timed out after 30s'] : [],
    }
  } finally {
    activeCleanups.delete(teardown)
    await teardown()
  }
}

async function runPtyScenario(options, scenarioId, files) {
  const { chromium } = await import('playwright-core')
  const def = SCENARIOS[scenarioId]
  const fixture = prepareScenarioFixture({
    repoRoot: options.repoRoot,
    binaryPath: options.binaryPath,
    scenarioId,
    scratchRoot: options.scratchRoot,
  })
  const viewport = {
    width: Math.max(920, def.cols * 8 + 110),
    height: Math.max(640, def.rows * 19 + 140),
  }

  const videoDir = path.join(options.outDir, `.video-${options.label}-${scenarioId}`)
  const stepErrors = []
  let finalScreenText = ''
  let videoRecordPath = null
  let sim = null
  let browser = null
  let exitCode = null
  let rawTranscript = ''
  let sideEffects = {}

  const teardownOnSignal = async () => {
    if (browser) await browser.close().catch(() => undefined)
    if (sim) await sim.close().catch(() => undefined)
    fixture.cleanup()
    rmSync(videoDir, { recursive: true, force: true })
  }
  activeCleanups.add(teardownOnSignal)

  try {
    sim = await startSimServer({
      title: `rsim — ${def.title}`,
      badge: `${options.label} · ${options.git.sha.slice(0, 7)}`,
      commandLine: def.displayCommand,
      cols: def.cols,
      rows: def.rows,
      spawnImmediately: false,
      ptyFactory: ({ cols, rows }) => ({
        command: options.binaryPath,
        args: fixture.cliArgs,
        cwd: fixture.cwd,
        env: fixture.env,
        cols,
        rows,
      }),
    })
    browser = await chromium.launch({ headless: !options.headed })
    const context = await browser.newContext({
      viewport,
      colorScheme: 'dark',
      ...(options.video ? { recordVideo: { dir: videoDir, size: viewport } } : {}),
    })
    const page = await context.newPage()
    const pageErrors = []
    page.on('pageerror', (error) => pageErrors.push(error.message))
    page.on('console', (msg) => {
      if (msg.type() === 'error') pageErrors.push(msg.text())
    })
    await page.goto(sim.url, { waitUntil: 'load' })
    try {
      await page.waitForFunction(() => Boolean(globalThis.__rsimSim), undefined, { timeout: 15_000 })
    } catch (error) {
      throw new Error(
        `wterm simulator failed to mount (${pageErrors.join('; ') || (error instanceof Error ? error.message : String(error))})`,
        { cause: error }
      )
    }
    await page.evaluate(async () => {
      await globalThis.__rsimSim.ready
    })

    if (!(await waitForExit(page))) {
      stepErrors.push('CLI did not exit within 30 seconds')
    }
    // Give wterm a frame to flush final PTY bytes into the DOM before capturing.
    await page.waitForTimeout(150)
    const shotFile = `${options.label}-${scenarioId}-result.png`
    await page.locator('#sim-window').screenshot({ path: path.join(options.outDir, shotFile) })
    files.push({
      file: shotFile,
      kind: 'screenshot',
      scenario: scenarioId,
      step: 'result',
      caption: def.title,
    })
    finalScreenText = await readScreen(page)
    if (options.video) {
      // Hold the completed terminal briefly so the walkthrough video ends cleanly on the result.
      await page.waitForTimeout(450)
    }
    const video = page.video()
    await context.close()
    if (video) videoRecordPath = await video.path()
  } finally {
    activeCleanups.delete(teardownOnSignal)
    if (browser) await browser.close().catch(() => undefined)
    if (sim) {
      exitCode = sim.getExitCode()
      rawTranscript = sim.getTranscript()
      await sim.close().catch(() => undefined)
    }
    try {
      sideEffects = fixture.readSideEffects()
    } finally {
      fixture.cleanup()
    }
  }

  if (videoRecordPath && existsSync(videoRecordPath)) {
    const rawWebm = path.join(options.outDir, `${options.label}-${scenarioId}.webm`)
    renameSync(videoRecordPath, rawWebm)
    rmSync(videoDir, { recursive: true, force: true })
    const finalVideo = toMp4(rawWebm)
    files.push({
      file: path.basename(finalVideo),
      kind: 'video',
      scenario: scenarioId,
      step: 'walkthrough',
      caption: `${def.title} walkthrough`,
    })
  } else {
    rmSync(videoDir, { recursive: true, force: true })
  }

  return {
    scenario: scenarioId,
    mode: 'pty',
    exitCode,
    screenText: finalScreenText,
    rawTranscript,
    stderr: '',
    sideEffects,
    stepErrors,
  }
}

/** Runs selected scenarios, writes `<label>.json`, `<label>-observations.json`, and PNG/MP4 captures. */
export async function driveScenarios(options) {
  mkdirSync(options.outDir, { recursive: true })
  const scratchRoot = options.scratchRoot ?? os.tmpdir()
  mkdirSync(scratchRoot, { recursive: true })
  const files = []
  const observations = []
  const results = []

  for (const scenarioId of options.scenarios) {
    const observed =
      SCENARIOS[scenarioId].mode === 'headless'
        ? await runHeadlessScenario({ ...options, scratchRoot }, scenarioId)
        : await runPtyScenario({ ...options, scratchRoot }, scenarioId, files)
    const obs = applyControl(observed, options.control)
    const assertions = evaluateScenario(obs)
    observations.push(obs)
    results.push({
      scenario: scenarioId,
      passed: assertions.every((item) => item.ok),
      exitCode: obs.exitCode,
      assertions,
    })
  }

  const manifest = {
    label: options.label,
    gitSha: options.git.sha,
    ...(options.git.base ? { gitBase: options.git.base } : {}),
    gitBranch: options.git.branch,
    dirty: options.git.dirty,
    binaryFresh: options.binaryFresh,
    binarySha256: options.binarySha256,
    binaryPath: options.binaryPath,
    capturedAt: new Date().toISOString(),
    ...(options.control ? { control: options.control } : {}),
    scenarios: results,
    files,
  }

  writeFileSync(path.join(options.outDir, `${options.label}.json`), `${JSON.stringify(manifest, null, 2)}\n`)
  writeFileSync(
    path.join(options.outDir, `${options.label}-observations.json`),
    `${JSON.stringify(observations, null, 2)}\n`
  )
  return manifest
}
