// Connect once and assert the result. Used by the host-key e2e checks.
//   node rust/scripts/connect-once.mjs <url> <port> <connected|host_key_mismatch>
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18080', portArg = '12241', expected = 'connected'] = process.argv.slice(2)
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 6000 })
const tab_id = 'hostkeytab'

const result = await new Promise((resolve, reject) => {
  const timer = setTimeout(() => reject(new Error('timeout')), 8000)
  socket.once('connect', () => {
    socket.emit('session:register', { session_id: 'hostkeysession', tab_id })
    socket.emit('ssh:connect', {
      session_id: 'hostkeysession',
      tab_id,
      host: '127.0.0.1',
      port: Number(portArg),
      username: 'tester',
      password: 'secret',
      cols: 80,
      rows: 24,
    })
  })
  socket.on('ssh:connected', payload => {
    if (payload.tab_id !== tab_id) return
    clearTimeout(timer)
    resolve('connected')
  })
  socket.on('ssh:error', payload => {
    if (payload.tab_id !== tab_id) return
    clearTimeout(timer)
    resolve(payload.code)
  })
  socket.once('connect_error', reject)
})

console.log(result)
socket.close()
setTimeout(() => process.exit(result === expected ? 0 : 1), 50)
