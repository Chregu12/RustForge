# Laravel 13 local development workflows in RustForge

| Laravel workflow | RustForge API and command | Evidence and boundaries |
| --- | --- | --- |
| [Sail](https://laravel.com/docs/13.x/sail) | `rf_sail::SailConfig` and `Sail` generate a project-local Compose stack. `rf-sail generate`, `up`, `down`, `ps`, `logs`, `shell`, `db-shell`, `redis-cli` and `exec` provide the container workflow. Service publications bind to loopback. | [Workflow tests](../extensions/rf-sail/tests/workflows.rs) cover generated Compose, command arguments, and remote-daemon refusal. The Compose syntax and live container tests opt in separately. Runtime commands use a local Unix socket or Windows named pipe. Docker owns registry, build and image transports. |
| [Homestead](https://laravel.com/docs/13.x/homestead) | `vm::execute` generates a Vagrantfile from project settings and a user-supplied provisioner. The VM mounts the project at `/workspace` and forwards declared ports to loopback. `vm::execute_with_external_transport` and `rf-sail vm --allow-external-transport …` permit Vagrant commands explicitly. | [Workflow tests](../extensions/rf-sail/tests/workflows.rs) check project-scoped generation, preservation of custom Vagrantfiles, and refusal to invoke Vagrant without consent. Vagrant and its SSH connection remain explicit external tools. `rf-sail vm guest-provision --allow-guest-provision` runs the same validated hook inside an existing Linux VM. The [Debian guest smoke script](../extensions/rf-sail/tests/debian_guest_smoke.sh) uses a guest-native binary and tests provisioning offline. When Python 3 is available it also exercises streaming, WebSockets and the background lifecycle. |
| [Valet](https://laravel.com/docs/13.x/valet) | `rf-sail route proxy`, `link`, `links`, `unlink` and `doctor` manage project domains and diagnose upstream reachability. `start`, `status` and `stop` operate a project-local background instance. `router::serve_listener` proxies local HTTP and `serve_https_listener` adds TLS with pure ML-KEM-768. The CLI uses `route secure` and `unsecure` to configure an existing certificate and key. | [Live HTTP and HTTPS tests](../extensions/rf-sail/tests/workflows.rs) cover domain routing, streamed uploads and downloads above 8 MiB, actual HTTP and TLS WebSocket upgrades, simultaneous background starts and shutdown after the config is removed. Use a compatible client with per-client CA trust for TLS. |

The [rf-sail README](../extensions/rf-sail/README.md) gives command lines
for the native suite and optional daemon integrations. The proxy serves `.localhost` directly and reserved `.test` domains through client-supplied resolution. The frontend supports verified pure ML-KEM-768 TLS, with loopback HTTP on the application side. Background commands use project-local state and operating-system file locks. System DNS, service registration and system CA stores remain under the operator’s control.

The optional prebuilt-image test verifies Compose start, status, exec, local
HTTP, restart, log output, and teardown on a Unix Docker socket. It runs
with networking disabled, without published ports or volumes and without
building or pulling an image. Use the command in the
[rf-sail README](../extensions/rf-sail/README.md#checks).

The [native Sail VM](../extensions/rf-sail/README.md#native-arm64-project-vm)
provides a separate Homestead-style local path on ARM64 macOS/HVF and Linux/KVM.
It imports only explicitly selected project files through a read-only disk,
provisions and starts services as an unprivileged Linux user, and persists data
on the private writable disk across stop and restart. The guest starts without
networking. Optional forwarding binds to host loopback and checks pure
ML-KEM-768, hostname and CA trust before reporting readiness. Vagrant remains
available as the external provider. The [native smoke test](../extensions/rf-sail/tests/native_guest_smoke.sh)
exercises the guest lifecycle and persistence on verified images.

## Run the live Compose check in a private Linux VM

The ARM64 rehearsal used Debian 12, kernel `7.0.14-linuxkit`, Docker Engine
`20.10.24+dfsg1`, Compose `v2.32.4`, containerd `1.6.20`, and runc `1.1.5`.
One vCPU and 896 MiB RAM were enough for Sail and the Compose smoke tests.
Use a disposable writable root disk and a separate read-only payload disk.
QEMU can run the guest with `-nic none` and without host directories or Docker
sockets attached. For the two-disk layout, see [the guest init](../scripts/staging-vm/rf-guest-init)
and [the QEMU command builder](../scripts/staging-vm/manage.py). Omit its
network arguments for this offline test.

Stage guest-native `rf-sail` and the `workflows` test executable, Docker
packages and the Compose plugin before booting. Verify Debian package hashes
against the signed Bookworm index. Pin OCI image digests and verify the selected
Linux ARM64 manifest, image configuration and layers before importing them.
The guest runs its own Docker daemon on `/var/run/docker.sock`, using cgroup v2,
`overlay2`, and guest-local iptables for the Docker bridge and DNS. The Sail
container itself runs with `network_mode: none`.

```sh
export DOCKER_HOST=unix:///var/run/docker.sock
export RF_SAIL_TEST_BIN=/stage/sail/rf-sail
# docker load --input imports the previously verified Nginx archive.
export RF_SAIL_PREBUILT_NGINX_ID="$(docker image inspect --format '{{.Id}}' nginx:1.29.7-alpine)"
/stage/sail/workflows --exact \
  compose_controller_uses_an_isolated_prebuilt_image_without_external_network \
  --ignored --nocapture
```

For a generic application, generate Compose with `forge deploy generate
--with-postgres 18-trixie --with-redis`. Preload the pinned PostgreSQL and Redis
images and a guest-native application image. Docker archives imported with
`docker load` may only retain a local tag. When needed, use an offline override
that substitutes the tag verified against the original digest and sets
`pull_policy: never`. Preserve the generated command, environment, networks,
volumes and health checks. Start with `docker compose up --no-build --pull never`.
For the database, check a real application query and observe the negotiated
TLS group from an additional client in the Compose network. For Redis, run
`PING` through the mounted Unix socket from the application container.
