# Laravel 13 console commands

## Current Forge CLI

Forge delegates project commands to the generated application's `--forge-console` entry point. The project owns its route inventory, configuration and worker handlers. The generated starter supports `forge optimize`, `forge optimize --clear` and the database queue commands `install`, `dispatch`, `listen`, `work`, `failed`, `retry` and `flush`. Generated project integration tests exercise the SQLite queue and deployment artifacts in [new_project.rs](../crates/forge-cli/tests/new_project.rs). The current starter also registers application-owned tasks from `src/schedule.rs` and exposes `forge schedule:list --json`, `forge schedule:run` and `forge schedule:work`. The list shows the next cron occurrence with the task's offset, including daylight-saving transitions. JSON uses an RFC 3339 `next_run` timestamp or `null` when the expression is exhausted. The project-local OS lock rejects concurrent execution in the same project directory. The optional `schedule-redis` Cargo feature uses the scheduler's strict Redis transport and supports `on_one_server` for per-occurrence coordination across replicas sharing a deployment namespace. Without Redis, separate invocations can run the same occurrence after the local lock is released. The legacy Git starter requires an upgrade for these commands.

The generated-project scheduler test covers a real registered task, minute execution, failure status, a running interval worker, duplicate process rejection and the optional Redis transport configuration. Set `RF_FORGE_SCHEDULE_TEST_REDIS_URL` to a dedicated local Redis endpoint to also verify election across two separate project directories.

```sh
cargo test --locked -p forge-cli --test new_project generated_schedule_lists_runs_and_excludes_duplicate_workers -- --ignored
cargo test --locked -p forge-cli --test deploy deploy_uses_the_real_binary_and_an_independent_service_name
```

## Embedded Foundry console

| Laravel 13 contract | RustForge path | Test |
| --- | --- | --- |
| [Call or queue an Artisan command](https://laravel.com/docs/13.x/artisan#programmatically-executing-commands) | `CommandExecutor::with_context` accepts a real application context. `execute` invokes the registered handler. `queue` writes a replay envelope to the configured `QueuePort`. Consumers call `execute_queued` and can use its exit status to acknowledge or retry the job. | [application_context.rs](../extensions/rf-command-executor/tests/application_context.rs) |
| [Run a queue worker](https://laravel.com/docs/13.x/queues#running-the-queue-worker) | `queue:work` drives the injected `rf_queue::Worker` with `--once` and `--stop-when-empty`. It reports completed, retried and permanently failed jobs and the process-local discard count of an explicitly configured null connection. Legacy `--timeout=<seconds>` limits the worker's run; the injected worker controls each job's timeout and queue selection. | [console_runtime.rs](../extensions/rf-application/tests/console_runtime.rs) |
| [Inspect and retry failed jobs](https://laravel.com/docs/13.x/queues#retrying-failed-jobs) | `queue:failed` lists failed database jobs and supports `--queue=<name>`, `--limit=<count>`, `--json` and `--retry`. The separate `queue:retry <id|all> [--queue=<name>]` command selects an exact ID or the scoped set. Each replay atomically returns the failed entry to the queue. Dry runs preview the scoped selection. Output omits payloads and exception messages. | [console_runtime.rs](../extensions/rf-application/tests/console_runtime.rs) |
| [List and run scheduled tasks](https://laravel.com/docs/13.x/scheduling#running-the-scheduler) | `schedule:list` shows registered expressions, time zones and their next cron occurrence. `schedule:run` evaluates the current minute and reports actual outcomes. Use `schedule:work` to run continuously. Ctrl-C or Unix SIGTERM shuts it down, and `--max-time=<seconds>` bounds its lifetime. | [console_runtime.rs](../extensions/rf-application/tests/console_runtime.rs) and [Scheduler tests](../extensions/rf-scheduler/src/lib.rs) |
| [Build caches for deployment](https://laravel.com/docs/13.x/deployment#optimization) | `optimize` executes application-supplied cache commands in order and stops at the first failure. Without explicit steps, Foundry discovers registered `config:cache`, `event:cache`, `route:cache`, and `view:cache` command implementations in that order. Dry runs enumerate the steps without invoking them. | [console_runtime.rs](../extensions/rf-application/tests/console_runtime.rs) |

Embedded applications attach these services with `FoundryAppBuilder::with_console_runtime`. A command fails explicitly when its required service is absent. The standalone legacy `foundry` binary still bootstraps without these services. Applications that queue commands across processes must supply a durable `QueuePort` and a consumer. The default Foundry port rejects dispatch until a backend is configured. A queued invocation stores its arguments and options in the queue payload.

Embedded Foundry exposes queue replay, continuous scheduling and cache discovery through the application command registry. Applications register the deployment cache handlers they support. It relies on the application lifecycle for worker supervision and deployment scheduling. The legacy HTTP request, export and auth operation commands also retain preview paths.

## Queue and scheduler operator commands

| Laravel operation | Forge implementation | Boundary |
| --- | --- | --- |
| [Select named queue connections](https://laravel.com/docs/13.x/queues#connections-vs-queues) | `queue --connection <name>` selects the configured database or optional strict Redis backend for dispatch, monitoring and workers. | Named databases need their own database or schema. Forge's failed-job commands use the database backend. |
| [Restart or pause queue workers](https://laravel.com/docs/13.x/queues#worker-restart-and-pause-signals) | `queue:pause`, `queue:continue`, `queue:status` and `queue:restart` use atomic project-local states or shared Redis generations. Operators can pause a logical queue, an entire connection or all connections. Workers check before claiming jobs and finish active reservations before exiting. | Restart relies on a process supervisor to launch the replacement worker. |
| [Monitor queue depth](https://laravel.com/docs/13.x/queues#monitoring-your-queues) | `queue:monitor --max <limit>` emits a typed `QueueBusy` event to the generated application's handler when depth exceeds its threshold. | The application supplies its alert delivery and polling interval. |
| [Pause, resume or interrupt a schedule](https://laravel.com/docs/13.x/scheduling#pausing-scheduled-tasks) | `schedule:pause`, `schedule:continue`, `schedule:status` and `schedule:interrupt` control active scheduler processes. `TaskBuilder::even_when_paused()` exempts maintenance tasks. | A local store coordinates processes in the same project directory. Use shared Redis control state across hosts. |
| [Background execution and lifecycle](https://laravel.com/docs/13.x/scheduling#background-tasks) | `ProcessTask` runs a configured executable under managed process-tree ownership and propagates a nonzero exit. An interrupt cancels tasks and tears down managed descendants. | Cron, the supervisor and intentionally detached programs remain deployment responsibilities. |

The starter's local operator controls store pause state and restart generations
under `storage/framework`. Use `queue-redis`, `RF_CONTROL_REDIS_URL`, and
`RF_CONTROL_NAMESPACE` for shared state. The dedicated Redis control backend
is distinct from task occurrence locking and uses verified pure ML-KEM TLS
for remote endpoints.

```sh
cargo test --locked -p forge-cli --test new_project generated_operator_controls_drain_jobs_and_interrupt_process_trees -- --ignored
```

Set `RF_FORGE_OPERATOR_TEST_REDIS_URL` to a disposable Redis endpoint to also
exercise distributed queue selection and operator state across independent
project directories.

Run the embedded tests from the workspace root.

```sh
cargo test --locked -p rf-application --test console_runtime
cargo test --locked -p rf-command-executor --test application_context
cargo test --locked -p rf-scheduler --lib tasks_preserve_cron_expression_and_timezone
```
