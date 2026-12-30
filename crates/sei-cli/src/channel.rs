//! `sei channel`: messages from chat services become suggested Tasks, Tasks run for what
//! happened on GitHub and elsewhere, and answers that you wrote or approved go back.
use crate::{by_a_person, call, fail, line, new_key};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

/// How long `reply` waits to see what becomes of the answer.
const TOLD: Duration = Duration::from_secs(20);

#[derive(clap::Subcommand)]
pub enum Channel {
    /// Take in messages or events with a credential from config.toml. Nothing answers by itself,
    /// and only a Task that `sei tasks schedule --on` named starts for an event.
    ///
    /// To change a channel, add it again.
    Add {
        /// The name of the credential. Its kind is telegram, slack, discord, lark, email,
        /// github or webhook.
        credential: String,
        /// The full ID of the project that Tasks made of messages belong to.
        #[arg(long)]
        project: String,
        /// Who is in charge of them, instead of the project's coordinator.
        #[arg(long)]
        bot: Option<String>,
        /// Your own ID there. Messages from anybody else are marked as from outside, and a Task
        /// made of them runs only in a sandbox. For events, everybody whose doing may start a
        /// Task; the only one that a webhook has is `service`. Not for mail, which anybody can
        /// write in your name.
        #[arg(long, value_name = "SENDER", value_delimiter = ',')]
        allow: Vec<String>,
    },
    /// Every channel and the threads that somebody wrote in.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Take in nothing more, and keep back what was not sent yet.
    Remove { channel: String },
    /// Answer in a thread. What you write goes out as it is, once.
    Reply { thread: String, text: String },
    /// Answers, and what became of each part of them.
    Messages {
        thread: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// The last 50 events that came in the last seven days, and what became of each.
    Events {
        channel: String,
        #[arg(long)]
        json: bool,
    },
    /// Keep back the parts of an answer that were not sent yet.
    Cancel { message: String },
}

fn text(of: &Value, key: &str) -> String {
    line(of[key].as_str().unwrap_or_default())
}

fn all(of: &Value) -> &[Value] {
    of.as_array().map_or(&[], Vec::as_slice)
}

fn show(message: &Value) {
    println!(
        "{}  {:<9}  {}  to {}",
        text(message, "message_id"),
        text(message, "state"),
        text(message, "created_at"),
        text(message, "thread_id")
    );
    for (n, part) in all(&message["parts"]).iter().enumerate() {
        println!(
            "    part {}: {}  {}",
            n + 1,
            text(part, "state"),
            text(part, "reason")
        );
    }
}

fn became(what: &str) -> &str {
    match what {
        "started" => "runs a Task",
        "suggested" => {
            "suggested as a Task, because --allow does not name the sender or it is from outside"
        }
        "no_rule" => "nothing, because no Task is there for events of this kind",
        "no_match" => "nothing, because it does not have the values that --match asks for",
        "full" => "left out, because the workflow of a plugin already has too much under way",
        "own" => "nothing, because Sei did this itself",
        "bot" => "nothing, because a bot did this that --allow does not name",
        "told_before" => "nothing, because Sei was told of it before",
        "too_many" => "left out, because too many suggested Tasks wait for you",
        other => other,
    }
}

pub async fn run(home: &Path, action: Channel) -> Result<(), (u8, String)> {
    let ask =
        async |method: &str, params: Value| call(home, method, params, None).await.map_err(fail);
    match action {
        Channel::Add {
            credential,
            project,
            bot,
            allow,
        } => {
            by_a_person().map_err(fail)?;
            let bot = match bot {
                Some(bot) => crate::bot::find(home, &bot).await?["id"].take(),
                None => Value::Null,
            };
            let params = json!({ "credential": credential, "project_id": project, "bot": bot, "allow": allow });
            let channel = ask("channel.connect", params).await?;
            println!(
                "added {}; see `sei channel list`",
                text(&channel, "channel_id")
            );
        }
        Channel::List { json } => {
            let found = ask("channel.list", json!({})).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for channel in all(&found["channels"]) {
                let state = match channel["on"] == true || channel["status"] == "error" {
                    true => text(channel, "status"),
                    false => "removed".into(),
                };
                let id = text(channel, "channel_id");
                println!(
                    "{id}  {:<12}  {}  {}",
                    state,
                    text(channel, "credential"),
                    text(channel, "error")
                );
                if let Some(address) = channel["address"].as_str() {
                    println!("    takes events at {}", line(address));
                }
                if let Some(dropped) = channel["dropped"].as_u64().filter(|n| *n > 0) {
                    println!(
                        "    {dropped} messages were left out, because too many waited for you"
                    );
                }
                for thread in all(&found["threads"])
                    .iter()
                    .filter(|t| text(t, "channel_id") == id)
                {
                    println!(
                        "    {}  {}  last from {}",
                        text(thread, "thread_id"),
                        text(thread, "place"),
                        text(thread, "last_from")
                    );
                }
            }
        }
        Channel::Remove { channel } => {
            by_a_person().map_err(fail)?;
            ask("channel.remove", json!({ "channel_id": channel })).await?;
            println!("removed {}", line(&channel));
        }
        Channel::Reply { thread, text: said } => {
            by_a_person().map_err(fail)?;
            let params = json!({ "thread_id": thread, "text": said });
            let sent = call(home, "channel.reply", params, Some(new_key())).await;
            let mut message = sent.map_err(fail)?;
            let id = text(&message, "message_id");
            let until = tokio::time::Instant::now() + TOLD;
            while matches!(text(&message, "state").as_str(), "pending" | "sending")
                && tokio::time::Instant::now() < until
            {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let now = ask("channel.messages", json!({ "thread_id": thread })).await?;
                let now = all(&now).iter().find(|now| text(now, "message_id") == id);
                message = now.cloned().unwrap_or(message);
            }
            show(&message);
            return match text(&message, "state").as_str() {
                "sent" => Ok(()),
                "pending" | "sending" => Err((1, "it is not sent yet, and goes out later".into())),
                _ => Err((
                    1,
                    "it did not arrive, or not for certain. Nothing sends it again".into(),
                )),
            };
        }
        Channel::Messages { thread, json } => {
            let found = ask("channel.messages", json!({ "thread_id": thread })).await?;
            match json {
                true => println!("{found}"),
                false => all(&found).iter().for_each(show),
            }
        }
        Channel::Events { channel, json } => {
            let found = ask("channel.events", json!({ "channel_id": channel })).await?;
            if json {
                println!("{found}");
                return Ok(());
            }
            for event in all(&found) {
                println!(
                    "{}  {}  {}  {}: {}",
                    text(event, "at"),
                    text(event, "kind"),
                    text(event, "thread"),
                    text(event, "sender"),
                    became(event["became"].as_str().unwrap_or_default())
                );
            }
        }
        Channel::Cancel { message } => {
            by_a_person().map_err(fail)?;
            show(&ask("channel.cancel", json!({ "message_id": message })).await?);
        }
    }
    Ok(())
}
