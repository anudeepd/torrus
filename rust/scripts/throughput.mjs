// Measure terminal input→echo throughput through Socket.IO.
//   node rust/scripts/throughput.mjs <url> <ssh-port> [bytes]
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18090', portArg = '12270', sizeArg = '1048576'] = process.argv.slice(2)
const port = Number(portArg)
const size = Number(sizeArg)
const session_id = 'benchsession'
const tab_id = 'benchtab'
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
const banner = waitFor('ssh:output', p => p.tab_id === tab_id)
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
await banner

const payload = 'x'.repeat(size)
let received = 0
let started = 0
const done = new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error(`timeout after ${received} bytes`)), 60000)
  socket.on('ssh:output', p => {
    if (p.tab_id !== tab_id) return
    if (!started) return
    const data = Buffer.isBuffer(p.data) ? p.data : Buffer.from(p.data)
    received += data.length
    if (received >= size) {
      clearTimeout(timer)
      resolve()
    }
  })
})
started = Date.now()
socket.emit('ssh:input', { session_id, tab_id, data: payload })
await done
const elapsed = (Date.now() - started) / 1000
console.log(`${(size / (1024 * 1024)).toFixed(2)} MiB echoed in ${elapsed.toFixed(3)} s = ${(size / (1024 * 1024) / elapsed).toFixed(1)} MiB/s`)
socket.emit('ssh:disconnect', { session_id, tab_id })
socket.close()
setTimeout(() => process.exit(0), 50)
