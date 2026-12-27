import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import { resolve } from 'node:path'

const [sdk, address, mode] = process.argv.slice(2)
const endpoint = new URL(`http://${address}`)
assert.equal(endpoint.hostname, '127.0.0.1')
const require = createRequire(resolve(sdk, 'package.json'))
const encrypted = mode === 'encrypted'
if (encrypted) {
    globalThis.self = globalThis
}
const Pusher = require(encrypted ? 'pusher-js/worker/with-encryption' : 'pusher-js')
const { default: Echo } = require('laravel-echo')
const deadline = setTimeout(() => {
    process.stderr.write('Official client did not receive the expected fixture event\n')
    process.exit(1)
}, 12_000)

const echo = new Echo({
    broadcaster: 'reverb',
    Pusher,
    key: 'sandbox-key',
    wsHost: endpoint.hostname,
    wsPort: Number(endpoint.port),
    wssPort: Number(endpoint.port),
    forceTLS: false,
    enabledTransports: ['ws'],
    enableStats: false,
    cluster: 'mt1',
    channelAuthorization: {
        customHandler(params, done) {
            const body = new URLSearchParams({
                socket_id: params.socketId,
                channel_name: params.channelName,
            })
            fetch(new URL('/broadcasting/auth', endpoint), {
                method: 'POST',
                body,
                headers: { Authorization: 'Bearer alice' },
            })
                .then(response => {
                    assert.equal(response.status, 200)
                    return response.json()
                })
                .then(data => done(null, data), error => done(error, null))
        },
    },
})

const presence = new Promise(resolvePresence => {
    echo.join('team').here(members => resolvePresence(members.length))
})
const received = new Promise(resolveEvent => {
    const orders = encrypted ? echo.encryptedPrivate('orders') : echo.private('orders')
    orders.listen('.sdk-event', resolveEvent)
})
assert.deepEqual(await Promise.all([presence, received]), [1, { transport: 'pusher' }])
echo.disconnect()
clearTimeout(deadline)
console.log('authorized-and-received')
