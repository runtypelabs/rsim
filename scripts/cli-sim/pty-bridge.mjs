import { spawn } from 'node:child_process'
import { EventEmitter } from 'node:events'

const PYTHON_PTY_HARNESS = String.raw`
import base64, errno, fcntl, json, os, pty, select, signal, struct, sys, termios, time

def set_winsize(fd, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

cfg = json.loads(sys.stdin.readline())
master_fd, slave_fd = pty.openpty()
set_winsize(slave_fd, int(cfg["rows"]), int(cfg["cols"]))

pid = os.fork()
if pid == 0:
    os.setsid()
    fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)
    os.dup2(slave_fd, 0)
    os.dup2(slave_fd, 1)
    os.dup2(slave_fd, 2)
    if slave_fd > 2:
        os.close(slave_fd)
    os.close(master_fd)
    os.chdir(cfg["cwd"])
    os.execvpe(cfg["command"], [cfg["command"], *cfg["args"]], cfg["env"])
    os._exit(127)

os.close(slave_fd)
os.set_blocking(master_fd, False)
stdin_fd = sys.stdin.fileno()
os.set_blocking(stdin_fd, False)
stdin_buf = b""
exit_code = None
stop_requested = False

def decode_status(status):
    if os.WIFEXITED(status):
        return os.WEXITSTATUS(status)
    if os.WIFSIGNALED(status):
        return 128 + os.WTERMSIG(status)
    return 1

def kill_child(sig):
    try:
        os.killpg(pid, sig)
    except ProcessLookupError:
        pass

def terminate_child(grace_seconds=0.8):
    global exit_code
    if exit_code is not None:
        return
    kill_child(signal.SIGTERM)
    deadline = time.monotonic() + grace_seconds
    while time.monotonic() < deadline:
        try:
            wpid, status = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            exit_code = 0
            return
        if wpid == pid:
            exit_code = decode_status(status)
            return
        time.sleep(0.02)
    kill_child(signal.SIGKILL)
    try:
        _, status = os.waitpid(pid, 0)
        exit_code = decode_status(status)
    except ChildProcessError:
        exit_code = 137

def on_signal(_signum, _frame):
    terminate_child()
    try:
        os.close(master_fd)
    except OSError:
        pass
    emit({"type": "exit", "code": exit_code if exit_code is not None else 143})
    sys.exit(0)

signal.signal(signal.SIGTERM, on_signal)
signal.signal(signal.SIGINT, on_signal)

def handle_cmd(line):
    global stop_requested
    if not line:
        return
    msg = json.loads(line)
    kind = msg.get("type")
    if kind == "input":
        raw = base64.b64decode(msg["b64"])
        view = memoryview(raw)
        while view:
            try:
                written = os.write(master_fd, view)
                view = view[written:]
            except BlockingIOError:
                select.select([], [master_fd], [], 0.1)
            except OSError:
                break
    elif kind == "resize":
        try:
            set_winsize(master_fd, int(msg["rows"]), int(msg["cols"]))
            kill_child(signal.SIGWINCH)
        except OSError:
            pass
    elif kind == "kill":
        stop_requested = True
        terminate_child()

while not stop_requested:
    watch = [master_fd]
    if stdin_fd is not None:
        watch.append(stdin_fd)
    rlist, _, _ = select.select(watch, [], [], 0.05)
    if master_fd in rlist:
        try:
            chunk = os.read(master_fd, 8192)
            if chunk:
                emit({"type": "data", "b64": base64.b64encode(chunk).decode("ascii")})
            else:
                break
        except OSError as exc:
            if exc.errno == errno.EIO:
                break
            raise
    if stdin_fd is not None and stdin_fd in rlist:
        try:
            chunk = os.read(stdin_fd, 8192)
            if not chunk:
                stdin_fd = None
                stop_requested = True
                terminate_child()
                break
            else:
                stdin_buf += chunk
                while b"\n" in stdin_buf:
                    line, stdin_buf = stdin_buf.split(b"\n", 1)
                    handle_cmd(line.decode("utf-8", errors="replace"))
                    if stop_requested:
                        break
        except BlockingIOError:
            pass
    if stop_requested:
        break
    wpid, status = os.waitpid(pid, os.WNOHANG)
    if wpid == pid:
        exit_code = decode_status(status)
        while True:
            try:
                tail = os.read(master_fd, 8192)
                if not tail:
                    break
                emit({"type": "data", "b64": base64.b64encode(tail).decode("ascii")})
            except OSError:
                break
        break

if exit_code is None:
    try:
        _, status = os.waitpid(pid, 0)
        exit_code = decode_status(status)
    except ChildProcessError:
        exit_code = 0

try:
    os.close(master_fd)
except OSError:
    pass
emit({"type": "exit", "code": exit_code})
`

