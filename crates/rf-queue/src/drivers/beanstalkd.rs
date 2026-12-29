//! Native Beanstalkd tube driver with connection-bound reservations.

use crate::{JobMetadata, JobOutcome, JobReservation, Queue, QueueError, QueueResult};
use async_trait::async_trait;
use rf_tls::rustls::{pki_types::ServerName, ClientConfig, RootCertStore};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::Mutex,
    task::AbortHandle,
    time::{sleep_until, timeout, Instant},
};
use tokio_rustls::TlsConnector;
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_FRAME: usize = 65_535;
const MAX_LEGACY_RESERVATIONS: usize = 1024;
const TTR_MARGIN: u64 = 5;

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

enum Endpoint {
    Loopback(SocketAddr),
    #[cfg(unix)]
    Unix(std::path::PathBuf),
    Tls(SocketAddr, ServerName<'static>, Arc<ClientConfig>),
}

impl Endpoint {
    async fn open(&self) -> QueueResult<Connection> {
        let socket: Box<dyn Io> = timeout(TIMEOUT, async {
            match self {
                Self::Loopback(address) => {
                    Ok(Box::new(TcpStream::connect(address).await?) as Box<dyn Io>)
                }
                #[cfg(unix)]
                Self::Unix(path) => {
                    Ok(Box::new(tokio::net::UnixStream::connect(path).await?) as Box<dyn Io>)
                }
                Self::Tls(address, name, config) => {
                    let socket = TcpStream::connect(address).await?;
                    let tls = TlsConnector::from(config.clone())
                        .connect(name.clone(), socket)
                        .await?;
                    Ok(Box::new(tls) as Box<dyn Io>)
                }
            }
        })
        .await
        .map_err(|_| backend("Beanstalkd connection timed out"))?
        .map_err(|_: std::io::Error| backend("Beanstalkd connection failed"))?;
        Ok(Connection(BufReader::new(socket)))
    }
}

struct Connection(BufReader<Box<dyn Io>>);

impl Connection {
    async fn request(
        &mut self,
        line: &str,
        body: Option<&[u8]>,
        wait: Duration,
    ) -> QueueResult<String> {
        timeout(wait, async {
            self.0.write_all(line.as_bytes()).await?;
            self.0.write_all(b"\r\n").await?;
            if let Some(body) = body {
                self.0.write_all(body).await?;
                self.0.write_all(b"\r\n").await?;
            }
            let mut response = Vec::new();
            (&mut self.0)
                .take(513)
                .read_until(b'\n', &mut response)
                .await?;
            if response.len() > 512 || !response.ends_with(b"\r\n") {
                return Err(std::io::Error::other("invalid response line"));
            }
            response.truncate(response.len() - 2);
            String::from_utf8(response).map_err(std::io::Error::other)
        })
        .await
        .map_err(|_| backend("Beanstalkd request timed out"))?
        .map_err(|_| backend("Invalid or incomplete Beanstalkd response"))
    }

    async fn body(&mut self, size: usize) -> QueueResult<Vec<u8>> {
        if size > MAX_FRAME {
            return Err(backend("Beanstalkd response exceeds the frame limit"));
        }
        let mut body = vec![0; size + 2];
        timeout(TIMEOUT, self.0.read_exact(&mut body))
            .await
            .map_err(|_| backend("Beanstalkd body timed out"))?
            .map_err(|_| backend("Incomplete Beanstalkd body"))?;
        if !body.ends_with(b"\r\n") {
            return Err(backend("Invalid Beanstalkd frame separator"));
        }
        body.truncate(size);
        Ok(body)
    }

    async fn expect(&mut self, line: &str, expected: &str) -> QueueResult<()> {
        if self.request(line, None, TIMEOUT).await? == expected {
            Ok(())
        } else {
            Err(backend("Unexpected Beanstalkd command reply"))
        }
    }

    async fn stats(&mut self, line: &str) -> QueueResult<Option<String>> {
        let response = self.request(line, None, TIMEOUT).await?;
        if response == "NOT_FOUND" {
            return Ok(None);
        }
        let length = response
            .strip_prefix("OK ")
            .and_then(|length| length.parse().ok())
            .ok_or_else(|| backend("Invalid Beanstalkd stats reply"))?;
        let bytes = self.body(length).await?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| backend("Invalid Beanstalkd stats data"))
    }
}

