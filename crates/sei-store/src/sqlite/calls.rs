//! What an agent elsewhere asked the application of the user for: to use a tool that it offered, or
//! to answer a question. All that one turn asked goes back together, once. A tool is handed to one
//! device, once. What became of it is only known from that device or from the user.
use super::{
    StoreError, StorePool, estop, feed,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use sei_types::{
    id::{AgentId, EffectId, PhysicalSessionId, QueueItemId},
    store::{CallAnswer, CallProof, CallStore, ClientCall, FeedCard, NewCall, StoreResult},
};
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, StoreError>;

pub(super) const ACTION: &str = "client_call";
/// How often one is sent at most, with all proofs that it cannot be done twice.
const TRIES: i64 = 3;
const OF: &str = "id,agent_id,state,external_ref,last_error,receipt_json,payload_json,created_at";
/// One that belongs to something that still waits.
const OPEN: &str = "action='client_call' AND payload_json->>'$.set' IS NOT NULL AND payload_json->>'$.over' IS NULL";
const SETTLED: &str = "state IN ('sent','failed','dropped','withdrawn')";

fn id<T: std::str::FromStr>(text: &str) -> Result<T> {
    text.parse().map_err(|_| StoreError::Reconcile)
}

fn refused(why: impl Into<String>) -> StoreError {
    StoreError::Refused(why.into())
}

/// How a device is named here. The Space's own machine is none.
fn named(device: Option<sei_types::id::DeviceId>) -> String {
    device.map_or_else(|| "local".into(), |id| id.to_string())
}

type Columns = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
);

fn columns(r: &Row<'_>) -> rusqlite::Result<Columns> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
    ))
}

fn call(of: Columns) -> Result<ClientCall> {
    let (own, session, state, by, reason, receipt, payload, created_at) = of;
    let mut is: Value = serde_json::from_str(&payload)?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let answer = receipt.as_deref().map(serde_json::from_str).transpose()?;
    Ok(ClientCall {
        id: id(&own)?,
        session: super::session::of(&session)?,
        set: id(&text(&is["set"]))?,
        turn: id(&text(&is["turn"]))?,
        call: text(&is["call"]),
        question: is["question"] == true,
        name: text(&is["name"]),
        input: is["input"].take(),
        about: is["about"].take(),
        offered_by: text(&is["device"]),
        allowed: serde_json::from_value(is["allowed"].take()).unwrap_or_default(),
        over: !is["over"].is_null(),
        state,
        by,
        reason,
        answer,
        created_at,
    })
}

fn some(db: &Connection, which: &str, value: &str) -> Result<Vec<ClientCall>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT {OF} FROM effect_receipts WHERE {which} ORDER BY rowid"
    ))?;
    let rows = query.query_map([value], columns)?;
    rows.map(|row| call(row?)).collect()
}

/// All that the last turn of a Session asked for, while not all of it went back.
pub(super) fn open(db: &Connection, session: &str) -> Result<Vec<ClientCall>> {
    some(db, &format!("agent_id=? AND {OPEN}"), session)
}

fn one(db: &Connection, own: EffectId) -> Result<ClientCall> {
    let found = some(
        db,
        "id=? AND action='client_call' AND payload_json->>'$.set' IS NOT NULL",
        &own.to_string(),
    )?;
    (found.into_iter().next()).ok_or_else(|| refused("there is no such call"))
}

/// Two calls with the same of these do the same.
fn digest(new: &NewCall) -> Result<String> {
    let what = json!([new.name, new.about, new.input]);
    Ok(sei_types::sanitize::canonical_content_sha256(&what)?)
}

