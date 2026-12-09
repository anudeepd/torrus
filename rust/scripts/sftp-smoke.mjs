// End-to-end SFTP smoke test against examples/mock_ssh.rs with a local root.
//   node rust/scripts/sftp-smoke.mjs http://127.0.0.1:18080 12223
import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'
import { writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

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
  const reconnected = waitFor('ssh:connected', p => p.tab_id === source_tab_id)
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
  await reconnected

  const restored = waitFor('session:restored', p => p.tab_id === source_tab_id)
  socket.emit('session:register', {
    session_id,
    tab_id: source_tab_id,
    resume: { stream: 'resume-stream', offset: 0 },
  })
  await restored
  console.log('session resume registration ok')

  const cloneTab = 'sftpclone'
  const cloned = waitFor('ssh:connected', p => p.tab_id === cloneTab)
  socket.emit('ssh:clone', { session_id, source_tab_id, new_tab_id: cloneTab, cols: 100, rows: 30 })
  await cloned
  socket.emit('ssh:input', { session_id, tab_id: cloneTab, data: [104, 105] })
  socket.emit('terminal:resize', { session_id, tab_id: cloneTab, cols: 120, rows: 40 })
  socket.emit('ssh:interrupt', { session_id, tab_id: cloneTab })
  const clonedAgain = waitFor('ssh:connected', p => p.tab_id === cloneTab)
  socket.emit('ssh:clone', { session_id, source_tab_id, new_tab_id: cloneTab, cols: 100, rows: 30 })
  await clonedAgain
  socket.emit('ssh:disconnect', { session_id, tab_id: cloneTab })
  console.log('ssh clone ok')

  const open = waitFor('sftp:open:result', p => p.tab_id === tab_id)
  socket.emit('sftp:open', { session_id, tab_id, source_tab_id, path: '.' })
  const listing = await open
  assert(listing.ok === true, `open failed: ${JSON.stringify(listing)}`)
  assert(listing.entries.some(entry => entry.name === 'hello.txt' && entry.type === 'file'), 'hello.txt missing')
  assert(listing.entries.some(entry => entry.name === 'sub' && entry.type === 'directory'), 'sub missing')
  assert(listing.entries.some(entry => entry.name === 'link.txt' && entry.type === 'symlink'), 'symlink file missing')
  assert(listing.entries.some(entry => entry.name === 'linkdir' && entry.type === 'directory'), 'symlink dir missing')
  assert(!listing.entries.some(entry => entry.name.includes('upload-part')), 'staging file leaked into listing')
  console.log('sftp open/listing ok:', listing.entries.length, 'entries')

  const fallbackTab = 'sftpfallback'
  const fallbackOpen = waitFor('sftp:open:result', p => p.tab_id === fallbackTab)
  socket.emit('sftp:open', {
    session_id,
    tab_id: fallbackTab,
    source_tab_id,
    path: '/missing-open-' + Date.now(),
  })
  const fallbackListing = await fallbackOpen
  assert(fallbackListing.ok === true, `fallback open failed: ${JSON.stringify(fallbackListing)}`)
  socket.emit('sftp:close', { session_id, tab_id: fallbackTab })
  console.log('sftp open fallback ok')

  const accounts = waitFor('sftp:accounts:result', p => p.tab_id === tab_id)
  socket.emit('sftp:accounts', { session_id, tab_id })
  const accountsResult = await accounts
  assert(accountsResult.ok === true, `accounts failed: ${JSON.stringify(accountsResult)}`)
  console.log('sftp accounts ok')

  const dir = listing.path.replace(/\/$/, '')
  const suffix = Date.now()
  const sub = waitFor('sftp:list:result', p => p.tab_id === tab_id)
  socket.emit('sftp:list', { session_id, tab_id, path: dir + '/sub' })
  const subListing = await sub
  assert(subListing.ok === true && subListing.entries.some(e => e.name === 'nested.txt'), 'nested.txt missing')
  console.log('sftp list ok')

  const missingList = waitFor('sftp:list:result', p => p.tab_id === tab_id)
  socket.emit('sftp:list', { session_id, tab_id, path: dir + '/missing-' + suffix })
  assert((await missingList).ok === false, 'missing list should fail')
  console.log('sftp list error ok')

  const inline = waitFor('sftp:download:result', p => p.tab_id === tab_id)
  socket.emit('sftp:download', { session_id, tab_id, path: dir + '/hello.txt' })
  const download = await inline
  assert(download.ok === true && Buffer.from(download.data, 'base64').toString() === 'hello sftp\n', 'inline download mismatch')
  console.log('sftp inline download ok')

  const emptyDownload = waitFor('sftp:error', p => p.tab_id === tab_id)
  socket.emit('sftp:download', { session_id, tab_id, path: '' })
  assert((await emptyDownload).code === 'INVALID_REQUEST', 'empty download should fail')
  const directoryDownload = waitFor('sftp:error', p => p.tab_id === tab_id)
  socket.emit('sftp:download', { session_id, tab_id, path: dir + '/sub' })
  assert((await directoryDownload).code, 'directory download should fail')
  const largeDownload = waitFor('sftp:error', p => p.tab_id === tab_id)
  socket.emit('sftp:download', { session_id, tab_id, path: dir + '/large.bin' })
  assert((await largeDownload).code === 'TRANSFER_TOO_LARGE', 'large download should fail')
  const directoryHttp = await fetch(
    `${url}/sftp/download?session_id=${session_id}&tab_id=${tab_id}&path=${encodeURIComponent(dir + '/sub')}`,
  )
  assert(directoryHttp.status === 502, `directory HTTP download status ${directoryHttp.status}`)
  const missingHttp = await fetch(
    `${url}/sftp/download?session_id=${session_id}&tab_id=${tab_id}&path=${encodeURIComponent(dir + '/missing-http-' + suffix)}`,
  )
  assert(missingHttp.status === 404, `missing HTTP download status ${missingHttp.status}`)
  console.log('sftp download error ok')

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

  const badChmod = waitFor('sftp:chmod:result', p => p.tab_id === tab_id)
  socket.emit('sftp:chmod', { session_id, tab_id, path: dir + '/renamed-' + suffix + '.txt', mode: 0o10000 })
  assert((await badChmod).ok === false, 'invalid chmod should fail')
  const badChown = waitFor('sftp:chown:result', p => p.tab_id === tab_id)
  socket.emit('sftp:chown', { session_id, tab_id, path: dir + '/renamed-' + suffix + '.txt', uid: 'bad', gid: 1 })
  assert((await badChown).ok === false, 'invalid chown should fail')
  const badMkdir = waitFor('sftp:error', p => p.tab_id === tab_id)
  socket.emit('sftp:mkdir', { session_id, tab_id, path: dir + '/missing-parent-' + suffix + '/child' })
  assert((await badMkdir).code, 'empty mkdir should fail')
  const badMkdirs = waitFor('sftp:mkdirs:result', p => p.tab_id === tab_id)
  socket.emit('sftp:mkdirs', { session_id, tab_id, request_id: 'bad-mkdirs', paths: [] })
  assert((await badMkdirs).ok === false, 'empty mkdirs should fail')
  const badRename = waitFor('sftp:error', p => p.tab_id === tab_id)
  socket.emit('sftp:rename', { session_id, tab_id, old_path: dir + '/missing-rename-' + suffix, new_path: dir + '/renamed-target-' + suffix })
  assert((await badRename).code, 'empty rename should fail')
  const badDelete = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
  socket.emit('sftp:delete', { session_id, tab_id, paths: [dir + '/missing-delete-' + suffix] })
  assert((await badDelete).ok === false, 'missing delete should fail')
  const nonEmptyDelete = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
  socket.emit('sftp:delete', { session_id, tab_id, paths: [dir + '/sub'] })
  assert((await nonEmptyDelete).ok === false, 'non-empty delete should fail')
  const emptyDirDelete = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
  socket.emit('sftp:delete', { session_id, tab_id, paths: [dir + '/empty'] })
  assert((await emptyDirDelete).ok === true, 'empty directory delete should succeed')
  const tooManyMkdirs = waitFor('sftp:mkdirs:result', p => p.tab_id === tab_id)
  socket.emit('sftp:mkdirs', {
    session_id,
    tab_id,
    request_id: 'too-many-mkdirs',
    paths: Array.from({ length: 501 }, (_, index) => dir + '/many-' + index),
  })
  assert((await tooManyMkdirs).ok === false, 'too many mkdirs should fail')
  const singularDelete = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
  socket.emit('sftp:delete', { session_id, tab_id, path: dir + '/missing-singular-' + suffix })
  assert((await singularDelete).ok === false, 'singular missing delete should fail')
  const tooManyDelete = waitFor('sftp:error', p => p.tab_id === tab_id)
  socket.emit('sftp:delete', {
    session_id,
    tab_id,
    paths: Array.from({ length: 501 }, (_, index) => dir + '/missing-' + index),
  })
  assert((await tooManyDelete).code === 'too_many_paths', 'too many delete should fail')
  const missingDownload = waitFor('sftp:error', p => p.tab_id === tab_id)
  socket.emit('sftp:download', { session_id, tab_id, path: dir + '/missing-download-' + suffix })
  assert((await missingDownload).code, 'missing download should fail')
  const stringChmod = waitFor('sftp:chmod:result', p => p.tab_id === tab_id)
  socket.emit('sftp:chmod', { session_id, tab_id, path: dir + '/renamed-' + suffix + '.txt', mode: 'bad' })
  assert((await stringChmod).ok === false, 'string chmod should fail')
  console.log('sftp validation errors ok')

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

  const invalidInit = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'invalid-' + suffix + '.bin', size: 10, dir }),
  })
  assert(invalidInit.response.ok, `invalid upload init failed ${invalidInit.text}`)
  const invalidId = invalidInit.json.upload_id
  const badOffset = await request(`/_upload/${invalidId}?session_id=${session_id}&tab_id=${tab_id}&offset=11`, {
    method: 'PUT',
    body: Buffer.alloc(1),
  })
  assert(badOffset.response.status === 400, `expected invalid offset, got ${badOffset.response.status}`)
  const nonNumericOffset = await request(`/_upload/${invalidId}?session_id=${session_id}&tab_id=${tab_id}&offset=abc`, {
    method: 'PUT',
    body: Buffer.alloc(1),
  })
  assert(nonNumericOffset.response.status === 400, `expected non-numeric offset, got ${nonNumericOffset.response.status}`)
  const tooLarge = await request(`/_upload/${invalidId}?session_id=${session_id}&tab_id=${tab_id}&offset=0`, {
    method: 'PUT',
    body: Buffer.alloc(11),
  })
  assert(tooLarge.response.status === 413, `expected too large, got ${tooLarge.response.status}`)
  const status = await request(`/_upload/${invalidId}?session_id=${session_id}&tab_id=${tab_id}`)
  assert(status.response.ok && status.json.size === 10, 'upload status failed')
  const wrongOwner = await request(`/_upload/${invalidId}?session_id=wrong&tab_id=${tab_id}`, {
    method: 'DELETE',
  })
  assert(wrongOwner.response.status === 403, `expected owner mismatch, got ${wrongOwner.response.status}`)
  const cancelled = await request(`/_upload/${invalidId}?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'DELETE',
  })
  assert(cancelled.response.ok, `cancel failed ${cancelled.text}`)

  const raceInit = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'race-' + suffix + '.bin', size: 4, dir }),
  })
  assert(raceInit.response.ok, `race init failed ${raceInit.text}`)
  const racePut = await request(
    `/_upload/${raceInit.json.upload_id}?session_id=${session_id}&tab_id=${tab_id}&offset=0`,
    { method: 'PUT', body: Buffer.from('race') },
  )
  assert(racePut.response.ok, `race put failed ${racePut.text}`)
  const raceComplete = (id) =>
    request(`/_upload/${id}/complete?session_id=${session_id}&tab_id=${tab_id}`, { method: 'POST' })
  const [raceOne, raceTwo] = await Promise.all([
    raceComplete(raceInit.json.upload_id),
    raceComplete(raceInit.json.upload_id),
  ])
  assert(
    [raceOne, raceTwo].filter(result => result.response.ok).length === 1,
    `expected one complete winner, got ${raceOne.response.status}/${raceTwo.response.status}`,
  )

  const streamInit = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'stream-' + suffix + '.bin', size: 8, dir }),
  })
  assert(streamInit.response.ok, `stream init failed ${streamInit.text}`)
  const brokenStream = new ReadableStream({
    start(controller) {
      controller.enqueue(Buffer.from('a'))
      controller.error(new Error('stream failed'))
    },
  })
  let streamFailed = false
  try {
    const response = await fetch(
      `${url}/_upload/${streamInit.json.upload_id}?session_id=${session_id}&tab_id=${tab_id}&offset=0`,
      { method: 'PUT', body: brokenStream, duplex: 'half' },
    )
    streamFailed = !response.ok
  } catch {
    streamFailed = true
  }
  assert(streamFailed, 'broken upload stream should fail')

  const dirInit = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'sub', size: 0, dir }),
  })
  assert(dirInit.response.ok, `directory init failed ${dirInit.text}`)
  const dirComplete = await request(
    `/_upload/${dirInit.json.upload_id}/complete?session_id=${session_id}&tab_id=${tab_id}`,
    { method: 'POST' },
  )
  assert(dirComplete.response.status === 400, `expected directory destination refusal, got ${dirComplete.response.status}`)
  console.log('upload validation errors ok')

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

  const emptyBulk = await fetch(`${url}/sftp/bulk-download`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ session_id, tab_id, paths: [] }),
  })
  assert(emptyBulk.status === 400, `empty bulk status ${emptyBulk.status}`)
  const missingBulk = await fetch(`${url}/sftp/bulk-download`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ session_id, tab_id, paths: [dir + '/missing-bulk-' + suffix] }),
  })
  assert(missingBulk.status === 404, `missing bulk status ${missingBulk.status}`)
  const tooManyBulk = await fetch(`${url}/sftp/bulk-download`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      session_id,
      tab_id,
      paths: Array.from({ length: 501 }, (_, index) => dir + '/missing-' + index),
    }),
  })
  assert(tooManyBulk.status === 400, `too-many bulk status ${tooManyBulk.status}`)
  const bulk = await fetch(`${url}/sftp/bulk-download`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      session_id,
      tab_id,
      paths: [
        dir + '/sub',
        dir + '/sub',
        dir + '/linkdir',
        dir + '/etc/passwd',
        dir + '/renamed-' + suffix + '.txt',
        dir + '/uploaded-' + suffix + '.bin',
      ],
    }),
  })
  assert(bulk.status === 200, `bulk status ${bulk.status}`)
  assert((bulk.headers.get('cache-control') || '').includes('no-store'), 'bulk missing no-store header')
  const zip = Buffer.from(await bulk.arrayBuffer())
  assert(zip.subarray(0, 2).toString() === 'PK', 'bulk response is not a zip')
  writeFileSync(join(tmpdir(), 'torrus-bulk.zip'), zip)
  console.log('bulk zip ok:', zip.length, 'bytes')

  const deleted = waitFor('sftp:delete:result', p => p.tab_id === tab_id)
  socket.emit('sftp:delete', { session_id, tab_id, paths: [dir + '/renamed-' + suffix + '.txt'] })
  const deleteResult = await deleted
  assert(deleteResult.ok === true, `delete failed ${JSON.stringify(deleteResult)}`)
  console.log('sftp delete ok')

  const activeInit = await request(`/_upload/init?session_id=${session_id}&tab_id=${tab_id}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ filename: 'active-' + suffix + '.bin', size: 100, dir }),
  })
  assert(activeInit.response.ok, `active upload init failed ${activeInit.text}`)
  const activePut = await request(
    `/_upload/${activeInit.json.upload_id}?session_id=${session_id}&tab_id=${tab_id}&offset=0`,
    { method: 'PUT', body: Buffer.alloc(10) },
  )
  assert(activePut.response.ok, `active upload put failed ${activePut.text}`)

  const closedTab = 'closed-tab'
  const closedOpen = waitFor('sftp:open:result', p => p.tab_id === closedTab)
  socket.emit('sftp:open', { session_id, tab_id: closedTab, source_tab_id, path: '.' })
  assert((await closedOpen).ok === true, 'closed-tab open failed')
  const closeInit = await request(
    `/_upload/init?session_id=${session_id}&tab_id=${closedTab}`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ filename: 'closed-' + suffix + '.bin', size: 4, dir: '.' }),
    },
  )
  assert(closeInit.response.ok, `closed upload init failed ${closeInit.text}`)
  const closePut = await request(
    `/_upload/${closeInit.json.upload_id}?session_id=${session_id}&tab_id=${closedTab}&offset=0`,
    { method: 'PUT', body: 'data' },
  )
  assert(closePut.response.ok, `closed upload put failed ${closePut.text}`)
  const closeResult = waitFor('sftp:close:result', p => p.tab_id === closedTab)
  socket.emit('sftp:close', { session_id, tab_id: closedTab })
  assert((await closeResult).ok === true, 'closed-tab close failed')
  const closeComplete = await request(
    `/_upload/${closeInit.json.upload_id}/complete?session_id=${session_id}&tab_id=${closedTab}`,
    { method: 'POST' },
  )
  assert(closeComplete.response.ok, `closed upload complete failed ${closeComplete.text}`)
  console.log('upload complete after tab close ok')

  socket.emit('sftp:close', { session_id, tab_id })
  socket.emit('ssh:disconnect', { session_id, tab_id: source_tab_id })
  await waitFor('ssh:closed', p => p.tab_id === source_tab_id)
  const deadClone = waitFor('ssh:error', p => p.tab_id === 'dead-clone')
  socket.emit('ssh:clone', { session_id, source_tab_id, new_tab_id: 'dead-clone' })
  assert((await deadClone).code === 'clone_failed', 'dead clone should fail')
  socket.close()
  setTimeout(() => process.exit(0), 100)
  console.log('sftp smoke ok')
}

main().catch(err => {
  console.error(err)
  socket.close()
  setTimeout(() => process.exit(1), 100)
})
