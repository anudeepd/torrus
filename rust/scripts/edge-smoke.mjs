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

const connect = async (tab = source_tab_id, sid = session_id, password = 'secret') => {
  const connected = waitFor('ssh:connected', p => p.tab_id === tab)
  const error = waitFor('ssh:error', p => p.tab_id === tab)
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
    const replaced = await openSftp()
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
    const closed = waitFor('ssh:closed', p => p.tab_id === source_tab_id)
    disconnect()
    await closed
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
      body: JSON.stringify({ session_id, tab_id, paths: [dir, dir + '/sub', dir + '/many'] }),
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
    await new Promise(resolve => setTimeout(resolve, 150))
    const closing = await request(`/_upload/${id}?session_id=${session_id}&tab_id=${tab_id}`)
    assert(closing.response.ok, `status while completing failed: ${closing.response.status}`)
    const latePut = await putUpload(session_id, tab_id, id, 0, Buffer.from('s'))
    assert(latePut.response.status === 409, `expected late put conflict, got ${latePut.response.status}`)
    const complete = await completing
    assert(complete.response.ok, `complete failed ${complete.text}`)
    disconnect()
    console.log('edge upload ok')
  } else if (mode === 'upload-fsync' || mode === 'upload-posix') {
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
    const result = await connect(source_tab_id, session_id, extra === 'password' ? 'secret' : '')
    assert(!result.ok, `expected auth failure, got ${JSON.stringify(result)}`)
    console.log(`edge ${mode} ok`)
  } else if (mode === 'probe-fail' || mode === 'probe-big' || mode === 'tmux-off') {
    const result = await connect()
    assert(result.ok, `connect failed: ${JSON.stringify(result)}`)
    disconnect()
    console.log(`edge ${mode} ok`)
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
}

main().catch(error => {
  console.error(error)
  socket.close()
  setTimeout(() => process.exit(1), 100)
})
