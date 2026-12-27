#![cfg(all(feature = "pusher", feature = "redis-backend"))]

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use rf_broadcast::{
    reverb::{
        reverb_auth_router, reverb_router, ReverbApp, ReverbConfig, ReverbRedisConfig,
        ReverbRedisSource,
    },
    Broadcaster, Channel, ChannelAuthorizer, PusherBroadcaster, PusherConfig, WebSocketAuth,
};
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

const KEY: &str = "reverb-scale-key";
const SECRET: &str = "reverb-scale-fixture";
const CHILD: &str = "RF_REVERB_TEST_CHILD";

struct Auth;

#[async_trait]
impl WebSocketAuth for Auth {
    async fn authenticate(&self, token: &str) -> Result<String, String> {
        match token {
            "alice" | "bob" | "charlie" => Ok(token.to_owned()),
            _ => Err("Unknown fixture user".into()),
        }
    }
}

#[async_trait]
impl ChannelAuthorizer for Auth {
    async fn can_subscribe(&self, _user_id: &String, channel: &Channel) -> bool {
        channel.name() == "presence-team"
    }
}

fn loopback(value: &str) -> SocketAddr {
    let address: SocketAddr = value.parse().unwrap();
    assert!(address.ip().is_loopback());
    address
}

fn source() -> ReverbRedisSource {
    #[cfg(feature = "redis-sentinel")]
    if let Ok(addresses) = std::env::var("RF_REVERB_TEST_SENTINELS") {
        return ReverbRedisSource::Sentinel {
            endpoints: addresses
                .split(',')
                .map(|address| format!("redis://{}", loopback(address)))
                .collect(),
            service: "reverb-fixture".into(),
            node: redis::sentinel::SentinelNodeConnectionInfo::default(),
        };
    }
    let address =
        loopback(&std::env::var("RF_REVERB_TEST_REDIS_ADDR").expect("isolated fixture required"));
    let scheme = if std::env::var("RF_REVERB_TEST_REDIS_TLS").as_deref() == Ok("1") {
        "rediss"
    } else {
        "redis"
    };
    ReverbRedisSource::Direct(format!("{scheme}://{address}"))
}

#[tokio::test]
#[ignore = "run the multiserver Reverb fixture instead"]
async fn run_reverb_node() {
    let Ok(address) = std::env::var(CHILD) else {
        return;
    };
    let app_id = std::env::var("RF_REVERB_TEST_APP").unwrap();
    let mut options = ReverbConfig::new(app_id, KEY, SECRET);
    options.client_events = true;
    options.max_connections = 4;
    let app = ReverbApp::with_redis(
        options,
        ReverbRedisConfig {
            source: source(),
            lease_duration: Duration::from_secs(6),
        },
    )
    .await
    .unwrap();
    let handler = reverb_router([app.clone()])
        .unwrap()
        .merge(reverb_auth_router(app, Arc::new(Auth), Arc::new(Auth)))
        .route("/ready", axum::routing::get(|| async { "ready" }));
    let listener = TcpListener::bind(loopback(&address)).await.unwrap();
    axum::serve(listener, handler).await.unwrap();
}

struct Node {
    address: SocketAddr,
    child: Child,
}

