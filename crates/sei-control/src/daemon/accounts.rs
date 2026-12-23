//! Who pays for models: which accounts there are, which of them are at a limit, and who goes first.
use super::*;
use sei_store::LimitStore;

fn harness(params: &Value) -> Result<&str, SeiError> {
    let harness = params["harness"].as_str().filter(|name| !name.is_empty());
    harness.ok_or_else(|| {
        error(
            ErrorCode::InvalidParams,
            "harness is codex, claude, pi or opencode",
        )
    })
}

pub(super) async fn list(shared: &Shared) -> Result<Value, SeiError> {
    Ok(json!({ "accounts": shared.store.accounts().await?, "zone": shared.derived.zone }))
}

pub(super) async fn rotate(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let first = shared.store.rotate_account(harness(params)?).await?;
    Ok(json!({ "first": first }))
}

pub(super) async fn reopen(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let account = params["account"].as_str().map(str::to_owned);
    let open = (shared.store)
        .reopen_account(harness(params)?, account)
        .await?;
    // What waited for it may start.
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    Ok(json!({ "reopened": open }))
}
