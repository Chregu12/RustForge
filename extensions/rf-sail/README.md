# rf-sail

`rf-sail` operates project-local Docker Compose stacks, generates a Vagrant VM
configuration, and serves development apps under `.localhost` domains.

## Docker Compose

Install Docker with the Compose v2 CLI. Put a `Sail.toml` beside your
application's Dockerfile. The configuration path is relative to the invoking
directory. `project_dir` is relative to the configuration file.

```toml
app_name = "notes"
app_port = 8000
dockerfile = "Dockerfile"
build_target = "development"
services = ["postgres", "redis"]
```

```sh
rf-sail generate
rf-sail up --build
rf-sail ps
rf-sail logs notes --follow
rf-sail exec notes cargo test -- --nocapture
rf-sail db-shell
rf-sail redis-cli
rf-sail down
```

Docker operations select a local Unix socket or Windows named pipe. If
`DOCKER_HOST` is set, it must name that type of local transport. Docker owns
image pulls and other registry or build dependencies. The application should
listen on its configured port inside the container.
Generated publications bind to `127.0.0.1`. The CLI preserves command
arguments as separate tokens, including tokens containing spaces. Use
`down --volumes` when you explicitly want to remove project volumes.
`generate` creates a Compose file. If a file already exists, Sail stops and
lets you inspect it before selecting a different `compose_file`.

## Vagrant VM

Install Vagrant and a compatible provider on the host. Select a box supported
by that provider and platform. The generated Vagrantfile attaches the project
at `/workspace` and runs your provisioner inside the guest.

```toml
# Sail.vm.toml
box_name = "debian/bookworm64"
memory = 2048
cpus = 2
provision = "provision.sh"

[[forwards]]
host = 8080
guest = 8000
```

```sh
rf-sail vm generate
rf-sail vm --allow-external-transport up
rf-sail vm --allow-external-transport status
rf-sail vm --allow-external-transport ssh
rf-sail vm --allow-external-transport provision
rf-sail vm --allow-external-transport halt
```

The provisioner is an existing script inside the project. Put guest packages,
runtime installation, and app setup in that script. Host forwards bind to
loopback. CPU and memory settings apply to VirtualBox. Vagrant itself handles
provider and architecture compatibility, box acquisition, and confirmation
during `rf-sail vm --allow-external-transport destroy`. Generation works
offline. Any invocation of Vagrant requires explicit acceptance of its
external transports, including its SSH connection.

For an already running Linux VM, invoke the same project hook inside the
guest. The command verifies the VM with `systemd-detect-virt` or the kernel’s
QEMU virt device-tree identifier. It runs as the current guest user,
uses the project directory as its working directory,
and sets `RF_SAIL_WORKSPACE`.

```sh
rf-sail vm guest-provision --allow-guest-provision
bash extensions/rf-sail/tests/debian_guest_smoke.sh /path/to/guest-native/rf-sail
```

The smoke script requires Bash in the guest. With Python 3 it also checks the streaming proxy. It uses a temporary workspace and loopback network sockets.

## Native ARM64 project VM

`rf-sail vm native` runs a project in a private Debian-compatible guest
without Vagrant or SSH. On an ARM64 macOS host it uses HVF. On ARM64 Linux it
uses KVM and requires access to `/dev/kvm`. The host needs Python 3.9 or later, QEMU and
`mke2fs`. Use a trusted, prebuilt ext4 guest image with the [RustForge guest
init](../../scripts/staging-vm/rf-guest-init), Bash, Python 3, `setpriv`, and
`setsid`. The guest also needs an ARM64 `rf-sail` binary. The operator requires
pins for these inputs and copies them into private state. It uses one vCPU and
896 MiB of memory. Linux KVM and macOS HVF use native ARM64 virtualization.
Supply a prepared guest image and matching ARM64 artifacts.

`Sail.native.json` takes the following settings. Supply real SHA-256 values
for an independently verified kernel, root image and native executable.
`qemu`, `mke2fs` and `firmware` are optional tool overrides.
`boot_timeout_secs` defaults to 60 and accepts 15 through 600 seconds.

```json
{
  "rootfs": {"path": "/trusted/debian.ext4", "sha256": "<sha256>"},
  "kernel": {"path": "/trusted/kernel", "sha256": "<sha256>"},
  "guest_sail": {"path": "/trusted/rf-sail-arm64", "sha256": "<sha256>"},
  "service": "serve.sh",
  "guest_port": 8443
}
```

Use a short private state path for the Unix control sockets. Select the
provisioner, foreground service script and application files explicitly.
`--file` selects the existing `Sail.vm.toml` and its provision hook. The import
rejects symlinks, special files, `.env` files and path traversal. The guest
copies only the selection from an immutable input disk. It has no host file
mounts and can keep working if the original project files change.

```sh
rf-sail vm --file Sail.vm.toml native --state /tmp/my-sail-vm prepare \
  --settings Sail.native.json --allow-project-import \
  --include provision.sh --include serve.sh --include app
rf-sail vm native --state /tmp/my-sail-vm start
rf-sail vm native --state /tmp/my-sail-vm status
rf-sail vm native --state /tmp/my-sail-vm stop
```

