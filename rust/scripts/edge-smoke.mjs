// Edge-case smoke tests used by scripts/e2e.sh. Each mode targets branches
// that the happy-path scripts do not reach.
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'
import { createConnection } from 'node:net'

const [url = 'http://127.0.0.1:18080', portArg = '12223', mode = 'session', extra = ''] =
  process.argv.slice(2)
const port = Number(portArg)
const session_id = `edge-${mode}`
const source_tab_id = 'edge-source'
const tab_id = 'edge-tab'
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 10000 })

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

const assert = (condition, message) => {
  if (!condition) throw new Error(message)
}

const request = async (path, options) => {
  const response = await fetch(url + path, options)
  const text = await response.text()
  let json = null
  try {
    json = JSON.parse(text)
  } catch {}
  return { response, text, json }
}

const rawRequest = (path, payloads, delays = []) =>
  new Promise((resolve, reject) => {
    const target = new URL(url)
    const socket = createConnection(Number(target.port), target.hostname)
    let response = ''
    socket.setTimeout(10000, () => {
      socket.destroy()
      reject(new Error('raw request timed out'))
    })
    socket.on('data', chunk => {
      response += chunk.toString()
    })
    socket.on('error', reject)
    socket.on('close', () => resolve(response))
    socket.on('connect', async () => {
      socket.write(
        `PUT ${path} HTTP/1.1\r\nHost: ${target.host}\r\nTransfer-Encoding: chunked\r\n` +
          `Content-Type: application/octet-stream\r\nConnection: close\r\n\r\n`,
      )
      for (let index = 0; index < payloads.length; index += 1) {
        if (index > 0 && delays[index - 1]) {
          await new Promise(resolve => setTimeout(resolve, delays[index - 1]))
        }
        socket.write(payloads[index])
      }
    })
  })

const connect = async (
  tab = source_tab_id,
  sid = session_id,
  password = 'secret',
  timeout = 15000,
) => {
  const connected = waitFor('ssh:connected', p => p.tab_id === tab, timeout)
  const error = waitFor('ssh:error', p => p.tab_id === tab, timeout)
  socket.emit('ssh:connect', {
    session_id: sid,
    tab_id: tab,
    host: '127.0.0.1',
    port,
    username: 'tester',
    password,
    cols: 80,
    rows: 24,
  })
  return Promise.race([
    connected.then(payload => ({ ok: true, payload })),
    error.then(payload => ({ ok: false, payload })),
  ])
}

const openSftp = async (tab = tab_id, source = source_tab_id, sid = session_id, path = '.') => {
  const opened = waitFor('sftp:open:result', p => p.tab_id === tab)
  socket.emit('sftp:open', { session_id: sid, tab_id: tab, source_tab_id: source, path })
  return opened
}

const disconnect = (tab = source_tab_id, sid = session_id) => {
  socket.emit('ssh:disconnect', { session_id: sid, tab_id: tab })
}

