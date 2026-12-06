// Agent API smoke test. Requires TORRUS_API_TOKEN=test-token.
//   node rust/scripts/api-smoke.mjs http://127.0.0.1:18080 12320
const [url = 'http://127.0.0.1:18080', portArg = '12320'] = process.argv.slice(2)
const token = process.env.TORRUS_API_TOKEN || 'test-token'
const headers = { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' }

const request = async (path, options = {}) => {
  const response = await fetch(url + path, { ...options, headers: { ...headers, ...(options.headers || {}) } })
  const text = await response.text()
  let json = null
  try {
    json = JSON.parse(text)
  } catch {}
  return { status: response.status, json, text }
}

const assert = (condition, message) => {
  if (!condition) throw new Error(message)
}

const unauthorized = await fetch(url + '/api/v1/sessions')
assert(unauthorized.status === 401, `expected 401 without token, got ${unauthorized.status}`)

// Lifecycle event stream. Keep it open across the key-auth session below.
const eventController = new AbortController()
const eventResponse = await fetch(`${url}/api/v1/events?token=${encodeURIComponent(token)}`, {
  signal: eventController.signal,
})
assert(eventResponse.status === 200, `events stream failed ${eventResponse.status}`)
const eventReader = eventResponse.body.getReader()
const eventDecoder = new TextDecoder()
let eventText = ''
const eventPump = (async () => {
  try {
    for (;;) {
      const { done, value } = await eventReader.read()
      if (done) break
      eventText += eventDecoder.decode(value, { stream: true })
    }
  } catch {}
})()

const created = await request('/api/v1/sessions', {
  method: 'POST',
  body: JSON.stringify({
    host: '127.0.0.1',
    port: Number(portArg),
    username: 'tester',
    password: 'secret',
    cols: 100,
    rows: 30,
    capture: true,
  }),
})
assert(created.status === 200, `create failed ${created.status} ${created.text}`)
const { session_id, tab_id } = created.json
console.log('api session created', session_id)

let offset = 0
let output = ''
for (let attempt = 0; attempt < 40; attempt += 1) {
  const chunk = await request(`/api/v1/sessions/${session_id}/${tab_id}/output?offset=${offset}`)
  assert(chunk.status === 200, `output failed ${chunk.status} ${chunk.text}`)
  if (chunk.json.data) output += Buffer.from(chunk.json.data, 'base64').toString()
  offset = chunk.json.next_offset
  if (output.includes('mock-shell-ready')) break
  await new Promise(resolve => setTimeout(resolve, 50))
}
assert(output.includes('mock-shell-ready'), `missing banner: ${output}`)

await request(`/api/v1/sessions/${session_id}/${tab_id}/input`, {
  method: 'POST',
  body: JSON.stringify({ data: 'api-hello' }),
})
await new Promise(resolve => setTimeout(resolve, 300))

const next = await request(`/api/v1/sessions/${session_id}/${tab_id}/output?offset=${offset}`)
assert(next.status === 200, `next output failed ${next.status}`)
const echoed = Buffer.from(next.json.data || '', 'base64').toString()
assert(echoed.includes('api-hello'), `missing echo: ${echoed}`)
console.log('api input/output ok')

// Server-side SSH key authentication: no password, identity from
// TORRUS_SSH_IDENTITY, agent disabled.
const keyCreated = await request('/api/v1/sessions', {
  method: 'POST',
  body: JSON.stringify({
    host: '127.0.0.1',
    port: Number(portArg),
    username: 'tester',
    cols: 80,
    rows: 24,
    capture: false,
  }),
})
assert(keyCreated.status === 200, `key auth failed ${keyCreated.status} ${keyCreated.text}`)
const disabledCapture = await request(
  `/api/v1/sessions/${keyCreated.json.session_id}/${keyCreated.json.tab_id}/capture`,
)
assert(disabledCapture.status === 409, `expected disabled capture, got ${disabledCapture.status}`)
await request(
  `/api/v1/sessions/${keyCreated.json.session_id}/${keyCreated.json.tab_id}`,
  { method: 'DELETE' },
)
console.log('ssh key auth ok')

const aliasCreated = await request('/api/v1/sessions', {
  method: 'POST',
  body: JSON.stringify({
    host: 'mockalias',
    port: 22,
    username: 'tester',
    cols: 80,
    rows: 24,
    capture: false,
  }),
})
assert(aliasCreated.status === 200, `ssh config alias failed ${aliasCreated.status} ${aliasCreated.text}`)
await request(
  `/api/v1/sessions/${aliasCreated.json.session_id}/${aliasCreated.json.tab_id}`,
  { method: 'DELETE' },
)
console.log('ssh config alias ok')

for (let attempt = 0; attempt < 40; attempt += 1) {
  if (eventText.includes('event: opened') && eventText.includes('event: closed')) break
  await new Promise(resolve => setTimeout(resolve, 50))
}
await eventReader.cancel()
eventController.abort()
await eventPump
assert(eventText.includes('event: opened'), `missing opened event: ${eventText}`)
assert(eventText.includes('event: closed'), `missing closed event: ${eventText}`)
console.log('agent event stream ok')

const capture = await request(`/api/v1/sessions/${session_id}/${tab_id}/capture`)
assert(capture.status === 200, `capture failed ${capture.status} ${capture.text}`)
assert(capture.json.text.includes('api-hello'), `capture missing text: ${capture.text}`)
console.log('server-side capture ok')

const waited = await request(`/api/v1/sessions/${session_id}/${tab_id}/wait?timeout_ms=100`, { method: 'POST' })
assert(waited.status === 200 && waited.json.closed === false, `unexpected wait: ${waited.text}`)
console.log('wait ok')

const reset = await request(`/api/v1/sessions/${session_id}/${tab_id}/output?offset=999999`)
assert(reset.status === 200 && reset.json.reset === true, `expected reset snapshot: ${reset.text}`)
const resized = await request(`/api/v1/sessions/${session_id}/${tab_id}/resize`, {
  method: 'POST',
  body: JSON.stringify({ cols: 120, rows: 40 }),
})
assert(resized.status === 200, `resize failed ${resized.text}`)
const interrupted = await request(`/api/v1/sessions/${session_id}/${tab_id}/interrupt`, { method: 'POST' })
assert(interrupted.status === 200, `interrupt failed ${interrupted.text}`)
console.log('reset/resize/interrupt ok')

const deleted = await request(`/api/v1/sessions/${session_id}/${tab_id}`, { method: 'DELETE' })
assert(deleted.status === 200, `delete failed ${deleted.status} ${deleted.text}`)
const status = await request(`/api/v1/sessions/${session_id}/${tab_id}`)
assert(status.status === 404, `expected 404 after delete, got ${status.status}`)
console.log('api delete ok')
console.log('api smoke ok')
