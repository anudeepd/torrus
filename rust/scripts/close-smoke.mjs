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

// Race the browser close against the reader noticing the shell closed. Whichever
// wins must produce exactly one close path.
for (let index = 0; index < 8; index += 1) {
  const tab = `closetab-${index}`
  const session = `closesession-${index}`
  const connected = waitFor('ssh:connected', p => p.tab_id === tab)
  const closed = waitFor('ssh:closed', p => p.tab_id === tab)
  socket.emit('ssh:connect', {
    session_id: session,
    tab_id: tab,
    host: '127.0.0.1',
    port: Number(portArg),
    username: 'tester',
    password: 'secret',
  })
  await connected
  await new Promise(resolve => setTimeout(resolve, index * 2))
  socket.emit('ssh:disconnect', { session_id: session, tab_id: tab })
  await closed
}
console.log('close smoke ok')
socket.close()
