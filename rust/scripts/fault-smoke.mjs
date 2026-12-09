// Fault-injection smoke for the SSH/SFTP error paths. The mock server is
// started with TORRUS_MOCK_FAIL_* variables by e2e.sh.
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18080', portArg = '12223', mode = 'io'] =
  process.argv.slice(2)
const port = Number(portArg)
const session_id = `fault-${mode}`
const source_tab_id = 'fault-source'
const tab_id = 'fault-tab'
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })

const waitFor = (event, predicate = () => true, timeout = 15000) =>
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

const connect = async (tab = source_tab_id, sid = session_id) => {
  const connected = waitFor('ssh:connected', p => p.tab_id === tab)
  const error = waitFor('ssh:error', p => p.tab_id === tab)
  socket.emit('ssh:connect', {
    session_id: sid,
    tab_id: tab,
    host: '127.0.0.1',
    port,
    username: 'tester',
    password: 'secret',
    cols: 80,
    rows: 24,
  })
  return Promise.race([
    connected.then(payload => ({ ok: true, payload })),
    error.then(payload => ({ ok: false, payload })),
  ])
}

const request = async (path, options) => {
  const response = await fetch(url + path, options)
  return { response, text: await response.text() }
}

const openSftp = async () => {
  const opened = waitFor('sftp:open:result', p => p.tab_id === tab_id)
  socket.emit('sftp:open', { session_id, tab_id, source_tab_id, path: '.' })
  return opened
}

const disconnect = () => {
  socket.emit('ssh:disconnect', { session_id, tab_id: source_tab_id })
}