pub(crate) struct Delivery {
    owner: Uuid,
    server_id: u64,
    metadata: JobMetadata,
    until: Instant,
    state: Arc<Mutex<Option<Connection>>>,
    expiry: AbortHandle,
}

impl Delivery {
    fn new(
        owner: Uuid,
        server_id: u64,
        metadata: JobMetadata,
        until: Instant,
        connection: Connection,
    ) -> Self {
        let state = Arc::new(Mutex::new(Some(connection)));
        let reservation = Arc::downgrade(&state);
        // The dedicated connection releases the job on close, even if the
        // broker has missed the reservation's timeout and a receipt is retained.
        let expiry = tokio::spawn(async move {
            sleep_until(until).await;
            if let Some(reservation) = reservation.upgrade() {
                reservation.lock().await.take();
            }
        })
        .abort_handle();
        Self {
            owner,
            server_id,
            metadata,
            until,
            state,
            expiry,
        }
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        self.expiry.abort();
    }
}

/// A Beanstalkd queue. Clone via an outer Arc and use receipt-based workers
/// so dropping a cancelled reservation closes its dedicated connection.
pub struct BeanstalkdQueue {
    endpoint: Endpoint,
    owner: Uuid,
    default_tube: String,
    poll: u32,
    dead_letter: Option<String>,
    legacy: Mutex<HashMap<Uuid, Arc<Delivery>>>,
}

impl BeanstalkdQueue {
    pub fn loopback(address: SocketAddr, tube: &str) -> QueueResult<Self> {
        if !address.ip().is_loopback() {
            return Err(config(
                "Plaintext Beanstalkd requires a literal loopback address",
            ));
        }
        Self::new(Endpoint::Loopback(address), tube)
    }

    #[cfg(unix)]
    pub fn unix(path: impl Into<std::path::PathBuf>, tube: &str) -> QueueResult<Self> {
        Self::new(Endpoint::Unix(path.into()), tube)
    }

    pub fn tls(
        address: SocketAddr,
        name: &str,
        tube: &str,
        roots: RootCertStore,
    ) -> QueueResult<Self> {
        let name = ServerName::try_from(name.to_owned())
            .map_err(|_| config("Invalid Beanstalkd TLS server name"))?;
        let tls = rf_tls::client_config(rf_tls::TlsKeyExchange::default(), roots)
            .map_err(|_| config("Could not configure pure ML-KEM for Beanstalkd"))?;
        Self::new(Endpoint::Tls(address, name, Arc::new(tls)), tube)
    }

    fn new(endpoint: Endpoint, tube: &str) -> QueueResult<Self> {
        validate_tube(tube)?;
        Ok(Self {
            endpoint,
            owner: Uuid::new_v4(),
            default_tube: tube.into(),
            poll: 1,
            dead_letter: None,
            legacy: Mutex::new(HashMap::new()),
        })
    }

    pub fn with_poll_seconds(mut self, seconds: u32) -> QueueResult<Self> {
        if seconds > 60 {
            return Err(config(
                "Beanstalkd polling must be between zero and sixty seconds",
            ));
        }
        self.poll = seconds;
        Ok(self)
    }

    /// Route terminal failures to a dedicated tube, or leave them buried
    /// on their original tube when no dead-letter tube is configured.
    pub fn with_dead_letter_tube(mut self, name: &str) -> QueueResult<Self> {
        validate_tube(name)?;
        if name == self.default_tube {
            return Err(config("Beanstalkd dead-letter tube must be distinct"));
        }
        self.dead_letter = Some(name.into());
        Ok(self)
    }

    fn tube<'a>(&'a self, name: &'a str) -> QueueResult<&'a str> {
        let name = if name.is_empty() || name == "default" {
            &self.default_tube
        } else {
            name
        };
        validate_tube(name)?;
        Ok(name)
    }

