//! Turns in flight, so any number of clients can follow one, detach, and come back. A
//! subscriber registers and takes the open blocks' text under one lock, so nothing published
//! after its snapshot is missed and nothing before it is repeated.
use sei_types::{
    envelope::Position,
    id::{AgentId, PhysicalSessionId, SessionId},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, broadcast, watch};

/// What a slow subscriber may fall behind, at most 2 MiB. It only ever misses live text, and
/// gets the text of the open blocks anew.
const BACKLOG: usize = 512;
const DELTA: usize = 4096;
/// Most text of an open block in one frame, which holds more bytes once some are escaped.
const SNAPSHOT: usize = 256 * 1024;

pub(crate) struct Frame {
    pub topic: &'static str,
    pub position: Position,
    pub data: Value,
}

/// What subscribers are told while a turn runs.
#[derive(Clone, Debug)]
pub(crate) enum News {
    /// Live text, which nobody can ask for again.
    Text(Value),
    /// Facts were committed. They are read from history, so that they wait for nobody here.
    Committed,
}

/// A frame of live text.
pub(crate) fn text(data: Value) -> Frame {
    Frame {
        topic: "agent.delta",
        position: Position::Live {
            ephemeral: sei_types::envelope::Flag,
        },
        data,
    }
}

/// Tool servers that an editor lends for one turn.
#[derive(Clone)]
pub(crate) struct Lent {
    pub servers: Vec<sei_worker::lent::Server>,
    /// Closes when they are taken back.
    pub over: watch::Receiver<()>,
}

pub(crate) struct Turn {
    pub session: AgentId,
    /// The first turn of the request it belongs to, which that request's key stands for.
    pub request: PhysicalSessionId,
    /// Whether the client that asked waits for it, so that the turn ends when that client goes.
    pub foreground: bool,
    /// Set when it cannot go on under another daemon.
    pub pinned: std::sync::atomic::AtomicBool,
    tx: broadcast::Sender<News>,
    /// Open blocks: revision and the redacted text so far.
    blocks: Mutex<HashMap<String, (u64, String)>>,
    /// Tool calls that run now, as the Worker last reported them.
    pub tools: Mutex<Vec<sei_types::store::ToolProgress>>,
    pub cancel: watch::Sender<bool>,
    /// Set by an emergency stop: if the Worker does not answer the cancel, what it started is
    /// suspended and kept for a person to look at, instead of killed.
    pub hold: watch::Sender<bool>,
    /// All that the Worker started was seen to stand still.
    pub frozen: std::sync::atomic::AtomicBool,
    /// The plugin whose harness works in it, and which version of that.
    pub engine: Mutex<Option<(sei_types::id::PluginId, String)>>,
    /// What the user's editor lends for this turn.
    pub lent: std::sync::OnceLock<Lent>,
    /// What went to the model through Sei. Unset where nothing does, or not all of it was seen.
    pub calls: std::sync::OnceLock<Arc<Mutex<sei_types::store::Calls>>>,
    /// Told when guidance was queued for this turn.
    pub steer: Notify,
    /// The turn's result once it is settled.
    pub done: watch::Sender<Option<Result<Value, sei_types::error::SeiError>>>,
}

pub(crate) type Registry = Arc<Mutex<HashMap<AgentId, Arc<Turn>>>>;

impl Turn {
    pub(crate) fn new(session: AgentId, request: PhysicalSessionId, foreground: bool) -> Arc<Self> {
        Arc::new(Self {
            session,
            request,
            foreground,
            pinned: Default::default(),
            tx: broadcast::channel(BACKLOG).0,
            blocks: Mutex::default(),
            tools: Mutex::default(),
            cancel: watch::channel(false).0,
            hold: watch::channel(false).0,
            frozen: Default::default(),
            engine: Default::default(),
            lent: Default::default(),
            calls: Default::default(),
            steer: Notify::new(),
            done: watch::channel(None).0,
        })
    }

    /// End it. Kept for a turn that began a moment ago and does not listen yet.
    pub(crate) fn stop(&self) {
        self.cancel.send_replace(true);
    }

    /// Live text. The Worker sends a block's text in order; a new revision restarts it. The rest
    /// of a block whose start went to an earlier daemon is left to the committed fact.
    pub(crate) fn delta(&self, block: &str, revision: u64, offset: usize, text: &str) {
        let mut blocks = self.blocks.lock().unwrap();
        match blocks.get_mut(block) {
            Some((known, said)) if *known == revision && said.len() == offset => {
                said.push_str(text)
            }
            _ if offset == 0 => {
                blocks.insert(block.to_owned(), (revision, text.to_owned()));
            }
            _ => return,
        }
        for data in self.pieces(block, revision, offset, text, DELTA) {
            let _ = self.tx.send(News::Text(data));
        }
    }

