// Exercise the LDAP-feature admin console with trusted proxy auth.
// The e2e script starts a dedicated Torrus instance with
// TORRUS_TRUSTED_AUTH_PROXIES=127.0.0.1/32 and TORRUS_ADMIN_USERS=alice.
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18091', sshPortArg = '12241'] =
  process.argv.slice(2)
const sshPort = Number(sshPortArg)
const headers = { 'X-Forwarded-User': 'alice' }

const waitFor = (socket, event, predicate = () => true, timeout = 15000) =>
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

const connect = () =>
  new Promise((resolve, reject) => {
    const socket = io(url, {
      transports: ['websocket'],
      reconnection: false,
      timeout: 8000,
      extraHeaders: headers,
    })
    socket.once('connect', () => resolve(socket))
    socket.once('connect_error', reject)
  })

let cookieHeader = ''

const request = async (path, options = {}, customHeaders = headers) => {
  const response = await fetch(url + path, {
    ...options,
    headers: {
      ...customHeaders,
      ...(cookieHeader && customHeaders === headers ? { cookie: cookieHeader } : {}),
      ...(options.headers ?? {}),
    },
  })
  const setCookie = response.headers.get('set-cookie')
  if (setCookie && customHeaders === headers) {
    const pair = setCookie.split(';', 1)[0]
    if (pair.startsWith('torrus_admin_csrf=')) {
      cookieHeader = pair
    }
  }
  const text = await response.text()
  if (!response.ok) {
    throw new Error(`${path} returned ${response.status}: ${text}`)
  }
  return JSON.parse(text)
}

