// Minimal SSH agent socket that accepts then immediately closes connections.
// Used to exercise the agent identity-request failure path.
import { createServer } from 'node:net'

const path = process.argv[2]
if (!path) throw new Error('socket path required')
const server = createServer(socket => socket.destroy())
server.listen(path, () => console.log('bad agent listening'))