fn ask(
    tx: &Transaction<'_>,
    session: AgentId,
    turn: PhysicalSessionId,
    device: &str,
    asked: &[NewCall],
) -> Result<Vec<ClientCall>> {
    let owner = session.to_string();
    let before = open(tx, &owner)?;
    // The same turn tells it again after a restart.
    if before.first().is_some_and(|one| one.turn == turn) {
        return Ok(before);
    }
    if !before.is_empty() {
        return Err(refused("not all that it asked for before has an answer"));
    }
    let set: EffectId = new_id("eff_");
    for (n, new) in asked.iter().enumerate() {
        let own: EffectId = match n {
            0 => set,
            _ => new_id("eff_"),
        };
        let payload = json!({ "set": set, "turn": turn, "call": new.call, "question": new.question,
            "name": new.name, "about": new.about, "input": new.input, "device": device });
        tx.execute(
            &format!("INSERT INTO effect_receipts(id,operation_id,agent_id,action,destination,request_sha256,payload_json,state,last_error,created_at,updated_at)
             VALUES(?1,?1,?2,'{ACTION}',?3,?4,?5,?6,?7,{NOW},{NOW})"),
            (
                own.to_string(),
                &owner,
                &new.name,
                digest(new)?,
                payload.to_string(),
                if new.refused.is_some() { "dropped" } else { "pending" },
                &new.refused,
            ),
        )?;
    }
    open(tx, &owner)
}

/// Hand a call to `device`, which nobody else gets from then on. `with` is the tool as the device
/// has it now, and `approves` whether it may decide about what changes something.
fn take(
    tx: &Transaction<'_>,
    own: EffectId,
    device: &str,
    with: Option<&Value>,
    approves: bool,
) -> Result<ClientCall> {
    let call = one(tx, own)?;
    if call.question {
        return Err(refused("this is a question; answer it"));
    }
    match call.state.as_str() {
        "pending" if !call.over => {}
        "sending" | "unknown" if call.by.as_deref() == Some(device) => {
            return Err(refused(
                "this device has it already; it is never handed over twice, so say what became of it",
            ));
        }
        "sending" | "unknown" => return Err(refused("another device has it already")),
        _ => return Err(refused("it has its answer already")),
    }
    if let Some(why) = estop::holds(tx, &own.to_string())? {
        return Err(StoreError::CannotRun(why));
    }
    let allowed = call.allowed.iter().any(|one| one == device);
    if device != call.offered_by {
        if !allowed {
            return Err(refused(
                "another device offered this tool; the user can let this one take over with `sei tool allow`",
            ));
        }
        // That the names are alike says nothing.
        if call.about["group"].is_null() {
            return Err(refused("only the device that offered this tool can use it"));
        }
    }
    let as_offered = with.is_none_or(|with| *with == call.about);
    if !as_offered || (device != call.offered_by && with.is_none()) {
        return Err(refused(
            "the tool of this device is not the one that was offered: another version, account, target or description",
        ));
    }
    if call.about["effect"] != "read" && !approves && !allowed {
        return Err(refused(
            "this changes something, which this device may not decide; the user can allow it with `sei tool allow`",
        ));
    }
    let equal: Option<String> = tx
        .query_row(
            "SELECT o.id FROM effect_receipts o JOIN effect_receipts e ON e.id=?
             WHERE o.action='client_call' AND o.request_sha256=e.request_sha256 AND o.id<>e.id AND o.state IN ('sending','unknown') LIMIT 1",
            [own.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(equal) = equal {
        return Err(refused(format!(
            "nobody knows yet what became of {equal}, which does the same; the user can say it with `sei tool settle`"
        )));
    }
    tx.execute(
        &format!("UPDATE effect_receipts SET state='sending',external_ref=?2,attempts=attempts+1,updated_at={NOW} WHERE id=?1"),
        (own.to_string(), device),
    )?;
    one(tx, own)
}

fn put(tx: &Transaction<'_>, own: EffectId, by: &str, answer: &CallAnswer) -> Result<ClientCall> {
    tx.execute(
        &format!("UPDATE effect_receipts SET state=?2,external_ref=?3,last_error=?4,receipt_json=?5,updated_at={NOW} WHERE id=?1"),
        (
            own.to_string(),
            answer.state(),
            by,
            answer.why(),
            answer.given().map(Value::to_string),
        ),
    )?;
    one(tx, own)
}

fn answer(
    tx: &Transaction<'_>,
    own: EffectId,
    device: &str,
    approves: bool,
    answer: &CallAnswer,
) -> Result<ClientCall> {
    let call = one(tx, own)?;
    let same = call.state == answer.state()
        && call.reason.as_deref() == answer.why()
        && call.answer.as_ref() == answer.given();
    match call.state.as_str() {
        // It came twice.
        "sent" | "failed" | "dropped" if same && call.by.as_deref() == Some(device) => {
            return Ok(call);
        }
        "sent" | "failed" | "dropped" | "withdrawn" => {
            return Err(refused("it has its answer already"));
        }
        _ => {}
    }
    if call.question {
        if !approves {
            return Err(StoreError::Forbidden);
        }
        let expired: bool = tx.query_row(
            "SELECT coalesce(julianday(?)<=julianday('now'),0)",
            [call.about["expiresAt"].as_str()],
            |r| r.get(0),
        )?;
        return match answer {
            CallAnswer::Done(_) if expired => Err(refused(
                "it is too late for this answer; you can only decline",
            )),
            CallAnswer::Done(_) | CallAnswer::Refused(_) => put(tx, own, device, answer),
            _ => Err(refused("answer the question, or decline")),
        };
    }
    match (call.state.as_str(), answer) {
        // Nobody did it, so anybody who may use the conversation can say that nobody will.
        ("pending", CallAnswer::Refused(_)) => put(tx, own, device, answer),
        ("pending", _) => Err(refused("take it first")),
        (_, CallAnswer::Refused(_)) => Err(refused(
            "it was handed over; say whether it was done with `sei tool settle`",
        )),
        _ if call.by.as_deref() == Some(device) => put(tx, own, device, answer),
        _ => Err(refused("another device has it")),
    }
}

/// The user says what became of a call that was handed over.
fn settle(tx: &Transaction<'_>, own: EffectId, done: bool) -> Result<ClientCall> {
    let call = one(tx, own)?;
    if call.question || !matches!(call.state.as_str(), "sending" | "unknown") {
        return Err(refused("nothing about it is unknown"));
    }
    let by = call.by.unwrap_or_default();
    let says = match done {
        true => CallAnswer::Done(json!(
            "The user says that it was done. What it gave is lost."
        )),
        false => CallAnswer::Failed("the user says that it was not done".into(), None),
    };
    put(tx, own, &by, &says)
}

/// Send a call again whose end nobody knows, if the target itself keeps it from being done twice.
/// That a device or a plugin says so is no proof.
fn again(tx: &Transaction<'_>, own: EffectId, proof: &CallProof) -> Result<ClientCall> {
    let call = one(tx, own)?;
    let CallProof::Target {
        key,
        request_sha256,
        account,
        until,
    } = proof
    else {
        return Err(refused("nothing proves that it would not be done twice"));
    };
    if call.state != "unknown" || call.question {
        return Err(refused("nobody waits for this to be sent again"));
    }
    if let Some(why) = estop::holds(tx, &own.to_string())? {
        return Err(StoreError::CannotRun(why));
    }
    let by = call.by.as_deref().unwrap_or_default();
    let (digest, tries, still, in_time): (String, i64, bool, bool) = tx.query_row(
        "SELECT request_sha256,attempts,
           ?2='local' OR EXISTS(SELECT 1 FROM paired_devices WHERE id=?2 AND revoked_at IS NULL),
           coalesce(julianday(?3)>julianday('now'),0) FROM effect_receipts WHERE id=?1",
        (own.to_string(), by, until),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let why = if *key != own || *request_sha256 != digest {
        "the target would not know it as the same one"
    } else if call.about["account"].as_str() != Some(account) {
        "it would be done for another account"
    } else if !in_time {
        "the target does not remember it any more"
    } else if !still {
        "the device that did it has no access any more"
    } else if tries >= TRIES {
        "it was sent often enough"
    } else {
        tx.execute(
            &format!("UPDATE effect_receipts SET state='sending',attempts=attempts+1,updated_at={NOW} WHERE id=?"),
            [own.to_string()],
        )?;
        return one(tx, own);
    };
    Err(refused(why))
}

/// Everything that was asked goes back now. After this, nothing of it is open.
/// They go to the agent in `turn`, with the message that this turn is for.
fn close(
    tx: &Transaction<'_>,
    session: &str,
    turn: PhysicalSessionId,
) -> Result<Option<Vec<ClientCall>>> {
    let all = open(tx, session)?;
    if all.is_empty() || !all.iter().all(ClientCall::settled) {
        return Ok(None);
    }
    tx.execute(
        &format!(
            "UPDATE effect_receipts SET receipt_json=NULL,payload_json=json_set(payload_json,'$.over',{NOW},'$.with',
               (SELECT q.id FROM agent_queue_items q JOIN timeline_events e ON e.id=q.input_event_id
                WHERE q.agent_id=?1 AND e.physical_session_id=?2))
             WHERE agent_id=?1 AND {OPEN}"
        ),
        (session, turn.to_string()),
    )?;
    Ok(Some(all))
}

/// What the turn asked for is not wanted any more. What was handed over stays as it is.
pub(super) fn withdraw(tx: &Transaction<'_>, session: &str, why: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE effect_receipts SET state=iif(state='pending','withdrawn',state),
           last_error=iif(state='pending',?2,last_error),
           payload_json=json_set(payload_json,'$.over',{NOW}) WHERE agent_id=?1 AND {OPEN}"
        ),
        (session, why),
    )?;
    Ok(())
}

/// Clear what a turn asked for. What nobody knows the end of still
/// holds back what does the same, until the user says what became of it.
pub(super) fn forget(tx: &Transaction<'_>, session: &str, turn: &str) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE effect_receipts SET receipt_json=NULL,destination='',last_error=NULL,
           state=iif(state='pending','withdrawn',state),
           payload_json=json_object('set',payload_json->>'$.set','turn',payload_json->>'$.turn','over',{NOW})
         WHERE agent_id=?1 AND action='{ACTION}' AND payload_json->>'$.turn'=?2"
        ),
        (session, turn),
    )?;
    Ok(())
}

pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let mut all = Vec::new();
    let limit = format!("?1='' AND {OPEN} AND NOT {SETTLED}");
    for call in some(db, &limit, "")?.into_iter().take(100) {
        let name = &call.name;
        let out = call.state != "pending";
        let title = match (call.question, call.about["message"].as_str(), out) {
            (true, Some(asks), _) => format!("An agent asks: {asks}"),
            (true, None, _) => "An agent asks something".into(),
            (_, _, false) => format!("An agent waits for {name}"),
            (_, _, true) => format!("Nobody said yet what became of {name}"),
        };
        let options = match out {
            false => vec![feed::option("decline", "Decline", None)],
            true => vec![
                feed::option("done", "It was done", None),
                feed::option("not_done", "It was not", None),
            ],
        };
        all.push(FeedCard {
            card_id: call.id.to_string(),
            kind: ACTION.into(),
            version: String::new(),
            needs_you: true,
            title,
            project_id: None,
            work_item_id: None,
            session_id: Some(call.session),
            lead: None,
            options,
            details: json!({ "input": call.input, "device": call.by.unwrap_or(call.offered_by),
                "expires_at": call.about["expiresAt"] }),
            blocks: 0,
            created_at: call.created_at,
        });
    }
    Ok(all)
}

impl CallStore for StorePool {
    async fn ask_client(
        &self,
        session: AgentId,
        turn: PhysicalSessionId,
        offered_by: Option<sei_types::id::DeviceId>,
        asked: Vec<NewCall>,
    ) -> StoreResult<Vec<ClientCall>> {
        self.queued(move |tx| ask(tx, session, turn, &named(offered_by), &asked))
            .await
    }

