# rf-echo

An asynchronous Rust client for Pusher Channels and Laravel Reverb.

```rust,no_run
use rf_echo::{Connector, Echo, EchoConfig};

# async fn example() -> rf_echo::EchoResult<()> {
let echo = Echo::new(EchoConfig {
    broadcaster: Connector::reverb("app-key", "broadcast.example.test", 443, true),
    auth_endpoint: Some("https://app.example.test/broadcasting/auth".into()),
    ..EchoConfig::default()
});
echo.connect().await?;
echo.channel("orders").await?.listen(".order.updated", |event| {
    println!("{}", event.data);
});
# Ok(())
# }
```

`connect` returns after the Pusher v7 handshake. `channel`, `private`, and
`join` await subscription acknowledgement. The auth endpoint supplies the
presence identity and signature using the current socket ID. Configure headers
or CSRF tokens in `EchoConfig`, or pass an `AuthProvider` for app-specific auth.
An event beginning with a dot uses its exact name. Configure `namespace` for
Laravel-style PHP event classes such as `App\\Events\\OrderUpdated`.

The client supports server and client ping/pong, reconnects, reauthorization,
presence snapshots and membership callbacks, client whispers, and unsubscribe.
`try_whisper` reports whether the event was queued for the active socket.
Enable client events on the server before using whispers. WebSocket TLS verifies
hostnames and roots. Public, private, and presence subscriptions use ordinary
Pusher messages. Enable `encrypted-channels` and use
`echo.private_encrypted("orders").await?` for Pusher encrypted private channels.
The authorization endpoint returns `shared_secret` over HTTPS alongside the
ordinary socket signature. `Echo` verifies the authenticated ciphertext and
delivers the decoded JSON through `listen`. On a decryption failure it can
refresh the channel key once, with a short cooldown. Encrypted channels are
server-to-client.

## Interoperability checks

```sh
cargo test --locked -p rf-echo --test reverb_protocol

sdk_dir="$(mktemp -d)"
npm install --prefix "$sdk_dir" --ignore-scripts --no-fund --no-audit \
  laravel-echo@2.6.5 pusher-js@8.4.0
RF_ECHO_JS_SDK_DIR="$sdk_dir" cargo test --locked -p rf-echo \
  --test reverb_protocol -- --ignored --exact \
  official_javascript_echo_client_receives_a_rust_pusher_rest_event
```

The Node test runs the installed upstream Laravel Echo and Pusher JS clients.
It authenticates private and presence subscriptions against the Rust server and
receives an event accepted through its signed REST endpoint.

To test an upstream PHP server, install Laravel Reverb in a disposable Laravel
13 application and configure the fixture app ID `sandbox-id`, key `sandbox-key`
and secret `sandbox-secret`. Start Reverb with `php artisan reverb:start
--host=127.0.0.1 --port=18080`. Run the Rust publisher and subscriber check
against that address.

```sh
RF_UPSTREAM_REVERB_ADDR=127.0.0.1:18080 cargo test --locked -p rf-echo \
  --test reverb_protocol -- --ignored --exact \
  rust_publisher_and_subscriber_connect_to_upstream_laravel_reverb
```

For the clustered deployment check, start two loopback Reverb instances with
the same app configuration and Redis service, both with
`REVERB_SCALING_ENABLED=true`. Set `RF_UPSTREAM_REVERB_PUBLISH_ADDR` to the
second instance's loopback address in the same test. RustForge subscribes on
one node and sends the event through the other node's signed REST API.

Check encrypted delivery over a loopback RustForge Reverb instance and verify
the ciphertext and derived key in both directions with the official Pusher PHP
SDK. Set the autoloader path to a disposable Composer installation of
`pusher/pusher-php-server`; PHP must have sodium enabled.

```sh
cargo test --locked -p rf-echo --features encrypted-channels --test reverb_protocol \
  echo_receives_encrypted_private_events_over_reverb
RF_PUSHER_PHP_AUTOLOAD=/path/to/vendor/autoload.php \
  cargo test --locked -p rf-echo --features encrypted-channels --test reverb_protocol \
  encrypted_payload_is_bidirectionally_compatible_with_pusher_php -- --ignored
```

The same installed JavaScript SDKs can verify an encrypted private
subscription. The fixture uses Pusher's encrypted worker build and requires
Node.js with the global WebSocket API.

```sh
RF_ECHO_JS_SDK_DIR="$sdk_dir" cargo test --locked -p rf-echo \\
  --features encrypted-channels --test reverb_protocol -- --ignored --exact \\
  official_javascript_echo_client_receives_an_encrypted_rest_event
```


## TLS transport

WSS and HTTPS authorization use verified TLS 1.3 with pure ML-KEM768.
With a private CA, configure `Echo::with_private_roots` for both connections.
A custom `AuthProvider` owns the transport it uses for authorization.
Use explicit plain WS or HTTP loopback URLs for local protocol tests.

Run `reverb_protocol_clients_require_pure_ml_kem_for_tls` with
`RF_TLS_FIXTURE_BIN` set to the `rf-tls` loopback proxy test binary. The
test covers WSS, HTTPS channel authorization, and signed REST publication
with a private CA and checks the rejection of classical and hybrid peers.
