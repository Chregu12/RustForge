use crate::{ClientError, RequestBuilder, Response};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use tokio::task::JoinSet;

/// Send at most `limit` requests concurrently, including middleware and retries.
///
/// Each builder uses its own client. Results follow input order and one failed
/// request does not short-circuit the rest. A slot is freed once `send` returns,
/// even if the response body has not been read. Dropping the batch future cancels
/// unfinished tasks locally.
pub async fn send_batch(
    requests: impl IntoIterator<Item = RequestBuilder>,
    limit: NonZeroUsize,
) -> Vec<anyhow::Result<Response>> {
    let mut requests = requests.into_iter().fuse();
    let mut active = JoinSet::new();
    let mut positions = HashMap::new();
    let mut results = Vec::new();

    loop {
        while active.len() < limit.get() {
            let Some(request) = requests.next() else {
                break;
            };
            let task = active.spawn(request.send());
            positions.insert(task.id(), results.len());
            results.push(None);
        }

        match active.join_next_with_id().await {
            Some(Ok((id, result))) => {
                results[positions.remove(&id).expect("registered batch task")] = Some(result);
            }
            Some(Err(error)) => {
                results[positions
                    .remove(&error.id())
                    .expect("registered batch task")] = Some(Err(ClientError::BatchTask.into()));
            }
            None => break,
        }
    }

    results
        .into_iter()
        .map(|result| result.expect("completed batch task"))
        .collect()
}
