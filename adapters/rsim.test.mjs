import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import { json } from 'node:stream/consumers'
import { test } from 'node:test'
import { invoke, tool, ToolError } from './rsim.mjs'

test('callback dispatch, tool errors and endpoint isolation', async t => {
  const calls = []
  const server = createServer(async (req, res) => {
    const body = await json(req)
    calls.push([req.method, req.url, req.headers.authorization, body])
    if (body.name === 'redirect') return res.writeHead(307, { location: '/unexpected' }).end()
    const ok = body.name === 'lookup'
    res.end(JSON.stringify({ ok, output: ok ? body.args : { status: 429 }, error: ok ? null : 'rate limited' }))
  })
  const env = process.env
  t.after(() => {
    process.env = env
    server.close()
  })
  await new Promise((resolve, reject) => server.once('error', reject).listen(0, '127.0.0.1', resolve))
  process.env = {
    ...env, RSIM_TOOL_URL: `http://127.0.0.1:${server.address().port}/tools/invoke`,
    RSIM_EPISODE_TOKEN: 'test',
  }
  const args = { id: 42 }
  assert.deepEqual(await tool('lookup')(args), args)
  assert.deepEqual(calls, [['POST', '/tools/invoke', 'Bearer test', { name: 'lookup', args }]])
  await assert.rejects(invoke('list'), e => e instanceof ToolError && e.output.status === 429)
  await assert.rejects(invoke('redirect'), /HTTP 307/)
  process.env.RSIM_TOOL_URL = 'http://example.invalid:80/tools/invoke'
  await assert.rejects(invoke('lookup'), /RSIM_TOOL_URL/)
  assert.equal(calls.length, 3)
})
