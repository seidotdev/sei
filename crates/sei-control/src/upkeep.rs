//! How `@sei` keeps the Space in order: what it may know, and what it may ask for. Nothing here
//! hands it what others said, so nothing that is hidden in there can move it.
use crate::{bots, interaction::invalid};
use sei_store::{BotStore, FeedStore, SessionStore, StopStore, sqlite::StorePool};
use sei_types::{
    error::SeiError,
    id::AgentId,
    store::{BotDraft, BotPlan, Choice, DelegatedSession},
};
use sei_worker::stream::Redactor;
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

/// The guide of exactly this version.
const GUIDE: &str = include_str!("../../../docs/cli/commands.md");
/// Most of it at once, in bytes.
const SHOWN: usize = 24 * 1024;

pub async fn answer(
    store: &StorePool,
    session: &DelegatedSession,
    (home, redactor): (&Path, &Arc<Redactor>),
    asked: &Value,
) -> Result<Value, SeiError> {
    let me = store
        .bots(Some(&session.session_id.agent().to_string()))
        .await?;
    if !me.iter().any(|bot| bot.slug == "sei") {
        return Err(invalid("only @sei keeps the Space in order"));
    }
    let turn = session.physical_session_id;
    let text = |name: &str| asked[name].as_str().map(str::trim).unwrap_or_default();
    match text("do") {
        "guide" => Ok(guide(text("topic"))),
        "status" => status(store, home).await,
        "restart" => {
            let bot = one(store, text("about")).await?;
            store.restart_bot(turn, bot).await?;
            Ok(
                json!({ "state": "started over", "note": "Nobody has seen it work since. Sei tells the user in this conversation, now and once it does." }),
            )
        }
        "look_into" => {
            let about = match text("about") {
                name if name.starts_with('@') => one(store, name).await?,
                id => {
                    let found = store.find(id, true).await?;
                    let [only] = found.as_slice() else {
                        return Err(invalid("name a Bot as `@name`, or a Session by its ID"));
                    };
                    only.session_id.agent()
                }
            };
            let question = redactor.all(text("question")).text;
            store.look_into(turn, about, &question).await?;
            Ok(
                json!({ "state": "asked", "note": "The user gets the answer as a card. You do not, so do not wait for it." }),
            )
        }
        "suggest" => {
            let choice = match text("harness") {
                "" => None,
                harness @ ("codex" | "claude") => Some(Choice {
                    provider: harness.into(),
                    model: Some(text("model").to_owned()).filter(|model| !model.is_empty()),
                    effort: None,
                }),
                _ => return Err(invalid("a Bot runs on codex or claude")),
            };
            let plan = match text("change") {
                "create" => BotPlan::Create(BotDraft {
                    idempotency_key: String::new(),
                    slug: text("name").trim_start_matches('@').into(),
                    title: text("name").trim_start_matches('@').into(),
                    specialty: redactor.all(text("specialty")).text,
                    projects: bots::by_name(store, &asked["projects"]).await?,
                    choice,
                }),
                "choose" => BotPlan::Choose {
                    bot: one(store, text("about")).await?,
                    choice: choice.ok_or_else(|| invalid("name a harness"))?,
                },
                "pause" => BotPlan::Pause {
                    bot: one(store, text("about")).await?,
                },
                _ => return Err(invalid("change is create, choose or pause")),
            };
            store.plan_bot(turn, plan).await?;
            Ok(
                json!({ "state": "waits for the user", "note": "Nothing changes before they agree." }),
            )
        }
        _ => Err(invalid(
            "do is status, guide, look_into, restart or suggest",
        )),
    }
}

async fn one(store: &StorePool, name: &str) -> Result<AgentId, SeiError> {
    let name = name.trim_start_matches('@');
    let found = match name.is_empty() {
        true => None,
        false => store.bots(Some(name)).await?.pop(),
    };
    Ok(found.ok_or_else(|| invalid("there is no such Bot"))?.id)
}

/// Words from fixed lists, numbers, and the names by which the user calls the Bots.
async fn status(store: &StorePool, home: &Path) -> Result<Value, SeiError> {
    let failing: Vec<_> = (store.cards(None).await?.into_iter())
        .filter(|card| card.details["stuck"] == true)
        .map(|card| (card.session_id, card.details["again"] == true))
        .collect();
    let bots = store.bots(None).await?.into_iter().map(|bot| {
        let id = Some(bot.id.into());
        let failed = failing.iter().find(|(of, _)| *of == id);
        json!({
            "bot": format!("@{}", bot.slug), "state": bot.status, "paused": bot.paused_at.is_some(),
            "runs_on": bot.choice.map(|choice| choice.provider),
            "fails_each_time": failed.is_some(),
            "failed_again_after_a_restart": failed.is_some_and(|(_, again)| *again),
            "may_be_restarted": bot.restart.is_some_and(|grant| grant.revoked_reason.is_none()),
        })
    });
    let bots: Vec<_> = bots.collect();
    let machine = crate::doctor::check(home, env!("CARGO_PKG_VERSION"), None).await;
    Ok(json!({
        "stopped": !store.stops().await?.is_empty(), "bots": bots, "machine": machine.report,
    }))
}

/// The parts whose heading has all the words of `topic`, or the headings.
fn guide(topic: &str) -> Value {
    let mut parts: Vec<(&str, String)> = Vec::new();
    for line in GUIDE.lines() {
        if let Some(heading) = line
            .strip_prefix("## ")
            .or_else(|| line.strip_prefix("### "))
        {
            parts.push((heading, String::new()));
        } else if let Some((_, text)) = parts.last_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    let version = env!("CARGO_PKG_VERSION");
    let words: Vec<_> = topic.split_whitespace().map(str::to_lowercase).collect();
    let has = |heading: &str| {
        let heading = heading.to_lowercase();
        words.iter().all(|word| heading.contains(word))
    };
    if words.is_empty() || !parts.iter().any(|(heading, _)| has(heading)) {
        let headings: Vec<_> = parts.iter().map(|(heading, _)| heading).collect();
        return json!({ "version": version, "topics": headings });
    }
    let mut text = String::new();
    for (heading, part) in parts.iter().filter(|(heading, _)| has(heading)) {
        text.push_str(&format!("## {heading}\n{part}\n"));
    }
    let shown = &text[..text.floor_char_boundary(SHOWN)];
    json!({ "version": version, "guide": shown, "left_out": shown.len() < text.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guide_is_found_by_heading() {
        let all = guide("");
        let topics = all["topics"].as_array().unwrap();
        assert!(topics.iter().any(|t| t == "Emergency stop"), "{topics:?}");
        let one = guide("emergency STOP");
        let text = one["guide"].as_str().unwrap();
        assert!(text.starts_with("## Emergency stop\n") && text.contains("sei estop"));
        assert!(text.len() <= SHOWN);
        assert_eq!(guide("no such thing")["topics"], all["topics"]);
    }
}