/** Real PTY child process driven via Python's stdlib `pty` module (no native C++ addons). */
export class PtyProcess extends EventEmitter {
  #child
  #stdoutChunks = []
  #exited = false
  #exitCode = null
  #stdoutLineBuffer = ''

  constructor(options) {
    super()
    this.#child = spawn('python3', ['-u', '-c', PYTHON_PTY_HARNESS], {
      detached: true,
      stdio: ['pipe', 'pipe', 'pipe'],
    })
    this.#child.stdin?.write(`${JSON.stringify(options)}\n`)
    this.#child.stdout?.on('data', (chunk) => {
      this.#stdoutLineBuffer += chunk.toString('utf8')
      let newlineIndex = this.#stdoutLineBuffer.indexOf('\n')
      while (newlineIndex !== -1) {
        const line = this.#stdoutLineBuffer.slice(0, newlineIndex).trim()
        this.#stdoutLineBuffer = this.#stdoutLineBuffer.slice(newlineIndex + 1)
        if (line) this.#handleMessage(line)
        newlineIndex = this.#stdoutLineBuffer.indexOf('\n')
      }
    })
    this.#child.stderr?.on('data', (chunk) => {
      this.emit('stderr', chunk.toString('utf8'))
    })
    this.#child.on('exit', (code) => {
      if (!this.#exited) {
        this.#exited = true
        this.#exitCode = code ?? 1
        this.emit('exit', this.#exitCode)
      }
    })
  }

  #handleMessage(line) {
    let parsed
    try {
      parsed = JSON.parse(line)
    } catch {
      return
    }
    if (parsed.type === 'data' && typeof parsed.b64 === 'string') {
      const bytes = Buffer.from(parsed.b64, 'base64')
      this.#stdoutChunks.push(bytes)
      this.emit('data', bytes)
      return
    }
    if (parsed.type === 'exit') {
      this.#exited = true
      this.#exitCode = typeof parsed.code === 'number' ? parsed.code : 0
      this.emit('exit', this.#exitCode)
    }
  }

  write(data) {
    if (this.#exited || !this.#child.stdin?.writable) return
    const b64 = Buffer.from(data).toString('base64')
    this.#child.stdin.write(`${JSON.stringify({ type: 'input', b64 })}\n`)
  }

  resize(cols, rows) {
    if (this.#exited || !this.#child.stdin?.writable) return
    this.#child.stdin.write(`${JSON.stringify({ type: 'resize', cols, rows })}\n`)
  }

  get transcript() {
    return Buffer.concat(this.#stdoutChunks).toString('utf8')
  }

  get hasExited() {
    return this.#exited
  }

  get code() {
    return this.#exitCode
  }

  async kill() {
    const pid = this.#child.pid
    if (!this.#exited) {
      if (this.#child.stdin?.writable) {
        this.#child.stdin.write(`${JSON.stringify({ type: 'kill' })}\n`)
      } else if (pid) {
        try {
          process.kill(pid, 'SIGTERM')
        } catch {
          return
        }
      }
    }
    if (!pid) return
    const waitExit = new Promise((resolve) => {
      if (this.#exited) return resolve()
      const timer = setTimeout(resolve, 2000)
      this.once('exit', () => {
        clearTimeout(timer)
        resolve()
      })
    })
    await waitExit
    if (!this.#exited) {
      try {
        process.kill(-pid, 'SIGKILL')
      } catch {
        return
      }
    }
  }
}