const initUpload = async (sid, tab, dir, filename, size) => {
  const result = await request(`/_upload/init?session_id=${sid}&tab_id=${tab}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename, size, dir }),
  })
  assert(result.response.ok, `upload init failed: ${result.response.status} ${result.text}`)
  return result.json.upload_id
}

const putUpload = (sid, tab, id, offset, body) =>
  request(`/_upload/${id}?session_id=${sid}&tab_id=${tab}&offset=${offset}`, {
    method: 'PUT',
    body,
  })

const completeUpload = (sid, tab, id) =>
  request(`/_upload/${id}/complete?session_id=${sid}&tab_id=${tab}`, { method: 'POST' })

const main = async () => {
  await new Promise((resolve, reject) => {
    socket.once('connect', resolve)
    socket.once('connect_error', reject)
  })

  if (mode === 'session') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    socket.emit('ssh:input', { session_id, tab_id: source_tab_id, data: [] })
    socket.emit('terminal:resize', { session_id, tab_id: source_tab_id, cols: 90, rows: 30 })
    socket.emit('ssh:interrupt', { session_id, tab_id: source_tab_id })
    const firstOpen = await openSftp()
    assert(firstOpen.ok, `sftp open failed: ${JSON.stringify(firstOpen)}`)
    const dir = firstOpen.path.replace(/\/$/, '')
    const streaming = await fetch(`${url}/sftp/bulk-download`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ session_id, tab_id, paths: [dir + '/large.bin'] }),
    })
    await new Promise(resolve => setTimeout(resolve, 100))
    const replaced = await openSftp()
    if (streaming.body) await streaming.body.cancel()
    assert(replaced.ok, 'sftp replace failed')
    const cloned = waitFor('ssh:connected', p => p.tab_id === 'edge-clone')
    socket.emit('ssh:clone', {
      session_id,
      source_tab_id,
      new_tab_id: 'edge-clone',
      cols: 80,
      rows: 24,
    })
    assert((await cloned).ok !== false, 'clone failed')
    const cloneSftp = await openSftp('edge-clone-sftp', 'edge-clone')
    assert(cloneSftp.ok, 'clone sftp open failed')
    const closed = waitFor('ssh:closed', p => p.tab_id === source_tab_id)
    disconnect()
    await closed
    const cloneList = await openSftp('edge-clone-sftp', 'edge-clone')
    assert(cloneList.ok, 'clone sftp tab was closed with the source')
    disconnect('edge-clone')
    console.log('edge session ok')
  } else if (mode === 'bulk' || mode === 'bulk-limit') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, `open failed: ${JSON.stringify(open)}`)
    const dir = open.path.replace(/\/$/, '')
    const bulk = await fetch(`${url}/sftp/bulk-download`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ session_id, tab_id, paths: [dir, dir + '/sub', dir + '/many', dir + '/hello.txt', dir + '/hello.txt'] }),
    })
    if (mode === 'bulk-limit') {
      assert(bulk.status === 413, `expected archive limit, got ${bulk.status}`)
      const fileOnly = await fetch(`${url}/sftp/bulk-download`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ session_id, tab_id, paths: [dir + '/large.bin'] }),
      })
      assert(fileOnly.status === 413, `expected file archive limit, got ${fileOnly.status}`)
    } else {
      assert(bulk.status === 200, `bulk status ${bulk.status}`)
      const body = bulk.body
      if (body) {
        const reader = body.getReader()
        await reader.read()
        await reader.cancel()
      }
      const aborted = await fetch(`${url}/sftp/bulk-download`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ session_id, tab_id, paths: [dir + '/large.bin'] }),
      })
      if (aborted.body) {
        await aborted.body.cancel()
      }
      await new Promise(resolve => setTimeout(resolve, 300))
      console.log('edge bulk ok')
    }
    disconnect()
  } else if (mode === 'upload') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    const missingParams = await fetch(`${url}/_upload/not-an-id`)
    assert(missingParams.status === 404, `missing params status ${missingParams.status}`)
    const id = await initUpload(session_id, tab_id, dir, 'slow.bin', 4)
    const put = await putUpload(session_id, tab_id, id, 0, Buffer.from('slow'))
    assert(put.response.ok, `put failed ${put.text}`)
    const completing = completeUpload(session_id, tab_id, id)
    const competing = completeUpload(session_id, tab_id, id)
    await new Promise(resolve => setTimeout(resolve, 150))
    const closing = await request(`/_upload/${id}?session_id=${session_id}&tab_id=${tab_id}`)
    assert(closing.response.ok, `status while completing failed: ${closing.response.status}`)
    const latePut = await putUpload(session_id, tab_id, id, 0, Buffer.from('s'))
    assert(latePut.response.status === 409, `expected late put conflict, got ${latePut.response.status}`)
    const [complete, other] = await Promise.all([completing, competing])
    assert(complete.response.ok, `complete failed ${complete.text}`)
    assert(other.response.status === 409, `expected competing complete conflict, got ${other.response.status}`)
    disconnect()
    console.log('edge upload ok')
  } else if (mode === 'upload-params') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    const id = await initUpload(session_id, tab_id, dir, 'params.bin', 4)
    const noParams = await fetch(`${url}/_upload/${id}`)
    assert(noParams.status === 404, `expected missing params 404, got ${noParams.status}`)
    const halfParams = await fetch(`${url}/_upload/${id}?session_id=${session_id}`)
    assert(halfParams.status === 404, `expected half params 404, got ${halfParams.status}`)
    const cancelled = await request(`/_upload/${id}?session_id=${session_id}&tab_id=${tab_id}`, {
      method: 'DELETE',
    })
    assert(cancelled.response.ok, `cancel failed ${cancelled.text}`)
    disconnect()
    console.log('edge upload params ok')
  } else if (mode === 'upload-fsync' || mode === 'upload-posix' || mode === 'upload-posix-fail') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    const id = await initUpload(session_id, tab_id, dir, 'sync.bin', 4)
    const put = await putUpload(session_id, tab_id, id, 0, Buffer.from('sync'))
    assert(put.response.ok, `put failed ${put.text}`)
    const complete = await completeUpload(session_id, tab_id, id)
    if (mode === 'upload-fsync') {
      assert(complete.response.status === 502, `expected fsync failure, got ${complete.response.status}`)
    } else {
      assert(complete.response.ok, `expected posix rename success, got ${complete.text}`)
    }
    disconnect()
    console.log(`edge ${mode} ok`)
  } else if (mode === 'upload-staging' || mode === 'upload-first-staging') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    const filename = mode === 'upload-staging' ? 'hello.txt' : 'staging.bin'
    const id = await initUpload(session_id, tab_id, dir, filename, 4)
    const put = await putUpload(session_id, tab_id, id, 0, Buffer.from('stag'))
    assert(put.response.ok, `put failed ${put.text}`)
    const complete = await completeUpload(session_id, tab_id, id)
    if (mode === 'upload-staging') {
      assert(complete.response.status === 502, `expected staging rename failure, got ${complete.response.status}`)
    } else {
      assert(complete.response.ok, `expected first rename retry success, got ${complete.text}`)
    }
    disconnect()
    console.log(`edge ${mode} ok`)
  } else if (mode === 'upload-body-error' || mode === 'upload-slow-body') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    const bodySize = mode === 'upload-body-error' ? 10 : 4
    const id = await initUpload(session_id, tab_id, dir, 'body-' + mode + '.bin', bodySize)
    if (mode === 'upload-body-error') {
      const response = await rawRequest(
        `/_upload/${id}?session_id=${session_id}&tab_id=${tab_id}&offset=0`,
        ['5\r\nabcde\r\nZZ\r\n'],
      )
      assert(/ 400 /.test(response), `expected body error 400, got ${response.split('\r\n')[0]}`)
    } else {
      const seeded = await putUpload(session_id, tab_id, id, 0, Buffer.from('seed'))
      assert(seeded.response.ok, `seed put failed ${seeded.text}`)
      const pending = rawRequest(
        `/_upload/${id}?session_id=${session_id}&tab_id=${tab_id}&offset=0`,
        ['', '1\r\nx\r\n0\r\n\r\n'],
        [400],
      )
      await new Promise(resolve => setTimeout(resolve, 100))
      const completing = completeUpload(session_id, tab_id, id)
      await new Promise(resolve => setTimeout(resolve, 200))
      const response = await pending
      assert(/ 409 /.test(response), `expected closing conflict, got ${response.split('\r\n')[0]}`)
      await completing
    }
    disconnect()
    console.log(`edge ${mode} ok`)
  } else if (mode === 'upload-write') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    const payload = Buffer.alloc(1024 * 1024, 7)
    const id = await initUpload(session_id, tab_id, dir, 'write.bin', payload.length)
    const put = await putUpload(session_id, tab_id, id, 0, payload)
    assert(put.response.status === 502, `expected write failure, got ${put.response.status}`)
    disconnect()
    console.log('edge upload write ok')
  } else if (mode === 'upload-sweep') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    const id = await initUpload(session_id, tab_id, dir, 'sweep.bin', 4)
    await new Promise(resolve => setTimeout(resolve, 2500))
    const status = await request(`/_upload/${id}?session_id=${session_id}&tab_id=${tab_id}`)
    assert(status.response.status === 404, `expected swept upload, got ${status.response.status}`)
    disconnect()
    console.log('edge upload sweep ok')
  } else if (mode === 'listing-no-size') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, `open failed: ${JSON.stringify(open)}`)
    assert(
      open.entries.some(entry => entry.name === 'link.txt' && entry.type === 'symlink'),
      'symlink entry missing',
    )
    disconnect()
    console.log('edge listing no-size ok')
  } else if (mode === 'sftp-reopen') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const first = await openSftp()
    assert(first.ok, `open failed: ${JSON.stringify(first)}`)
    const second = await openSftp()
    assert(second.ok, `reopen failed: ${JSON.stringify(second)}`)
    disconnect()
    console.log('edge sftp reopen ok')
  } else if (mode === 'invalid-events') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const long = 'x'.repeat(300)
    socket.emit('ssh:connect', {
      session_id,
      tab_id: 'edge-extra',
      host: '127.0.0.1',
      username: '',
      password: 'x',
      port: 22,
    })
    socket.emit('ssh:connect', {
      session_id,
      tab_id: 'edge-extra',
      host: '127.0.0.1',
      username: long,
      password: 'x',
      port: 22,
    })
    socket.emit('ssh:connect', {
      session_id,
      tab_id: 'edge-extra',
      host: '127.0.0.1',
      username: 'u',
      password: 'x'.repeat(5000),
      port: 22,
    })
    socket.emit('sftp:open', { session_id, tab_id: 'bad!', source_tab_id })
    socket.emit('sftp:open', { session_id, tab_id, source_tab_id: 'bad!' })
    socket.emit('sftp:mkdirs', {
      session_id,
      tab_id: 'bad!',
      request_id: 'req',
      paths: ['/x'],
    })
    socket.emit('sftp:mkdirs', {
      session_id,
      tab_id,
      request_id: 'bad!',
      paths: ['/x'],
    })
    socket.emit('sftp:close', { session_id, tab_id: 'bad!' })
    socket.emit('sftp:list', { session_id, tab_id: 'bad!', path: '.' })
    await new Promise(resolve => setTimeout(resolve, 300))
    disconnect()
    console.log('edge invalid events ok')
  } else if (mode === 'delete-dir') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, `open failed: ${JSON.stringify(open)}`)
    const dir = open.path.replace(/\/$/, '')
    const deleted = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
    socket.emit('sftp:delete', { session_id, tab_id, paths: [dir + '/sub'] })
    const value = await deleted
    assert(value.ok === false, 'non-empty delete should fail')
    disconnect()
    console.log('edge delete dir ok')
  } else if (mode === 'stall' || mode === 'drop-data') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const interrupter = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })
    await new Promise((resolve, reject) => {
      interrupter.once('connect', resolve)
      interrupter.once('connect_error', reject)
    })
    if (mode === 'stall') {
      const big = 'a'.repeat(8 * 1024 * 1024)
      socket.emit('ssh:input', { session_id, tab_id: source_tab_id, data: big })
      await new Promise(resolve => setTimeout(resolve, 100))
    } else {
      socket.emit('ssh:input', { session_id, tab_id: source_tab_id, data: 'drop' })
      await new Promise(resolve => setTimeout(resolve, 50))
      socket.emit('ssh:input', {
        session_id,
        tab_id: source_tab_id,
        data: 'b'.repeat(1024 * 1024),
      })
    }
    for (let index = 0; index < 12; index += 1) {
      interrupter.emit('ssh:interrupt', { session_id, tab_id: source_tab_id })
    }
    if (mode === 'stall') {
      const closer = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })
      await new Promise((resolve, reject) => {
        closer.once('connect', resolve)
        closer.once('connect_error', reject)
      })
      await new Promise(resolve => setTimeout(resolve, 400))
      closer.emit('ssh:disconnect', { session_id, tab_id: source_tab_id })
      await new Promise(resolve => setTimeout(resolve, 1200))
      closer.close()
    } else {
      await new Promise(resolve => setTimeout(resolve, 1500))
    }
    interrupter.close()
    console.log(`edge ${mode} ok`)
  } else if (mode === 'id-cert-ok') {
    const result = await connect(source_tab_id, session_id, '')
    assert(result.ok, `expected certificate auth success, got ${JSON.stringify(result)}`)
    disconnect()
    console.log('edge id-cert-ok ok')
  } else if (mode === 'clone-capacity') {
    const first = await connect('clone-one', 'clone-a')
    assert(first.ok, `first connect failed: ${JSON.stringify(first)}`)
    const pending = connect('clone-pending', 'clone-b')
    await new Promise(resolve => setTimeout(resolve, 250))
    const cloneError = waitFor('ssh:error', p => p.tab_id === 'clone-new')
    socket.emit('ssh:clone', {
      session_id: 'clone-a',
      source_tab_id: 'clone-one',
      new_tab_id: 'clone-new',
    })
    const clone = await cloneError
    assert(clone.code === 'capacity_reached', `expected clone capacity, got ${JSON.stringify(clone)}`)
    await pending
    disconnect('clone-one', 'clone-a')
    disconnect('clone-pending', 'clone-b')
    console.log('edge clone capacity ok')
  } else if (mode === 'upload-cancel-race') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const open = await openSftp()
    assert(open.ok, 'open failed')
    const dir = open.path.replace(/\/$/, '')
    let conflicts = 0
    for (let index = 0; index < 5; index += 1) {
      const id = await initUpload(session_id, tab_id, dir, `cancel-${index}.bin`, 4)
      const put = await putUpload(session_id, tab_id, id, 0, Buffer.from('race'))
      assert(put.response.ok, `put failed ${put.text}`)
      const completing = completeUpload(session_id, tab_id, id)
      const cancelling = request(`/_upload/${id}?session_id=${session_id}&tab_id=${tab_id}`, {
        method: 'DELETE',
      })
      const [complete] = await Promise.all([completing, cancelling])
      if (complete.response.status === 409) conflicts += 1
    }
    console.log(`edge upload cancel race ok (${conflicts} conflicts)`)
    disconnect()
  } else if (mode === 'connect-race') {
    const firstConnected = waitFor('ssh:connected', p => p.tab_id === 'race-one')
    socket.emit('ssh:connect', {
      session_id: 'race-a',
      tab_id: 'race-one',
      host: '127.0.0.1',
      port,
      username: 'tester',
      password: 'secret',
      cols: 80,
      rows: 24,
    })
    await new Promise(resolve => setTimeout(resolve, 150))
    const duplicateError = waitFor(
      'ssh:error',
      p => p.tab_id === 'race-one' && p.code === 'connect_in_progress',
    )
    socket.emit('ssh:connect', {
      session_id: 'race-a',
      tab_id: 'race-one',
      host: '127.0.0.1',
      port,
      username: 'tester',
      password: 'secret',
      cols: 80,
      rows: 24,
    })
    await duplicateError
    await firstConnected
    const secondResult = await connect('race-two', 'race-b')
    assert(secondResult.ok, `second connect failed: ${JSON.stringify(secondResult)}`)
    const third = await connect('race-three', 'race-c')
    assert(!third.ok && third.payload.code === 'capacity_reached', `expected capacity, got ${JSON.stringify(third)}`)
    disconnect('race-one', 'race-a')
    disconnect('race-two', 'race-b')
    console.log('edge connect race ok')
  } else if (mode === 'limits-per-sid' || mode === 'limits-clone') {
    const first = await connect('limit-one', 'limit-a')
    assert(first.ok, `first connect failed: ${JSON.stringify(first)}`)
    if (mode === 'limits-per-sid') {
      const second = await connect('limit-two', 'limit-b')
      assert(
        !second.ok && second.payload.code === 'session_limit',
        `expected per-sid limit, got ${JSON.stringify(second)}`,
      )
    } else {
      const second = await connect('limit-two', 'limit-b')
      assert(
        !second.ok && second.payload.code === 'capacity_reached',
        `expected active capacity, got ${JSON.stringify(second)}`,
      )
    }
    const cloneError = waitFor('ssh:error', p => p.tab_id === 'limit-clone')
    socket.emit('ssh:clone', {
      session_id: 'limit-a',
      source_tab_id: 'limit-one',
      new_tab_id: 'limit-clone',
    })
    const clone = await cloneError
    const expected = mode === 'limits-per-sid' ? 'session_limit' : 'capacity_reached'
    assert(clone.code === expected, `expected ${expected}, got ${JSON.stringify(clone)}`)
    disconnect('limit-one', 'limit-a')
    console.log(`edge ${mode} ok`)
  } else if (mode === 'auth-error' || mode === 'auth-timeout') {
    const result = await connect(
      source_tab_id,
      session_id,
      extra === 'password' ? 'secret' : '',
      60000,
    )
    assert(!result.ok, `expected auth failure, got ${JSON.stringify(result)}`)
    console.log(`edge ${mode} code=${result.payload.code}`)
    console.log(`edge ${mode} ok`)
  } else if (mode === 'silent') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const restored = waitFor('session:restored', p => p.tab_id === source_tab_id)
    socket.emit('session:register', {
      session_id,
      tab_id: source_tab_id,
      resume: { stream: 'other-stream', offset: 0 },
    })
    assert((await restored).status === 'active', 'reset restore should be active')
    disconnect()
    console.log('edge silent ok')
  } else if (mode === 'probe-fail' || mode === 'probe-big' || mode === 'tmux-off') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    disconnect()
    console.log(`edge ${mode} ok`)
  } else if (mode === 'kex-drop') {
    const result = await connect()
    assert(!result.ok, `expected transport failure, got ${JSON.stringify(result)}`)
    assert(
      result.payload.code !== 'host_key_mismatch',
      `expected a generic transport failure, got ${JSON.stringify(result)}`,
    )
    console.log(`edge kex drop ok (${result.payload.code})`)
  } else if (mode === 'agent-cert' || mode === 'id-cert' || mode === 'bad-agent') {
    const result = await connect(source_tab_id, session_id, '')
    assert(!result.ok && result.payload.code === 'auth_failed', `expected auth failure, got ${JSON.stringify(result)}`)
    console.log(`edge ${mode} ok`)
  } else if (mode === 'maintenance') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    const closed = waitFor('ssh:closed', p => p.tab_id === source_tab_id, 20000)
    await closed
    console.log('edge maintenance ok')
  } else if (mode === 'sessions-dir' || mode === 'known-hosts-dir') {
    const result = await connect()
    if (mode === 'sessions-dir') {
      assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
      disconnect()
    } else {
      assert(!result.ok && result.payload.code === 'host_key_mismatch', `expected host key error, got ${JSON.stringify(result)}`)
    }
    console.log(`edge ${mode} ok`)
  } else {
    throw new Error(`unknown mode ${mode}`)
  }

  await new Promise(resolve => setTimeout(resolve, 150))
  socket.close()
  setTimeout(() => process.exit(0), 100)
}

main().catch(error => {
  console.error(error)
  socket.close()
  setTimeout(() => process.exit(1), 100)
})
