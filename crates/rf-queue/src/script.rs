//! Queue adapters for one-shot scripts. A direct call blocks on completion.
//! When a worker uses the same handle through `dyn Queue`, the underlying
//! future is awaited normally, preserving error reporting and retries.
use crate::{JobMetadata, Queue, QueueResult};

#[cfg(feature = "database")]
pub use crate::drivers::database::ScriptDatabaseQueue as DatabaseQueue;
#[cfg(feature = "sqs")]
pub use crate::drivers::sqs::ScriptSqsQueue as SqsQueue;

#[derive(Clone, Default)]
pub struct MemoryQueue(crate::MemoryQueue);

impl MemoryQueue {
    pub fn new() -> Self {
        Self::default()
    }
}

macro_rules! queue_methods {
    ($driver:ident, $(fn $op:ident($($param:ident: $ty:ty),*) -> $out:ty;)+) => {
        impl $driver {
            $(
                #[track_caller]
                pub fn $op(&self, $($param: $ty),*) -> $out {
                    rf_async_bridge::run_script(self.0.$op($($param),*))
                        .expect(concat!(stringify!($driver), "::", stringify!($op), " failed"))
                }
            )+
        }

        #[async_trait::async_trait]
        impl Queue for $driver {
            $(
                async fn $op(&self, $($param: $ty),*) -> QueueResult<$out> {
                    self.0.$op($($param),*).await
                }
            )+
        }
    };
}

macro_rules! script_queue {
    ($driver:ident) => {
        queue_methods! {
            $driver,
            fn push(metadata: JobMetadata) -> String;
            fn reserve(queue: &str) -> Option<JobMetadata>;
            fn complete(job_id: &str) -> ();
            fn fail(job_id: &str, error: &str) -> ();
            fn retry(metadata: JobMetadata) -> ();
            fn failed() -> Vec<JobMetadata>;
            fn size(queue: &str) -> usize;
            fn clear(queue: &str) -> ();
        }
    };
}

script_queue!(MemoryQueue);
#[cfg(feature = "database")]
script_queue!(DatabaseQueue);
#[cfg(feature = "sqs")]
script_queue!(SqsQueue);
