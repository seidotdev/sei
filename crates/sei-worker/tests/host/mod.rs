//! Stands in for the daemon: answers what a turn waits for and keeps everything it reports.
use sei_types::store::Handover;
use sei_worker::harness::Out;
use tokio::sync::{mpsc, oneshot};

/// `first` answers the open native_session, `then` what became of its messages; `None` refuses.
pub fn host(
    mut outs: mpsc::Receiver<Out>,
    first: Option<Handover>,
    then: Option<Handover>,
) -> mpsc::UnboundedReceiver<Out> {
    let (keep, kept) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let give = |answer: oneshot::Sender<Handover>, handover: &Option<Handover>| {
            if let Some(handover) = handover {
                let _ = answer.send(handover.clone());
            }
            oneshot::channel().0
        };
        while let Some(out) = outs.recv().await {
            let _ = keep.send(match out {
                Out::Opened(opened, answer) => Out::Opened(opened, give(answer, &first)),
                Out::HandedOver {
                    state,
                    native_session,
                    answer,
                } => Out::HandedOver {
                    state,
                    native_session,
                    answer: give(answer, &then),
                },
                // Tells back what was asked.
                Out::Diary {
                    tool,
                    params,
                    answer,
                } => {
                    let _ = answer.send(match params["session_id"].is_null() {
                        true => Ok(format!("RECALLED {params}")),
                        false => Err("SCOPE_FORBIDDEN: only its own".into()),
                    });
                    Out::Diary {
                        tool,
                        params,
                        answer: oneshot::channel().0,
                    }
                }
                out => out,
            });
        }
    });
    kept
}

/// Everything a turn that has ended reported.
pub fn all(mut outs: mpsc::UnboundedReceiver<Out>) -> Vec<Out> {
    tokio::task::block_in_place(|| std::iter::from_fn(|| outs.blocking_recv()).collect())
}
