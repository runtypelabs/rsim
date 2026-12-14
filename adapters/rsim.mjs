import { request } from 'node:http'
import { json } from 'node:stream/consumers'

export class ToolError extends Error {
  constructor(message, output) {
    super(message)
    this.name = 'ToolError'
    this.output = output
  }
}

export async function invoke(name, args = {}) {
  const endpoint = /^http:\/\/127\.0\.0\.1:([0-9]+)\/tools\/invoke$/.exec(process.env.RSIM_TOOL_URL)
  const token = process.env.RSIM_EPISODE_TOKEN
  if (!endpoint || !token) throw new Error('Expected a local RSIM_TOOL_URL and RSIM_EPISODE_TOKEN from rsim')

  // Direct loopback only: no redirects or proxy-aware global agent.
  const body = JSON.stringify({ name, args })
  const response = await new Promise((resolve, reject) => {
    const req = request({
      hostname: '127.0.0.1', port: Number(endpoint[1]), path: '/tools/invoke',
      method: 'POST', agent: false, signal: AbortSignal.timeout(30_000),
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' },
    }, resolve)
    req.on('error', reject)
    req.end(body)
  })
  if (response.statusCode !== 200) {
    response.destroy()
    throw new Error(`rsim returned HTTP ${response.statusCode}`)
  }
  const data = await json(response)
  if (data.ok !== true) throw new ToolError(data.error || 'tool failed', data.output)
  return data.output
}

export const tool = name => args => invoke(name, args)