    async fn send(&self, tube: &str, metadata: &JobMetadata, delay: u32) -> QueueResult<()> {
        metadata.require_unrestricted_enqueue()?;
        if metadata
            .backoff_secs
            .iter()
            .any(|delay| u32::try_from(*delay).is_err())
        {
            return Err(config("Beanstalkd retry delay is out of range"));
        }
        let ttr = server_ttr(metadata)?;
        let body =
            serde_json::to_vec(metadata).map_err(|_| config("Could not encode Beanstalkd job"))?;
        if body.len() > MAX_FRAME {
            return Err(config("Beanstalkd job exceeds the 65,535 byte frame size"));
        }
        let mut connection = self.endpoint.open().await?;
        connection
            .expect(&format!("use {tube}"), &format!("USING {tube}"))
            .await?;
        let command = format!("put {} {delay} {ttr} {}", priority(metadata), body.len());
        let result = connection.request(&command, Some(&body), TIMEOUT).await?;
        if result
            .strip_prefix("INSERTED ")
            .and_then(|id| id.parse::<u64>().ok())
            .is_some()
        {
            Ok(())
        } else {
            Err(backend(
                "Beanstalkd did not insert the job as ready or delayed",
            ))
        }
    }

    async fn receive(&self, tube: &str) -> QueueResult<Option<Arc<Delivery>>> {
        let mut connection = self.endpoint.open().await?;
        if tube != "default" {
            connection
                .expect(&format!("watch {tube}"), "WATCHING 2")
                .await?;
            connection.expect("ignore default", "WATCHING 1").await?;
        }
        let response = connection
            .request(
                &format!("reserve-with-timeout {}", self.poll),
                None,
                TIMEOUT + Duration::from_secs(self.poll.into()),
            )
            .await?;
        if response == "TIMED_OUT" {
            return Ok(None);
        }
        let (id, length) = response
            .strip_prefix("RESERVED ")
            .and_then(|fields| fields.split_once(' '))
            .and_then(|(id, length)| Some((id.parse::<u64>().ok()?, length.parse::<usize>().ok()?)))
            .ok_or_else(|| backend("Invalid Beanstalkd reserve reply"))?;
        let mut metadata = match JobMetadata::from_bytes(&connection.body(length).await?) {
            Ok(metadata) => metadata,
            Err(error) => {
                connection.expect(&format!("bury {id} 0"), "BURIED").await?;
                return Err(error);
            }
        };
        let stats = connection
            .stats(&format!("stats-job {id}"))
            .await?
            .ok_or_else(|| backend("Beanstalkd reservation was lost"))?;
        metadata.attempts = metadata
            .attempts
            .saturating_add(stat(&stats, "reserves")?.saturating_sub(1));
        metadata.queue = tube.into();
        let ttr = stat(&stats, "ttr")?;
        if u64::from(ttr) < u64::from(server_ttr(&metadata)?) {
            connection
                .expect(&format!("bury {id} {}", priority(&metadata)), "BURIED")
                .await?;
            return Err(config(
                "Beanstalkd reservation has less TTR than the local worker requires",
            ));
        }
        let now = Instant::now();
        connection.expect(&format!("touch {id}"), "TOUCHED").await?;
        let delivery = Arc::new(Delivery::new(
            self.owner,
            id,
            metadata,
            now + Duration::from_secs(u64::from(ttr)),
            connection,
        ));
        if delivery.metadata.attempts > delivery.metadata.max_retries
            || delivery
                .metadata
                .max_attempts
                .is_some_and(|limit| delivery.metadata.attempts >= limit)
            || delivery
                .metadata
                .retry_until
                .is_some_and(|until| time::OffsetDateTime::now_utc() >= until)
        {
            self.finish(
                &delivery,
                JobOutcome::Failed("Beanstalkd retry budget exhausted".into()),
                None,
            )
            .await?;
            return Ok(None);
        }
        Ok(Some(delivery))
    }

