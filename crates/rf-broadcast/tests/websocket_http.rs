//! Exercise the HTTP upgrade and subscription policy with actual socket clients.
use async_trait::async_trait;
use axum::Router;
use futures::{SinkExt, StreamExt};
use rf_broadcast::{
    authenticated_websocket_router, websocket_router, Broadcaster, Channel, ChannelAuthorizer,
    MemoryBroadcaster, SimpleEvent, WebSocketAuth,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error, Message},
    MaybeTlsStream, WebSocketStream,
};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Accounts;

#[async_trait]
impl WebSocketAuth for Accounts {
    async fn authenticate(&self, token: &str) -> Result<String, String> {
        match token {
            "test-a" => Ok("a".into()),
            "test-b" => Ok("b".into()),
            #[cfg(feature = "redis-backend")]
            "test-c" => Ok("c".into()),
            _ => Err("invalid credentials".into()),
        }
    }
}

#[async_trait]
impl ChannelAuthorizer for Accounts {
    async fn can_subscribe(&self, user: &String, channel: &Channel) -> bool {
        channel.is_public()
            || channel.name() == format!("private-{user}")
            || channel.name() == "presence-chat"
    }
}

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{addr}/ws")
}

async fn connect(url: &str, tokens: &[&str]) -> Result<Client, Error> {
    let mut req = url.into_client_request().unwrap();
    for token in tokens {
        req.headers_mut()
            .append("authorization", token.parse().unwrap());
    }
    let (client, _) = timeout(Duration::from_secs(5), connect_async(req))
        .await
        .unwrap()?;
    Ok(client)
}

