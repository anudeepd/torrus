// TCP proxy that drops each connection after a short delay, forcing an SSH
// transport error during authentication.
import { createServer, connect } from 'node:net'

const [listenPort, targetPort, delayArg = '300'] = process.argv.slice(2)
const delay = Number(delayArg)
const server = createServer(client => {
  const upstream = connect(Number(targetPort), '127.0.0.1')
  client.pipe(upstream)
  upstream.pipe(client)
  const drop = socket => {
    if (typeof socket.resetAndDestroy === 'function') socket.resetAndDestroy()
    else socket.destroy()
  }
  const timer = setTimeout(() => {
    drop(client)
    drop(upstream)
  }, delay)
  const close = () => {
    clearTimeout(timer)
    drop(client)
    drop(upstream)
  }
  client.on('error', close)
  upstream.on('error', close)
  client.on('close', close)
  upstream.on('close', close)
})
server.listen(Number(listenPort), '127.0.0.1', () => console.log('drop proxy listening'))
