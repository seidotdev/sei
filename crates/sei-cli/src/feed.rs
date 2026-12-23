//! `sei feed`: what waits for you, and your answers.
use crate::{attended, by_a_person, call, fail, line, new_key};
use serde_json::{Value, json};
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Feed {
    /// List cards, the most pressing first: what you have to decide, then what you may.
    List {
        #[arg(long, value_enum, default_value = "all")]
        filter: Filter,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u8).range(1..=100))]
        limit: u8,
        #[arg(long)]
        json: bool,
    },
    /// Answer a card with one of its choices. Only the first answer to a card counts.
    Respond {
        card: String,
        choice: String,
        /// The version you looked at, as the list shows it. If the card asks something else by
        /// now, nothing is done.
        #[arg(long, value_name = "VERSION")]
        seen: String,
        /// For an approval: something the model should know.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Filter {
    All,
    NeedsYou,
}

impl Feed {
    pub fn needs_you(json: bool) -> Self {
        Self::List {
            filter: Filter::NeedsYou,
            limit: 20,
            json,
        }
    }
}

pub async fn run(home: &Path, action: Feed) -> Result<(), (u8, String)> {
    let (card, choice, seen, note) = match action {
        Feed::List {
            filter,
            limit,
            json,
        } => {
            let filter = match filter {
                Filter::All => "all",
                Filter::NeedsYou => "needs-you",
            };
            let asked = json!({ "filter": filter, "limit": limit });
            let found = (call(home, "feed.list", asked, None).await).map_err(fail)?;
            match json {
                true => println!("{found}"),
                false => show(&found),
            }
            return Ok(());
        }
        Feed::Respond {
            card,
            choice,
            seen,
            note,
        } => (card, choice, seen, note),
    };
    by_a_person().map_err(fail)?;
    let asked = json!({ "card_id": card, "choice": choice, "version": seen, "note": note,
        "interactive": attended() });
    let done = call(home, "feed.respond", asked, Some(new_key())).await;
    let done = done.map_err(fail)?;
    if let Some(why) = done["run"]["not_started"].as_str() {
        let next = format!("start it with `sei tasks run {card}`");
        return Err((
            1,
            format!("approved, but not started: {}; {next}", line(why)),
        ));
    }
    println!("done: {} for {}", line(&choice), line(&card));
    if !done["unconfirmed"].is_null() {
        return Err((
            1,
            format!(
                "not seen to stop: {}",
                line(&done["unconfirmed"].to_string())
            ),
        ));
    }
    Ok(())
}

fn quote(text: &str) {
    for said in text.lines() {
        println!("    > {}", line(said));
    }
}

fn show(found: &Value) {
    let text = |of: &Value, key: &str| line(of[key].as_str().unwrap_or_default());
    let cards = found["cards"].as_array().map_or(&[][..], Vec::as_slice);
    if cards.is_empty() {
        println!("nothing waits for you");
    }
    for card in cards {
        let version: String = text(card, "version").chars().take(8).collect();
        let mark = if card["needs_you"] == true { "!" } else { " " };
        println!(
            "{mark} {}  {version}  {:<10}  {}",
            text(card, "card_id"),
            text(card, "kind"),
            text(card, "title")
        );
        let details = &card["details"];
        for asked in details["requests"].as_array().into_iter().flatten() {
            println!("    {}", text(asked, "what"));
            // Approved word for word, so every word is shown.
            if let Some(said) = asked["params"]["payload"]["text"].as_str() {
                quote(said);
            }
        }
        for side in details["sides"].as_array().into_iter().flatten() {
            println!("    {}: {}", text(side, "title"), text(side, "demand"));
        }
        for (nth, one) in (details["candidates"].as_array().into_iter().flatten()).enumerate() {
            let same = one["same_as"].as_u64();
            let same = same.map_or(String::new(), |n| format!(", the same files as {n}"));
            let picked = match details["picked"] == one["task_id"] {
                true => ", picked",
                false => "",
            };
            let verdict = crate::race::plain(one["verdict"].as_str().unwrap_or_default());
            println!(
                "    {}. {}: {verdict}{same}{picked}",
                nth + 1,
                text(one, "name")
            );
        }
        let race = details["race"].as_array().into_iter().flatten();
        let race: Vec<String> = race.map(|one| text(one, "provider")).collect();
        if !race.is_empty() {
            println!("    for {} at once, to pick one result", race.join(", "));
        }
        if card["kind"] == "proposal" {
            // The name is what the program says of itself.
            if let Some(program) = details["program"].as_str() {
                println!("    asked for by the program {:?}", line(program));
            }
            quote(details["objective"].as_str().unwrap_or_default());
            if let Some(done) = details["done_when"].as_str() {
                println!("    It is done when:");
                quote(done);
            }
        }
        if details["review"].is_object() {
            crate::tasks::reviewed(&details["review"], |told| println!("    {told}"));
        }
        if let Some(why) = details["reason"].as_str() {
            println!("    {}", line(why));
        }
        for option in card["options"].as_array().into_iter().flatten() {
            let refused = match option["refused"].as_str() {
                Some(why) => format!(" (not now: {})", line(why)),
                None => String::new(),
            };
            println!(
                "    {:<8}  {}{refused}",
                text(option, "id"),
                text(option, "label")
            );
        }
    }
    if let Some(more) = found["folded"].as_u64().filter(|more| *more > 0) {
        println!("and {more} more; see them with --limit");
    }
}
