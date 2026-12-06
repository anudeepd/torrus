// End-to-end SSH smoke test against examples/mock_ssh.rs.
//   node rust/scripts/ssh-smoke.mjs http://127.0.0.1:18080 127.0.0.1 12222
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18080', host = '127.0.0.1', portArg = '12222'] = process.argv.slice(2)
const port = Number(portArg)
const session_id = 'smokesession'
const tab_id = 'smoketab'
let lastOffset = 0
let lastStream = null

const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })

const waitFor = (event, predicate = () => true, timeout = 8000) =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      socket.off(event, handler)
      reject(new Error(`timeout waiting for ${event}`))
    }, timeout)
    const handler = payload => {
      if (!predicate(payload)) return
      clearTimeout(timer)
      socket.off(event, handler)
      resolve(payload)
    }
    socket.on(event, handler)
  })

const assert = (condition, message) => {
  if (!condition) throw new Error(message)
}

const collectOutput = (needle, timeout = 8000) =>
  waitFor(
    'ssh:output',
    payload => {
      if (payload.tab_id !== tab_id) return false
      const buffer = Buffer.isBuffer(payload.data) ? payload.data : Buffer.from(payload.data)
      return buffer.includes(Buffer.from(needle))
    },
    timeout,
  )

const main = async () => {
  await new Promise((resolve, reject) => {
    socket.once('connect', resolve)
    socket.once('connect_error', reject)
  })
  socket.emit('session:register', { session_id, tab_id })

  const banner = collectOutput('mock-shell-ready', 12000)
  socket.emit('ssh:connect', {
    session_id,
    tab_id,
    host,
    port,
    username: 'tester',
    password: 'secret',
    cols: 100,
    rows: 30,
  })
  const connected = await waitFor('ssh:connected', p => p.tab_id === tab_id, 12000)
  assert(connected.session_instance_id, 'missing stream id')
  console.log('ssh:connected', connected.session_instance_id)
  const bannerOutput = await banner
  assert(Buffer.isBuffer(bannerOutput.data), 'ssh:output data should be a binary attachment')
  assert(typeof bannerOutput.offset === 'number', 'missing offset')
  assert(bannerOutput.stream === connected.session_instance_id, 'stream id mismatch')
  lastOffset = bannerOutput.offset
  lastStream = bannerOutput.stream
  console.log('binary output ok:', bannerOutput.data.length, 'bytes at', lastOffset)

  const echoed = collectOutput('hello world')
  socket.emit('ssh:input', { session_id, tab_id, data: 'hello world' })
  await echoed
  console.log('input echo ok')

  const resized = collectOutput('mock:resize 120x40')
  socket.emit('terminal:resize', { session_id, tab_id, cols: 120, rows: 40 })
  await resized
  console.log('resize ok')

  const interrupted = collectOutput('^C')
  socket.emit('ssh:interrupt', { session_id, tab_id })
  await interrupted
  console.log('interrupt ok')

  // Disconnect and resume: the session must survive and replay from the
  // position the terminal already drew.
  const resumed_offset = lastOffset
  socket.close()
  await new Promise(resolve => setTimeout(resolve, 300))
  const socket2 = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })
  const wait2 = (event, predicate = () => true, timeout = 8000) =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`timeout waiting for ${event}`)), timeout)
      const handler = payload => {
        if (!predicate(payload)) return
        clearTimeout(timer)
        socket2.off(event, handler)
        resolve(payload)
      }
      socket2.on(event, handler)
    })
  await new Promise((resolve, reject) => {
    socket2.once('connect', resolve)
    socket2.once('connect_error', reject)
  })
  socket2.emit('session:register', {
    session_id,
    tab_id,
    resume: { stream: lastStream, offset: resumed_offset },
  })
  const restored = await wait2('session:restored', p => p.tab_id === tab_id)
  assert(restored.status === 'active', `expected active on resume, got ${restored.status}`)
  console.log('resume ok')

  const echoed2 = wait2(
    'ssh:output',
    p => {
      if (p.tab_id !== tab_id) return false
      return (Buffer.isBuffer(p.data) ? p.data : Buffer.from(p.data)).includes(Buffer.from('after-resume'))
    },
  )
  socket2.emit('ssh:input', { session_id, tab_id, data: 'after-resume' })
  await echoed2
  console.log('post-resume input ok')

  const reset = wait2(
    'ssh:output',
    p => p.tab_id === tab_id && p.reset === true,
  )
  socket2.emit('session:register', {
    session_id,
    tab_id,
    resume: { stream: 'stale-stream', offset: 0 },
  })
  await reset
  console.log('resume reset ok')

  const farReset = wait2(
    'ssh:output',
    p => p.tab_id === tab_id && p.reset === true,
  )
  socket2.emit('session:register', {
    session_id,
    tab_id,
    resume: { stream: lastStream, offset: 10_000_000 },
  })
  await farReset
  console.log('resume far-offset reset ok')

  socket2.emit('ssh:disconnect', { session_id, tab_id })
  await new Promise(resolve => setTimeout(resolve, 100))
  socket2.emit('ssh:disconnect', { session_id, tab_id })
  await new Promise(resolve => setTimeout(resolve, 200))
  socket2.close()
  console.log('ssh smoke ok')
}

main().catch(err => {
  console.error(err)
  process.exitCode = 1
  socket.close()
  setTimeout(() => process.exit(1), 100)
})
