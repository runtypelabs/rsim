#!/usr/bin/env node

import { chmodSync, copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const LAUNCHER_DIR = join(ROOT, 'packages', 'rsim')

/** The five release targets, keyed by `${process.platform}-${process.arch}`. */
export const PLATFORM_TARGETS = {
  'darwin-arm64': 'aarch64-apple-darwin',
  'darwin-x64': 'x86_64-apple-darwin',
  'linux-arm64': 'aarch64-unknown-linux-musl',
  'linux-x64': 'x86_64-unknown-linux-musl',
  'win32-x64': 'x86_64-pc-windows-msvc',
}

const PLATFORM_FIELDS = Object.fromEntries(
  Object.entries(PLATFORM_TARGETS).map(([key, target]) => {
    const [os, cpu] = key.split('-')
    return [target, { os: [os], cpu: [cpu] }]
  })
)

const VERSION = /^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/

const USAGE = `usage: node scripts/rsim-npm-package.mjs platform --binary <path> [--target <triple>] [--version <v>] [--out <dir>] [--public]
       node scripts/rsim-npm-package.mjs launcher [--version <v>] [--out <dir>] [--public]

platform  copies a built rsim binary into packages/rsim-<target>/bin and sets the version and the os and cpu npm installs it for
launcher  sets the version of packages/rsim and pins each platform package to that exact version
  --target   release target; default: this machine's
  --version  package version; default: the version in Cargo.toml
  --out      write a filled copy of the package here instead of filling it in place
  --public   remove "private" from the filled manifest, so that npm publish accepts it`

export function hostTarget() {
  return PLATFORM_TARGETS[`${process.platform}-${process.arch}`]
}

export function crateVersion() {
  const manifest = readFileSync(join(ROOT, 'Cargo.toml'), 'utf8')
  const version = /^version\s*=\s*"([^"]+)"/m.exec(manifest)?.[1]
  if (!version) throw new Error('Cargo.toml has no version')
  return version
}

export function executableFor(target) {
  return target.includes('windows') ? 'rsim.exe' : 'rsim'
}

function checkedVersion(version) {
  const resolved = version ?? crateVersion()
  if (!VERSION.test(resolved)) throw new Error(`${resolved} is not a semver version`)
  return resolved
}

/** Copies `packageDir` to `out` (when given) without `skip`, then writes the version, `fields(version)` and, when publishable, no `private`. */
function fillManifest({ packageDir, skip, out, version, publishable, fields }) {
  const dest = out ? resolve(out) : packageDir
  if (out) cpSync(packageDir, dest, { recursive: true, filter: (path) => !path.startsWith(join(packageDir, skip)) })
  const resolvedVersion = checkedVersion(version)
  const manifestPath = join(dest, 'package.json')
  const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'))
  const filled = { ...manifest, version: resolvedVersion, ...fields(manifest, resolvedVersion) }
  if (publishable) delete filled.private
  writeFileSync(manifestPath, `${JSON.stringify(filled, null, 2)}\n`)
  return dest
}

/** Fills one platform package with its binary and returns the package directory. */
export function fillPlatformPackage({ target = hostTarget(), binary, version, out, public: publishable = false }) {
  if (!target || !Object.values(PLATFORM_TARGETS).includes(target)) throw new Error(`no rsim platform package for target ${target}`)
  if (!binary) throw new Error('--binary is required')
  const source = resolve(binary)
  if (!existsSync(source)) throw new Error(`no binary at ${source}`)
  const packageDir = join(ROOT, 'packages', `rsim-${target}`)
  const dest = fillManifest({ packageDir, skip: 'bin', out, version, publishable, fields: () => PLATFORM_FIELDS[target] })
  const executable = executableFor(target)
  mkdirSync(join(dest, 'bin'), { recursive: true })
  copyFileSync(source, join(dest, 'bin', executable))
  chmodSync(join(dest, 'bin', executable), 0o755)
  return dest
}

/** Sets the launcher's version and pins every platform package to it; returns the package directory. */
export function fillLauncher({ version, out, public: publishable = false } = {}) {
  return fillManifest({
    packageDir: LAUNCHER_DIR,
    skip: 'node_modules',
    out,
    version,
    publishable,
    fields: (manifest, resolvedVersion) => ({
      optionalDependencies: Object.fromEntries(Object.keys(manifest.optionalDependencies).map((name) => [name, resolvedVersion])),
    }),
  })
}

function parseArgs(argv) {
  const [command, ...rest] = argv
  if (command === undefined || command === '--help' || command === '-h') return { help: true }
  if (command !== 'platform' && command !== 'launcher') throw new Error(`unknown command ${command}\n${USAGE}`)
  const options = { command }
  for (let index = 0; index < rest.length; index++) {
    const flag = rest[index]
    if (flag === '--public') {
      options.public = true
      continue
    }
    const value = rest[index + 1]
    if (!['--target', '--binary', '--out', '--version'].includes(flag) || value === undefined) {
      throw new Error(`unknown or incomplete option ${flag}\n${USAGE}`)
    }
    options[flag.slice(2)] = value
    index++
  }
  return options
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const options = parseArgs(process.argv.slice(2))
    if (options.help) console.log(USAGE)
    else console.log(options.command === 'platform' ? fillPlatformPackage(options) : fillLauncher(options))
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error))
    process.exit(1)
  }
}
