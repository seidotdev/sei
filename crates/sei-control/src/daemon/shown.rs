//! "The second one" means the list that was on the screen of whoever wrote it, not the list as it is
//! by the time that the Bot reads it. So the message keeps that list, and the Bot is told what of it
//! is still the same. It never gets a title here: what it may see of a Task is in its own tools.
use super::*;
use crate::interaction::invalid;
use sei_types::store::{OutcomeStore, Still};

pub(super) const NAME: &str = "on the screen";
const MOST: usize = 50;

/// The list that goes with a message, if there is one: `id` and `version` of each entry in its order.
pub(super) fn asked(given: &Value, may: bool) -> Result<Option<Value>, SeiError> {
    if given.is_null() {
        return Ok(None);
    }
    if !may {
        return Err(invalid(
            "`shown` goes with a new message to a Bot, and with nothing else",
        ));
    }
    let part = |one: &Value, name: &str, most: usize| -> Option<Value> {
        let text = one[name].as_str()?;
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"_-@.:/".contains(&b);
        let fine = !text.is_empty() && text.len() <= most && text.bytes().all(plain);
        fine.then(|| json!(text))
    };
    let all = given.as_array().filter(|all| all.len() <= MOST);
    let all = all.and_then(|all| {
        (all.iter())
            .map(|one| {
                Some(json!({ "id": part(one, "id", 200)?, "version": part(one, "version", 80)? }))
            })
            .collect::<Option<Vec<_>>>()
    });
    let all = all.ok_or_else(|| {
        invalid("`shown` lists what was on the screen in its order, up to 50, each with `id` and `version`")
    })?;
    Ok((!all.is_empty()).then(|| json!(all)))
}

/// What the Bot is told of the list that goes with its input, as things are now.
pub(super) async fn along(
    shared: &Shared,
    attached: &mut Vec<Value>,
) -> Result<Option<String>, SeiError> {
    let is = |file: &Value| file["media_type"] == sei_types::policy::SHOWN;
    let Some(at) = attached.iter().position(is) else {
        return Ok(None);
    };
    let list = attached.remove(at);
    let list = serde_json::from_str(list["data"].as_str().unwrap_or_default());
    let list: Vec<Value> = list.map_err(internal)?;
    let text = |one: &Value, name: &str| one[name].as_str().unwrap_or_default().to_owned();
    let list: Vec<_> = list
        .iter()
        .map(|one| (text(one, "id"), text(one, "version")))
        .collect();
    let now = shared.store.still(list.clone()).await?;
    let lines = (list.iter().zip(now).enumerate()).map(|(n, ((id, _), still))| {
        let how = match still {
            Still::Same => "as they saw it",
            Still::Changed => "changed since",
            Still::Gone => "not there any more",
        };
        format!("{}. {id}: {how}", n + 1)
    });
    Ok(Some(format!(
        "Sei, not the owner: when they wrote this, a list on their screen showed, in this order:\n{}\n\
         If they point at something by its place, they mean this list, whatever the order is now. Look at it \
         before you act on it. If it changed in what matters or is not there any more, or you cannot tell which \
         one they mean, ask.",
        lines.collect::<Vec<_>>().join("\n")
    )))
}