    async fn finish(
        &self,
        delivery: &Delivery,
        outcome: JobOutcome,
        delay: Option<Duration>,
    ) -> QueueResult<()> {
        if delivery.owner != self.owner {
            return Err(config("Beanstalkd receipt belongs to a different queue"));
        }
        let delay = if matches!(outcome, JobOutcome::Retry(_)) {
            let attempt = delivery.metadata.attempts.saturating_add(1);
            Some(seconds(
                delay
                    .or_else(|| delivery.metadata.retry_backoff(attempt))
                    .unwrap_or_default(),
            )?)
        } else {
            None
        };
        let connection = delivery.state.lock().await.take();
        delivery.expiry.abort();
        let mut connection = connection
            .filter(|_| Instant::now() < delivery.until)
            .ok_or_else(|| QueueError::JobNotFound("Beanstalkd reservation expired".into()))?;
        let id = delivery.server_id;
        let priority = priority(&delivery.metadata);
        match outcome {
            JobOutcome::Completed => {
                // Delete alone can act on a ready job. Touch proves that
                // this socket still owns the receipt and renews its TTR.
                connection.expect(&format!("touch {id}"), "TOUCHED").await?;
                connection.expect(&format!("delete {id}"), "DELETED").await
            }
            JobOutcome::Retry(_) => {
                connection
                    .expect(
                        &format!("release {id} {priority} {}", delay.unwrap()),
                        "RELEASED",
                    )
                    .await
            }
            JobOutcome::Failed(error) => {
                if let Some(tube) = self
                    .dead_letter
                    .as_deref()
                    .filter(|tube| *tube != delivery.metadata.queue)
                {
                    connection.expect(&format!("touch {id}"), "TOUCHED").await?;
                    let mut metadata = delivery.metadata.clone();
                    metadata.last_error = Some(error);
                    metadata.queue = tube.into();
                    metadata.execute_at = None;
                    metadata.retry_until = None;
                    metadata.attempts = 0;
                    self.send(tube, &metadata, 0).await?;
                    connection.expect(&format!("touch {id}"), "TOUCHED").await?;
                    connection.expect(&format!("delete {id}"), "DELETED").await
                } else {
                    connection
                        .expect(&format!("bury {id} {priority}"), "BURIED")
                        .await
                }
            }
        }
    }

    async fn take_legacy(&self, job_id: &str) -> QueueResult<Arc<Delivery>> {
        let id = Uuid::parse_str(job_id).map_err(|_| config("Invalid Beanstalkd receipt ID"))?;
        self.legacy
            .lock()
            .await
            .remove(&id)
            .ok_or_else(|| QueueError::JobNotFound("Beanstalkd receipt not found".into()))
    }

    async fn counts(&self, queue: &str) -> QueueResult<[usize; 4]> {
        let tube = self.tube(queue)?;
        let Some(stats) = self
            .endpoint
            .open()
            .await?
            .stats(&format!("stats-tube {tube}"))
            .await?
        else {
            return Ok([0; 4]);
        };
        let result = ["ready", "delayed", "reserved", "buried"]
            .map(|kind| stat(&stats, &format!("current-jobs-{kind}")));
        let [ready, delayed, reserved, buried] = result;
        Ok([
            ready? as usize,
            delayed? as usize,
            reserved? as usize,
            buried? as usize,
        ])
    }
}

