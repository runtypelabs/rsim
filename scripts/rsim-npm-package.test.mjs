import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { basename, join } from 'node:path'
import { after, describe, test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { executableFor, fillLauncher, fillPlatformPackage, hostTarget, PLATFORM_TARGETS } from './rsim-npm-package.mjs'

const binary = process.env.RSIM_TEST_BINARY
const scratch = mkdtempSync(join(tmpdir(), 'rsim-npm-'))
after(() => rmSync(scratch, { recursive: true, force: true }))

function install(name, { withPlatformPackage }) {
  const modules = join(scratch, name, 'node_modules', '@runtypelabs')
  fillLauncher({ version: '9.8.7', out: join(modules, 'rsim'), public: true })
  if (withPlatformPackage) fillPlatformPackage({ binary, version: '9.8.7', out: join(modules, `rsim-${hostTarget()}`), public: true })
  return join(modules, 'rsim', 'bin', 'rsim.js')
}

function run(launcher, args, env = {}) {
  const environment = { ...process.env, ...env }
  if (!('RSIM_BINARY' in env)) delete environment.RSIM_BINARY
  return spawnSync(process.execPath, [launcher, ...args], { encoding: 'utf8', env: environment })
}

test('private and GitHub Packages modes never opt into the public registry', () => {
  assert.throws(() => fillLauncher({ out: join(scratch, 'conflict'), public: true, npmjs: true }), /--public or --npmjs/)
  for (const publishable of [false, true]) {
    const out = join(scratch, publishable ? 'github' : 'private')
    fillLauncher({ out, public: publishable })
    const manifest = JSON.parse(readFileSync(join(out, 'package.json'), 'utf8'))
    assert.equal(manifest.private, publishable ? undefined : true)
    assert.equal(manifest.publishConfig.registry, 'https://npm.pkg.github.com')
    assert.equal(manifest.publishConfig.access, undefined)
  }
})

test('--npmjs prepares the launcher and all five native packages with a license', () => {
  const generator = fileURLToPath(new URL('./rsim-npm-package.mjs', import.meta.url))
  const license = readFileSync(new URL('../LICENSE', import.meta.url))
  const version = '9.8.7'
  function generate(name, ...args) {
    const out = join(scratch, 'npmjs', name)
    const result = run(generator, [...args, '--npmjs', '--version', version, '--out', out])
    assert.equal(result.status, 0, result.stderr)
    const manifest = JSON.parse(readFileSync(join(out, 'package.json'), 'utf8'))
    assert.equal(manifest.name, `@runtypelabs/${name}`)
    assert.equal(manifest.version, version)
    assert.equal(manifest.private, undefined)
    assert.equal(manifest.publishConfig.registry, 'https://registry.npmjs.org/')
    assert.equal(manifest.publishConfig.access, 'public')
    assert.equal(manifest.license, 'MIT')
    assert.deepEqual(readFileSync(join(out, 'LICENSE')), license)
    return manifest
  }
  const launcher = generate('rsim', 'launcher')
  for (const target of Object.values(PLATFORM_TARGETS)) {
    const platform = generate(`rsim-${target}`, 'platform', '--target', target, '--binary', generator)
    assert.equal(launcher.optionalDependencies[platform.name], version)
    assert.deepEqual(platform.publishConfig.executableFiles, [`./bin/${executableFor(target)}`])
  }
})

describe('filled manifests', { skip: !binary && 'set RSIM_TEST_BINARY to a built rsim' }, () => {
  test('the launcher pins every platform package to its own version and is publishable', () => {
    const manifest = JSON.parse(readFileSync(join(install('manifest', { withPlatformPackage: true }), '..', '..', 'package.json'), 'utf8'))
    assert.equal(manifest.version, '9.8.7')
    assert.equal(manifest.private, undefined)
    assert.equal(Object.keys(manifest.optionalDependencies).length, 5)
    for (const range of Object.values(manifest.optionalDependencies)) assert.equal(range, '9.8.7')
  })

  test('the platform package carries an executable binary and its os and cpu', () => {
    const dir = join(scratch, 'manifest', 'node_modules', '@runtypelabs', `rsim-${hostTarget()}`)
    const manifest = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'))
    assert.deepEqual(manifest.os, [process.platform])
    assert.deepEqual(manifest.cpu, [process.arch])
    assert.deepEqual(manifest.publishConfig.executableFiles, [`./bin/${executableFor(hostTarget())}`])
    if (process.platform !== 'win32') assert.ok(statSync(join(dir, 'bin', 'rsim')).mode & 0o100)
  })
})

describe('launcher', { skip: !binary && 'set RSIM_TEST_BINARY to a built rsim' }, () => {
  test('runs the platform package binary with the given arguments', () => {
    const result = run(install('installed', { withPlatformPackage: true }), ['--version'])
    assert.equal(result.status, 0, result.stderr)
    assert.match(result.stdout, /^rsim \d+\.\d+\.\d+/)
  })

  test('returns the exit code and stderr of rsim', () => {
    const result = run(install('installed', { withPlatformPackage: true }), ['no-such-command'])
    assert.equal(result.status, 2)
    assert.match(result.stderr, /no-such-command/)
  })

  test('passes stdin and stdout through', () => {
    const result = spawnSync(process.execPath, [install('installed', { withPlatformPackage: true }), 'guards', '-', '--json'], {
      input: '[]\n',
      encoding: 'utf8',
      env: { ...process.env, RSIM_BINARY: '' },
    })
    assert.equal(result.status, 0, result.stderr)
    assert.equal(JSON.parse(result.stdout).valid, true)
  })

  test('RSIM_BINARY wins over a missing platform package', () => {
    const result = run(install('override', { withPlatformPackage: false }), ['--version'], { RSIM_BINARY: binary })
    assert.equal(result.status, 0, result.stderr)
    assert.match(result.stdout, /^rsim /)
  })

  test('a bare RSIM_BINARY filename runs that file from the working directory', () => {
    const cwd = join(scratch, 'bare-name')
    mkdirSync(cwd, { recursive: true })
    const name = `local-${basename(binary)}`
    copyFileSync(binary, join(cwd, name))
    const launcher = install('override', { withPlatformPackage: false })
    const result = spawnSync(process.execPath, [launcher, '--version'], { cwd, encoding: 'utf8', env: { ...process.env, RSIM_BINARY: name } })
    assert.equal(result.status, 0, result.stderr)
    assert.match(result.stdout, /^rsim /)
  })

  test('a RSIM_BINARY that does not exist fails without falling back', () => {
    const result = run(install('installed', { withPlatformPackage: true }), ['--version'], { RSIM_BINARY: join(scratch, 'missing') })
    assert.equal(result.status, 1)
    assert.match(result.stderr, /RSIM_BINARY is set to .*missing, which does not exist/)
  })

  test('a missing platform package names the package to reinstall', () => {
    const result = run(install('override', { withPlatformPackage: false }), ['--version'])
    assert.equal(result.status, 1)
    assert.match(result.stderr, new RegExp(`@runtypelabs/rsim-${hostTarget()} is not installed`))
  })

  test('SIGTERM reaches rsim and the launcher exits by the same signal', { skip: process.platform === 'win32' && 'POSIX signals' }, async () => {
    const launcher = install('signals', { withPlatformPackage: true })
    const dir = join(scratch, 'signals')
    const ready = join(dir, 'rsim.pid')
    const spec = join(dir, 'sim.json')
    writeFileSync(spec, JSON.stringify({
      name: 'launcher-signal',
      trials: 1,
      concurrency: 1,
      llm: { kind: 'mock' },
      target: { kind: 'cli_command', command: ['sh', '-c', 'echo "$PPID" > "$1.tmp" && mv "$1.tmp" "$1" && exec sleep 15', 'target', ready] },
      world: { schema_sql: '', seed_sql: '', tools: [] },
      variants: [{ id: 'base', name: 'Base', model: 'mock', system_prompt: 'Wait' }],
      scenarios: [{ id: 'wait', name: 'Wait', persona: 'User', goal: 'Wait', opening_message: 'Wait' }],
    }))
    const child = spawn(process.execPath, [launcher, 'run', spec, '--out-dir', dir, '--no-cache'], {
      stdio: ['ignore', 'ignore', 'pipe'], env: { ...process.env, RSIM_BINARY: '', RSIM_OFFLINE: '1' },
    })
    const exited = new Promise((resolve) => child.on('exit', (...result) => resolve(result)))
    let stderr = ''
    child.stderr.setEncoding('utf8').on('data', (chunk) => {
      stderr += chunk
    })
    const deadline = Date.now() + 5000
    try {
      while (!existsSync(ready) && child.exitCode === null && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 50))
      assert.ok(existsSync(ready), `rsim did not start its target: ${stderr}`)
      const pid = Number(readFileSync(ready, 'utf8').trim())
      assert.ok(Number.isSafeInteger(pid) && pid > 1)
      child.kill('SIGTERM')
      const [code, signal] = await exited
      assert.equal(code, null)
      assert.equal(signal, 'SIGTERM')
      assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' }, 'rsim kept running after the launcher exited')
    } finally {
      if (child.exitCode === null && child.signalCode === null) child.kill('SIGTERM')
    }
  })
})
