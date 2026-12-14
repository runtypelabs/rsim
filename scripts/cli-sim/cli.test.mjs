import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'

const source = path.dirname(fileURLToPath(import.meta.url))

function fixture(t) {
  const root = mkdtempSync(path.join(os.tmpdir(), 'rsim-cli-sim-test-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const scripts = path.join(root, 'scripts/cli-sim')
  mkdirSync(scripts, { recursive: true })
  for (const file of readdirSync(source).filter((name) => name.endsWith('.mjs') && !name.endsWith('.test.mjs'))) {
    cpSync(path.join(source, file), path.join(scripts, file))
  }
  return { root, scripts, cli: path.join(scripts, 'cli.mjs') }
}

test('help and doctor explain missing Playwright instead of crashing at startup', (t) => {
  const { root, cli } = fixture(t)
  const opts = { cwd: root, encoding: 'utf8', env: { HOME: root, PATH: root } }
  const help = spawnSync(process.execPath, [cli, '--help'], opts)
  assert.equal(help.status, 0, help.stderr)
  assert.match(help.stdout, /Usage: node scripts\/cli-sim\/cli.mjs/)

  const doctor = spawnSync(process.execPath, [cli, 'doctor', '--json'], opts)
  assert.equal(doctor.status, 2, doctor.stderr)
  const check = JSON.parse(doctor.stdout).checks.find(({ id }) => id === 'playwright-chromium')
  assert.equal(check.ok, false)
  assert.match(check.remedy, /npm --prefix scripts\/cli-sim ci/)
})

test('custom run keeps relative inputs but leaves saved repo reports unchanged', { skip: process.platform === 'win32', timeout: 15000 }, async (t) => {
  const { root, scripts, cli } = fixture(t)
  for (const name of ['dom', 'core']) {
    const pkg = path.join(scripts, 'node_modules/@wterm', name)
    mkdirSync(path.join(pkg, 'dist'), { recursive: true })
    mkdirSync(path.join(pkg, 'src'), { recursive: true })
    writeFileSync(path.join(pkg, 'package.json'), '{"main":"dist/index.js"}')
    writeFileSync(path.join(pkg, 'dist/index.js'), '')
    writeFileSync(path.join(pkg, 'src/terminal.css'), '')
  }
  const playwright = path.join(scripts, 'node_modules/playwright-core')
  mkdirSync(playwright)
  writeFileSync(path.join(playwright, 'package.json'), '{"main":"index.mjs"}')
  writeFileSync(path.join(playwright, 'index.mjs'), 'export const chromium = {}')
  const binary = path.join(root, 'rsim')
  writeFileSync(binary, `#!${process.execPath}
const fs = require('node:fs');
const path = require('node:path');
const argv = process.argv.slice(2);
const spec = argv.find((arg) => arg.endsWith('.toml'));
const outPos = argv.indexOf('--out-dir');
const out = outPos < 0 ? '.rsim-out' : argv[outPos + 1];
fs.mkdirSync(out, { recursive: true });
fs.writeFileSync(path.join(out, 'report.json'), 'fresh report');
console.log(JSON.stringify({
  spec: fs.readFileSync(spec, 'utf8'),
  out: path.resolve(out),
  noCacheFlags: argv.filter((arg) => arg === '--no-cache').length,
  cacheHome: process.env.XDG_CACHE_HOME,
}));
`, { mode: 0o700 })
  mkdirSync(path.join(root, 'examples'))
  writeFileSync(path.join(root, 'examples/mock spec.toml'), 'relative synthetic fixture')
  mkdirSync(path.join(root, '.rsim-out'))
  const existingReport = path.join(root, '.rsim-out/report.json')
  writeFileSync(existingReport, 'do not overwrite')

  const child = spawn(process.execPath, [cli, 'serve', '--binary', binary, '--allow-stale', '--json', '--args', 'run "examples/mock spec.toml"'], {
    cwd: root, env: { ...process.env, XDG_CACHE_HOME: path.join(root, 'real-cache') },
  })
  const closed = new Promise((resolve) => child.once('close', resolve))
  t.after(async () => { child.kill(); await closed })
  const url = await new Promise((resolve, reject) => {
    let stdout = ''
    let stderr = ''
    child.stdout.on('data', (chunk) => {
      stdout += chunk
      try { resolve(JSON.parse(stdout).url) } catch {}
    })
    child.stderr.on('data', (chunk) => { stderr += chunk })
    child.once('error', reject)
    child.once('close', (code) => reject(new Error(`serve exited before listening (${code}): ${stderr}`)))
  })
  const response = await fetch(`${url}/api/stream`, { signal: AbortSignal.timeout(7000) })
  assert.equal(response.status, 200)
  const reader = response.body.getReader()
  let frames = ''
  let output = ''
  try {
    let exited = false
    while (!exited) {
      const { value, done } = await reader.read()
      if (done) break
      frames += Buffer.from(value).toString('utf8')
      const lines = frames.split('\n')
      frames = lines.pop()
      for (const line of lines) {
        if (!line.startsWith('data: ')) continue
        const msg = JSON.parse(line.slice(6))
        if (msg.type === 'data') output += Buffer.from(msg.b64, 'base64').toString('utf8')
        if (msg.type === 'exit') {
          assert.equal(msg.code, 0, output)
          exited = true
        }
      }
    }
    assert.equal(exited, true)
  } finally {
    await reader.cancel()
  }
  assert.equal(readFileSync(existingReport, 'utf8'), 'do not overwrite')
  const run = JSON.parse(output)
  assert.equal(run.spec, 'relative synthetic fixture')
  assert.equal(run.noCacheFlags, 1)
  assert.equal(path.isAbsolute(run.out), true)
  assert.equal(readFileSync(path.join(run.out, 'report.json'), 'utf8'), 'fresh report')
  assert.notEqual(run.cacheHome, path.join(root, 'real-cache'))
})

test('custom preview rejects explicit output paths and live proxying before listening', (t) => {
  const { root, cli } = fixture(t)
  const binary = path.join(root, 'rsim')
  writeFileSync(binary, '')
  for (const args of ['run example.toml --out-dir=.rsim-out', 'report .rsim-out --out report.html', 'import trace.json --spec-out draft.toml']) {
    const result = spawnSync(process.execPath, [cli, 'serve', '--binary', binary, '--allow-stale', '--args', args], { encoding: 'utf8' })
    assert.equal(result.status, 2, result.stderr)
    assert.match(JSON.parse(result.stderr).error, /manage their own outputs/)
  }
  const proxy = spawnSync(process.execPath, [cli, 'serve', '--binary', binary, '--allow-stale', '--args', 'proxy'], { encoding: 'utf8' })
  assert.equal(proxy.status, 2, proxy.stderr)
  assert.match(JSON.parse(proxy.stderr).error, /do not support "proxy"/)
})