    fn pieces(
        &self,
        block: &str,
        revision: u64,
        offset: usize,
        text: &str,
        most: usize,
    ) -> Vec<Value> {
        let (mut pieces, mut from) = (Vec::new(), 0);
        while from < text.len() {
            let to = text.floor_char_boundary(from + most);
            pieces.push(
                json!({ "session_id": SessionId::from(self.session), "block": block, "revision": revision,
                "offset": offset + from, "text": text[from..to] }),
            );
            from = to;
        }
        pieces
    }

    /// Facts were committed, which end the live text of `blocks`.
    pub(crate) fn committed<'a>(&self, blocks: impl IntoIterator<Item = &'a str>) {
        let mut open = self.blocks.lock().unwrap();
        for block in blocks {
            open.remove(block);
        }
        let _ = self.tx.send(News::Committed);
    }

    pub(crate) fn followed(&self) -> bool {
        self.tx.receiver_count() > 0
    }

    /// Subscribe, with the open blocks' text at this point.
    pub(crate) fn subscribe(&self) -> (broadcast::Receiver<News>, Vec<Value>) {
        let blocks = self.blocks.lock().unwrap();
        let open = blocks
            .iter()
            .flat_map(|(block, (revision, text))| {
                let mut pieces = self.pieces(block, *revision, 0, text, SNAPSHOT);
                if let Some(first) = pieces.first_mut() {
                    first["snapshot"] = json!(true);
                }
                pieces
            })
            .collect();
        (self.tx.subscribe(), open)
    }
}

/// A subscription cursor: the last complete batch a client applied. Opaque to clients. It
/// proves nothing by itself; resuming checks every field against the store.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Cursor {
    pub session: AgentId,
    pub segment: i64,
    pub path_version: i64,
    pub seq: i64,
    /// The batch's last event, which must still sit at `seq` in `segment`.
    pub event: sei_types::id::EventId,
    /// The history version the client's copy was read under; see `StorePool::history_version`.
    pub view: String,
}

/// Read this before the history it will vouch for: a purge in between then costs the client
/// one extra snapshot instead of leaving erased text on its screen.
pub(crate) async fn view(
    store: &sei_store::sqlite::StorePool,
) -> Result<String, sei_types::error::SeiError> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.history_version())
        .await
        .map_err(|e| {
            sei_types::error::SeiError::from(sei_store::sqlite::StoreError::Io(
                std::io::Error::other(e),
            ))
        })?
        .map_err(Into::into)
}

impl Cursor {
    pub(crate) fn encode(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        let hex: String = json.iter().map(|b| format!("{b:02x}")).collect();
        format!("c1.{hex}")
    }

    pub(crate) fn decode(text: &str) -> Option<Self> {
        let hex = text.strip_prefix("c1.")?;
        if hex.len() % 2 != 0 || !hex.is_ascii() {
            return None;
        }
        let bytes: Option<Vec<u8>> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
            .collect();
        serde_json::from_slice(&bytes?).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_link::live::{Applied, LiveView};

    #[test]
    fn long_live_text_in_pieces_joins_up_again() {
        let ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let (agent, request) = (format!("agt_{ulid}"), format!("psn_{ulid}"));
        let turn = Turn::new(agent.parse().unwrap(), request.parse().unwrap(), false);
        let (mut news, _) = turn.subscribe();
        let text = "é1".repeat(SNAPSHOT / 2);
        turn.delta("b", 1, 0, "start ");
        turn.delta("b", 1, 6, &text);
        let mut live = Vec::new();
        while let Ok(News::Text(data)) = news.try_recv() {
            live.push(data);
        }
        for pieces in [live, turn.subscribe().1] {
            assert!(pieces.len() > 1);
            let (mut view, mut said) = (LiveView::default(), String::new());
            for piece in pieces {
                let text = piece["text"].as_str().unwrap();
                let applied = if piece["snapshot"] == true {
                    view.snapshot("b", 1, text)
                } else {
                    view.delta("b", 1, piece["offset"].as_u64().unwrap() as usize, text)
                };
                match applied {
                    Applied::Append(more) => said.push_str(&more),
                    Applied::Replace(all) => said = all,
                    _ => panic!("the pieces do not fit"),
                }
            }
            assert!(said == format!("start {text}"));
        }
    }
}
