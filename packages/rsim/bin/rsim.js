#!/usr/bin/env node

import { spawn } from 'node:child_process'
import { existsSync } from 'node:fs'
import { createRequire } from 'node:module'
import { constants } from 'node:os'
import { resolve } from 'node:path'
import process from 'node:process'

const PLATFORM_PACKAGES = {
  'darwin-arm64': '@runtypelabs/rsim-aarch64-apple-darwin',
  'darwin-x64': '@runtypelabs/rsim-x86_64-apple-darwin',
  'linux-arm64': '@runtypelabs/rsim-aarch64-unknown-linux-musl',
  'linux-x64': '@runtypelabs/rsim-x86_64-unknown-linux-musl',
  'win32-x64': '@runtypelabs/rsim-x86_64-pc-windows-msvc',
}

const EXECUTABLE = process.platform === 'win32' ? 'rsim.exe' : 'rsim'
const FORWARDED_SIGNALS = ['SIGINT', 'SIGTERM', 'SIGHUP']
const WINDOWS_CONSOLE_SENDS_CTRL_C_TO_RSIM_ITSELF = process.platform === 'win32'

function fail(message) {
  process.stderr.write(`rsim: ${message}\n`)
  process.exit(1)
}

function resolveBinary() {
  if (process.env.RSIM_BINARY) {
    const override = resolve(process.env.RSIM_BINARY)
    if (!existsSync(override)) fail(`RSIM_BINARY is set to ${process.env.RSIM_BINARY}, which does not exist.`)
    return override
  }
  const platform = `${process.platform}-${process.arch}`
  const name = PLATFORM_PACKAGES[platform]
  if (!name) fail(`no rsim binary is published for ${platform}. Set RSIM_BINARY to an rsim executable.`)
  try {
    return createRequire(import.meta.url).resolve(`${name}/bin/${EXECUTABLE}`)
  } catch {
    fail(`${name} is not installed. Reinstall @runtypelabs/rsim with optional dependencies enabled, or set RSIM_BINARY to an rsim executable.`)
  }
}

const binary = resolveBinary()
const child = spawn(binary, process.argv.slice(2), { stdio: 'inherit' })

for (const signal of FORWARDED_SIGNALS) {
  process.on(signal, () => {
    if (signal === 'SIGINT' && WINDOWS_CONSOLE_SENDS_CTRL_C_TO_RSIM_ITSELF) return
    if (child.exitCode === null && child.signalCode === null) child.kill(signal)
  })
}

child.on('error', (error) => fail(`could not start ${binary}: ${error.message}`))
child.on('exit', (code, signal) => {
  if (signal) {
    for (const forwarded of FORWARDED_SIGNALS) process.removeAllListeners(forwarded)
    process.kill(process.pid, signal)
    process.exit(128 + (constants.signals[signal] ?? 0))
  }
  process.exit(code ?? 1)
})
