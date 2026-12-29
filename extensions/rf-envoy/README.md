# rf-envoy

Run named deployment tasks and ordered stories from TOML. Install Bash on
hosts that execute scripts. Treat task definitions and template variables
as trusted local deployment code. The [Laravel Envoy guide](https://laravel.com/docs/13.x/envoy)
describes the corresponding Laravel workflow.

## Approved remote tasks

The executing host owns the commands. A private HTTPS listener accepts only
approved names and a confirmation flag. It validates the client certificate
chain and pins the operator's exact leaf. Use distinct server and client
identities with serverAuth and clientAuth, respectively. Configure a private
network, a dedicated unprivileged account and protected paths to the keys.
Never expose the control port to the public Internet.

```toml
# agent.toml on the server
[tasks.check]
commands = ['cargo check --locked --offline']

[tasks.publish]
confirm = true
commands = ['bash ./deploy-approved-artifact.sh']
```

Run the agent in its project directory. `--bind` defaults to `127.0.0.1:9443`.
For an internal address bind it explicitly and use an agent certificate
with the matching SAN. The default Bash executable is `/bin/bash` on Unix or
`C:\Program Files\Git\bin\bash.exe` on Windows. Override `RF_ENVOY_BASH`
with an absolute path if necessary.

```sh
rf-envoy --file agent.toml serve \
  --ca operator-ca.pem --client-certificate operator.crt \
  --certificate stage.crt --key stage.key \
  --allow check --allow publish
```

On the operator's workstation, use paths relative to the TOML file.
For the loopback example the server certificate must include `127.0.0.1`.

```toml
# Envoy.toml
[agents.stage]
url = "https://127.0.0.1:9443"
ca = "stage-ca.pem"
certificate = "operator.crt"
key = "operator.key"

[tasks.check]
servers = ["stage"]

[tasks.publish]
servers = ["stage"]
confirm = true

[stories.release]
tasks = ["check", "publish"]
```

```sh
rf-envoy list
rf-envoy run check
rf-envoy run --yes release
```

TLS 1.3 uses only ML-KEM-768. The client disables proxies, redirects,
automatic retries and TLS resumption. The agent accepts one task at a time.
The client receives the exit code. Command output stays off the network.
A client with the pinned key can send its own confirmation, so only
allowlist operations the operator may perform. The server enforces a
15-minute process timeout and supervises the process group or Windows Job
Object. An interrupted connection can leave partially applied changes.
Check the deployment state before repeating an operation.

## Local tasks and external OpenSSH

Tasks without servers run locally. Use Bash positional arguments
(`"$1"` or `"$@"`) for input. Agent tasks reject arguments and command text.
Parallel tasks dispatch to up to 16 destinations. `once = true` selects the
first one, `hidden = true` hides a task from listing, and `confirm = true`
requires `--yes`. Stories validate their members before starting and stop
after a failed task.

Existing `[servers]` entries require separate explicit authorization for
external OpenSSH. An agent connection never retries over SSH.
[OpenSSH's post-quantum algorithms](https://www.openssh.org/pq.html) use
hybrid exchanges. Keep `--allow-external-ssh` off for pure ML-KEM deployments.
The library applies the same default to command sessions and SCP. Only
`Envoy::allow_external_ssh()` or `Server::allow_external_ssh()` can authorize
those external clients. SSH host keys must still be verified. A supplied
`--known-hosts` file disables the user's SSH configuration for that invocation.

## Verify the implementation

```sh
cargo test --locked -p rf-envoy
cargo build --locked -p rf-envoy --bin rf-envoy
python3 -B scripts/test-envoy-tls.py
```

The CLI check needs OpenSSL with ML-DSA and ML-KEM. It creates ephemeral
identities, uses the agent through both OpenSSL and the Rust client, checks
that the private task log stays local, and rejects other clients, classical
groups, hybrid groups, request bodies and unlisted tasks.