impl Node {
    async fn boot(app: &str) -> Self {
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, address.to_string())
            .env("RF_REVERB_TEST_APP", app)
            .arg("--ignored")
            .arg("--exact")
            .arg("run_reverb_node")
            .arg("--nocapture")
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let node = Self { address, child };
        timeout(Duration::from_secs(15), async {
            let client = reqwest::Client::new();
            loop {
                if client
                    .get(format!("http://{address}/ready"))
                    .send()
                    .await
                    .is_ok()
                {
                    break;
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("Reverb node accepts loopback requests");
        node
    }

    fn publisher(&self, app: &str) -> PusherBroadcaster {
        PusherBroadcaster::new(PusherConfig {
            app_id: app.into(),
            key: KEY.into(),
            secret: SECRET.into(),
            cluster: "local".into(),
            use_tls: false,
            host: Some(self.address.to_string()),
        })
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Socket {
    stream: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    id: String,
}

impl Socket {
    async fn connect(node: &Node) -> Self {
        let url = format!("ws://{}/app/{KEY}?protocol=7", node.address);
        let (stream, _) = connect_async(&url).await.unwrap();
        let mut socket = Self {
            stream,
            id: String::new(),
        };
        let connection = socket.until("pusher:connection_established").await;
        socket.id = connection["socket_id"].as_str().unwrap().into();
        socket
    }

    async fn join(&mut self, auth_node: &Node, user: &str) -> Value {
        let request = reqwest::Client::new()
            .post(format!("http://{}/broadcasting/auth", auth_node.address))
            .bearer_auth(user)
            .form(&[
                ("socket_id", self.id.as_str()),
                ("channel_name", "presence-team"),
            ])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        let mut authorization = request;
        authorization["channel"] = json!("presence-team");
        self.send(json!({"event":"pusher:subscribe","data":authorization}))
            .await;
        self.until("pusher_internal:subscription_succeeded").await
    }

    async fn send(&mut self, frame: Value) {
        self.stream
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    async fn until(&mut self, expected: &str) -> Value {
        timeout(Duration::from_secs(20), async {
            loop {
                let frame = self
                    .stream
                    .next()
                    .await
                    .expect("socket remains connected")
                    .unwrap();
                if let Message::Text(text) = frame {
                    let frame: Value = serde_json::from_str(text.as_str()).unwrap();
                    if frame["event"] == "pusher:subscription_error" {
                        panic!("subscription failed: {frame}");
                    }
                    if frame["event"] == expected {
                        return serde_json::from_str(frame["data"].as_str().unwrap()).unwrap();
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing {expected}"))
    }

    #[cfg(feature = "redis-sentinel")]
    async fn observe_disconnect(&mut self) {
        timeout(Duration::from_secs(20), async {
            while let Some(frame) = self.stream.next().await {
                if matches!(frame, Ok(Message::Close(_)) | Err(_)) {
                    return;
                }
            }
        })
        .await
        .expect("scaling announces Redis failover to open sockets");
    }
}

#[tokio::test]
#[ignore = "requires RF_REVERB_TEST_REDIS_ADDR on a private Redis server"]
async fn independent_reverb_nodes_share_presence_and_expire_a_crashed_node() {
    let app = format!("direct-{}", uuid::Uuid::new_v4().simple());
    let first = Node::boot(&app).await;
    let second = Node::boot(&app).await;
    let mut alice = Socket::connect(&first).await;
    let alices_view = alice.join(&second, "alice").await;
    assert_eq!(alices_view["presence"]["count"], 1);

    let mut bob = Socket::connect(&second).await;
    let bobs_view = bob.join(&first, "bob").await;
    assert_eq!(bobs_view["presence"]["count"], 2);
    assert_eq!(
        alice.until("pusher_internal:member_added").await["user_id"],
        "bob"
    );

    let mut alices_other_device = Socket::connect(&second).await;
    assert_eq!(
        alices_other_device.join(&first, "alice").await["presence"]["count"],
        2
    );
    let mut charlie = Socket::connect(&first).await;
    assert_eq!(
        charlie.join(&second, "charlie").await["presence"]["count"],
        3
    );
    assert_eq!(
        bob.until("pusher_internal:member_added").await["user_id"],
        "charlie"
    );

    let publisher = first.publisher(&app);
    let info = publisher
        .channel_list(Some("presence-"), &["user_count", "subscription_count"])
        .await
        .unwrap();
    assert_eq!(info["presence-team"].user_count, Some(3));
    assert_eq!(info["presence-team"].subscription_count, Some(4));
    assert_eq!(publisher.connection_count().await.unwrap(), 4);
    let (mut refused, _) = connect_async(format!("ws://{}/app/{KEY}?protocol=7", second.address))
        .await
        .unwrap();
    let refusal = timeout(Duration::from_secs(3), refused.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let refusal: Value = serde_json::from_str(refusal.to_text().unwrap()).unwrap();
    assert_eq!(refusal["event"], "pusher:error");
    let detail: Value = serde_json::from_str(refusal["data"].as_str().unwrap()).unwrap();
    assert_eq!(detail["code"], 4004);
    let clients = publisher
        .connections(&Channel::presence("team"))
        .await
        .unwrap();
    assert!(clients.contains(&bob.id) && clients.contains(&alice.id));
    publisher
        .trigger(
            &["presence-team"],
            "order.ready",
            &json!(73),
            Some(&alice.id),
        )
        .await
        .unwrap();
    assert_eq!(bob.until("order.ready").await, 73);
    bob.send(json!({"event":"client-typing","channel":"presence-team","data":{"typing":true}}))
        .await;
    assert_eq!(alice.until("client-typing").await["typing"], true);

    drop(first);
    assert_eq!(
        bob.until("pusher_internal:member_removed").await["user_id"],
        "charlie"
    );
    let publisher = second.publisher(&app);
    assert_eq!(
        publisher
            .connections(&Channel::presence("team"))
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(publisher.connection_count().await.unwrap(), 2);
}

#[cfg(feature = "redis-sentinel")]
#[tokio::test]
#[ignore = "requires disposable Redis Sentinel and a Redis replica"]
async fn reverb_clients_rejoin_after_sentinel_promotes_a_primary() {
    let addresses = std::env::var("RF_REVERB_TEST_SENTINELS").unwrap();
    let fixture = loopback(addresses.split(',').next().unwrap());
    let app = format!("sentinel-{}", uuid::Uuid::new_v4().simple());
    let first = Node::boot(&app).await;
    let second = Node::boot(&app).await;
    let mut alice = Socket::connect(&first).await;
    let mut bob = Socket::connect(&second).await;
    alice.join(&second, "alice").await;
    bob.join(&first, "bob").await;

    let mut sentinel = redis::Client::open(format!("redis://{fixture}"))
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("SENTINEL")
        .arg("FAILOVER")
        .arg("reverb-fixture")
        .query_async(&mut sentinel)
        .await
        .unwrap();

    tokio::join!(alice.observe_disconnect(), bob.observe_disconnect());
    let publisher = second.publisher(&app);
    let ingress = first.publisher(&app);
    timeout(Duration::from_secs(20), async {
        loop {
            if publisher.connection_count().await.is_ok()
                && ingress.connection_count().await.is_ok()
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("second Reverb node reconnects to the promoted Redis primary");

    let mut fresh = Socket::connect(&second).await;
    fresh.join(&first, "alice").await;
    first
        .publisher(&app)
        .trigger(&["presence-team"], "after-failover", &json!(true), None)
        .await
        .unwrap();
    assert_eq!(fresh.until("after-failover").await, true);
}
