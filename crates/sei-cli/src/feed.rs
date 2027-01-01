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
        /// Give the same answer to exactly these other cards as well. Each is answered by itself.
        #[arg(long, value_name = "CARD@VERSION", value_delimiter = ',')]
        also: Vec<String>,
    },
    /// Print a line whenever something is worth interrupting you for, until you end it.
    Watch {
        #[arg(long)]
        json: bool,
    },
    /// Compare what a model guessed that you would answer with what you did: see `[feed] guess`.
    Guesses {
        #[arg(long)]
        json: bool,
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
    let (card, choice, seen, note, also) = match action {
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
            also,
        } => (card, choice, seen, note, also),
        Feed::Watch { json } => return watch(home, json).await,
        Feed::Guesses { json } => {
            let found = (call(home, "feed.guesses", json!({}), None).await).map_err(fail)?;
            if json {
                println!("{found}");
                return Ok(());
            }
            println!(
                "{} the same as yours, {} it would have approved and you denied, {} it would have \
                 denied and you approved, {} it could not tell",
                found["same"],
                found["would_have_approved"],
                found["would_have_denied"],
                found["unsure"]
            );
            return Ok(());
        }
    };
    by_a_person().map_err(fail)?;
    let mut all = vec![(card, seen)];
    for one in also {
        let (card, seen) =
            (one.split_once('@')).ok_or((2, format!("{} is not <card>@<version>", line(&one))))?;
        all.push((card.into(), seen.into()));
    }
    let (mut worst, many) = (None, all.len() > 1);
    for (card, seen) in all {
        if let Err((code, why)) = respond(home, &card, &choice, &seen, &note).await {
            match many {
                true => eprintln!("{}: {why}", line(&card)),
                false => return Err((code, why)),
            }
            worst = Some(code);
        }
    }
    match worst {
        Some(code) => Err((code, "not every card was answered".into())),
        None => Ok(()),
    }
}

async fn watch(home: &Path, as_json: bool) -> Result<(), (u8, String)> {
    let mut connection = crate::request::connect(home).await?;
    let done = connection.call_streaming("feed.watch", json!({}), None, |_, told| {
        if as_json {
            println!("{told}");
            return;
        }
        let one = |card: &Value| {
            let text = |key: &str| line(card[key].as_str().unwrap_or_default());
            let urgent = if card["urgent"] == true { "!" } else { " " };
            println!(
                "{urgent} {}  {:<10}  {}",
                text("card_id"),
                text("card_kind"),
                text("title")
            );
        };
        match told["kind"].as_str() {
            Some("stopped") => println!("! an emergency stop is in force: `sei estop --status`"),
            Some("summary") => {
                println!(
                    "{} wait for you, and {} Tasks wait for them: `sei needs-you`",
                    told["count"], told["blocks"]
                );
                (told["cards"].as_array().into_iter().flatten()).for_each(one);
            }
            _ => one(told),
        }
    });
    done.await.map(|_| ()).map_err(fail)
}