Provisioning runs once on the prepared disk. On every start, `serve.sh` runs
in the foreground as guest UID and GID 10000. It receives
`RF_SAIL_GUEST_BIND`, `RF_SAIL_GUEST_PORT` and `RF_SAIL_GUEST_DATA`. Bind at the
first two values and keep persistent files under the third. `stop` asks the
guest to terminate its service group and flush the writable disk. Restart by
calling `start` again. Prepare a separate state directory to import a new
project snapshot. Failed boots surface in `serial.log` in the host state
and `provision.log` or `service.log` under `/var/lib/rf-sail-native` on the
private guest disk. Only inspect the filesystem after the VM has stopped.

The guest has no network device by default. To forward a single service,
add `"forward": {"host_port": 9443, "server_name": "localhost", "ca":
{"path": "/trusted/service-ca.pem", "sha256": "<sha256>"}}` and include
`iproute2` in the guest image. The guest NIC is restricted and the host port
binds to `127.0.0.1`. The service must terminate TLS 1.3 with pure ML-KEM-768
and present the configured certificate identity. Start and status verify that
handshake before reporting the service ready. The guest does not get a
default network route. Ordinary local clients need a pure ML-KEM-768-capable
TLS implementation and the specified CA.

Run the [native VM smoke test](tests/native_guest_smoke.sh) with a host
`rf-sail` binary and verified guest settings. It provisions and serves as an
unprivileged guest user, rejects a second simultaneous start, shuts down twice
and verifies that the data disk retains both service starts and one provision.

## Loopback domains

Point each domain at the loopback port of an app running locally, in Compose,
or behind a VM port forward.

```toml
# Sail.routes.toml
port = 8787

[routes]
"notes.localhost" = 8000
"docs.localhost" = 8080
```

Create, inspect or remove a route. Changes to the route table and TLS
configuration take effect on the next start. The doctor probes upstream
TCP connectivity.

```sh
rf-sail route link notes 8000
rf-sail route proxy docs.test http://127.0.0.1:8080
rf-sail route links
rf-sail route doctor
rf-sail route start
rf-sail route status
rf-sail route stop
rf-sail route unproxy docs.test
```

Use `rf-sail route serve` to run in the foreground. Start and stop use
project-local sidecar files. A file lock identifies the running instance
and prevents duplicate starts. Stop requests that same instance to drain
for up to three seconds before its process exits. The proxy stays on
loopback and does not require a system service.

Most clients resolve `.localhost` directly. For a reserved `.test` domain,
supply its loopback address in the client.

```sh
curl --noproxy '*' --resolve docs.test:8787:127.0.0.1 http://docs.test:8787/
```

The proxy streams request and response bodies, including event streams,
and tunnels HTTP/1.1 WebSocket upgrades. Upstream connections go directly
to the configured TCP port on `127.0.0.1`. Redirects are relayed to the
client for its own handling.

To secure the frontend, provide a PEM certificate chain whose SANs include
the linked names, plus its matching private key. Restart a running proxy
after changing the certificate configuration.

```sh
rf-sail route secure ./dev-cert.pem ./dev-key.pem
rf-sail route start
rf-sail route stop
rf-sail route unsecure
```

The secured frontend negotiates TLS 1.3 with pure ML-KEM-768 through
`rf-tls`. Supply trust to the client separately. The local application
behind the proxy uses ordinary HTTP on loopback.

## Checks

```sh
cargo test --locked -p rf-sail
cargo test --locked -p rf-sail --test workflows -- --ignored --exact generated_compose_passes_docker_compose_config_validation
cargo test --locked -p rf-sail --test workflows -- --ignored --exact generated_compose_runs_an_application_and_executes_literal_arguments
```

The first command includes VM generation, guest opt-in validation, background process management and live HTTP/WebSocket streaming over both plain loopback and pure ML-KEM-768 TLS. Set `RF_SAIL_TEST_BIN` when running a copied test harness against a native CLI binary. The second checks the generated file with the Compose CLI. The third
requires a Docker engine with Compose and an available local `nginx:1.29.7-alpine@sha256:e7257f1ef28ba17cf7c248cb8ccf6f0c6e0228ab9c315c152f9c203cd34cf6d1`
image. Set `RF_SAIL_TEST_IMAGE` for another local Alpine-based Nginx tag. The test starts and
tears down a temporary Compose project. A VM boot requires Vagrant, the
chosen provider and a compatible downloaded box.

For an isolated Unix Docker smoke test with an already cached Nginx image,
supply its immutable ID:

```sh
export RF_SAIL_PREBUILT_NGINX_ID="$(docker --host unix:///var/run/docker.sock image inspect --format '{{.Id}}' nginx:1.29.7-alpine)"
cargo test --locked -p rf-sail --test workflows -- --ignored --exact compose_controller_uses_an_isolated_prebuilt_image_without_external_network
```

The fixture disables networking, pulls and builds. It has no published host
ports or volumes. It tests container loopback HTTP, command arguments,
restart, logs and teardown in its own temporary Compose project.
