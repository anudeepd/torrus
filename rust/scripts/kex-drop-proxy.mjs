// TCP proxy that forwards the SSH key exchange, then sends a disconnect right
// after the server's KEX_ECDH_REPLY. The client verifies and records the host
// key, then the transport fails, exercising the generic connection-error path
// with a recorded host key.
import { createServer, connect } from 'node:net'

const [listenPort, targetPort] = process.argv.slice(2)

const disconnectPacket = () => {
  // SSH_MSG_DISCONNECT, reason BY_APPLICATION, empty description/language.
  const payload = Buffer.from([1, 0, 0, 0, 11, 0, 0, 0, 0, 0, 0, 0, 0])
  const padding = Buffer.alloc(6)
  const length = 1 + payload.length + padding.length
  const header = Buffer.alloc(4)
  header.writeUInt32BE(length, 0)
  return Buffer.concat([header, Buffer.from([padding.length]), payload, padding])
}

const server = createServer(client => {
  const upstream = connect(Number(targetPort), '127.0.0.1')
  let clientBuffer = Buffer.alloc(0)
  let serverBuffer = Buffer.alloc(0)
  let clientVersion = false
  let serverVersion = false
  let dropping = false
  let dropped = false
  const drop = () => {
    if (dropped) return
    dropped = true
    client.destroy()
    upstream.destroy()
  }

  client.on('data', chunk => {
    if (dropping) return
    clientBuffer = Buffer.concat([clientBuffer, chunk])
    if (!clientVersion) {
      const end = clientBuffer.indexOf('\r\n')
      if (end < 0) return
      upstream.write(clientBuffer.subarray(0, end + 2))
      clientBuffer = clientBuffer.subarray(end + 2)
      clientVersion = true
    }
    while (clientBuffer.length >= 4) {
      const length = clientBuffer.readUInt32BE(0)
      if (clientBuffer.length < 4 + length) break
      const packet = clientBuffer.subarray(0, 4 + length)
      clientBuffer = clientBuffer.subarray(4 + length)
      upstream.write(packet)
    }
  })

  upstream.on('data', chunk => {
    if (dropping) return
    serverBuffer = Buffer.concat([serverBuffer, chunk])
    if (!serverVersion) {
      const end = serverBuffer.indexOf('\r\n')
      if (end < 0) return
      client.write(serverBuffer.subarray(0, end + 2))
      serverBuffer = serverBuffer.subarray(end + 2)
      serverVersion = true
    }
    while (serverBuffer.length >= 4) {
      const length = serverBuffer.readUInt32BE(0)
      if (serverBuffer.length < 4 + length) break
      const packet = serverBuffer.subarray(0, 4 + length)
      serverBuffer = serverBuffer.subarray(4 + length)
      client.write(packet)
      if (packet[5] === 31) {
        dropping = true
        client.write(disconnectPacket(), () => setTimeout(drop, 50))
        return
      }
    }
  })

  client.on('error', drop)
  upstream.on('error', drop)
  client.on('close', drop)
  upstream.on('close', drop)
})
server.listen(Number(listenPort), '127.0.0.1', () => console.log('kex drop proxy listening'))
