use async_trait::async_trait;
use rf_broadcast::{
    reverb::{reverb_auth_router, reverb_router, ReverbApp, ReverbConfig},
    Broadcaster, Channel, ChannelAuthorizer, PusherBroadcaster, PusherConfig, PusherEvent,
    SimpleEvent, WebSocketAuth,
};
use rf_echo::{Connector, Echo, EchoConfig};
use serde_json::{json, Value};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle, time::timeout};

const FIXTURE_KEY: &str = "sandbox-key";
const FIXTURE_SECRET: &str = "sandbox-secret";
const FIXTURE_APP: &str = "sandbox-id";
#[cfg(feature = "encrypted-channels")]
const FIXTURE_MASTER: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
#[cfg(feature = "encrypted-channels")]
const ENCRYPTED_ROOM: &str = "private-encrypted-orders";

struct TokenAuth;

#[async_trait]
impl WebSocketAuth for TokenAuth {
    async fn authenticate(&self, token: &str) -> Result<String, String> {
        match token {
            "alice" | "bob" => Ok(token.to_owned()),
            _ => Err("Invalid fixture token".to_owned()),
        }
    }
}

#[async_trait]
impl ChannelAuthorizer for TokenAuth {
    async fn can_subscribe(&self, user: &String, channel: &Channel) -> bool {
        match channel.name() {
            "private-orders" | "presence-team" => true,
            "private-encrypted-orders" => user == "alice",
            "private-sensitive" => user == "alice",
            _ => false,
        }
    }
}

struct Fixture {
    app: ReverbApp,
    address: SocketAddr,
    _web: JoinHandle<()>,
}