#[async_trait]
impl Queue for BeanstalkdQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        let tube = self.tube(&metadata.queue)?;
        let delay = metadata
            .execute_at
            .map(|scheduled| {
                Duration::try_from(scheduled - time::OffsetDateTime::now_utc()).unwrap_or_default()
            })
            .unwrap_or_default();
        self.send(tube, &metadata, seconds(delay)?).await?;
        Ok(metadata.id)
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        let Some(receipt) = self.receive(self.tube(queue)?).await? else {
            return Ok(None);
        };
        let mut legacy = self.legacy.lock().await;
        legacy.retain(|_, delivery| delivery.until > Instant::now());
        if legacy.len() >= MAX_LEGACY_RESERVATIONS {
            return Err(backend("Too many active Beanstalkd legacy reservations"));
        }
        let id = Uuid::new_v4();
        let mut metadata = receipt.metadata.clone();
        metadata.dispatch_id = Some(metadata.id);
        metadata.id = id.to_string();
        legacy.insert(id, receipt);
        Ok(Some(metadata))
    }

    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        Ok(self
            .receive(self.tube(queue)?)
            .await?
            .map(|delivery| JobReservation {
                beanstalkd_delivery: Some(delivery.clone()),
                ..delivery.metadata.clone().into()
            }))
    }

    async fn finish_job(
        &self,
        reservation: JobReservation,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        let delivery = reservation
            .beanstalkd_delivery
            .ok_or_else(|| config("Missing Beanstalkd receipt"))?;
        self.finish(&delivery, outcome, reservation.metadata.release_after)
            .await
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        let delivery = self.take_legacy(job_id).await?;
        self.finish(&delivery, JobOutcome::Completed, None).await
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        let delivery = self.take_legacy(job_id).await?;
        self.finish(&delivery, JobOutcome::Failed(error.into()), None)
            .await
    }

    async fn retry(&self, metadata: JobMetadata) -> QueueResult<()> {
        let delivery = self.take_legacy(&metadata.id).await?;
        self.finish(
            &delivery,
            JobOutcome::Retry(String::new()),
            metadata.release_after,
        )
        .await
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        Ok(self.counts(queue).await?.into_iter().sum())
    }

    async fn pending_size(&self, queue: &str) -> QueueResult<usize> {
        Ok(self.counts(queue).await?[0])
    }
    async fn delayed_size(&self, queue: &str) -> QueueResult<usize> {
        Ok(self.counts(queue).await?[1])
    }
    async fn reserved_size(&self, queue: &str) -> QueueResult<usize> {
        Ok(self.counts(queue).await?[2])
    }

    async fn clear(&self, _queue: &str) -> QueueResult<()> {
        Err(config("Beanstalkd has no atomic tube purge"))
    }
}

fn validate_tube(tube: &str) -> QueueResult<()> {
    if tube.is_empty()
        || tube.len() > 200
        || tube.starts_with('-')
        || !tube
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    {
        Err(config("Invalid Beanstalkd tube name"))
    } else {
        Ok(())
    }
}

fn stat(stats: &str, name: &str) -> QueueResult<u32> {
    stats
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == name).then(|| value.trim().parse().ok()).flatten()
        })
        .ok_or_else(|| backend("Missing Beanstalkd statistic"))
}

fn priority(metadata: &JobMetadata) -> u32 {
    // RustForge uses higher priority numbers first, Beanstalkd does the reverse.
    (i64::from(i32::MAX) - i64::from(metadata.priority)) as u32
}

fn server_ttr(metadata: &JobMetadata) -> QueueResult<u32> {
    u32::try_from(metadata.timeout_secs.saturating_add(TTR_MARGIN))
        .map_err(|_| config("Beanstalkd TTR out of range"))
}

fn seconds(duration: Duration) -> QueueResult<u32> {
    u32::try_from(
        duration
            .as_secs()
            .saturating_add(u64::from(duration.subsec_nanos() != 0)),
    )
    .map_err(|_| config("Beanstalkd delay out of range"))
}

fn config(message: &str) -> QueueError {
    QueueError::ConfigError(message.into())
}
fn backend(message: &str) -> QueueError {
    QueueError::Backend(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize, serde::Serialize)]
    struct TestJob;

    #[async_trait]
    impl crate::Job for TestJob {
        fn job_type(&self) -> &'static str {
            "beanstalk-lease-fixture"
        }

        async fn handle(&self) -> QueueResult<()> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn releases_the_connection_at_expiry_even_with_a_live_receipt() {
        let (socket, mut broker) = tokio::io::duplex(64);
        let delivery = Delivery::new(
            Uuid::new_v4(),
            1,
            JobMetadata::new(&TestJob).unwrap(),
            Instant::now() + Duration::from_secs(5),
            Connection(BufReader::new(Box::new(socket))),
        );

        assert!(timeout(Duration::from_secs(4), broker.read_u8())
            .await
            .is_err());
        let mut buffer = [0];
        assert_eq!(
            timeout(Duration::from_secs(2), broker.read(&mut buffer))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        drop(delivery);
    }
}
