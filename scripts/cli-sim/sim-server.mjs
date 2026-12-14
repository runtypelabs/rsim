import { existsSync, readFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { createRequire } from 'node:module'
import path from 'node:path'
import { PtyProcess } from './pty-bridge.mjs'

/** Resolves `@wterm/dom` and `@wterm/core` browser assets from local node_modules. */
export function resolveWtermAssets() {
  const localRequire = createRequire(import.meta.url)
  const domEntry = localRequire.resolve('@wterm/dom')
  const domDistDir = path.dirname(domEntry)
  const domCssPath = path.resolve(domDistDir, '../src/terminal.css')
  const domRequire = createRequire(domEntry)
  const coreEntry = domRequire.resolve('@wterm/core')
  const coreDistDir = path.dirname(coreEntry)
  return { domDistDir, domCssPath, coreDistDir }
}

function escapeHtml(value) {
  return String(value)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
}

function renderSimulatorHtml({ title, badge, commandLine, cols, rows }) {
  const safeTitle = escapeHtml(title)
  const badgeHtml = badge ? `<span class="badge">${escapeHtml(badge)}</span>` : ''
  const cmdHtml = commandLine ? `<div class="cmdbar"><span class="prompt">$</span><code>${escapeHtml(commandLine)}</code></div>` : ''
  return `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>${safeTitle}</title>
  <link rel="stylesheet" href="/vendor/wterm.css" />
  <script type="importmap">
    {
      "imports": {
        "@wterm/dom": "/vendor/wterm-dom/index.js",
        "@wterm/core": "/vendor/wterm-core/index.js"
      }
    }
  </script>
  <style>
    :root {
      --bg-outer: #070a12;
      --bg-term: #0c111e;
      --bg-chrome: #131a2b;
      --bg-cmd: #0f1626;
      --border: #23304d;
      --fg: #e6ecf8;
      --muted: #8b9bb8;
      --accent: #a78bfa;
      --green: #34d399;
      --yellow: #fbbf24;
    }
    * { box-sizing: border-box; }
    html, body {
      margin: 0;
      padding: 0;
      background: radial-gradient(circle at 20% 0%, #151e36 0%, var(--bg-outer) 70%);
      color: var(--fg);
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 18px;
    }
    .window {
      background: var(--bg-term);
      border: 1px solid var(--border);
      border-radius: 12px;
      box-shadow: 0 24px 64px rgba(0, 0, 0, 0.55);
      overflow: hidden;
      display: inline-flex;
      flex-direction: column;
      max-width: 100%;
    }
    .titlebar {
      height: 36px;
      padding: 0 14px;
      background: var(--bg-chrome);
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 12px;
      font-size: 12px;
      color: var(--muted);
      user-select: none;
    }
    .titlebar-left {
      display: flex;
      align-items: center;
      gap: 10px;
      min-width: 0;
    }
    .lights {
      display: inline-flex;
      gap: 6px;
    }
    .light {
      width: 10px;
      height: 10px;
      border-radius: 999px;
      background: #2f3b58;
    }
    .light.red { background: #ef4444; }
    .light.amber { background: #f59e0b; }
    .light.green { background: #10b981; }
    .title-text {
      color: var(--fg);
      font-weight: 600;
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
    }
    .badge {
      padding: 2px 7px;
      border-radius: 999px;
      background: rgba(167, 139, 250, 0.16);
      border: 1px solid rgba(167, 139, 250, 0.4);
      color: #d8cbff;
      font-size: 11px;
      font-family: "JetBrains Mono", "SF Mono", Menlo, monospace;
    }
    .titlebar-right {
      display: flex;
      align-items: center;
      gap: 10px;
      font-family: "JetBrains Mono", "SF Mono", Menlo, monospace;
      font-size: 11px;
    }
    .status-dot {
      display: inline-block;
      width: 7px;
      height: 7px;
      border-radius: 999px;
      background: var(--green);
      margin-right: 5px;
    }
    .status-dot.exited { background: var(--muted); }
    .restart-btn {
      background: transparent;
      color: var(--muted);
      border: 1px solid var(--border);
      border-radius: 6px;
      padding: 2px 8px;
      font-size: 11px;
      cursor: pointer;
    }
    .restart-btn:hover { color: var(--fg); border-color: var(--accent); }
    .cmdbar {
      padding: 6px 14px;
      background: var(--bg-cmd);
      border-bottom: 1px solid rgba(35, 48, 77, 0.7);
      font-family: "JetBrains Mono", "SF Mono", Menlo, monospace;
      font-size: 12px;
      color: #b7c6e4;
      display: flex;
      gap: 8px;
      align-items: center;
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
    }
    .cmdbar .prompt {
      color: var(--accent);
      font-weight: 600;
    }
    .term-wrap {
      padding: 8px 10px 10px;
      background: var(--bg-term);
    }
    #terminal.wterm {
      --term-bg: #0c111e;
      --term-fg: #e6ecf8;
      --term-cursor: #a78bfa;
      --term-color-0: #0c111e;
      --term-color-1: #f87171;
      --term-color-2: #34d399;
      --term-color-3: #fbbf24;
      --term-color-4: #60a5fa;
      --term-color-5: #a78bfa;
      --term-color-6: #2dd4bf;
      --term-color-7: #d6deeb;
      --term-color-8: #64748b;
      --term-color-9: #fca5a5;
      --term-color-10: #6ee7b7;
      --term-color-11: #fde68a;
      --term-color-12: #93c5fd;
      --term-color-13: #c4b5fd;
      --term-color-14: #5eead4;
      --term-color-15: #f8fafc;
      --term-font-family: "JetBrains Mono", "SF Mono", "Menlo", "Monaco", "DejaVu Sans Mono", monospace;
      --term-font-size: 13px;
      --term-line-height: 1.25;
      --term-row-height: 17px;
      padding: 6px 8px;
      border-radius: 0;
      box-shadow: none;
    }
  </style>
</head>
<body>
  <div class="window" id="sim-window">
    <div class="titlebar">
      <div class="titlebar-left">
        <span class="lights">
          <span class="light red"></span>
          <span class="light amber"></span>
          <span class="light green"></span>
        </span>
        <span class="title-text">${safeTitle}</span>
        ${badgeHtml}
      </div>
      <div class="titlebar-right">
        <span id="sim-size">${cols}×${rows}</span>
        <span><span class="status-dot" id="sim-dot"></span><span id="sim-state">running</span></span>
        <button class="restart-btn" id="sim-restart" type="button">Restart</button>
      </div>
    </div>
    ${cmdHtml}
    <div class="term-wrap">
      <div id="terminal"></div>
    </div>
  </div>
  <script type="module">
    import { WTerm } from "@wterm/dom";

    const initialCols = ${cols};
    const initialRows = ${rows};
    const termEl = document.getElementById("terminal");
    const sizeEl = document.getElementById("sim-size");
    const dotEl = document.getElementById("sim-dot");
    const stateEl = document.getElementById("sim-state");
    const restartBtn = document.getElementById("sim-restart");

    const state = {
      cols: initialCols,
      rows: initialRows,
      exited: false,
      exitCode: null,
      bytesReceived: 0,
      streamOpen: false,
    };

    const sendInput = async (data) => {
      await fetch("/api/input", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ data }),
      });
    };

    const term = new WTerm(termEl, {
      cols: initialCols,
      rows: initialRows,
      autoResize: false,
      renderer: "dom",
      cursorBlink: false,
      onData: (data) => {
        void sendInput(data);
      },
    });

    const b64ToBytes = (b64) => {
      const bin = atob(b64);
      const out = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i += 1) out[i] = bin.charCodeAt(i);
      return out;
    };

    let resolveReady;
    const ready = new Promise((resolve) => {
      resolveReady = resolve;
    });

    await term.init();

    const source = new EventSource("/api/stream");
    source.addEventListener("open", () => {
      state.streamOpen = true;
      resolveReady();
    });
    source.addEventListener("message", (event) => {
      const msg = JSON.parse(event.data);
      if (msg.type === "data") {
        const bytes = b64ToBytes(msg.b64);
        state.bytesReceived += bytes.length;
        term.write(bytes);
      } else if (msg.type === "exit") {
        state.exited = true;
        state.exitCode = msg.code;
        dotEl.classList.add("exited");
        stateEl.textContent = "exit " + String(msg.code);
      } else if (msg.type === "reset") {
        state.exited = false;
        state.exitCode = null;
        dotEl.classList.remove("exited");
        stateEl.textContent = "running";
        term.write("\\x1bc");
      }
    });

    const resize = async (cols, rows) => {
      state.cols = cols;
      state.rows = rows;
      sizeEl.textContent = cols + "×" + rows;
      term.resize(cols, rows);
      await fetch("/api/resize", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ cols, rows }),
      });
    };

    restartBtn.addEventListener("click", async () => {
      await fetch("/api/restart", { method: "POST" });
    });

    const readText = async () => {
      for (let attempt = 0; attempt < 3; attempt += 1) {
        try {
          return await term.readText();
        } catch (error) {
          if (!(error instanceof Error) || error.name !== "AbortError") throw error;
        }
      }
      return termEl.innerText || "";
    };

    globalThis.__rsimSim = {
      ready,
      sendInput,
      resize,
      readText,
      getStatus: () => ({ ...state }),
    };
  </script>
</body>
</html>`
}

function safeStaticPath(baseDir, relPath) {
  let decoded
  try {
    decoded = decodeURIComponent(relPath)
  } catch {
    return null
  }
  const cleaned = decoded.replace(/^\/+/, '')
  if (!cleaned || cleaned.includes('..') || cleaned.includes('\0')) return null
  const resolved = path.resolve(baseDir, cleaned)
  if (!resolved.startsWith(`${path.resolve(baseDir)}${path.sep}`)) return null
  return existsSync(resolved) ? resolved : null
}

function contentTypeFor(filePath) {
  if (filePath.endsWith('.js') || filePath.endsWith('.mjs')) return 'application/javascript; charset=utf-8'
  if (filePath.endsWith('.css')) return 'text/css; charset=utf-8'
  if (filePath.endsWith('.wasm')) return 'application/wasm'
  if (filePath.endsWith('.map')) return 'application/json; charset=utf-8'
  return 'application/octet-stream'
}

const MAX_BODY_BYTES = 64 * 1024

async function readJsonBody(req) {
  const chunks = []
  let total = 0
  for await (const chunk of req) {
    total += chunk.length
    if (total > MAX_BODY_BYTES) throw new Error('Request body too large')
    chunks.push(chunk)
  }
  const raw = Buffer.concat(chunks).toString('utf8')
  if (!raw.trim()) return {}
  return JSON.parse(raw)
}

function isAllowedOrigin(req, expectedOrigin) {
  const origin = req.headers.origin
  if (!origin) return true
  return origin === expectedOrigin
}

/** Serves the browser `@wterm/dom` CLI simulator backed by a live Python PTY process. */
export async function startSimServer(
  options,
  { assets = resolveWtermAssets(), createPty = (spawnOpts) => new PtyProcess(spawnOpts) } = {}
) {
  const clients = new Set()
  let currentCols = options.cols
  let currentRows = options.rows
  let pty = null
  let pendingRestart = null
  let pendingClose = null
  let closing = false
  const replayChunks = []

  const broadcast = (payload) => {
    const frame = `data: ${JSON.stringify(payload)}\n\n`
    for (const res of clients) {
      if (!res.writableEnded) res.write(frame)
    }
  }

  const spawnPty = () => {
    replayChunks.length = 0
    const spawnOpts = options.ptyFactory({ cols: currentCols, rows: currentRows })
    const next = createPty(spawnOpts)
    pty = next
    next.on('data', (chunk) => {
      if (pty !== next) return
      replayChunks.push(chunk)
      broadcast({ type: 'data', b64: chunk.toString('base64') })
    })
    next.on('exit', (code) => {
      if (pty !== next) return
      broadcast({ type: 'exit', code })
    })
  }

  const restart = () => {
    if (closing) return Promise.resolve(false)
    if (!pendingRestart) {
      pendingRestart = (async () => {
        if (pty) {
          await pty.kill()
          pty = null
        }
        if (closing) return false
        broadcast({ type: 'reset' })
        spawnPty()
        return true
      })().finally(() => {
        pendingRestart = null
      })
    }
    return pendingRestart
  }

  let expectedOrigin = ''
  const allowedHosts = new Set()

  const server = createServer(async (req, res) => {
    try {
      const hosts = req.headersDistinct.host
      if (hosts?.length !== 1 || !allowedHosts.has(hosts[0])) {
        res.writeHead(403, { 'content-type': 'application/json' }).end(JSON.stringify({ error: 'forbidden_host' }))
        return
      }
      if (closing) {
        res.writeHead(503).end('simulator is closing')
        return
      }
      const parsed = new URL(req.url ?? '/', expectedOrigin)
      const pathname = parsed.pathname

      if (parsed.origin !== expectedOrigin || !isAllowedOrigin(req, expectedOrigin)) {
        res.writeHead(403, { 'content-type': 'application/json' }).end(JSON.stringify({ error: 'forbidden_origin' }))
        return
      }

      if (req.method === 'GET' && pathname === '/') {
        res.writeHead(200, { 'content-type': 'text/html; charset=utf-8', 'cache-control': 'no-store' })
        res.end(
          renderSimulatorHtml({
            title: options.title,
            badge: options.badge,
            commandLine: options.commandLine,
            cols: currentCols,
            rows: currentRows,
          })
        )
        return
      }

      if (req.method === 'GET' && pathname === '/vendor/wterm.css') {
        res.writeHead(200, { 'content-type': 'text/css; charset=utf-8' }).end(readFileSync(assets.domCssPath))
        return
      }

      if (req.method === 'GET' && pathname.startsWith('/vendor/wterm-dom/')) {
        const target = safeStaticPath(assets.domDistDir, pathname.slice('/vendor/wterm-dom/'.length))
        if (!target) {
          res.writeHead(404).end('not found')
          return
        }
        res.writeHead(200, { 'content-type': contentTypeFor(target) }).end(readFileSync(target))
        return
      }

      if (req.method === 'GET' && pathname.startsWith('/vendor/wterm-core/')) {
        const target = safeStaticPath(assets.coreDistDir, pathname.slice('/vendor/wterm-core/'.length))
        if (!target) {
          res.writeHead(404).end('not found')
          return
        }
        res.writeHead(200, { 'content-type': contentTypeFor(target) }).end(readFileSync(target))
        return
      }

      if (req.method === 'GET' && pathname === '/api/stream') {
        res.writeHead(200, {
          'content-type': 'text/event-stream; charset=utf-8',
          'cache-control': 'no-cache',
          connection: 'keep-alive',
        })
        res.write(': connected\n\n')
        clients.add(res)
        res.once('close', () => {
          clients.delete(res)
        })
        if (!pty) {
          spawnPty()
        } else {
          for (const chunk of replayChunks) {
            res.write(`data: ${JSON.stringify({ type: 'data', b64: chunk.toString('base64') })}\n\n`)
          }
          if (pty.hasExited) {
            res.write(`data: ${JSON.stringify({ type: 'exit', code: pty.code ?? 0 })}\n\n`)
          }
        }
        return
      }

      if (req.method === 'POST' && pathname === '/api/input') {
        const body = await readJsonBody(req)
        if (typeof body.data === 'string' && pty) pty.write(body.data)
        res.writeHead(200, { 'content-type': 'application/json' }).end(JSON.stringify({ ok: true }))
        return
      }

      if (req.method === 'POST' && pathname === '/api/resize') {
        const body = await readJsonBody(req)
        const cols = Number(body.cols)
        const rows = Number(body.rows)
        if (Number.isInteger(cols) && Number.isInteger(rows) && cols >= 10 && rows >= 4) {
          currentCols = cols
          currentRows = rows
          pty?.resize(cols, rows)
        }
        res
          .writeHead(200, { 'content-type': 'application/json' })
          .end(JSON.stringify({ ok: true, cols: currentCols, rows: currentRows }))
        return
      }

      if (req.method === 'POST' && pathname === '/api/restart') {
        const ok = await restart()
        if (!res.destroyed) {
          res.writeHead(ok ? 200 : 503, { 'content-type': 'application/json' }).end(JSON.stringify({ ok }))
        }
        return
      }

      if (req.method === 'GET' && pathname === '/api/status') {
        res.writeHead(200, { 'content-type': 'application/json' }).end(
          JSON.stringify({
            cols: currentCols,
            rows: currentRows,
            exited: pty?.hasExited ?? false,
            exitCode: pty?.code ?? null,
          })
        )
        return
      }

      res.writeHead(404).end('not found')
    } catch (error) {
      const status = error instanceof SyntaxError ? 400 : 500
      if (res.destroyed) return
      if (!res.headersSent) {
        res
          .writeHead(status, { 'content-type': 'application/json' })
          .end(JSON.stringify({ error: error instanceof Error ? error.message : String(error) }))
      } else {
        res.destroy()
      }
    }
  })

  const close = () => {
    if (!pendingClose) {
      closing = true
      for (const res of clients) {
        if (!res.writableEnded) res.end()
      }
      clients.clear()
      const serverClosed = new Promise((resolve) => server.close(() => resolve()))
      server.closeAllConnections()
      pendingClose = (async () => {
        try {
          await pendingRestart?.catch(() => {})
          if (pty) {
            await pty.kill()
            pty = null
          }
        } finally {
          await serverClosed
        }
      })()
    }
    return pendingClose
  }

  let url
  let port
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(options.port ?? 0, '127.0.0.1', () => {
      server.off('error', reject)
      const address = server.address()
      port = address.port
      const authority = `${address.address}:${port}`
      url = `http://${authority}`
      const boundUrl = new URL(url)
      expectedOrigin = boundUrl.origin
      allowedHosts.add(authority).add(boundUrl.host)
      resolve()
    })
  })
  if (options.spawnImmediately) {
    try {
      spawnPty()
    } catch (error) {
      await close()
      throw error
    }
  }

  return {
    url,
    port,
    getTranscript: () => pty?.transcript ?? '',
    getExitCode: () => pty?.code ?? null,
    hasExited: () => pty?.hasExited ?? false,
    restart,
    close,
  }
}
