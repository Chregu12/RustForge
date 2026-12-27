//! Shared console options compiled by Forge and the generated project.
use clap::Subcommand;

#[derive(Subcommand)]
pub enum ConsoleCommand {
    /// Route management
    #[command(subcommand)]
    Route(RouteCommands),

    /// Cache management
    #[command(subcommand)]
    Cache(CacheCommands),

    /// Configuration management
    #[command(subcommand)]
    Config(ConfigCommands),

    /// Queue management
    Queue {
        /// Select a named application queue connection
        #[arg(long, global = true)]
        connection: Option<String>,
        #[command(subcommand)]
        command: QueueCommands,
    },

    /// Inspect and run the application scheduler
    #[command(subcommand)]
    Schedule(ScheduleCommands),

    /// Inspect mail in the application's local mailbox
    #[command(subcommand)]
    Mail(MailCommands),

    /// Build the release program and refresh its config and route index
    Optimize {
        /// Remove generated config and route caches
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Subcommand)]
pub enum ScheduleCommands {
    /// Prevent new scheduled tasks from starting
    Pause,
    /// Continue starting due tasks
    Continue,
    /// Interrupt active scheduler processes
    Interrupt,
    /// Show the scheduler's operator state
    Status,
    /// Show registered schedules
    List {
        /// Write a JSON array
        #[arg(long)]
        json: bool,
    },
    /// Evaluate schedules due in the current minute
    Run,
    /// Run the scheduler until stopped
    Work {
        /// Stop after this many seconds
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=86400))]
        max_time: Option<u64>,
    },
}

#[derive(Subcommand)]
pub enum MailCommands {
    /// Deliver a test message to storage/mail without contacting a remote mail server
    Test {
        to: String,
        #[arg(long)]
        subject: Option<String>,
        #[arg(long)]
        markdown: bool,
    },
}

#[derive(Subcommand)]
pub enum RouteCommands {
    /// List all registered routes
    List {
        /// Filter by method (GET, POST, etc.)
        #[arg(long)]
        method: Option<String>,

        /// Filter by path pattern
        #[arg(long)]
        path: Option<String>,

        /// Write a JSON array instead of the text view
        #[arg(long)]
        json: bool,
    },

    /// Save the compiled route inventory for route list
    Cache,

    /// Clear the route cache
    Clear,
}

#[derive(Subcommand)]
pub enum CacheCommands {
    /// Clear the selected application cache store
    Clear {
        /// Clear specific store
        #[arg(long)]
        store: Option<String>,
    },

    /// Forget a specific cache key
    Forget {
        /// Key to forget
        key: String,

        /// Store to use
        #[arg(long)]
        store: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommands {
    /// Cache the typed server settings from config/app.json
    Cache,

    /// Clear the config cache
    Clear,
}

#[derive(Subcommand)]
pub enum QueueCommands {
    /// Stop starting jobs on a queue, connection, or the whole fleet
    Pause(QueueControlScope),
    /// Resume jobs on a queue, connection, or the whole fleet
    Continue(QueueControlScope),
    /// Drain active jobs and stop existing workers
    Restart {
        /// Restart workers across all connections
        #[arg(long)]
        all: bool,
    },
    /// Show effective worker admission state
    Status(QueueControlScope),
    /// Raise a queue-busy event if depth exceeds the limit
    Monitor {
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        max: usize,
    },
    /// Create the starter queue tables and install its reservation schema
    Install,

    /// Enqueue a sample report through the starter application's typed job
    Dispatch {
        /// Business identifier for the report
        report_id: u64,
        #[arg(long)]
        queue: Option<String>,
    },

    /// Start processing jobs on the queue
    Work {
        /// Poll once and exit, including when no job is ready
        #[arg(long, conflicts_with = "max_jobs")]
        once: bool,

        /// Return after the last ready job
        #[arg(long)]
        stop_when_empty: bool,

        /// Queue to process
        #[arg(long)]
        queue: Option<String>,

        /// Number of times to try a job
        #[arg(long)]
        tries: Option<u32>,

        /// Maximum seconds a job may run
        #[arg(long)]
        timeout: Option<u64>,

        /// Number of jobs to process before stopping
        #[arg(long)]
        max_jobs: Option<u32>,

        /// Reserved for custom runners with a process memory limit
        #[arg(long)]
        memory: Option<u32>,
    },

    /// Listen to the queue and process jobs
    Listen {
        /// Queue to listen to
        #[arg(long)]
        queue: Option<String>,
    },

    /// Retry a failed job
    Retry {
        /// ID of the job to retry (use 'all' to retry all)
        id: String,

        /// Queue name
        #[arg(long)]
        queue: Option<String>,
    },

    /// List failed jobs
    Failed {
        /// Queue name
        #[arg(long)]
        queue: Option<String>,
    },

    /// Flush all failed jobs
    Flush {
        /// Only remove failures older than this many hours
        #[arg(long)]
        hours: Option<u32>,

        /// Queue name
        #[arg(long)]
        queue: Option<String>,

        /// Confirm removal in production
        #[arg(long)]
        force: bool,
    },
}

#[derive(clap::Args)]
pub struct QueueControlScope {
    /// Select a logical queue on the selected connection
    #[arg(long)]
    pub queue: Option<String>,
    /// Select all queues across all connections
    #[arg(long, conflicts_with = "queue")]
    pub all: bool,
}