impl Fixture {
    async fn start() -> Self {
        let mut config = ReverbConfig::new(FIXTURE_APP, FIXTURE_KEY, FIXTURE_SECRET);
        config.allowed_origins = vec!["https://allowed.test".into()];
        config.activity_timeout = Duration::from_secs(1);
        config.client_events = true;
        #[cfg(feature = "encrypted-channels")]
        {
            config.encryption_key = Some(
                rf_broadcast::pusher_crypto::EncryptedChannelsKey::from_base64(FIXTURE_MASTER)
                    .unwrap(),
            );
        }
        let app = ReverbApp::new(config).unwrap();
        let second_app = ReverbApp::new(ReverbConfig::new(
            "another-id",
            "another-key",
            "other-secret",
        ))
        .unwrap();
        let router = reverb_router([app.clone(), second_app])
            .unwrap()
            .merge(reverb_auth_router(
                app.clone(),
                Arc::new(TokenAuth),
                Arc::new(TokenAuth),
            ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let web = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            app,
            address,
            _web: web,
        }
    }

    fn client(&self, token: &str) -> Echo {
        Echo::new(EchoConfig {
            broadcaster: Connector::reverb(FIXTURE_KEY, "127.0.0.1", self.address.port(), false),
            auth_endpoint: Some(format!("http://{}/broadcasting/auth", self.address)),
            auth_headers: [("authorization".into(), format!("Bearer {token}"))].into(),
            namespace: Some("App.Events".into()),
            reconnect_delay_ms: 30,
            ..EchoConfig::default()
        })
    }

    fn publisher(&self, secret: &str) -> PusherBroadcaster {
        PusherBroadcaster::new(PusherConfig {
            app_id: FIXTURE_APP.into(),
            key: FIXTURE_KEY.into(),
            secret: secret.into(),
            cluster: "mt1".into(),
            use_tls: false,
            host: Some(self.address.to_string()),
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self._web.abort();
    }
}

async fn received<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
    timeout(Duration::from_secs(4), receiver.recv())
        .await
        .expect("time waiting for event")
        .expect("listener channel closed")
}

#[tokio::test]
async fn echo_and_pusher_rest_publish_share_real_authenticated_protocol() {
    use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};

    let fixture = Fixture::start().await;
    let alice = fixture.client("alice");
    let bob = fixture.client("bob");
    let unauthenticated = fixture.client("wrong-token");
    let mut denied_request = format!("ws://{}/app/{FIXTURE_KEY}?protocol=7", fixture.address)
        .into_client_request()
        .unwrap();
    denied_request
        .headers_mut()
        .insert("Origin", "https://rejected.test".parse().unwrap());
    assert!(matches!(
        connect_async(denied_request).await,
        Err(tokio_tungstenite::tungstenite::Error::Http(response))
            if response.status().as_u16() == 403
    ));

    alice.connect().await.unwrap();
    bob.connect().await.unwrap();
    unauthenticated.connect().await.unwrap();
    assert!(unauthenticated.private("orders").await.is_err());
    assert!(bob.private("sensitive").await.is_err());

    let public = alice.channel("feed").await.unwrap();
    let (public_tx, mut public_rx) = mpsc::unbounded_channel();
    public.listen("OrderCreated", move |event| {
        public_tx.send(event.data).unwrap();
    });

    let alices_orders = alice.private("orders").await.unwrap();
    let bobs_orders = bob.private("orders").await.unwrap();
    let (alice_tx, mut alice_rx) = mpsc::unbounded_channel();
    let (bob_tx, mut bob_rx) = mpsc::unbounded_channel();
    alices_orders.listen(".order.updated", move |event| {
        alice_tx.send(event.data).unwrap();
    });
    bobs_orders.listen(".order.updated", move |event| {
        bob_tx.send(event.data).unwrap();
    });
    let (whisper_tx, mut whisper_rx) = mpsc::unbounded_channel();
    alices_orders.listen_for_whisper("typing", move |event| {
        whisper_tx.send(event.data).unwrap();
    });

    let alices_team = alice.join("team").await.unwrap();
    let (joined_tx, mut joined) = mpsc::unbounded_channel();
    let (left_tx, mut left) = mpsc::unbounded_channel();
    alices_team.joining(move |member| {
        joined_tx.send(member.user_id).unwrap();
    });
    alices_team.leaving(move |member| {
        left_tx.send(member.user_id).unwrap();
    });
    bob.join("team").await.unwrap();
    assert_eq!(received(&mut joined).await, "bob");
    assert_eq!(alices_team.member_count(), 2);
    let duplicate = fixture.client("bob");
    duplicate.connect().await.unwrap();
    duplicate.join("team").await.unwrap();
    duplicate.disconnect().await.unwrap();
    assert!(timeout(Duration::from_millis(100), joined.recv())
        .await
        .is_err());
    assert!(timeout(Duration::from_millis(100), left.recv())
        .await
        .is_err());

    let publisher = fixture.publisher(FIXTURE_SECRET);
    let channel = Channel::public("feed");
    publisher
        .broadcast(
            &channel,
            &SimpleEvent::new(
                "App\\Events\\OrderCreated",
                json!({"id": 41}),
                vec![channel.clone()],
            ),
        )
        .await
        .unwrap();
    assert_eq!(received(&mut public_rx).await, json!({"id": 41}));

    let other = Echo::new(EchoConfig {
        broadcaster: Connector::reverb("another-key", "127.0.0.1", fixture.address.port(), false),
        ..EchoConfig::default()
    });
    other.connect().await.unwrap();
    let other_feed = other.channel("feed").await.unwrap();
    let (other_tx, mut other_rx) = mpsc::unbounded_channel();
    other_feed.listen(".OrderCreated", move |event| {
        other_tx.send(event.data).unwrap();
    });
    let other_publisher = PusherBroadcaster::new(PusherConfig {
        app_id: "another-id".into(),
        key: "another-key".into(),
        secret: "other-secret".into(),
        cluster: "mt1".into(),
        use_tls: false,
        host: Some(fixture.address.to_string()),
    });
    other_publisher
        .trigger(&["feed"], "OrderCreated", &json!({"id": "isolated"}), None)
        .await
        .unwrap();
    assert_eq!(received(&mut other_rx).await, json!({"id": "isolated"}));
    assert!(timeout(Duration::from_millis(100), public_rx.recv())
        .await
        .is_err());

    let alices_id = alice.socket_id().await.unwrap();
    publisher
        .trigger(
            &["private-orders"],
            "order.updated",
            &json!({"id": 42}),
            Some(&alices_id),
        )
        .await
        .unwrap();
    assert_eq!(received(&mut bob_rx).await, json!({"id": 42}));
    assert!(timeout(Duration::from_millis(100), alice_rx.recv())
        .await
        .is_err());
    let forged = fixture.publisher("invalid");
    assert!(forged
        .trigger(&["private-orders"], "order.updated", &json!(null), None)
        .await
        .is_err());
    assert!(timeout(Duration::from_millis(100), bob_rx.recv())
        .await
        .is_err());

    let namespace = Channel::presence("team");
    let users = publisher.presence(&namespace).await.unwrap();
    assert_eq!(users.len(), 2);
    let info = publisher
        .channel_info(&namespace, &["user_count", "subscription_count"])
        .await
        .unwrap();
    assert!(info.occupied);
    assert_eq!(info.user_count, Some(2));
    assert_eq!(info.subscription_count, Some(2));

    bobs_orders
        .try_whisper("typing", json!({"typing": true}))
        .unwrap();
    assert_eq!(received(&mut whisper_rx).await, json!({"typing": true}));
    let batch = PusherEvent {
        channel: "private-orders".into(),
        name: "order.updated".into(),
        data: json!({"id": 43}).to_string(),
        socket_id: None,
    };
    assert_eq!(
        publisher
            .trigger_batch(vec![batch])
            .await
            .unwrap()
            .batch
            .len(),
        1
    );
    assert_eq!(received(&mut alice_rx).await, json!({"id": 43}));
    assert_eq!(received(&mut bob_rx).await, json!({"id": 43}));
    bob.leave("team").await.unwrap();
    assert_eq!(received(&mut left).await, "bob");
}

#[tokio::test]
async fn echo_reauthenticates_private_subscriptions_and_refreshes_presence_after_reconnect() {
    let fixture = Fixture::start().await;
    let echo = fixture.client("alice");
    echo.connect().await.unwrap();
    let initial_socket = echo.socket_id().await.unwrap();
    let orders = echo.private("orders").await.unwrap();
    let team = echo.join("team").await.unwrap();
    let (snapshot, mut snapshots) = mpsc::unbounded_channel();
    team.here(move |members| {
        snapshot.send(members).unwrap();
    });
    assert_eq!(received(&mut snapshots).await[0].user_id, "alice");
    let (seen, mut seen_events) = mpsc::unbounded_channel();
    orders.listen(".online-again", move |event| {
        seen.send(event.data).unwrap();
    });

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        echo.socket_id().await.as_deref(),
        Some(initial_socket.as_str())
    );
    fixture.app.disconnect_clients();
    assert_eq!(received(&mut snapshots).await[0].user_id, "alice");
    let new_socket = echo.socket_id().await.unwrap();
    assert_ne!(new_socket, initial_socket);
    timeout(Duration::from_secs(4), async {
        let publisher = fixture.publisher(FIXTURE_SECRET);
        loop {
            let info = publisher
                .channel_info(&Channel::private("orders"), &[])
                .await
                .unwrap();
            if info.occupied {
                publisher
                    .trigger(&["private-orders"], "online-again", &json!("ready"), None)
                    .await
                    .unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        received(&mut seen_events).await,
        Value::String("ready".into())
    );
    echo.disconnect().await.unwrap();
    assert!(echo.socket_id().await.is_none());
    assert_eq!(team.member_count(), 0);
}

#[tokio::test]
#[ignore = "requires Node.js and the external Laravel Echo/Pusher JS packages"]
async fn official_javascript_echo_client_receives_a_rust_pusher_rest_event() {
    let fixture = Fixture::start().await;
    let publisher = fixture.publisher(FIXTURE_SECRET);
    official_javascript_event(&fixture, publisher, "plain", "private-orders").await;
}

#[cfg(feature = "encrypted-channels")]
#[tokio::test]
#[ignore = "requires Node.js with WebSocket and the official Laravel Echo/Pusher JS packages"]
async fn official_javascript_echo_client_receives_an_encrypted_rest_event() {
    let fixture = Fixture::start().await;
    let publisher = fixture
        .publisher(FIXTURE_SECRET)
        .with_encryption_key(FIXTURE_MASTER)
        .unwrap();
    official_javascript_event(&fixture, publisher, "encrypted", ENCRYPTED_ROOM).await;
}

async fn official_javascript_event(
    fixture: &Fixture,
    publisher: PusherBroadcaster,
    mode: &'static str,
    room: &str,
) {
    let sdk = std::env::var_os("RF_ECHO_JS_SDK_DIR")
        .expect("Set RF_ECHO_JS_SDK_DIR to installed SDK modules");
    let address = fixture.address.to_string();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/reverb_client.mjs");
    let task = tokio::task::spawn_blocking(move || {
        std::process::Command::new("node")
            .arg(script)
            .arg(sdk)
            .arg(address)
            .arg(mode)
            .output()
            .expect("launch JavaScript Echo and Pusher client")
    });
    let joined = timeout(Duration::from_secs(10), async {
        loop {
            let room = publisher
                .channel_info(&Channel::new(room), &[])
                .await
                .unwrap();
            let team = publisher
                .channel_info(&Channel::presence("team"), &["user_count"])
                .await
                .unwrap();
            if room.occupied && team.user_count == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    if joined.is_err() {
        let output = task.await.unwrap();
        panic!(
            "official client did not join both channels: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    publisher
        .trigger(&[room], "sdk-event", &json!({"transport": "pusher"}), None)
        .await
        .unwrap();
    let output = task.await.unwrap();
    assert!(
        output.status.success(),
        "official Echo fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "authorized-and-received"
    );
}

#[tokio::test]
#[ignore = "requires an official Laravel Reverb server running on loopback with the fixture app"]
async fn rust_publisher_and_subscriber_connect_to_upstream_laravel_reverb() {
    use rf_echo::auth::LocalAuthProvider;

    let address: SocketAddr = std::env::var("RF_UPSTREAM_REVERB_ADDR")
        .expect("configure the upstream PHP Reverb fixture")
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    let host = address.ip().to_string();
    let echo = Echo::with_auth_provider(
        EchoConfig {
            broadcaster: Connector::reverb(FIXTURE_KEY, host, address.port(), false),
            auth_endpoint: None,
            ..EchoConfig::default()
        },
        Arc::new(LocalAuthProvider::new(FIXTURE_KEY, FIXTURE_SECRET)),
    );
    let publish_address = std::env::var("RF_UPSTREAM_REVERB_PUBLISH_ADDR")
        .ok()
        .map(|value| value.parse::<SocketAddr>().unwrap())
        .unwrap_or(address);
    assert!(publish_address.ip().is_loopback());
    let publisher = PusherBroadcaster::new(PusherConfig {
        app_id: FIXTURE_APP.into(),
        key: FIXTURE_KEY.into(),
        secret: FIXTURE_SECRET.into(),
        cluster: "mt1".into(),
        use_tls: false,
        host: Some(publish_address.to_string()),
    });

    echo.connect().await.unwrap();
    let private = echo.private("upstream-orders").await.unwrap();
    let presence = echo.join("upstream-team").await.unwrap();
    assert_eq!(presence.member_count(), 1);
    let (send, mut receive) = mpsc::unbounded_channel();
    private.listen(".order.updated", move |event| {
        send.send(event.data).unwrap();
    });
    publisher
        .trigger(
            &["private-upstream-orders"],
            "order.updated",
            &json!({"provider":"upstream-reverb"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        received(&mut receive).await,
        json!({"provider":"upstream-reverb"})
    );
    echo.disconnect().await.unwrap();
}

#[cfg(feature = "encrypted-channels")]
#[tokio::test]
async fn echo_receives_encrypted_private_events_over_reverb() {
    let fixture = Fixture::start().await;
    let alice = fixture.client("alice");
    let bob = fixture.client("bob");
    alice.connect().await.unwrap();
    bob.connect().await.unwrap();
    assert!(bob.private_encrypted("orders").await.is_err());
    let orders = alice.private_encrypted("orders").await.unwrap();
    assert!(orders.try_whisper("typing", json!(true)).is_err());
    let (sender, mut receiver) = mpsc::unbounded_channel();
    orders.listen(".paid", move |event| sender.send(event.data).unwrap());

    let publisher = fixture.publisher(FIXTURE_SECRET);
    assert!(publisher
        .trigger(&[ENCRYPTED_ROOM], "paid", &json!({"private": true}), None)
        .await
        .is_err());
    let publisher = publisher.with_encryption_key(FIXTURE_MASTER).unwrap();
    assert!(publisher
        .trigger(&[ENCRYPTED_ROOM, "feed"], "paid", &json!(null), None)
        .await
        .is_err());
    publisher
        .trigger(
            &[ENCRYPTED_ROOM],
            "paid",
            &json!({"via": "signed-rest"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(received(&mut receiver).await, json!({"via": "signed-rest"}));
    fixture
        .app
        .publish_async(ENCRYPTED_ROOM, "paid", &json!({"via": "native"}), None)
        .await
        .unwrap();
    assert_eq!(received(&mut receiver).await, json!({"via": "native"}));
}

#[cfg(feature = "encrypted-channels")]
#[test]
#[ignore = "requires PHP with sodium and the official Pusher PHP SDK"]
fn encrypted_payload_is_bidirectionally_compatible_with_pusher_php() {
    use rf_broadcast::pusher_crypto::EncryptedChannelsKey;
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    let autoload = std::env::var_os("RF_PUSHER_PHP_AUTOLOAD").expect("SDK vendor/autoload.php");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/reverb_encryption.php");
    let key = EncryptedChannelsKey::from_base64(FIXTURE_MASTER)
        .unwrap()
        .channel_key(ENCRYPTED_ROOM)
        .unwrap();
    let payload = json!({"via": "rust", "message": "Verschlüsselt 🔐"});
    let input = key.encrypt(&payload.to_string()).unwrap();
    let mut php = Command::new("php")
        .arg(fixture)
        .arg(autoload)
        .arg(FIXTURE_MASTER)
        .arg(ENCRYPTED_ROOM)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    php.stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = php.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["decoded"], payload);
    assert_eq!(result["shared_secret"], key.to_base64());
    assert_eq!(
        key.decrypt(&result["encrypted"]).unwrap(),
        json!({"via": "php"})
    );
}

#[cfg(feature = "encrypted-channels")]
#[tokio::test]
async fn encrypted_echo_reauthorizes_and_accepts_the_rotated_channel_key() {
    use rf_echo::auth::{
        AuthProvider, EncryptedAuth, LocalAuthProvider, PresenceAuth, PresenceUserInfo,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const ROTATED: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    struct Rotation {
        rotated: AtomicBool,
        auth_calls: AtomicUsize,
        initial: LocalAuthProvider,
        updated: LocalAuthProvider,
    }
    #[async_trait]
    impl AuthProvider for Rotation {
        async fn authenticate(&self, channel: &str, socket: &str) -> rf_echo::EchoResult<String> {
            self.initial.authenticate(channel, socket).await
        }

        async fn authenticate_encrypted(
            &self,
            channel: &str,
            socket: &str,
        ) -> rf_echo::EchoResult<EncryptedAuth> {
            self.auth_calls.fetch_add(1, Ordering::Relaxed);
            let authority = if self.rotated.load(Ordering::Acquire) {
                &self.updated
            } else {
                &self.initial
            };
            authority.authenticate_encrypted(channel, socket).await
        }

        async fn authenticate_presence(
            &self,
            channel: &str,
            socket: &str,
            user: &PresenceUserInfo,
        ) -> rf_echo::EchoResult<PresenceAuth> {
            self.initial
                .authenticate_presence(channel, socket, user)
                .await
        }
    }

    let fixture = Fixture::start().await;
    let make_provider = |key| {
        LocalAuthProvider::new(FIXTURE_KEY, FIXTURE_SECRET)
            .with_encryption_key(key)
            .unwrap()
    };
    let auth = Arc::new(Rotation {
        rotated: AtomicBool::new(false),
        auth_calls: AtomicUsize::new(0),
        initial: make_provider(FIXTURE_MASTER),
        updated: make_provider(ROTATED),
    });
    let client = Echo::with_auth_provider(
        EchoConfig {
            broadcaster: Connector::reverb(FIXTURE_KEY, "127.0.0.1", fixture.address.port(), false),
            ..EchoConfig::default()
        },
        auth.clone(),
    );
    client.connect().await.unwrap();
    let channel = client.private_encrypted("orders").await.unwrap();
    let (send, mut receive) = mpsc::unbounded_channel();
    channel.listen(".rotation", move |event| send.send(event.data).unwrap());
    assert_eq!(auth.auth_calls.load(Ordering::Relaxed), 1);

    auth.rotated.store(true, Ordering::Release);
    let new_publisher = fixture
        .publisher(FIXTURE_SECRET)
        .with_encryption_key(ROTATED)
        .unwrap();
    for event in [json!({"key": "new"}), json!({"key": "cached-new"})] {
        new_publisher
            .trigger(&[ENCRYPTED_ROOM], "rotation", &event, None)
            .await
            .unwrap();
        assert_eq!(received(&mut receive).await, event);
    }
    assert_eq!(auth.auth_calls.load(Ordering::Relaxed), 2);

    let old_publisher = fixture
        .publisher(FIXTURE_SECRET)
        .with_encryption_key(FIXTURE_MASTER)
        .unwrap();
    old_publisher
        .trigger(
            &[ENCRYPTED_ROOM],
            "rotation",
            &json!({"key": "stale"}),
            None,
        )
        .await
        .unwrap();
    assert!(timeout(Duration::from_millis(150), receive.recv())
        .await
        .is_err());
    assert_eq!(auth.auth_calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
#[ignore = "requires the disposable rf-tls loopback_proxy test binary"]
async fn reverb_protocol_clients_require_pure_ml_kem_for_tls() {
    struct Proxy {
        child: std::process::Child,
        ca: std::path::PathBuf,
    }
    impl Drop for Proxy {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(&self.ca);
        }
    }
    let binary = std::env::var_os("RF_TLS_FIXTURE_BIN").expect("build rf-tls loopback_proxy");
    let fixture = Fixture::start().await;
    for (group, should_connect) in [
        ("MLKEM768", true),
        ("X25519", false),
        ("X25519MLKEM768", false),
    ] {
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let ca = std::env::temp_dir().join(format!("reverb-mlkem-{}.pem", uuid::Uuid::new_v4()));
        let child = std::process::Command::new(&binary)
            .args(["--ignored", "--exact", "run_loopback_proxy", "--nocapture"])
            .env("RF_TLS_FIXTURE_LISTEN", address.to_string())
            .env("RF_TLS_FIXTURE_TARGET", fixture.address.to_string())
            .env("RF_TLS_FIXTURE_GROUP", group)
            .env("RF_TLS_FIXTURE_CA", &ca)
            .spawn()
            .unwrap();
        let mut proxy = Proxy { child, ca };
        timeout(Duration::from_secs(5), async {
            loop {
                if proxy.ca.is_file() {
                    break;
                }
                assert!(proxy.child.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let pem = std::fs::read(&proxy.ca).unwrap();
        let publisher = PusherBroadcaster::with_private_roots(
            PusherConfig {
                app_id: FIXTURE_APP.into(),
                key: FIXTURE_KEY.into(),
                secret: FIXTURE_SECRET.into(),
                cluster: "mt1".into(),
                use_tls: true,
                host: Some(address.to_string()),
            },
            &pem,
        )
        .unwrap();
        let echo = Echo::with_private_roots(
            EchoConfig {
                broadcaster: Connector::reverb(FIXTURE_KEY, "127.0.0.1", address.port(), true),
                auth_endpoint: Some(format!("https://{address}/broadcasting/auth")),
                auth_headers: [("authorization".into(), "Bearer alice".into())].into(),
                ..EchoConfig::default()
            },
            &pem,
        )
        .unwrap();

        if should_connect {
            echo.connect().await.unwrap();
            let channel = echo.private("orders").await.unwrap();
            let (send, mut receive) = mpsc::unbounded_channel();
            channel.listen(".fixture", move |event| {
                send.send(event.data).unwrap();
            });
            publisher
                .trigger(&["private-orders"], "fixture", &json!("pure"), None)
                .await
                .unwrap();
            assert_eq!(received(&mut receive).await, json!("pure"));
            echo.disconnect().await.unwrap();
        } else {
            assert!(
                echo.connect().await.is_err(),
                "unexpected WebSocket handshake with {group}"
            );
            assert!(
                publisher.connection_count().await.is_err(),
                "unexpected REST handshake with {group}"
            );
        }
    }
}
