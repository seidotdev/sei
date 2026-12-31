//! Giving up a Task with everything it was split up into.
use sei_store::{TaskStore, sqlite::StorePool};
use sei_types::{
    error::SeiError,
    id::{AgentId, SessionId, WorkItemId},
};
use serde_json::{Value, json};
use std::time::Duration;

/// How long the turns of what is cancelled have to end.
pub const LIMIT: Duration = Duration::from_secs(30);

/// Close `id` with all of its parts, and have `stop` end the turns in it. Returns what did not
/// end within `limit`: that stays open, and so does what it is a part of.
pub async fn tree(
    store: &StorePool,
    id: WorkItemId,
    limit: Duration,
    stop: impl Fn(AgentId),
) -> Result<Vec<Value>, SeiError> {
    let until = tokio::time::Instant::now() + limit;
    let mut before = u32::MAX;
    loop {
        let now = store.cancel_task(id).await?;
        if now.left == 0 {
            return Ok(Vec::new());
        }
        for (_, session) in &now.running {
            stop(*session);
        }
        if now.left < before {
            before = now.left;
            continue;
        }
        if tokio::time::Instant::now() > until {
            let left = now.running.into_iter();
            return Ok(left
                .map(|(task, session)| json!({ "work_item_id": task, "session_id": SessionId::from(session) }))
                .collect());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
