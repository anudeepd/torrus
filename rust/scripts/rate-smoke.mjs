import { io } from '../../frontend/node_modules/socket.io-client/build/esm/index.js'

const [url = 'http://127.0.0.1:18080', portArg = '1'] = process.argv.slice(2)
const socket = io(url, { transports: ['websocket'], reconnection: false, timeout: 8000 })
const errors = []
socket.on('ssh:error', payload => errors.push(payload))
await new Promise((resolve, reject) => {
  socket.once('connect', resolve)
  socket.once('connect_error', reject)
})
for (let index = 0; index < 11; index += 1) {
  socket.emit('ssh:connect', {
    session_id: 'rate-session',
    tab_id: `rate-${index}`,
    host: '127.0.0.1',
    port: Number(portArg),
    username: 'u',
    password: 'p',
  })
}
const deadline = Date.now() + 15000
while (Date.now() < deadline && !errors.some(error => error.code === 'rate_limited')) {
  await new Promise(resolve => setTimeout(resolve, 100))
}
if (!errors.some(error => error.code === 'rate_limited')) {
  throw new Error(`rate limit not reached: ${JSON.stringify(errors)}`)
}
console.log('rate smoke ok')
socket.close()
