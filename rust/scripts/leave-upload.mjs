// Leaves an active upload and SFTP tab behind so graceful shutdown exercises
// the upload-store cleanup path.
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18080', portArg = '12223'] = process.argv.slice(2)
const port = Number(portArg)
const session_id = 'shutdown-session'
const tab_id = 'shutdown-tab'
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
// Give the server-side registration a moment after the handshake; under a
// loaded coverage build a fast emit can otherwise race handler registration.
await new Promise(resolve => setTimeout(resolve, 150))
const connected = waitFor('ssh:connected', p => p.tab_id === tab_id, 15000)
socket.emit('ssh:connect', {
  session_id,
  tab_id,
  host: '127.0.0.1',
  port,
  username: 'tester',
  password: 'secret',
  cols: 80,
  rows: 24,
})
await connected
const opened = waitFor('sftp:open:result', p => p.tab_id === 'shutdown-sftp')
socket.emit('sftp:open', {
  session_id,
  tab_id: 'shutdown-sftp',
  source_tab_id: tab_id,
  path: '.',
})
const open = await opened
if (!open.ok) throw new Error(`sftp open failed: ${JSON.stringify(open)}`)
const dir = open.path.replace(/\/$/, '')
const init = await fetch(
  `${url}/_upload/init?session_id=${session_id}&tab_id=shutdown-sftp`,
  {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'shutdown.bin', size: 100, dir }),
  },
)
if (!init.ok) throw new Error(`init failed ${init.status}`)
const body = await init.json()
const put = await fetch(
  `${url}/_upload/${body.upload_id}?session_id=${session_id}&tab_id=shutdown-sftp&offset=0`,
  { method: 'PUT', body: Buffer.alloc(10) },
)
if (!put.ok) throw new Error(`put failed ${put.status}`)
console.log('left upload active')
socket.close()
