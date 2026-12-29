# RustForge TLS and key encapsulation

The TLS helpers use TLS 1.3 with one pure key agreement group. The default is
ML-KEM-768. Choose `TlsKeyExchange::PureMlKem1024` when both peers support it.
A peer with only a hybrid group, classical key agreement, or TLS 1.2 fails the
handshake. These groups use the IETF TLS ML-KEM wire format implemented by
rustls with AWS-LC and [OpenSSL 3.5 or newer](https://docs.openssl.org/3.5/man3/SSL_CONF_cmd/).
The peer must explicitly support the selected pure group. ML-KEM itself is specified in
[NIST FIPS 203](https://csrc.nist.gov/pubs/fips/203/final), and the pure TLS
groups use the [IETF TLS ML-KEM
Internet-Draft](https://datatracker.ietf.org/doc/draft-ietf-tls-mlkem/).

## Clients and servers

Enable the `reqwest` feature for `http_client()` or `http_client_builder()`.
These use the Mozilla root set, require normal HTTPS name and chain validation,
disable TLS resumption, and disable redirects by default. You can use explicit
HTTP URLs for cleartext fixtures. Set `https_only(true)` for an HTTPS-only
transport. For configurable service URLs, `http_client_builder_for(&url)`
requires HTTPS for an HTTPS endpoint and bypasses proxies for loopback HTTP.
Keep the builder scoped to the validated endpoint. General-purpose reqwest
builders expose their underlying transport configuration to the caller.

For custom trust, use `roots_from_pem` or a rustls root store. For a client
identity, use `client_config_builder(policy)` and the rustls mTLS API.
`server_config(policy, certificate_path, key_path)` loads PEM files and
disables session tickets, resumption, and early data. For a server that verifies
client certificates, use `server_config_builder(policy)`, configure the client
verifier, then call `disable_server_resumption`. Use compatible signatures and
certificates on the peer.
Pure post-quantum key agreement and the signature algorithms used for endpoint
authentication are separate settings.

`install_default_provider()` applies to dependencies that obtain the
process-wide rustls provider for this version of rustls. Call it at startup
before initializing those libraries and propagate any error. It fails if
another provider has already been installed. Dependencies that configure their
own provider or use native TLS need their own explicit integration.

## Data exchange outside TLS

`DecapsulationKey::generate` creates an AWS-LC ML-KEM key. Transport its
`public_key()` bytes through an authenticated mechanism. The sender calls
`encapsulate` and transmits its `ciphertext`. The recipient calls `decapsulate`
with the private key. Both sides use the AWS-LC `SharedSecret` as input to the
protocol's KDF, binding the relevant transcript and context. Authenticate the
result with the established protocol's AEAD or key confirmation. A KEM alone
does not authenticate the peer or encrypt application data.

## Tests

`cargo test --locked -p rf-tls --features reqwest` runs real loopback TLS
connections with generated certificates. The tests exercise both pure groups,
hostname and trust verification, and rejection of hybrid, classical, and TLS 1.2
peers. The HTTP client extension includes an independent OpenSSL mTLS fixture.

### AWS and Redis adapters

Enable `aws-smithy` for `aws::http_client` or
`aws::http_client_for_endpoint`. Install the returned client through the
AWS SDK's `http_client` configuration. It preserves signed request paths,
streams bodies and uses the SDK's connector timeout settings. A configured
emulator endpoint may explicitly use HTTP on a literal loopback IP.

Enable `redis` and call `redis::connection_info` before creating a pool or
a Redis subscription connection. The helper installs the process-wide
provider for encrypted URLs and rejects insecure certificate modes.
Plain TCP is available to explicit loopback endpoints. Redis obtains trust
roots through its configured certificate store.

```sh
cargo test --locked -p rf-tls --features aws-smithy --lib smithy_connector
cargo test --locked -p rf-tls --test loopback_proxy --no-run
```

The ignored `run_loopback_proxy` test can run as a fixture subprocess. Set
`RF_TLS_FIXTURE_LISTEN` and `RF_TLS_FIXTURE_TARGET` to loopback socket
addresses and `RF_TLS_FIXTURE_CA` to the PEM output file for the generated
certificate. Set `RF_TLS_FIXTURE_GROUP` to `MLKEM768`, `X25519`, or
`X25519MLKEM768`. The reference tests confirm the negotiated group and use
the proxy to run application protocols against local services.

### Run the local service fixtures

Run these from the repository root with Python 3.9 or newer, the Rust
toolchain, and the dependencies already available to Cargo. The runner builds
only the selected tests and defaults to offline builds. Each service binds to
loopback and uses disposable credentials, trust roots, and data. Pass `--logs`
with a new directory when retaining fixture startup and handshake records.

```sh
CARGO_BUILD_JOBS=1 python3 scripts/test-service-transports.py \
  --suite redis --suite memcached --suite echo --suite smtp --suite sns \
  --redis-server /usr/bin/redis-server --memcached /usr/bin/memcached \
  --openssl /usr/bin/openssl --logs /tmp/rustforge-transport-check
```

The Memcached sidecar fixture requires an OpenSSL release with pure ML-KEM
support, such as OpenSSL 3.5 or newer. The signed SES/SNS fixture also uses
the OpenSSL CLI. The cloud suite requires local Rclone and ElasticMQ binaries.
Choose a supplied standalone JAR and Java runtime, or an already loaded
Docker image identified by an immutable digest or image ID. The runner does
not pull container images.

```sh
python3 scripts/test-service-transports.py --suite cloud \
  --rclone /usr/bin/rclone --elasticmq-jar /path/to/elasticmq-server.jar
```