async fn respond(
    home: &Path,
    card: &str,
    choice: &str,
    seen: &str,
    note: &Option<String>,
) -> Result<(), (u8, String)> {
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
    if choice == "deliver" && !matches!(done["state"].as_str(), Some("sent" | "there")) {
        let why = line(done["reason"].as_str().unwrap_or_default());
        return Err((1, format!("not delivered: {why}; see `sei feed list`")));
    }
    println!("done: {} for {}", line(choice), line(card));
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

/// The lines from the first that differs to the last, as they are and as they would be.
pub fn differs(now: &str, wanted: &str) {
    let (now, wanted): (Vec<_>, Vec<_>) = (now.lines().collect(), wanted.lines().collect());
    let same =
        |pairs: &mut dyn Iterator<Item = (&&str, &&str)>| pairs.take_while(|(a, b)| a == b).count();
    let before = same(&mut now.iter().zip(&wanted));
    let (old, new) = (&now[before..], &wanted[before..]);
    let after = same(&mut old.iter().rev().zip(new.iter().rev()));
    for (sign, lines) in [('-', old), ('+', new)] {
        for said in &lines[..lines.len() - after] {
            println!("    {sign} {}", line(said));
        }
    }
}

fn show(found: &Value) {
    let text = |of: &Value, key: &str| line(of[key].as_str().unwrap_or_default());
    let cards = found["cards"].as_array().map_or(&[][..], Vec::as_slice);
    if cards.is_empty() {
        println!("nothing waits for you");
    }
    if let Some(minutes) = found["minutes"].as_u64().filter(|minutes| *minutes > 0) {
        println!(
            "{} wait for you, about {minutes} minutes of work, the oldest since {}",
            found["needs_you"],
            text(found, "oldest_at")
        );
    }
    let short = |card: &Value| text(card, "version").chars().take(8).collect::<String>();
    for (nth, card) in cards.iter().enumerate() {
        let version = short(card);
        let mark = match card["needs_you"] == true {
            _ if card["urgent"] == true => "!!",
            true => "! ",
            false => "  ",
        };
        // Its reason and its choices are those of the one above it.
        if card["leads"] == false {
            println!(
                "   and {}  {version}  {}",
                text(card, "card_id"),
                text(card, "title")
            );
            continue;
        }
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
            if let Some(lacks) = details["lacks"].as_str() {
                println!("    it did not begin by itself: {lacks}");
            }
            let before = &details["refused_before"];
            if before.is_object() {
                let named = |of, key| match text(of, key) {
                    none if none.is_empty() => "no version".to_owned(),
                    version => version,
                };
                println!(
                    "    You refused this for {} on {}: {}. This one is for {}.",
                    named(before, "version"),
                    text(before, "at").get(..10).unwrap_or_default(),
                    line(&text(before, "title")),
                    named(before, "now")
                );
            }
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
        crate::tasks::how(&details["how"], |told| println!("    {told}"));
        crate::tasks::delegated(&details["delegated"], |told| println!("    {told}"));
        for one in details["inputs"].as_array().into_iter().flatten() {
            let state = match text(one, "state").as_str() {
                "current" => String::new(),
                other => format!(" ({})", other.replace('_', " ")),
            };
            let newer = one["newer"].as_str();
            let newer = newer.map_or(String::new(), |id| format!(", and there is {}", line(id)));
            println!(
                "    works from {}{state}: {}{newer}",
                text(one, "result"),
                text(one, "title")
            );
        }
        if card["kind"] == "rules" {
            println!("    {}", text(details, "why"));
            let [now, wanted] =
                ["now", "wanted"].map(|key| details[key].as_str().unwrap_or_default());
            differs(now, wanted);
        }
        if card["kind"] == "file" {
            println!("    {}", text(details, "why"));
            let gone = details["gone"].as_array().into_iter().flatten();
            for path in gone.filter_map(serde_json::Value::as_str) {
                println!("    - {}", line(path));
            }
            if details["gone"][0].is_null() {
                println!("    {}", text(details, "file"));
                println!("    sei bot files diff {}", text(details, "name"));
            }
        }
        if details["again"] == true {
            println!("    Sei started it over by itself already, and it failed again.");
        }
        let look = &details["look"];
        if look.is_object() {
            println!("    asked: {}", line(&text(look, "question")));
            match (look["answer"].as_str(), look["failed"].as_str()) {
                (Some(answer), _) => quote(answer),
                (_, Some(why)) => println!("    nothing was found out: {}", line(why)),
                _ => println!("    it is still being looked into"),
            }
        }
        for (what, plan) in details["plan"].as_object().into_iter().flatten() {
            println!("    {what}: {}", line(&plan.to_string()));
        }
        if card["kind"] == "pull" {
            println!(
                "    {}",
                line(details["reason"].as_str().unwrap_or_default())
            );
            println!("    {}", crate::tasks::pull(&details["pull"]));
        }
        if card["kind"] == "doubt" {
            quote(details["summary"].as_str().unwrap_or_default());
            for task in details["tasks"].as_array().into_iter().flatten() {
                println!(
                    "    {} works from it: {}",
                    text(task, "work_item_id"),
                    text(task, "title")
                );
            }
        }
        for of in details["follows"].as_array().into_iter().flatten() {
            println!("    follows up on: {}", line(&text(of, "title")));
        }
        if details["reworded"] == true {
            println!("    its text, or what it works from, was changed after this run began");
        }
        match details["evidence"]["check"].as_str() {
            Some("passed") if details["reworded"] == true => {
                println!("    its check still counts: the same command passed on what is there");
            }
            Some("changed") => println!("    it has another check now, which did not run yet"),
            Some("erased") => println!(
                "    what this run was given was erased, so nothing shows that its check passed"
            ),
            _ if details["unchecked"] == true => {
                println!("    its check did not pass on what there is now");
            }
            _ => {}
        }
        // Paused for one reason, so one command answers exactly those that are listed.
        let count = card["same_cause"].as_u64().unwrap_or(1);
        let same = cards[nth + 1..].iter();
        let same: Vec<_> = same.take_while(|card| card["leads"] == false).collect();
        if card["kind"] == "workflow" && !same.is_empty() {
            println!("    {count} pieces of work were paused for this reason");
            let listed = same.len() as u64 + 1;
            if listed < count {
                println!("    {listed} of them are listed, and the next ones after these");
            }
            let retry = |option: &Value| option["id"] == "retry" && option["refused"].is_null();
            let can = |card: &&Value| {
                let options = card["options"].as_array();
                options.is_some_and(|options| options.iter().any(retry))
            };
            let mut all = std::iter::once(card).chain(same).filter(can);
            let first = all.next();
            let also: Vec<_> = all
                .map(|card| format!("{}@{}", text(card, "card_id"), short(card)))
                .collect();
            if let Some(first) = first.filter(|_| !also.is_empty()) {
                println!(
                    "    try {} again: sei feed respond {} retry --seen {} --also {}",
                    also.len() + 1,
                    text(first, "card_id"),
                    short(first),
                    also.join(",")
                );
            }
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