const main = async () => {
  await new Promise((resolve, reject) => {
    socket.once('connect', resolve)
    socket.once('connect_error', reject)
  })

  if (mode === 'auth') {
    const result = await connect()
    if (result.ok || result.payload.code !== 'auth_failed') {
      throw new Error(`expected auth failure, got ${JSON.stringify(result)}`)
    }
    console.log('fault auth ok')
  } else if (mode === 'no-sftp' || mode === 'open') {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const opened = waitFor('sftp:open:result', p => p.tab_id === tab_id)
    socket.emit('sftp:open', {
      session_id,
      tab_id,
      source_tab_id,
      path: mode === 'open' ? '/missing-' + Date.now() : '.',
    })
    const open = await opened
    if (open.ok !== false) throw new Error(`expected open failure, got ${JSON.stringify(open)}`)
    if (mode === 'open') {
      const secondOpen = waitFor('sftp:open:result', p => p.tab_id === 'fault-tab-2')
      socket.emit('sftp:open', {
        session_id,
        tab_id: 'fault-tab-2',
        source_tab_id,
        path: '.',
      })
      if ((await secondOpen).ok !== false) throw new Error('root open should fail')
    }
    disconnect()
    console.log(`fault ${mode} ok`)
  } else if (mode === 'sftp-open' || mode === 'sftp-stat') {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    if (open.ok === true) {
      const download = waitFor('sftp:error', p => p.tab_id === tab_id)
      socket.emit('sftp:download', { session_id, tab_id, path: '/hello.txt' })
      if (!(await download).code) throw new Error('download should fail')
      const init = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ filename: 'fault-open.bin', size: 4, dir: '/' }),
      })
      if (init.response.ok) throw new Error('upload init should fail')
      const bulk = await fetch(`${url}/sftp/bulk-download`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ session_id, tab_id, paths: ['/hello.txt'] }),
      })
      try { await bulk.arrayBuffer() } catch {}
    }
    disconnect()
    console.log(`fault ${mode} ok`)
  } else if (mode === 'channel-open') {
    const result = await connect()
    if (result.ok) throw new Error(`expected ${mode} failure, got success`)
    disconnect()
    console.log(`fault ${mode} ok`)
  } else if (mode === 'sftp-handshake') {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    if (open.ok !== false) {
      throw new Error(`expected sftp handshake failure, got ${JSON.stringify(open)}`)
    }
    disconnect()
    console.log('fault sftp-handshake ok')
  } else if (mode === 'sftp-realpath') {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    if (open.ok !== true) {
      throw new Error(`expected realpath fallback, got ${JSON.stringify(open)}`)
    }
    disconnect()
    console.log('fault sftp-realpath ok')
  } else if (
    mode === 'upload-channel-open' ||
    mode === 'upload-sftp-subsystem' ||
    mode === 'upload-sftp-handshake'
  ) {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    if (open.ok !== true) throw new Error('sftp open should succeed')
    const init = await request(
      `/_upload/init?session_id=${session_id}&tab_id=${tab_id}`,
      {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ filename: 'fault-upload.bin', size: 4, dir: '.' }),
      },
    )
    if (init.response.ok) {
      throw new Error(`expected ${mode} upload failure, got success`)
    }
    disconnect()
    console.log(`fault ${mode} ok`)
  } else if (mode === 'sftp-channel-open') {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    if (open.ok !== false) {
      throw new Error(`expected sftp channel-open failure, got ${JSON.stringify(open)}`)
    }
    disconnect()
    console.log('fault sftp-channel-open ok')
  } else if (mode === 'tmux' || mode === 'no-probe') {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    disconnect()
    console.log(`fault ${mode} ok`)
  } else if (mode === 'limits') {
    const first = await connect('fault-one', 'fault-limits-a')
    if (!first.ok) throw new Error(`first connect failed: ${JSON.stringify(first)}`)
    const second = await connect('fault-two', 'fault-limits-b')
    if (second.ok || !['capacity_reached', 'session_limit'].includes(second.payload.code)) {
      throw new Error(`expected capacity/session limit, got ${JSON.stringify(second)}`)
    }
    const cloneError = waitFor('ssh:error', p => p.tab_id === 'fault-clone')
    socket.emit('ssh:clone', {
      session_id: 'fault-limits-a',
      source_tab_id: 'fault-one',
      new_tab_id: 'fault-clone',
    })
    const clone = await cloneError
    if (!['capacity_reached', 'session_limit'].includes(clone.code)) {
      throw new Error(`expected clone limit, got ${JSON.stringify(clone)}`)
    }
    socket.emit('ssh:disconnect', { session_id, tab_id: 'fault-one' })
    console.log('fault limits ok')
  } else if (mode === 'publish-existing' || mode === 'publish-fail') {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    if (open.ok !== true) throw new Error('open failed')
    const dir = open.path.replace(/\/$/, '')
    const init = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ filename: 'hello.txt', size: 5, dir }),
    })
    if (!init.response.ok) throw new Error(`init failed ${init.text}`)
    const uploadId = JSON.parse(init.text).upload_id
    const put = await request(
      `/_upload/${uploadId}?session_id=${session_id}&tab_id=${tab_id}&offset=0`,
      { method: 'PUT', body: 'hello' },
    )
    if (!put.response.ok) throw new Error(`put failed ${put.text}`)
    const complete = await request(
      `/_upload/${uploadId}/complete?session_id=${session_id}&tab_id=${tab_id}`,
      { method: 'POST' },
    )
    if (mode === 'publish-existing' && !complete.response.ok) {
      throw new Error(`expected overwrite success, got ${complete.text}`)
    }
    if (mode === 'publish-fail' && complete.response.ok) {
      throw new Error('expected publish failure')
    }
    disconnect()
    console.log(`fault ${mode} ok`)
  } else if (mode === 'agent') {
    const result = await connect()
    if (!result.ok) throw new Error(`agent connect failed: ${JSON.stringify(result)}`)
    disconnect()
    console.log('fault agent ok')
  } else {
    const result = await connect()
    if (!result.ok) throw new Error(`connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    if (open.ok !== true) throw new Error(`open failed: ${JSON.stringify(open)}`)

    const listed = waitFor('sftp:list:result', p => p.tab_id === tab_id)
    socket.emit('sftp:list', { session_id, tab_id, path: '.' })
    if ((await listed).ok !== true) throw new Error('list failed')

    const download = waitFor('sftp:error', p => p.tab_id === tab_id)
    socket.emit('sftp:download', { session_id, tab_id, path: '/hello.txt' })
    if (!(await download).code) throw new Error('download did not fail')
    const bulk = await fetch(`${url}/sftp/bulk-download`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ session_id, tab_id, paths: ['/hello.txt'] }),
    })
    try {
      await bulk.arrayBuffer()
    } catch {}

    console.log('fault io: upload')
    const mkdirs = waitFor('sftp:mkdirs:result', p => p.tab_id === tab_id)
    socket.emit('sftp:mkdirs', {
      session_id,
      tab_id,
      request_id: 'fault-mkdirs',
      paths: ['/fault-dir/sub'],
    })
    if ((await mkdirs).ok === true) throw new Error('mkdirs should fail')

    for (const [event, payload, resultEvent] of [
      ['sftp:mkdir', { path: '/fault-dir' }, 'sftp:error'],
      ['sftp:delete', { paths: ['/hello.txt'] }, 'sftp:delete:result'],
      ['sftp:rename', { old_path: '/hello.txt', new_path: '/renamed' }, 'sftp:error'],
      ['sftp:chmod', { path: '/hello.txt', mode: 0o644 }, 'sftp:chmod:result'],
      ['sftp:chown', { path: '/hello.txt', uid: 501, gid: 20 }, 'sftp:chown:result'],
    ]) {
      console.log(`fault io: ${event}`)
      const result = waitFor(resultEvent, p => p.tab_id === tab_id)
      socket.emit(event, { session_id, tab_id, ...payload })
      const value = await result
      if (value.ok === true) throw new Error(`${event} should fail`)
    }

    console.log('fault io: empty dir delete')
    const emptyDelete = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
    socket.emit('sftp:delete', { session_id, tab_id, paths: ['/empty'] })
    if ((await emptyDelete).ok === true) throw new Error('empty dir delete should fail')

    console.log('fault io: accounts')
    const accounts = waitFor('sftp:accounts:result', p => p.tab_id === tab_id)
    socket.emit('sftp:accounts', { session_id, tab_id })
    if ((await accounts).ok !== true) throw new Error('accounts should degrade to empty')
    socket.emit('sftp:close', { session_id, tab_id })
    disconnect()
    console.log('fault io ok')
  }

  await new Promise(resolve => setTimeout(resolve, 200))
  socket.close()
}

main().catch(error => {
  console.error(error)
  socket.close()
  setTimeout(() => process.exit(1), 100)
})
