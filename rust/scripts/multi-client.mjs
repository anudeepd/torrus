// Two browser-style clients attach to one session and both see live output.
//   node rust/scripts/multi-client.mjs <url> <ssh-port>
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18080', portArg = '12300'] = process.argv.slice(2)
const session_id = 'multisession'
const tab_id = 'multitab'
const make = () => io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })

const waitFor = (socket, event, predicate = () => true, timeout = 8000) =>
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

const connect = socket =>
  new Promise((resolve, reject) => {
    socket.once('connect', resolve)
    socket.once('connect_error', reject)
  })

const assert = (condition, message) => {
  if (!condition) throw new Error(message)
}

const a = make()
const b = make()
await Promise.all([connect(a), connect(b)])
a.emit('session:register', { session_id, tab_id })
const bannerA = waitFor(a, 'ssh:output', p => p.tab_id === tab_id)
a.emit('ssh:connect', {
  session_id,
  tab_id,
  host: '127.0.0.1',
  port: Number(portArg),
  username: 'tester',
  password: 'secret',
  cols: 100,
  rows: 30,
})
await waitFor(a, 'ssh:connected', p => p.tab_id === tab_id)
await bannerA

// Second client attaches to the same server-owned session.
const restoredB = waitFor(b, 'session:restored', p => p.tab_id === tab_id)
const bannerB = waitFor(b, 'ssh:output', p => p.tab_id === tab_id)
b.emit('session:register', { session_id, tab_id })
const restored = await restoredB
assert(restored.status === 'active', `second client status ${restored.status}`)
await bannerB
console.log('second client attached')

const sawA = waitFor(a, 'ssh:output', p => {
  if (p.tab_id !== tab_id) return false
  return (Buffer.isBuffer(p.data) ? p.data : Buffer.from(p.data)).includes(Buffer.from('multi-client'))
})
const sawB = waitFor(b, 'ssh:output', p => {
  if (p.tab_id !== tab_id) return false
  return (Buffer.isBuffer(p.data) ? p.data : Buffer.from(p.data)).includes(Buffer.from('multi-client'))
})
a.emit('ssh:input', { session_id, tab_id, data: 'multi-client' })
await Promise.all([sawA, sawB])
console.log('both clients received output')

a.emit('ssh:disconnect', { session_id, tab_id })
a.close()
b.close()
setTimeout(() => process.exit(0), 50)
