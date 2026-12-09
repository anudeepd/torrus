// Protocol smoke test for the built server. Run with:
//   node rust/scripts/socket-smoke.mjs http://127.0.0.1:18080
// It uses the frontend's own socket.io-client so the wire format is exactly
// what the browser sends.
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const url = process.argv[2] ?? 'http://127.0.0.1:18080'
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 5000 })

const waitFor = (event, predicate = () => true, timeout = 5000) =>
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

const main = async () => {
  await new Promise((resolve, reject) => {
    socket.once('connect', resolve)
    socket.once('connect_error', reject)
  })
  console.log('connected', socket.id)

  // Unknown session reports dead without creating anything.
  const restored = waitFor('session:restored', p => p.tab_id === 'tabdead')
  socket.emit('session:register', { session_id: 'sess1', tab_id: 'tabdead' })
  const dead = await restored
  assert(dead.status === 'dead', `expected dead, got ${dead.status}`)
  console.log('session:restored dead ok')

  // Invalid connect payload is refused before any network work.
  const invalid = waitFor('ssh:error', p => p.tab_id === 'tabbad')
  socket.emit('ssh:connect', { session_id: 'sess1', tab_id: 'tabbad', host: '', username: '', password: '' })
  const invalidPayload = await invalid
  assert(invalidPayload.code === 'invalid_request', `expected invalid_request, got ${invalidPayload.code}`)
  console.log('ssh:connect invalid ok')

  // A real TCP attempt to a closed loopback port reports a reachability error.
  const unreachable = waitFor('ssh:error', p => p.tab_id === 'tabport', 15000)
  socket.emit('ssh:connect', {
    session_id: 'sess1',
    tab_id: 'tabport',
    host: '127.0.0.1',
    port: 1,
    username: 'nobody',
    password: 'secret',
    cols: 80,
    rows: 24,
  })
  const unreachablePayload = await unreachable
  assert(
    ['host_unreachable', 'timeout', 'ssh_error'].includes(unreachablePayload.code),
    `unexpected code ${unreachablePayload.code}`,
  )
  console.log('ssh:connect unreachable ok:', unreachablePayload.code)

  // Missing SFTP tab reports the same code the frontend uses to mark it dead.
  const sftpError = waitFor('sftp:error', p => p.tab_id === 'tabsftp')
  socket.emit('sftp:list', { session_id: 'sess1', tab_id: 'tabsftp', path: '.' })
  const sftpPayload = await sftpError
  assert(sftpPayload.code === 'CONNECTION_CLOSED', `unexpected sftp code ${sftpPayload.code}`)
  console.log('sftp:list missing ok')

  const ack = await new Promise(resolve => socket.emit('admin:subscribe', {}, resolve))
  assert(ack.ok === false && ack.code === 'admin_required', 'admin subscribe should be refused')
  console.log('admin ack ok')

  socket.close()
  console.log('smoke ok')
}

main().catch(err => {
  console.error(err)
  process.exitCode = 1
  socket.close()
})
