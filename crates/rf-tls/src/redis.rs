//! Enforce the shared policy before opening Redis connections.

use redis::{ConnectionAddr, ConnectionInfo, IntoConnectionInfo};

/// Validate the transport and install the pure ML-KEM provider for TLS URLs.
///
/// Plain TCP is intended for an explicitly selected local Redis fixture.
/// Unix-domain sockets stay local to the machine.
pub fn connection_info(url: &str) -> redis::RedisResult<ConnectionInfo> {
    checked_info(url.into_connection_info()?)
}

fn local_ip(host: &str) -> Option<std::net::IpAddr> {
    if host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("localhost.") {
        return Some(std::net::Ipv4Addr::LOCALHOST.into());
    }
    host.trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()
        .map(|ip| ip.to_canonical())
        .filter(std::net::IpAddr::is_loopback)
}

fn checked_info(mut info: ConnectionInfo) -> redis::RedisResult<ConnectionInfo> {
    validate(&info)?;
    if let ConnectionAddr::Tcp(host, _) = &mut info.addr {
        // Pin plaintext fixtures to a literal loopback destination.
        *host = local_ip(host)
            .expect("plaintext address validated")
            .to_string();
    }
    Ok(info)
}

/// Validate an already parsed connection before passing it to Redis.
pub fn validate(info: &ConnectionInfo) -> redis::RedisResult<()> {
    match &info.addr {
        ConnectionAddr::TcpTls {
            insecure: false, ..
        } => crate::install_default_provider().map_err(|_| {
            redis::RedisError::from((
                redis::ErrorKind::InvalidClientConfig,
                "Could not install Redis TLS ML-KEM policy",
            ))
        }),
        ConnectionAddr::Tcp(host, _) if local_ip(host).is_some() => Ok(()),
        ConnectionAddr::Unix(_) => Ok(()),
        _ => Err(redis::RedisError::from((
            redis::ErrorKind::InvalidClientConfig,
            "Redis network connections require verified pure ML-KEM TLS",
        ))),
    }
}

/// A cluster node connection which applies the transport policy at connect time,
/// including nodes discovered through slot refresh and redirects.
#[cfg(feature = "redis-cluster")]
#[derive(Clone)]
pub struct ClusterNode(redis::aio::MultiplexedConnection);

#[cfg(feature = "redis-cluster")]
impl redis::cluster_async::Connect for ClusterNode {
    fn connect_with_config<'a, T>(
        info: T,
        config: redis::AsyncConnectionConfig,
    ) -> redis::RedisFuture<'a, Self>
    where
        T: IntoConnectionInfo + Send + 'a,
    {
        Box::pin(async move {
            let info = checked_info(info.into_connection_info()?)?;
            let connection = <redis::aio::MultiplexedConnection as redis::cluster_async::Connect>::connect_with_config(info, config).await?;
            Ok(Self(connection))
        })
    }
}

#[cfg(feature = "redis-cluster")]
impl redis::aio::ConnectionLike for ClusterNode {
    fn req_packed_command<'a>(
        &'a mut self,
        cmd: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        self.0.req_packed_command(cmd)
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        self.0.req_packed_commands(cmd, offset, count)
    }

    fn get_db(&self) -> i64 {
        self.0.get_db()
    }
}

#[cfg(feature = "redis-cluster")]
pub type ClusterConnection = redis::cluster_async::ClusterConnection<ClusterNode>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_fixture_addresses_are_pinned_without_changing_login_or_db() {
        for (host, expected) in [
            ("localhost", "127.0.0.1"),
            ("127.0.0.1", "127.0.0.1"),
            ("[::ffff:127.0.0.1]", "127.0.0.1"),
            ("[::1]", "::1"),
        ] {
            let info =
                connection_info(&format!("redis://fixture:fixture-only@{host}:16379/4")).unwrap();
            assert_eq!(info.addr, ConnectionAddr::Tcp(expected.into(), 16379));
            assert_eq!(info.redis.db, 4);
            assert_eq!(info.redis.username.as_deref(), Some("fixture"));
            assert_eq!(info.redis.password.as_deref(), Some("fixture-only"));
        }
        for host in ["example.invalid", "192.0.2.10", "[::ffff:192.0.2.10]"] {
            assert_eq!(
                connection_info(&format!("redis://{host}:16379/"))
                    .unwrap_err()
                    .kind(),
                redis::ErrorKind::InvalidClientConfig,
            );
        }
    }
}
