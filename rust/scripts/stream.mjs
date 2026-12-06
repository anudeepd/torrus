// Drain a server-streamed terminal payload and report throughput.
//   node rust/scripts/stream.mjs <url> <ssh-port> <bytes>
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18090', portArg = '12270', sizeArg = '268435456'] = process.argv.slice(2)
const port = Number(portArg)
const size = Number(sizeArg)
const session_id = 'streamsession'
const tab_id = 'streamtab'
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 10000 })

const waitFor = (event, predicate = () => true, timeout = 30000) =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`timeout waiting for ${event}`)), timeout)
    const handler = payload => {
      if (!predicate(payload)) return
      clearTimeout(timer)
      socket.off(event, handler)
      resolve(payload)
    }
    socket.on(event, handler)
  })

await new Promise((resolve, reject) => {
  socket.once('connect', resolve)
  socket.once('connect_error', reject)
})
socket.emit('session:register', { session_id, tab_id })
socket.emit('ssh:connect', {
  session_id,
  tab_id,
  host: '127.0.0.1',
  port,
  username: 'tester',
  password: 'secret',
  cols: 100,
  rows: 30,
})
await waitFor('ssh:connected', p => p.tab_id === tab_id)

let received = 0
let started = 0
await new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error(`timeout after ${received} bytes`)), 120000)
  socket.on('ssh:output', payload => {
    if (payload.tab_id !== tab_id) return
    if (started === 0) started = performance.now()
    const data = Buffer.isBuffer(payload.data) ? payload.data : Buffer.from(payload.data)
    received += data.length
    if (received >= size + 64) {
      clearTimeout(timer)
      resolve()
    }
  })
  socket.on('ssh:closed', payload => {
    if (payload.tab_id !== tab_id) return
    clearTimeout(timer)
    if (received >= size) resolve()
    else reject(new Error(`closed after ${received} bytes`))
  })
})
const elapsed = (performance.now() - started) / 1000
const mib = size / (1024 * 1024)
console.log(`${mib.toFixed(2)} MiB streamed in ${elapsed.toFixed(3)} s = ${(mib / elapsed).toFixed(1)} MiB/s (received ${received})`)
socket.emit('ssh:disconnect', { session_id, tab_id })
socket.close()
setTimeout(() => process.exit(0), 50)