const main = async () => {
  const mode = process.argv[4] ?? 'admin'
  if (mode === 'remote-close') {
    const socket = await connect()
    const tabId = 'remote-close'
    const connected = waitFor(socket, 'ssh:connected', p => p.tab_id === tabId)
    const closed = waitFor(socket, 'ssh:closed', p => p.tab_id === tabId)
    socket.emit('ssh:connect', {
      session_id: 'remote-close',
      tab_id: tabId,
      host: '127.0.0.1',
      port: sshPort,
      username: 'tester',
      password: 'secret',
      cols: 80,
      rows: 24,
    })
    await connected
    await closed
    socket.disconnect()
    console.log('admin remote-close ok')
    return
  }

  const socket = await connect()
  const tabId = 'admin-smoke'
  const connected = waitFor(socket, 'ssh:connected', p => p.tab_id === tabId)
  socket.emit('ssh:connect', {
    session_id: 'admin-smoke-session',
    tab_id: tabId,
    host: '127.0.0.1',
    port: sshPort,
    username: 'tester',
    password: 'secret',
    cols: 80,
    rows: 24,
  })
  const session = await connected
  socket.emit('ssh:input', {
    session_id: 'admin-smoke-session',
    tab_id: tabId,
    data: 'ls\r',
  })

  const subscribed = await new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error('admin:subscribe ack timed out')),
      8000,
    )
    socket.emit('admin:subscribe', ack => {
      clearTimeout(timer)
      resolve(ack)
    })
  })
  if (!subscribed?.ok) {
    throw new Error(`admin subscribe failed: ${JSON.stringify(subscribed)}`)
  }
  const resubscribed = await new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error('second admin:subscribe ack timed out')),
      8000,
    )
    socket.emit('admin:subscribe', ack => {
      clearTimeout(timer)
      resolve(ack)
    })
  })
  if (!resubscribed?.ok) {
    throw new Error(`second admin subscribe failed: ${JSON.stringify(resubscribed)}`)
  }

  const sftpTab = 'admin-sftp'
  const sftpOpened = waitFor(socket, 'sftp:open:result', p => p.tab_id === sftpTab)
  socket.emit('sftp:open', {
    session_id: 'admin-smoke-session',
    tab_id: sftpTab,
    source_tab_id: tabId,
  })
  const sftpResult = await sftpOpened
  if (!sftpResult?.ok) {
    throw new Error(`alice sftp open failed: ${JSON.stringify(sftpResult)}`)
  }
  const dir = (sftpResult.path ?? '.').replace(/\/$/, '')
  const uploadInit = await request(
    `/_upload/init?session_id=admin-smoke-session&tab_id=${sftpTab}`,
    {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ filename: 'owner-check.bin', size: 8, dir }),
    },
  )
  const defaultOffsetPut = await fetch(
    `${url}/_upload/${uploadInit.upload_id}?session_id=admin-smoke-session&tab_id=${sftpTab}`,
    { method: 'PUT', headers, body: Buffer.from('abcd') },
  )
  if (!defaultOffsetPut.ok) {
    throw new Error(`default offset put failed: ${defaultOffsetPut.status}`)
  }

  const intruder = io(url, {
    transports: ['websocket'],
    reconnection: false,
    timeout: 8000,
    extraHeaders: { 'X-Forwarded-User': 'bob' },
  })
  await new Promise((resolve, reject) => {
    intruder.once('connect', resolve)
    intruder.once('connect_error', reject)
  })
  const deadRestore = waitFor(intruder, 'session:restored', p => p.tab_id === tabId && p.status === 'dead')
  intruder.emit('session:register', { session_id: 'admin-smoke-session', tab_id: tabId })
  await deadRestore
  intruder.emit('ssh:input', { session_id: 'admin-smoke-session', tab_id: tabId, data: 'ls\r' })
  intruder.emit('ssh:interrupt', { session_id: 'admin-smoke-session', tab_id: tabId })
  intruder.emit('terminal:resize', { session_id: 'admin-smoke-session', tab_id: tabId, cols: 90, rows: 30 })
  intruder.emit('ssh:disconnect', { session_id: 'admin-smoke-session', tab_id: tabId })
  const cloneErr = waitFor(intruder, 'ssh:error', p => p.tab_id === 'bob-clone')
  intruder.emit('ssh:clone', { session_id: 'admin-smoke-session', source_tab_id: tabId, new_tab_id: 'bob-clone' })
  if ((await cloneErr).code !== 'session_owner_mismatch') {
    throw new Error('intruder ssh:clone should fail with session_owner_mismatch')
  }
  const intruderOpen = waitFor(intruder, 'sftp:open:result', p => p.tab_id === 'bob-sftp')
  intruder.emit('sftp:open', { session_id: 'admin-smoke-session', tab_id: 'bob-sftp', source_tab_id: tabId })
  if ((await intruderOpen).code !== 'PERMISSION_DENIED') {
    throw new Error('intruder sftp:open should fail with PERMISSION_DENIED')
  }
  const intruderList = waitFor(intruder, 'sftp:error', p => p.tab_id === sftpTab && p.code === 'PERMISSION_DENIED')
  intruder.emit('sftp:list', { session_id: 'admin-smoke-session', tab_id: sftpTab, path: dir })
  await intruderList
  const intruderMkdirs = waitFor(intruder, 'sftp:error', p => p.tab_id === sftpTab && p.code === 'PERMISSION_DENIED')
  intruder.emit('sftp:mkdirs', { session_id: 'admin-smoke-session', tab_id: sftpTab, request_id: 'bobmkdir', paths: [dir + '/x'] })
  await intruderMkdirs
  const intruderClose = waitFor(intruder, 'sftp:close:result', p => p.tab_id === sftpTab)
  intruder.emit('sftp:close', { session_id: 'admin-smoke-session', tab_id: sftpTab })
  await intruderClose
  intruder.disconnect()

  const bobHeaders = { 'X-Forwarded-User': 'bob' }
  const bobInit = await fetch(`${url}/_upload/init?session_id=admin-smoke-session&tab_id=${sftpTab}`, {
    method: 'POST',
    headers: { ...bobHeaders, 'content-type': 'application/json' },
    body: JSON.stringify({ filename: 'evil.bin', size: 1, dir }),
  })
  if (bobInit.status !== 403) throw new Error(`expected 403 bob upload init, got ${bobInit.status}`)
  const bobStatus = await fetch(`${url}/_upload/${uploadInit.upload_id}?session_id=admin-smoke-session&tab_id=${sftpTab}`, {
    headers: bobHeaders,
  })
  if (bobStatus.status !== 404) throw new Error(`expected 404 bob upload status, got ${bobStatus.status}`)
  const bobCancel = await fetch(`${url}/_upload/${uploadInit.upload_id}?session_id=admin-smoke-session&tab_id=${sftpTab}`, {
    method: 'DELETE',
    headers: bobHeaders,
  })
  if (bobCancel.status !== 403) throw new Error(`expected 403 bob upload cancel, got ${bobCancel.status}`)
  const bobDownload = await fetch(`${url}/sftp/download?session_id=admin-smoke-session&tab_id=${sftpTab}&path=${encodeURIComponent(dir + '/hello.txt')}`, {
    headers: bobHeaders,
  })
  if (bobDownload.status !== 403) throw new Error(`expected 403 bob sftp download, got ${bobDownload.status}`)
  const bobBulk = await fetch(`${url}/sftp/bulk-download`, {
    method: 'POST',
    headers: { ...bobHeaders, 'content-type': 'application/json' },
    body: JSON.stringify({ session_id: 'admin-smoke-session', tab_id: sftpTab, paths: [dir + '/sub'] }),
  })
  if (bobBulk.status !== 403) throw new Error(`expected 403 bob sftp bulk download, got ${bobBulk.status}`)

  await request(`/_upload/${uploadInit.upload_id}?session_id=admin-smoke-session&tab_id=${sftpTab}`, { method: 'DELETE' })
  const aliceCloseSftp = waitFor(socket, 'sftp:close:result', p => p.tab_id === sftpTab)
  socket.emit('sftp:close', { session_id: 'admin-smoke-session', tab_id: sftpTab })
  await aliceCloseSftp

  const csrf = await request('/api/admin/csrf')
  const sessions = await request('/api/admin/sessions')
  const target = sessions.items.find(
    item => item.session_instance_id === session.session_instance_id,
  )
  if (!target) throw new Error('active session missing from admin list')
  if (target.owner_ldap_username !== 'alice') {
    throw new Error(`unexpected owner ${target.owner_ldap_username}`)
  }

  const users = await request('/api/admin/users')
  const alice = users.items.find(item => item.username === 'alice')
  if (!alice || alice.active_sessions < 1) {
    throw new Error(`admin users missed the active session: ${JSON.stringify(users)}`)
  }

  const event = waitFor(socket, 'admin:event', p => p.kind === 'kick')
  await request(`/api/admin/sessions/${target.session_instance_id}/kick`, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      'x-torrus-csrf': csrf.token,
    },
    body: JSON.stringify({ generation: target.generation }),
  })
  const published = await event
  if (published.data?.status !== 'closed') {
    throw new Error(`unexpected kick event: ${JSON.stringify(published)}`)
  }

  const afterTab = 'publish-after'
  const afterConnected = waitFor(socket, 'ssh:connected', p => p.tab_id === afterTab)
  socket.emit('ssh:connect', {
    session_id: 'publish-after',
    tab_id: afterTab,
    host: '127.0.0.1',
    port: sshPort,
    username: 'tester',
    password: 'secret',
    cols: 80,
    rows: 24,
  })
  const afterSession = await afterConnected

  const limited = waitFor(socket, 'ssh:error', p => p.code === 'rate_limited')
  for (let index = 0; index < 11; index += 1) {
    socket.emit('ssh:connect', {
      session_id: `rate-${index}`,
      tab_id: `rate-${index}`,
      host: '127.0.0.1',
      port: sshPort,
      username: 'tester',
      password: 'secret',
      cols: 80,
      rows: 24,
    })
  }
  await limited

  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('admin:unsubscribe ack timed out')), 8000)
    socket.emit('admin:unsubscribe', ack => {
      clearTimeout(timer)
      if (!ack?.ok) reject(new Error('admin:unsubscribe failed'))
      else resolve(ack)
    })
  })
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('second admin:unsubscribe ack timed out')), 8000)
    socket.emit('admin:unsubscribe', ack => {
      clearTimeout(timer)
      if (!ack?.ok) reject(new Error('second admin:unsubscribe failed'))
      else resolve(ack)
    })
  })
  await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('third admin:subscribe ack timed out')), 8000)
    socket.emit('admin:subscribe', ack => {
      clearTimeout(timer)
      resolve(ack)
    })
  })
  socket.disconnect()
  await request(`/api/admin/sessions/${afterSession.session_instance_id}/kick`, {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      'x-torrus-csrf': csrf.token,
    },
    body: JSON.stringify({ generation: afterSession.generation }),
  })
  await new Promise(resolve => setTimeout(resolve, 200))

  const anonymous = io(url, {
    transports: ['websocket'],
    reconnection: false,
    timeout: 8000,
  })
  await new Promise((resolve, reject) => {
    anonymous.once('connect', resolve)
    anonymous.once('connect_error', reject)
  })
  const rejected = await new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error('anonymous admin:subscribe ack timed out')),
      8000,
    )
    anonymous.emit('admin:subscribe', ack => {
      clearTimeout(timer)
      resolve(ack)
    })
  })
  if (rejected?.ok !== false) {
    throw new Error(`anonymous admin subscribe was accepted: ${JSON.stringify(rejected)}`)
  }
  anonymous.disconnect()

  const nonAdmin = io(url, {
    transports: ['websocket'],
    reconnection: false,
    timeout: 8000,
    extraHeaders: { 'X-Forwarded-User': 'bob' },
  })
  await new Promise((resolve, reject) => {
    nonAdmin.once('connect', resolve)
    nonAdmin.once('connect_error', reject)
  })
  const nonAdminRejected = await new Promise((resolve, reject) => {
    const timer = setTimeout(
      () => reject(new Error('non-admin admin:subscribe ack timed out')),
      8000,
    )
    nonAdmin.emit('admin:subscribe', ack => {
      clearTimeout(timer)
      resolve(ack)
    })
  })
  if (nonAdminRejected?.ok !== false) {
    throw new Error(
      `non-admin admin subscribe was accepted: ${JSON.stringify(nonAdminRejected)}`,
    )
  }
  nonAdmin.disconnect()
  console.log('admin smoke ok')
}

main().catch(error => {
  console.error(error)
  process.exit(1)
})
