//! Actions towards the outside, each done at most once. One is stored before it is sent, and
//! after a crash the other side is asked what became of it; nothing is sent again.
use sei_store::EffectStore;
use sei_types::{
    error::SeiError,
    store::{EffectClaim, EffectFact, EffectIntent, EffectView},
};
use serde_json::Value;

/// The other side. Both calls name the action by its operation ID, which the other side keeps.
pub trait Remote {
    /// Do it. Without a clear answer it is [`EffectFact::Unknown`], never a failure.
    fn send(&self, effect: &EffectView, payload: &Value)
    -> impl Future<Output = EffectFact> + Send;

    /// Say what became of it, and change nothing. It is [`EffectFact::NeverArrived`] only if the
    /// other side can tell that it does not have it and that it is not still on its way.
    fn look_up(&self, effect: &EffectView) -> impl Future<Output = EffectFact> + Send;
}

/// Do it, if it is allowed and nobody did it before.
pub async fn carry_out(
    store: &impl EffectStore,
    remote: &impl Remote,
    intent: &EffectIntent,
) -> Result<EffectView, SeiError> {
    let effect = store.intend(intent).await?;
    send(store, remote, effect).await
}

/// Settle what an earlier process left: send what it never got to, if that is still allowed, and
/// look up what it may have sent. Call it before anything new is sent.
pub async fn reconcile(
    store: &impl EffectStore,
    remote: &impl Remote,
) -> Result<Vec<EffectView>, SeiError> {
    let left = store.unsettled_effects().await?;
    settle(store, remote, left).await
}

/// [`reconcile`] for what `unsettled_effects` returned before anything new could be stored.
pub async fn settle(
    store: &impl EffectStore,
    remote: &impl Remote,
    left: Vec<EffectView>,
) -> Result<Vec<EffectView>, SeiError> {
    let mut settled = Vec::new();
    for effect in left {
        settled.push(if effect.state == "pending" {
            send(store, remote, effect).await?
        } else {
            let fact = remote.look_up(&effect).await;
            store.settle_effect(&effect.operation_id, fact).await?
        });
    }
    Ok(settled)
}

async fn send(
    store: &impl EffectStore,
    remote: &impl Remote,
    effect: EffectView,
) -> Result<EffectView, SeiError> {
    match store.claim_effect(&effect.operation_id).await? {
        EffectClaim::Send(payload) => {
            let fact = remote.send(&effect, &payload).await;
            store.settle_effect(&effect.operation_id, fact).await
        }
        EffectClaim::Withdrawn(why) => Ok(EffectView {
            state: "withdrawn".into(),
            reason: Some(why),
            ..effect
        }),
        EffectClaim::Taken(state) => Ok(EffectView { state, ..effect }),
    }
}
