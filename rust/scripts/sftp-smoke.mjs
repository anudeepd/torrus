// End-to-end SFTP smoke test against examples/mock_ssh.rs with a local root.
//   node rust/scripts/sftp-smoke.mjs http://127.0.0.1:18080 12223
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'
import { writeFileSync } from 'node:fs'

const [url = 'http://127.0.0.1:18080', portArg = '12223'] = process.argv.slice(2)
const port = Number(portArg)
const session_id = 'sftpsession'
const tab_id = 'sftptab'
const source_tab_id = 'sftpsource'
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })

const waitFor = (event, predicate = () => true, timeout = 10000) =>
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

const main = async () => {
  await new Promise((resolve, reject) => {
    socket.once('connect', resolve)
    socket.once('connect_error', reject)
  })
  socket.emit('session:register', { session_id, tab_id: source_tab_id })
  socket.emit('ssh:connect', {
    session_id,
    tab_id: source_tab_id,
    host: '127.0.0.1',
    port,
    username: 'tester',
    password: 'secret',
    cols: 80,
    rows: 24,
  })
  await waitFor('ssh:connected', p => p.tab_id === source_tab_id)

  const open = waitFor('sftp:open:result', p => p.tab_id === tab_id)
  socket.emit('sftp:open', { session_id, tab_id, source_tab_id, path: '.' })
  const listing = await open
  assert(listing.ok === true, `open failed: ${JSON.stringify(listing)}`)
  assert(listing.entries.some(entry => entry.name === 'hello.txt' && entry.type === 'file'), 'hello.txt missing')
  assert(listing.entries.some(entry => entry.name === 'sub' && entry.type === 'directory'), 'sub missing')
  console.log('sftp open/listing ok:', listing.entries.length, 'entries')

  const dir = listing.path.replace(/\/$/, '')
  const suffix = Date.now()
  const sub = waitFor('sftp:list:result', p => p.tab_id === tab_id)
  socket.emit('sftp:list', { session_id, tab_id, path: dir + '/sub' })
  const subListing = await sub
  assert(subListing.ok === true && subListing.entries.some(e => e.name === 'nested.txt'), 'nested.txt missing')
  console.log('sftp list ok')

  const inline = waitFor('sftp:download:result', p => p.tab_id === tab_id)
  socket.emit('sftp:download', { session_id, tab_id, path: dir + '/hello.txt' })
  const download = await inline
  assert(download.ok === true && Buffer.from(download.data, 'base64').toString() === 'hello sftp\n', 'inline download mismatch')
  console.log('sftp inline download ok')

  const streamed = await fetch(
    `${url}/sftp/download?session_id=${session_id}&tab_id=${tab_id}&path=${encodeURIComponent(dir + '/hello.txt')}`,
  )
  assert(streamed.status === 200, `stream status ${streamed.status}`)
  assert((await streamed.text()) === 'hello sftp\n', 'stream content mismatch')
  console.log('sftp HTTP download ok')

  const mkdir = waitFor('sftp:mkdir:result', p => p.tab_id === tab_id)
  socket.emit('sftp:mkdir', { session_id, tab_id, path: dir + '/created-' + suffix })
  assert((await mkdir).ok === true, 'mkdir failed')
  const mkdirs = waitFor('sftp:mkdirs:result', p => p.tab_id === tab_id)
  socket.emit('sftp:mkdirs', {
    session_id,
    tab_id,
    request_id: 'reqmkdirs',
    paths: [dir + '/tree-' + suffix + '/a', dir + '/tree-' + suffix + '/a/b'],
  })
  const mkdirsResult = await mkdirs
  assert(mkdirsResult.ok === true && mkdirsResult.created.length >= 2, `mkdirs failed ${JSON.stringify(mkdirsResult)}`)
  console.log('sftp mkdir/mkdirs ok')

  const renamed = waitFor('sftp:rename:result', p => p.tab_id === tab_id)
  socket.emit('sftp:rename', { session_id, tab_id, old_path: dir + '/hello.txt', new_path: dir + '/renamed-' + suffix + '.txt' })
  const renameResult = await renamed
  assert(renameResult.ok === true, `rename failed ${JSON.stringify(renameResult)}`)
  console.log('sftp rename ok')

  const chmod = waitFor('sftp:chmod:result', p => p.tab_id === tab_id)
  socket.emit('sftp:chmod', { session_id, tab_id, path: dir + '/renamed-' + suffix + '.txt', mode: 0o640 })
  assert((await chmod).ok === true, 'chmod failed')
  const chown = waitFor('sftp:chown:result', p => p.tab_id === tab_id)
  socket.emit('sftp:chown', { session_id, tab_id, path: dir + '/renamed-' + suffix + '.txt', uid: 501, gid: 20 })
  assert((await chown).ok === true, 'chown failed')
  console.log('sftp chmod/chown ok')

  // Upload a 300 KiB body through the real chunked protocol.
  const payload = Buffer.alloc(300 * 1024)
  for (let index = 0; index < payload.length; index += 1) payload[index] = index % 251
  const init = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'uploaded-' + suffix + '.bin', size: payload.length, dir }),
  })
  assert(init.response.ok, `upload init failed ${init.response.status} ${init.text}`)
  const uploadId = init.json.upload_id
  const put = await request(`/_upload/${uploadId}?session_id=${session_id}&tab_id=${tab_id}&offset=0`, {
    method: 'PUT',
    body: payload,
  })
  assert(put.response.ok, `upload put failed ${put.response.status} ${put.text}`)
  const complete = await request(`/_upload/${uploadId}/complete?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
  })
  assert(complete.response.ok, `upload complete failed ${complete.response.status} ${complete.text}`)
  console.log('upload engine ok')

  const uploaded = await fetch(
    `${url}/sftp/download?session_id=${session_id}&tab_id=${tab_id}&path=${encodeURIComponent(dir + '/uploaded-' + suffix + '.bin')}`,
  )
  const uploadedBytes = Buffer.from(await uploaded.arrayBuffer())
  assert(uploadedBytes.length === payload.length && uploadedBytes.equals(payload), 'uploaded content mismatch')
  console.log('uploaded content verified')

  // Resume semantics: a partial upload is not publishable until every byte
  // range is present, and a duplicate window is harmless.
  const resumedPayload = Buffer.alloc(200 * 1024)
  for (let index = 0; index < resumedPayload.length; index += 1) resumedPayload[index] = (index * 7) % 251
  const resumedInit = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'resumed-' + suffix + '.bin', size: resumedPayload.length, dir }),
  })
  assert(resumedInit.response.ok, `resume init failed ${resumedInit.text}`)
  const resumedId = resumedInit.json.upload_id
  const half = resumedPayload.length / 2
  const firstHalf = await request(`/_upload/${resumedId}?session_id=${session_id}&tab_id=${tab_id}&offset=0`, {
    method: 'PUT',
    body: resumedPayload.subarray(0, half),
  })
  assert(firstHalf.response.ok, `first half failed ${firstHalf.text}`)
  const incomplete = await request(`/_upload/${resumedId}/complete?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
  })
  assert(incomplete.response.status === 400, `expected incomplete upload to be refused, got ${incomplete.response.status}`)
  const secondHalf = await request(
    `/_upload/${resumedId}?session_id=${session_id}&tab_id=${tab_id}&offset=${half}`,
    { method: 'PUT', body: resumedPayload.subarray(half) },
  )
  assert(secondHalf.response.ok, `second half failed ${secondHalf.text}`)
  const duplicate = await request(`/_upload/${resumedId}?session_id=${session_id}&tab_id=${tab_id}&offset=0`, {
    method: 'PUT',
    body: resumedPayload.subarray(0, 4096),
  })
  assert(duplicate.response.ok, `duplicate window failed ${duplicate.text}`)
  const resumedComplete = await request(`/_upload/${resumedId}/complete?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
  })
  assert(resumedComplete.response.ok, `resume complete failed ${resumedComplete.text}`)
  const resumedDownload = await fetch(
    `${url}/sftp/download?session_id=${session_id}&tab_id=${tab_id}&path=${encodeURIComponent(dir + '/resumed-' + suffix + '.bin')}`,
  )
  assert(
    Buffer.from(await resumedDownload.arrayBuffer()).equals(resumedPayload),
    'resumed upload content mismatch',
  )
  console.log('upload resume/duplicate ok')

  const bulk = await fetch(`${url}/sftp/bulk-download`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ session_id, tab_id, paths: [dir + '/sub', dir + '/uploaded-' + suffix + '.bin'] }),
  })
  assert(bulk.status === 200, `bulk status ${bulk.status}`)
  const zip = Buffer.from(await bulk.arrayBuffer())
  assert(zip.subarray(0, 2).toString() === 'PK', 'bulk response is not a zip')
  writeFileSync('/private/var/folders/0y/f4bq0sk94ql77w21gshzvtqw0000gn/T/opencode/torrus-bulk.zip', zip)
  console.log('bulk zip ok:', zip.length, 'bytes')

  const deleted = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
  socket.emit('sftp:delete', { session_id, tab_id, paths: [dir + '/renamed-' + suffix + '.txt'] })
  const deleteResult = await deleted
  assert(deleteResult.ok === true, `delete failed ${JSON.stringify(deleteResult)}`)
  console.log('sftp delete ok')

  socket.emit('sftp:close', { session_id, tab_id })
  socket.emit('ssh:disconnect', { session_id, tab_id: source_tab_id })
  socket.close()
  setTimeout(() => process.exit(0), 100)
  console.log('sftp smoke ok')
}

main().catch(err => {
  console.error(err)
  socket.close()
  setTimeout(() => process.exit(1), 100)
})
