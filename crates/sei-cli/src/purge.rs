//! Purging from this machine: look, permit, confirm.
use serde_json::{Value, json};
use std::path::Path;

#[derive(clap::Args)]
pub struct Step {
    /// Permit exactly what is shown, once, within 15 minutes. Purges nothing. Prints the ID of
    /// the permission.
    #[arg(long)]
    allow: bool,
    /// Purge what the permission of this ID is for. The same again tells how that ended.
    #[arg(long, value_name = "PERMISSION-ID", conflicts_with = "allow")]
    grant: Option<String>,
    /// Permit it to delete the harnesses' own records of these conversations too. They go whole.
    #[arg(long, requires = "allow")]
    vendor_transcripts: bool,
}

pub async fn run(
    home: &Path,
    method: &str,
    mut params: Value,
    id: &str,
    step: Step,
) -> Result<(), (u8, String)> {
    let acts = step.allow || step.grant.is_some();
    params["interactive"] = json!(crate::attended());
    if acts && params["interactive"] != true {
        return Err((
            3,
            "nothing was purged; only somebody at a terminal of this machine can permit or \
             confirm a purge, not a script, a pipe or a command that an agent runs"
                .into(),
        ));
    }
    params["grant"] = json!(step.grant);
    let ask = async |params: &Value| {
        let asked = crate::call(home, method, params.clone(), None).await;
        asked.map_err(crate::fail)
    };
    params["step"] = json!("review");
    let review = ask(&params).await?;
    if review["grant"]["used"] == true {
        eprintln!("This permission was used. Asking how that purge ended.");
    } else {
        let vendor = step.vendor_transcripts || review["grant"]["vendor_copies"] == true;
        show(&review, vendor);
        if !acts {
            eprintln!(
                "\nNothing was purged. The same command with --allow permits exactly this, and \
                 with --grant it is then done."
            );
            return Ok(());
        }
        let word = if step.allow { "allow" } else { "purge" };
        // The name of a file can have letters of more than one byte.
        let end: String = id
            .chars()
            .skip(id.chars().count().saturating_sub(6))
            .collect();
        eprint!("\nType `{word} {end}` to go on: ");
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if answer.trim() != format!("{word} {end}") {
            return Err((
                1,
                "that is not what was asked for; nothing was purged".into(),
            ));
        }
    }
    params["scope_sha256"] = review["scope_sha256"].clone();
    params["vendor_transcripts"] = json!(step.vendor_transcripts);
    params["step"] = json!(if step.allow { "allow" } else { "run" });
    let done = ask(&params).await?;
    if step.allow {
        eprintln!(
            "Permitted until {}. Nothing was purged yet: the same command with --grant and this \
             ID does it.",
            text(&done["expires_at"])
        );
        println!("{}", text(&done["id"]));
        return Ok(());
    }
    eprintln!(
        "{}",
        match done["finished"] == true {
            true => "Purged. What this Sei keeps on this machine is cleared.",
            false => {
                "Purged: nobody can read it any more. Some files are still being cleared; that \
                 goes on by itself."
            }
        }
    );
    if done["blocked"].is_string() {
        eprintln!("What holds that up now: {}", text(&done["blocked"]));
    }
    for one in all(&done["workers"]) {
        let name = text(&one["worker"]);
        eprintln!(
            "- on {name}: {}",
            match one["gone"].as_bool() {
                Some(true) => "its copy of the files was removed, with what the harness kept there",
                Some(false) =>
                    "it cannot be reached now; its copy of the files, with what the harness kept \
                     there, is removed once it is connected",
                None => "what the harness there keeps beside its copy of the files may have it",
            }
        );
    }
    let failed = copies(&done["vendor_transcripts"], false);
    if failed {
        return Err((
            1,
            "some of the harnesses' own records are still there".into(),
        ));
    }
    Ok(())
}

fn text(value: &Value) -> String {
    crate::line(value.as_str().unwrap_or_default())
}

