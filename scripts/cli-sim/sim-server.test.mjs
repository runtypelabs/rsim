import assert from 'node:assert/strict'
import { EventEmitter } from 'node:events'
import { request } from 'node:http'
import test from 'node:test'
import { startSimServer } from './sim-server.mjs'

function deferred() {
  let resolve
  const promise = new Promise((done) => { resolve = done })
  return { promise, resolve }
}

async function createSim(t, { stop = async () => {}, spawnImmediately = false } = {}) {
  const created = []
  const sim = await startSimServer(
    { title: 'Test', cols: 80, rows: 24, spawnImmediately, ptyFactory: () => ({}) },
    {
      assets: {},
      createPty() {
        const child = new EventEmitter()
        const index = created.push(child) - 1
        child.stopped = false
        child.kill = async () => {
          await stop(index)
          child.stopped = true
        }
        return child
      },
    }
  )
  t.after(() => sim.close())
  return { sim, created }
}

function send(sim, pathname, { method, host } = {}) {
  return new Promise((resolve, reject) => {
    const req = request(new URL(pathname, sim.url), { method, headers: host ? { host } : {} }, (res) => {
      res.resume()
      res.once('end', () => resolve(res.statusCode))
    })
    req.once('error', reject)
    req.end()
  })
}

test('only the published loopback authority is accepted before dispatching any route', async (t) => {
  const { sim, created } = await createSim(t)
  const wrongPort = sim.port === 1 ? 2 : 1
  assert.equal(await send(sim, '/api/status'), 200)
  assert.equal(await send(sim, '/api/status', { host: `localhost:${sim.port}` }), 403)
  assert.equal(await send(sim, '/', { host: `127.0.0.1:${wrongPort}` }), 403)
  assert.equal(await send(sim, '/api/restart', { method: 'POST', host: 'invalid.test' }), 403)
  assert.equal(created.length, 0)
})

test('overlapping HTTP and direct restarts share one replacement and never overlap commands', async (t) => {
  const stopping = deferred()
  const stopped = deferred()
  const { sim, created } = await createSim(t, {
    spawnImmediately: true,
    async stop(index) {
      if (index === 0) {
        stopping.resolve()
        await stopped.promise
      }
    },
  })
  const request = send(sim, '/api/restart', { method: 'POST' })
  await stopping.promise
  let restart
  try {
    restart = sim.restart()
    assert.equal(created.length, 1)
  } finally {
    stopped.resolve()
    await Promise.all([request, restart])
  }
  assert.equal(await request, 200)
  assert.equal(created.length, 2)
  assert.equal(created[0].stopped, true)
  await sim.close()
  assert.equal(created[1].stopped, true)
})

test('closing during a restart prevents a replacement and waits for the old command', async (t) => {
  const stopping = deferred()
  const stopped = deferred()
  const { sim, created } = await createSim(t, {
    spawnImmediately: true,
    async stop(index) {
      if (index === 0) {
        stopping.resolve()
        await stopped.promise
      }
    },
  })
  const restarted = sim.restart()
  await stopping.promise
  const closing = sim.close()
  stopped.resolve()
  await Promise.all([closing, restarted])
  assert.equal(created.length, 1)
  assert.equal(created[0].stopped, true)
})