async fn read(client: &mut Client) -> Value {
    let message = timeout(Duration::from_secs(3), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

async fn command(client: &mut Client, action: &str, channel: &str) -> Value {
    let payload = json!({"type":action, "channel":channel}).to_string();
    client.send(Message::Text(payload.into())).await.unwrap();
    read(client).await
}

#[tokio::test]
async fn public_endpoint_declines_private_and_presence_channels() {
    let broadcaster = Arc::new(MemoryBroadcaster::new());
    let url = serve(websocket_router(broadcaster.clone())).await;
    let mut socket = connect(&url, &[]).await.unwrap();
    for name in ["private-a", "presence-chat", ""] {
        assert_eq!(
            command(&mut socket, "subscribe", name).await["type"],
            "error"
        );
        assert!(broadcaster
            .connections(&Channel::new(name))
            .await
            .unwrap()
            .is_empty());
    }
    assert_eq!(
        command(&mut socket, "subscribe", "news").await["type"],
        "subscribed"
    );
    assert_eq!(
        command(&mut socket, "unsubscribe", "news").await["type"],
        "unsubscribed"
    );
    assert!(broadcaster
        .connections(&Channel::new("news"))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn authentication_precedes_upgrade_and_policy_controls_event_delivery() {
    let broadcaster = Arc::new(MemoryBroadcaster::new());
    let url = serve(authenticated_websocket_router(
        broadcaster.clone(),
        Arc::new(Accounts),
        Arc::new(Accounts),
    ))
    .await;
    for headers in [
        &[][..],
        &["Bearer invalid"],
        &["Basic test-a"],
        &["Bearer test-a", "Bearer test-b"],
    ] {
        match connect(&url, headers).await {
            Err(Error::Http(response)) => assert_eq!(response.status(), 401),
            _ => panic!("unexpected result for invalid authorization"),
        }
    }
    let mut a = connect(&url, &["Bearer test-a"]).await.unwrap();
    let mut b = connect(&url, &["bearer test-b"]).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            command(&mut a, "subscribe", "private-a").await["type"],
            "subscribed"
        );
    }
    assert_eq!(
        command(&mut b, "subscribe", "private-a").await["type"],
        "error"
    );
    let channel = Channel::new("private-a");
    assert_eq!(broadcaster.connections(&channel).await.unwrap().len(), 1);
    let event = SimpleEvent::new("order", json!({"id": 7}), vec![channel.clone()]);
    broadcaster.broadcast(&channel, &event).await.unwrap();
    assert_eq!(
        read(&mut a).await,
        json!({"type":"event","channel":"private-a","event":"order","data":{"id":7}})
    );
    assert!(timeout(Duration::from_millis(200), b.next()).await.is_err());

    let mut other_tab = connect(&url, &["Bearer test-a"]).await.unwrap();
    let room = Channel::new("presence-chat");
    for socket in [&mut a, &mut other_tab, &mut b] {
        assert_eq!(
            command(socket, "subscribe", room.name()).await["type"],
            "subscribed"
        );
    }
    assert_eq!(broadcaster.presence(&room).await.unwrap().len(), 2);
    a.close(None).await.unwrap();
    timeout(Duration::from_secs(3), async {
        while !broadcaster.connections(&channel).await.unwrap().is_empty()
            || broadcaster.connections(&room).await.unwrap().len() != 2
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(broadcaster.presence(&room).await.unwrap().len(), 2);
    assert_eq!(
        command(&mut other_tab, "unsubscribe", room.name()).await["type"],
        "unsubscribed"
    );
    let members = broadcaster.presence(&room).await.unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, "b");
}

#[cfg(feature = "redis-backend")]
mod redis_live {
    use super::*;
    use rf_broadcast::{authenticated_redis_websocket_router, RedisBroadcaster};

    struct DistributedPolicy {
        private: String,
        presence: String,
    }

    #[async_trait]
    impl ChannelAuthorizer for DistributedPolicy {
        async fn can_subscribe(&self, user: &String, channel: &Channel) -> bool {
            match channel {
                Channel::Public(_) => true,
                Channel::Private(name) => user == "a" && name == &self.private,
                Channel::Presence(name) => {
                    matches!(user.as_str(), "a" | "b") && name == &self.presence
                }
            }
        }
    }

    struct Node {
        socket: String,
        redis: Arc<RedisBroadcaster>,
    }

    async fn nodes() -> (Node, Node, Arc<DistributedPolicy>) {
        let url = redis_url();
        let suffix = uuid::Uuid::new_v4();
        let policy = Arc::new(DistributedPolicy {
            private: format!("private-orders:{suffix}"),
            presence: format!("presence-chat:{suffix}"),
        });
        (
            start_node(&url, policy.clone(), None).await,
            start_node(&url, policy.clone(), None).await,
            policy,
        )
    }

    fn redis_url() -> String {
        std::env::var("RF_BROADCAST_TEST_REDIS_URL")
            .expect("set RF_BROADCAST_TEST_REDIS_URL to a disposable Redis instance")
    }

    async fn start_node(
        url: &str,
        policy: Arc<DistributedPolicy>,
        lease: Option<Duration>,
    ) -> Node {
        let mut redis = RedisBroadcaster::new(url).await.unwrap();
        if let Some(lease) = lease {
            redis = redis.with_websocket_lease_timeout(lease).unwrap();
        }
        let redis = Arc::new(redis);
        let router =
            authenticated_redis_websocket_router(redis.clone(), Arc::new(Accounts), policy)
                .await
                .unwrap();
        Node {
            socket: serve(router).await,
            redis,
        }
    }

    async fn publish(node: &Node, channel: &Channel, event: &str) {
        node.redis
            .broadcast(
                channel,
                &SimpleEvent::new(event, json!({"order": 7}), vec![channel.clone()]),
            )
            .await
            .unwrap();
    }

    async fn expect_event(client: &mut Client, channel: &Channel, event: &str) {
        assert_eq!(
            read(client).await,
            json!({"type":"event","channel":channel.name(),"event":event,"data":{"order":7}})
        );
    }

    async fn eventually_connections(node: &Node, channel: &Channel, count: usize) {
        timeout(Duration::from_secs(3), async {
            while node.redis.connections(channel).await.unwrap().len() != count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    fn barrier_channel() -> Channel {
        Channel::public(format!("test-barrier-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn redis_websockets_deliver_private_events_only_to_authorized_clients() {
        let (first, second, policy) = nodes().await;
        match connect(&second.socket, &[]).await {
            Err(Error::Http(response)) => assert_eq!(response.status(), 401),
            _ => panic!("unauthenticated client upgraded"),
        }
        let mut owner = connect(&second.socket, &["Bearer test-a"]).await.unwrap();
        let mut denied = connect(&first.socket, &["Bearer test-b"]).await.unwrap();
        let channel = Channel::new(&policy.private);
        assert_eq!(
            command(&mut owner, "subscribe", channel.name()).await["type"],
            "subscribed"
        );
        assert_eq!(
            command(&mut denied, "subscribe", channel.name()).await,
            json!({"type":"error","message":"Channel access denied"})
        );
        assert_eq!(first.redis.connections(&channel).await.unwrap().len(), 1);

        let barrier = barrier_channel();
        assert_eq!(
            command(&mut denied, "subscribe", barrier.name()).await["type"],
            "subscribed"
        );
        publish(&first, &Channel::public(channel.name()), "wrong scope").await;
        publish(&first, &channel, "order.updated").await;
        publish(&first, &barrier, "barrier").await;
        expect_event(&mut owner, &channel, "order.updated").await;
        expect_event(&mut denied, &barrier, "barrier").await;

        assert_eq!(
            command(&mut owner, "unsubscribe", channel.name()).await["type"],
            "unsubscribed"
        );
        assert!(first.redis.connections(&channel).await.unwrap().is_empty());
        assert_eq!(
            command(&mut owner, "subscribe", barrier.name()).await["type"],
            "subscribed"
        );
        publish(&first, &channel, "after unsubscribe").await;
        publish(&first, &barrier, "after unsubscribe barrier").await;
        expect_event(&mut owner, &barrier, "after unsubscribe barrier").await;
        expect_event(&mut denied, &barrier, "after unsubscribe barrier").await;

        owner.close(None).await.unwrap();
        denied.close(None).await.unwrap();
        eventually_connections(&first, &barrier, 0).await;
    }

    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn redis_websocket_presence_tracks_distinct_users_and_disconnects_across_nodes() {
        let (first, second, policy) = nodes().await;
        let room = Channel::new(&policy.presence);
        let mut first_tab = connect(&first.socket, &["Bearer test-a"]).await.unwrap();
        let mut second_tab = connect(&second.socket, &["Bearer test-a"]).await.unwrap();
        let mut other_member = connect(&second.socket, &["Bearer test-b"]).await.unwrap();
        let mut denied = connect(&first.socket, &["Bearer test-c"]).await.unwrap();
        assert_eq!(
            command(&mut denied, "subscribe", room.name()).await["type"],
            "error"
        );
        assert!(second.redis.connections(&room).await.unwrap().is_empty());
        assert!(second.redis.presence(&room).await.unwrap().is_empty());

        for client in [&mut first_tab, &mut second_tab, &mut other_member] {
            assert_eq!(
                command(client, "subscribe", room.name()).await["type"],
                "subscribed"
            );
        }
        assert_eq!(first.redis.connections(&room).await.unwrap().len(), 3);
        let mut users: Vec<_> = second
            .redis
            .presence(&room)
            .await
            .unwrap()
            .into_iter()
            .map(|member| member.user_id)
            .collect();
        users.sort();
        assert_eq!(users, ["a", "b"]);

        let barrier = barrier_channel();
        assert_eq!(
            command(&mut denied, "subscribe", barrier.name()).await["type"],
            "subscribed"
        );
        publish(&second, &room, "chat.updated").await;
        publish(&second, &barrier, "barrier").await;
        for client in [&mut first_tab, &mut second_tab, &mut other_member] {
            expect_event(client, &room, "chat.updated").await;
        }
        expect_event(&mut denied, &barrier, "barrier").await;

        first_tab.close(None).await.unwrap();
        eventually_connections(&second, &room, 2).await;
        assert_eq!(first.redis.presence(&room).await.unwrap().len(), 2);
        assert_eq!(
            command(&mut second_tab, "unsubscribe", room.name()).await["type"],
            "unsubscribed"
        );
        let members = first.redis.presence(&room).await.unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].user_id, "b");
        other_member.close(None).await.unwrap();
        eventually_connections(&first, &room, 0).await;
        assert!(second.redis.presence(&room).await.unwrap().is_empty());

        denied.close(None).await.unwrap();
        eventually_connections(&first, &barrier, 0).await;
    }
    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn redis_presence_expires_after_worker_process_crash_and_renews_live_tabs() {
        const CHILD_ROOM: &str = "RF_BROADCAST_CRASH_TEST_ROOM";
        const TEST_NAME: &str =
            "redis_live::redis_presence_expires_after_worker_process_crash_and_renews_live_tabs";
        let url = redis_url();
        let lease = Duration::from_secs(3);
        let child_room = std::env::var(CHILD_ROOM).ok();
        let room = Channel::presence(
            child_room
                .clone()
                .unwrap_or_else(|| format!("presence-crash-{}", uuid::Uuid::new_v4())),
        );
        let policy = Arc::new(DistributedPolicy {
            private: String::new(),
            presence: room.name().to_owned(),
        });

        if child_room.is_some() {
            let node = start_node(&url, policy, Some(lease)).await;
            let mut crashed_tab = connect(&node.socket, &["Bearer test-a"]).await.unwrap();
            assert_eq!(
                command(&mut crashed_tab, "subscribe", room.name()).await["type"],
                "subscribed"
            );
            std::future::pending::<()>().await;
            return;
        }

        struct WorkerProcess(std::process::Child);
        impl Drop for WorkerProcess {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }

        let first = start_node(&url, policy.clone(), Some(lease)).await;
        let second = start_node(&url, policy, Some(lease)).await;
        let mut live_tab = connect(&first.socket, &["Bearer test-a"]).await.unwrap();
        let mut other_member = connect(&second.socket, &["Bearer test-b"]).await.unwrap();
        for client in [&mut live_tab, &mut other_member] {
            assert_eq!(
                command(client, "subscribe", room.name()).await["type"],
                "subscribed"
            );
        }

        let before: std::collections::HashSet<_> = first
            .redis
            .connections(&room)
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(before.len(), 2);
        let mut child = WorkerProcess(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--ignored", "--nocapture"])
                .env(CHILD_ROOM, room.name())
                .spawn()
                .unwrap(),
        );
        timeout(Duration::from_secs(8), async {
            loop {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "test worker exited before subscribing"
                );
                if first.redis.connections(&room).await.unwrap().len() == 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("child worker created a Redis presence lease");
        assert_eq!(second.redis.presence(&room).await.unwrap().len(), 2);
        child.0.kill().unwrap();
        assert!(!child.0.wait().unwrap().success());

        tokio::time::sleep(lease * 2).await;
        let after: std::collections::HashSet<_> = second
            .redis
            .connections(&room)
            .await
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(after, before, "only the killed worker's tab expired");
        let mut users: Vec<_> = first
            .redis
            .presence(&room)
            .await
            .unwrap()
            .into_iter()
            .map(|member| member.user_id)
            .collect();
        users.sort();
        assert_eq!(users, ["a", "b"]);
        publish(&first, &room, "after crash").await;
        expect_event(&mut live_tab, &room, "after crash").await;
        expect_event(&mut other_member, &room, "after crash").await;

        live_tab.close(None).await.unwrap();
        other_member.close(None).await.unwrap();
        eventually_connections(&first, &room, 0).await;
    }
}