fn all(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// Everything somebody has to know before they permit or confirm it.
fn show(review: &Value, vendor: bool) {
    let scope = &review["scope"];
    let event = &review["event"];
    if event.is_object() {
        let start: String = (event["payload_json"]["text"].as_str().unwrap_or_default())
            .chars()
            .take(60)
            .collect();
        eprintln!(
            "This permanently empties one event:\n  {}  {}  {}",
            text(&event["occurred_at"]),
            text(&event["kind"]),
            crate::line(&start)
        );
        eprintln!(
            "A title made of it goes too, and so does what a run was given if this is its prompt: \
             that run cannot be retried."
        );
    } else if scope["kind"] == "file" {
        eprintln!(
            "This permanently empties {}, in all versions that have a text: {}.",
            text(&scope["path"]),
            review["events"]
        );
        eprintln!(
            "A suggested change of it goes too, and its copy in the folder that `sei bot files \
             folder` made. An editor may still have the text open: Sei asks you before it takes over \
             what is saved there again."
        );
    } else if scope["kind"] == "library" {
        eprintln!(
            "This permanently erases {} from the project's library, versions {}. Tasks that work from \
             it wait until you choose something else for them.",
            text(&scope["path"]),
            all(&scope["versions"])
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    } else {
        eprintln!(
            "This permanently empties all that {} wrote itself: {} events and {} archives.",
            crate::session_of(&text(&scope["agent"])),
            review["events"],
            all(&scope["seals"]).count()
        );
        eprintln!(
            "Its title, waiting inputs, requests for approval, results, and what its runs were \
             given go too. No run of it can be retried. The text of its Tasks stays."
        );
        if review["snapshots"] != 0 {
            eprintln!(
                "{} snapshots of the code that it made go as well. The code itself stays as it is. \
                 Git removes what only they held at its next cleanup.",
                review["snapshots"]
            );
        }
    }
    eprintln!("\nThese can read it now. Each goes on without it, in a new native session:");
    for reader in all(&review["readers"]) {
        eprintln!(
            "  {}  {}",
            text(&reader["session_id"]),
            text(&reader["title"])
        );
    }
    if all(&scope["kept_for"]).next().is_some() {
        eprintln!(
            "\nThis stays, because these forks still read it; --shared empties that part too:"
        );
        for fork in all(&scope["kept_for"]) {
            eprintln!("  {}", crate::session_of(&text(fork)));
        }
    }
    eprintln!("\nWhat it does not reach:");
    copies(&review["copies"], vendor);
    eprintln!(
        "- Whatever else a harness keeps, such as a list of prompts, and what its provider has.\n\
         - Backups and exports that you made, and other Spaces that were copied from this one.\n\
         - What another Session took over from it, what an agent wrote into files, and what was \
         sent elsewhere.\n\
         - Paired devices that are offline, until they connect again.\n\
         - A disk that is put back to an earlier state as a whole. The record of this purge goes \
         back with it, so Sei may not notice, and the text can be read again there.\n\
         \nThe time, the order, the kind and a digest of each event stay. Short text, such as a \
         password, can be guessed from its digest. If this was a password or a key, replace it \
         where it is used.\n\
         This cannot be undone, and nothing can go back to before it."
    );
}

/// The harnesses' own records. Returns whether one that was to go is still there.
fn copies(found: &Value, will_go: bool) -> bool {
    let mut failed = false;
    for pair in all(found) {
        let (copy, paths) = (&pair[0], &pair[1]);
        let whose = format!("{} {}", text(&copy["provider"]), text(&copy["native_id"]));
        if !paths.is_array() {
            eprintln!("- {whose}: Sei cannot tell where that is, so it may still have the text");
        } else if all(paths).next().is_none() {
            eprintln!("- {whose}: no file found");
        }
        for path in all(paths) {
            match path {
                Value::String(_) if will_go => {
                    eprintln!("- {whose}: deleted afterwards: {}", text(path))
                }
                Value::String(_) => eprintln!("- {whose}: kept: {}", text(path)),
                _ if path["error"].is_null() => {
                    eprintln!("- {whose}: deleted: {}", text(&path["path"]))
                }
                _ => {
                    failed = true;
                    eprintln!(
                        "- {whose}: not deleted: {}: {}",
                        text(&path["path"]),
                        text(&path["error"])
                    );
                }
            }
        }
    }
    failed
}
