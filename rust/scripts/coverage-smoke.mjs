// Exercise validation and error branches in the Socket.IO surface.
// The e2e run instruments the server, so these calls contribute coverage even
// though they intentionally do not create SSH or SFTP sessions.
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const url = process.argv[2] ?? 'http://127.0.0.1:18080'
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 5000 })
const emit = (event, payload = {}) => socket.emit(event, payload)

const main = async () => {
  await new Promise((resolve, reject) => {
    socket.once('connect', resolve)
    socket.once('connect_error', reject)
  })
  socket.on('ssh:error', () => {})
  socket.on('sftp:error', () => {})
  socket.on('sftp:open:result', () => {})
  socket.on('sftp:list:result', () => {})
  socket.on('sftp:download:result', () => {})
  socket.on('sftp:delete:result', () => {})
  socket.on('sftp:rename:result', () => {})
  socket.on('sftp:mkdir:result', () => {})
  socket.on('sftp:mkdirs:result', () => {})
  socket.on('sftp:chmod:result', () => {})
  socket.on('sftp:chown:result', () => {})
  socket.on('sftp:accounts:result', () => {})
  socket.on('sftp:close:result', () => {})

  emit('session:register', { session_id: '', tab_id: '' })
  emit('session:register', { session_id: 'cov', tab_id: 'covtab', resume: { stream: '', offset: 0 } })

  emit('ssh:connect', { session_id: '', tab_id: '' })
  emit('ssh:connect', { session_id: 'cov', tab_id: 'cov1', host: '', username: '', password: '' })
  emit('ssh:connect', { session_id: 'cov', tab_id: 'cov2', host: 'h', username: 'u', password: 1 })
  emit('ssh:connect', { session_id: 'cov', tab_id: 'cov3', host: 'a'.repeat(256), username: 'u', password: 'p' })
  emit('ssh:connect', { session_id: 'cov', tab_id: 'cov4', host: '127.0.0.1', port: 0, username: 'u', password: 'p' })
  emit('ssh:connect', { session_id: 'cov', tab_id: 'cov5', host: '127.0.0.1', port: 1, username: 'u', password: 'p', cols: 5000, rows: 5000 })
  for (let index = 0; index < 11; index += 1) {
    emit('ssh:connect', {
      session_id: 'cov',
      tab_id: `cov-rate-${index}`,
      host: '127.0.0.1',
      port: 1,
      username: 'u',
      password: 'p',
    })
  }

  emit('ssh:input', { session_id: '', tab_id: '' })
  emit('ssh:input', { session_id: 'cov', tab_id: 'cov', data: 1 })
  emit('ssh:input', { session_id: 'cov', tab_id: 'cov', data: [1, 2, 300] })
  emit('ssh:interrupt', { session_id: '', tab_id: '' })
  emit('terminal:resize', { session_id: '', tab_id: '' })
  emit('ssh:disconnect', { session_id: '', tab_id: '' })
  emit('ssh:clone', { session_id: '', source_tab_id: '', new_tab_id: '' })
  emit('ssh:clone', { session_id: 'cov', source_tab_id: '', new_tab_id: 'covclone' })
  emit('ssh:clone', { session_id: 'cov', source_tab_id: 'missing', new_tab_id: 'covclone2' })

  emit('sftp:open', { session_id: '', tab_id: '' })
  emit('sftp:open', { session_id: 'cov', tab_id: 'covsftp', source_tab_id: 'missing' })
  emit('sftp:list', { session_id: '', tab_id: '' })
  emit('sftp:list', { session_id: 'cov', tab_id: 'covsftp' })
  emit('sftp:download', { session_id: 'cov', tab_id: 'covsftp', path: '' })
  emit('sftp:delete', { session_id: 'cov', tab_id: 'covsftp', paths: [] })
  emit('sftp:delete', { session_id: 'cov', tab_id: 'covsftp', paths: Array.from({ length: 501 }, (_, i) => `/x${i}`) })
  emit('sftp:rename', { session_id: 'cov', tab_id: 'covsftp', old_path: '', new_path: '' })
  emit('sftp:mkdir', { session_id: 'cov', tab_id: 'covsftp', path: '' })
  emit('sftp:mkdirs', { session_id: '', tab_id: '', request_id: '' })
  emit('sftp:mkdirs', { session_id: 'cov', tab_id: 'covsftp', request_id: 'r1', paths: [] })
  emit('sftp:mkdirs', { session_id: 'cov', tab_id: 'covsftp', request_id: 'r2', paths: Array.from({ length: 501 }, (_, i) => `/x${i}`) })
  emit('sftp:chmod', { session_id: 'cov', tab_id: 'covsftp', path: '/x', mode: 0o10000 })
  emit('sftp:chmod', { session_id: 'cov', tab_id: 'covsftp', path: '/x', mode: 'bad' })
  emit('sftp:chown', { session_id: 'cov', tab_id: 'covsftp', path: '/x', uid: 'bad', gid: 1 })
  emit('sftp:accounts', { session_id: 'cov', tab_id: 'covsftp' })
  emit('sftp:close', { session_id: '', tab_id: '' })
  emit('sftp:close', { session_id: 'cov', tab_id: 'covsftp' })

  await new Promise(resolve => socket.emit('admin:unsubscribe', {}, resolve))
  await new Promise(resolve => setTimeout(resolve, 500))
  socket.close()
  console.log('coverage smoke ok')
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
  socket.close()
})
