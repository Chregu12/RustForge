# rf-mail

Build and deliver mail with RustForge. The synchronous mail facade uses the
filesystem mailbox by default and can be configured for SMTP. The same mail
can also be sent with the asynchronous `Mailer` trait.

## Deliver a local EML file

```rust
use rf_mail::{Address, FileMailer, MailBuilder, MailResult};
use std::path::PathBuf;

fn deliver_fixture() -> MailResult<PathBuf> {
    let mail = MailBuilder::new()
        .from(Address::with_name("sender@example.test", "Jörg, Zürich"))
        .to("recipient@example.test")
        .subject("Rechnung für Élodie")
        .text("Vielen Dank für Ihre Bestellung.")
        .html("<p>Vielen Dank für Ihre Bestellung.</p>")
        .attach_data(vec![0, 255, 1], "Übersicht.bin", "application/octet-stream")
        .build()?;

    FileMailer::new("mailbox").deliver(&mail)
}
```

File, SMTP, and sendmail use the same Lettre MIME rendering. It encodes Unicode
subjects and display names, writes plain text and HTML as alternatives, and
wraps attachments as a mixed multipart message. The file mailbox retains
`Bcc` for local inspection. SMTP and sendmail carry blind recipients in the
envelope. [Internet message format](https://www.rfc-editor.org/rfc/rfc5322.html) ·
[Unicode mail headers](https://www.rfc-editor.org/rfc/rfc2047.html) ·
[Attachment filename encoding](https://www.rfc-editor.org/rfc/rfc2231.html)

`MailBuilder` and these transports validate recipient and sender addresses,
the subject, body presence, and attachment metadata. Address fields take
a mailbox address, with any display name supplied separately via
`Address::with_name`. Control characters in header fields and path separators
in attachment names are rejected.

A file delivery writes a private temporary file inside the configured mailbox,
flushes the contents, and publishes a unique `.eml` path without overwriting
an existing file. Concurrent deliveries of the same message produce separate
files. Use a mailbox directory controlled by the application. On Unix, newly
created directories are private to the process user. Existing directories
retain their permissions. Publication requires local filesystem support for
renaming without replacement or linking. An interrupted delivery may leave an
ignored staging file. EML files contain message contents, including addresses
and any attachments.

Standard delivery logs report the transport and recipient count. `LogMailer`
is an explicit development capture backend that writes message contents to its
configured file.

## Failover and round-robin delivery

`MailManager::failover` always tries the first healthy configured transport.
`MailManager::round_robin` rotates the first choice across transports.
Both can try another provider after a transport error and retry previously
unavailable providers after a configured cooldown. `TransportPool` also accepts
existing `Arc<dyn Mailer>` values, including application-managed transports.
Keep suppression outside the pool, or apply the same policy to every member.
A provider may accept a message before the connection fails, so failover can
produce duplicate delivery. The local sendmail backend hands off MIME and the
envelope to a local executable, which owns the subsequent network delivery.

## Templates and attachments on a draft

Use the same template registry as `MailBuilder::view`. A draft can keep
plain-text and rendered HTML alternatives in one message.

```rust
use rf_mail::{facade::Mail, templates::register_template};
use serde_json::json;

register_template("export", "<p>Hello, {{name}}. Your export is attached.</p>")?;
Mail::to("recipient@example.test")
    .subject("Export ready")
    .text("Your export is attached.")
    .template("export", json!({ "name": "Ada" }))?
    .attach("reports/export.csv")?
    .attach("reports/readme.txt")?
    .send()?;
```

Templates are rendered and attachment files are read when configuring the
draft. Both operations return errors immediately. Each attachment stores
the file's basename and bytes, so the sender or worker can deliver it without
access to the original file. Use trusted application paths for attachments.

## SMTP, queued delivery and tests

Use `rf_mail::facade::Mail` for facade calls. Configure the worker process as
well as the HTTP service. `SmtpMailer::with_encryption` supports implicit TLS
and required STARTTLS. To trust a private certificate authority, construct
`SmtpMailer::with_private_roots(config, encryption, pem)` with its root PEM
and pass the transport to `Mail::use_smtp_transport`. This replaces the trust
store for that relay. The certificate still has to match the configured host.
The [loopback TLS test](../../scripts/test-smtp-tls.py) covers both modes and
rejection of an untrusted issuer.

For Tokio handlers, use `Mail::send_async(message).await`,
`Mail::to(address).send_async(message).await` or
`Mail::to(address).subject(subject).text(body).send_async().await`.
The fake recorder takes precedence, followed by SMTP and the local file
transport. The worker awaits SMTP directly. Dropping the send future can
close an unfinished SMTP exchange. A relay may already have accepted a
message when the caller times out. A local file write that has started
can also complete after cancellation.

With the `queue` feature, configure a durable `rf_queue::Jobs` connection,
register `rf_mail::queue::SendMailJob` in the worker and call
`Mail::queue(message).await`, `Mail::later(delay, message).await`, or
`draft.queue().await` instead of `draft.send()`. Without the `queue` feature,
`draft.queue().await` returns a configuration error unless a mail fake is
active. A fake records the queue intent without sending the draft. Queue
records contain rendered mail and recipient details. Restrict queue and
failure-store access. A successful enqueue confirms acceptance by the
driver. Use a provider idempotency strategy where duplicate delivery matters.

An injected `MailQueue` uses its own driver and mailer. Its
`process_report().await` result counts delivered and dead-lettered messages
for that drain pass. Delayed jobs and retries can still be pending.

For concurrent tests use `Mail::with_fake(|recorder| async move { ... }).await`
and check the recorder's sent and queued messages separately. The recorder
belongs to that async scope. A separately spawned worker needs its own fake
or an injected test transport.

## Verification

```sh
cargo test --offline --locked -p rf-mail --features queue
python3 scripts/test-smtp-tls.py
```

The tests cover concurrent file delivery, Unicode multipart and attachment
rendering, and a real SMTP exchange with a local fixture. Existing tests that
require a separately configured SMTP sink are ignored by default.

MIT OR Apache-2.0.

## Mailgun bounce handling

Enable `bounce-sql` to use `SqlBounceStore` with SQLite or PostgreSQL. Create a
store per sending account and pass the account's Mailgun HTTP webhook signing
key to `MailgunBounceHandler`. Expose a TLS-protected endpoint and pass the JSON
body to `handle`. Respond with 200 for recorded, ignored and duplicate
deliveries. Use `BounceError::mailgun_status` for rejection or retry status.

Mailgun signs a timestamp and token. The store transaction binds the token
to the received payload and deduplicates the provider event by UTC date and
event ID. Configure the accepted age for the provider's retry window.
Keep receipts for at least that window before pruning them with
`SqlBounceStore::prune_receipts_before`. Schedule application-specific retention
for bounce history and preserve suppression records until an operator
confirms a mailbox can receive mail again.

`SuppressionMailer` wraps a configured transport such as SMTP. It checks all
envelope recipients and stops delivery before handing the message to the
transport if a permanent SMTP bounce or spam complaint suppressed a recipient.
Temporary and infrastructure failures remain visible as bounce events and
do not suppress a mailbox. Queue workers mark suppression as terminal.

### Postmark bounce and complaint webhooks

Enable `postmark,bounce` and use `PostmarkBounceHandler` with the expected
server ID, stream, dedicated Basic credentials, accepted event age and
`BounceStore`. Use a TLS endpoint with Postmark's approved sender IP ranges.
Choose an age that covers Postmark's retry window. Return HTTP 200 after
`Recorded`, `Duplicate`, or `Ignored` and map errors with
`BounceError::postmark_status`.

Hard bounces and spam complaints enter the same suppression policy as other
provider events. Temporary failures are recorded. The handler stores the
normalized event and rejects conflicting deliveries with the same scoped
provider ID. Use `bounce-sql` with SQLite or PostgreSQL for atomic persistence.

```sh
cargo test --locked -p rf-mail --features postmark,bounce-sql --test postmark_bounce
```

### Signed SendGrid batches

Enable `sendgrid-bounce` and configure `SendGridBounceHandler` with the
base64 public verification key from SendGrid's signed event webhook settings.
Pass the timestamp and signature headers and the exact raw request body before
JSON parsing. The handler verifies each batch with P-256 ECDSA, enforces its
accepted age and records recognized events with stable event receipts.
Each event and its receipt persist atomically. If the handler stops halfway
through a batch, a retry deduplicates events already written. Explicit hard
bounces and spam complaints suppress recipients. Blocked and deferred
deliveries are recorded. Acknowledge successful delivery with HTTP 200 and
map failure responses with `BounceError::sendgrid_status`.

The local fixture uses the OpenSSL CLI to create and sign test batches. It
sends them over loopback and verifies durable deduplication and suppression.

```sh
cargo test --locked -p rf-mail --features sendgrid-bounce,bounce-sql \\
  --test sendgrid_bounce -- --ignored
```

### Signed Amazon SES notifications over SNS

Enable `ses-bounce` and configure `bounce::SesBounceHandler` for the exact
topic ARN. Configure the SNS topic with `SignatureVersion=2`, and keep SNS
raw message delivery disabled so the request includes its signed envelope.
Pass the original request body to `handle`. Use `BounceError::sns_status`
for failures and HTTP 200 after the handler returns a report. The signed SNS
timestamp controls replay age. Set that window to cover the topic's retry
policy. Use a separate SNS topic and suppression-store namespace per sending
account and restrict publisher permissions to the intended SES source.

The handler verifies the exact regional certificate URL, X.509 chain and
hostname, and SNS RSA-SHA256 signature before parsing the embedded event.
The certificate fetch uses TLS 1.3 with pure ML-KEM768 and has no redirects.
If an AWS certificate endpoint cannot negotiate pure ML-KEM or does not serve
the required intermediates, configure `with_certificate_mirror` to serve the
regional AWS certificate and its chain from a pure ML-KEM HTTPS origin. The
mirror's transport CA can be private. The signing chain is still verified for
the regional AWS hostname. Keep the mirror current through certificate rotation.
Subscription confirmation messages are verified and acknowledged without
following their links. Confirm the subscription through your AWS management
workflow.

`Bounce` and `Complaint` are normalized by recipient. Hard mailbox bounces
and actionable complaints suppress recipients. Unsubscribes are recorded for
the application's list-management workflow. Transient and undetermined bounces
are recorded without suppression. Receipts allow a retry to finish recording
remaining recipients. SES can report several candidates for an anonymized
complaint. Send one message per recipient if individual attribution matters.

The local fixture signs independent SNS-format messages with OpenSSL, verifies
HTTP handling and SQLite storage, and checks certificate-fetch handshakes.

```sh
python3 scripts/test-service-transports.py --suite sns
```

[AWS SNS signature verification](https://docs.aws.amazon.com/sns/latest/dg/sns-verify-signature-of-message.html) ·
[Amazon SES event contents](https://docs.aws.amazon.com/ses/latest/dg/event-publishing-retrieving-sns-contents.html)


## TLS transport

Authenticated SMTP and STARTTLS require TLS 1.3 with pure ML-KEM768.
Use `SmtpMailer::with_private_roots` to verify a private relay. Credentials
are sent after the handshake. Built-in HTTP provider transports use the same
key agreement policy. A configured SMTP relay or HTTP provider must offer
pure ML-KEM768. Custom `Mailer` implementations own their transport.

`MailManager::from_env` accepts `SMTP_ENCRYPTION` (`tls`, `starttls`, or
`none`) and `SMTP_TIMEOUT_SECONDS`. With no encryption override, submission
ports 25, 587, and 2587 require STARTTLS. Other ports use implicit TLS.
Plaintext is available only by explicitly choosing it for an unauthenticated
loopback relay. To configure these choices in code use
`SmtpMailer::from_env_config` with `SmtpEnvConfig`.
