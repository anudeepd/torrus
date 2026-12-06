import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18080', portArg = '12223'] = process.argv.slice(2)
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })
const waitFor = (event, predicate = () => true, timeout = 8000) =>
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
const closed = waitFor('ssh:closed', p => p.tab_id === 'closetab')
socket.emit('ssh:connect', {
  session_id: 'closesession',
  tab_id: 'closetab',
  host: '127.0.0.1',
  port: Number(portArg),
  username: 'tester',
  password: 'secret',
})
await closed
console.log('close smoke ok')
socket.close()