    async fn open_calls(&self, session: AgentId) -> StoreResult<Vec<ClientCall>> {
        self.reading(move |db| open(db, &session.to_string())).await
    }

    async fn client_call(&self, own: EffectId) -> StoreResult<ClientCall> {
        self.reading(move |db| one(db, own)).await
    }

    async fn prompt_of(
        &self,
        turn: PhysicalSessionId,
    ) -> StoreResult<Option<sei_types::id::EventId>> {
        self.reading(move |db| {
            let found: Option<String> = db
                .query_row(
                    "SELECT id FROM timeline_events WHERE physical_session_id=? AND kind='message.user' AND codec<>254 ORDER BY seq LIMIT 1",
                    [turn.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            found.as_deref().map(id).transpose()
        })
        .await
    }

    async fn allow_call(
        &self,
        own: EffectId,
        device: Option<sei_types::id::DeviceId>,
    ) -> StoreResult<ClientCall> {
        self.queued(move |tx| {
            if one(tx, own)?.state != "pending" {
                return Err(refused("it was handed over already, and stays there"));
            }
            tx.execute(
                "UPDATE effect_receipts SET payload_json=json_set(payload_json,'$.allowed',
                   json_insert(coalesce(payload_json->'$.allowed','[]'),'$[#]',?2)) WHERE id=?1",
                (own.to_string(), named(device)),
            )?;
            one(tx, own)
        })
        .await
    }

    async fn take_call(
        &self,
        own: EffectId,
        device: Option<sei_types::id::DeviceId>,
        with: Option<Value>,
        approves: bool,
    ) -> StoreResult<ClientCall> {
        self.queued(move |tx| take(tx, own, &named(device), with.as_ref(), approves))
            .await
    }

    async fn answer_call(
        &self,
        own: EffectId,
        device: Option<sei_types::id::DeviceId>,
        approves: bool,
        given: CallAnswer,
    ) -> StoreResult<ClientCall> {
        self.queued(move |tx| answer(tx, own, &named(device), approves, &given))
            .await
    }

    async fn settle_call(&self, own: EffectId, done: bool) -> StoreResult<ClientCall> {
        self.queued(move |tx| settle(tx, own, done)).await
    }

    async fn repeat_call(&self, own: EffectId, proof: CallProof) -> StoreResult<ClientCall> {
        self.queued(move |tx| again(tx, own, &proof)).await
    }

    async fn close_calls(
        &self,
        session: AgentId,
        turn: PhysicalSessionId,
    ) -> StoreResult<Option<Vec<ClientCall>>> {
        self.queued(move |tx| close(tx, &session.to_string(), turn))
            .await
    }

    async fn went_with(&self, own: EffectId) -> StoreResult<Option<QueueItemId>> {
        self.reading(move |db| {
            let with: Option<String> = db.query_row(
                "SELECT payload_json->>'$.with' FROM effect_receipts WHERE id=?",
                [own.to_string()],
                |r| r.get(0),
            )?;
            with.as_deref().map(id).transpose()
        })
        .await
    }

    async fn answered_calls(&self) -> StoreResult<Vec<AgentId>> {
        self.reading(|db| {
            let mut query = db.prepare(&format!(
                "SELECT agent_id FROM effect_receipts WHERE {OPEN} GROUP BY agent_id HAVING min({SETTLED})=1"
            ))?;
            let ids = query.query_map([], |r| r.get::<_, String>(0))?;
            ids.map(|one| id(&one?)).collect()
        })
        .await
    }
}
