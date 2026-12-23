//! What this machine and its Space are like: in words for its user, and as a report that has
//! nothing of theirs in it.
use crate::provider::{Config, Providers};
use sei_store::sqlite::StorePool;
use serde_json::{Value, json};
use std::path::Path;

pub enum Finding {
    Good,
    /// Worth knowing, and nothing has to be done.
    Note,
    Bad,
}

pub struct Checked {
    pub findings: Vec<(Finding, String)>,
    /// Versions, numbers, and words from fixed lists. A text from outside never gets in here, not
    /// even that of an error, so it needs no redaction that could miss something.
    pub report: Value,
}

/// `service` is what the daemon says of itself, if one runs.
pub async fn check(home: &Path, version: &str, service: Option<&Value>) -> Checked {
    use Finding::{Bad, Good, Note};
    let mut findings = Vec::new();
    let mut say = |finding, text: String| findings.push((finding, text));

    let system = nix::sys::utsname::uname().ok();
    let system = |part: fn(&nix::sys::utsname::UtsName) -> &std::ffi::OsStr| {
        system.as_ref().and_then(|name| plain(part(name).to_str()?))
    };
    let config = Config::read(home);
    let settings = match &config {
        Ok(config) => json!({
            "readable": true, "offline": config.offline, "listen": config.listen.is_some(),
            "relay": config.relay.is_some(), "webhooks": config.webhooks.is_some(),
            "funnel": config.funnel.is_some(), "credentials": config.credentials.len(),
            "sandbox_folders": config.sandbox.read.len(),
            "observe": config.observe.otlp.is_some() || config.observe.metrics.is_some(),
        }),
        Err(e) => {
            say(Bad, format!("settings: {e}"));
            json!({ "readable": false })
        }
    };

    let running = match service {
        Some(service) => {
            let offline = service["offline"] == true;
            let offline = if offline { ", offline" } else { "" };
            say(Good, format!("service: runs{offline}"));
            let problems = service["storage"].as_array().map_or(&[][..], Vec::as_slice);
            for problem in problems {
                let text = problem["text"].as_str().unwrap_or_default();
                say(Bad, format!("service: {text}"));
            }
            let kinds = problems
                .iter()
                .filter_map(|p| plain(p["kind"].as_str()?))
                .collect::<Vec<_>>();
            json!({ "running": true, "offline": service["offline"] == true,
                "resident": service["resident"] == true, "draining": service["draining"] == true,
                "problems": kinds })
        }
        None => {
            say(
                Note,
                "service: does not run; the next command starts it".into(),
            );
            json!({ "running": false })
        }
    };

    let mb = |bytes: u64| bytes.div_ceil(1 << 20);
    let database = match StorePool::census(home) {
        Ok((census, refused)) => {
            match (&refused, census.format) {
                (Some(why), _) => {
                    let ours = census.supported_format;
                    say(
                        Bad,
                        format!("database: {why} (this Sei reads up to format {ours})"),
                    );
                }
                (None, None) => say(Note, "database: none yet".into()),
                (None, Some(format)) => {
                    let size = mb(census.database_bytes);
                    let older = if format < census.supported_format {
                        ", upgraded when the service starts"
                    } else {
                        ""
                    };
                    say(Good, format!("database: format {format}{older}, {size} MB"));
                }
            }
            if census.free_bytes < census.purge_needs_bytes {
                let (free, needs) = (mb(census.free_bytes), mb(census.purge_needs_bytes));
                say(
                    Bad,
                    format!(
                        "disk: {free} MB are free, and erasing something for good needs {needs} MB"
                    ),
                );
            }
            let mut told = json!(census);
            told["usable"] = json!(refused.is_none());
            told
        }
        Err(e) => {
            say(Bad, format!("database: {e}"));
            json!({ "usable": false })
        }
    };

    // Whatever it may look up, it does not now.
    let providers = Providers::new(home.into(), std::sync::Arc::new(true.into()));
    let listed = providers.list(false).await.unwrap_or_default();
    let mut harnesses = Vec::new();
    let mut usable = false;
    for harness in listed["providers"].as_array().into_iter().flatten() {
        let name = harness["name"].as_str().unwrap_or_default();
        if harness["installed"] != true {
            continue;
        }
        let version = harness["installed_version"].as_str();
        let shown = version.unwrap_or("installed");
        let works = harness["unusable"].is_null();
        usable |= works;
        match harness["unusable"].as_str() {
            Some(why) => say(Note, format!("{name}: {shown}, not usable: {why}")),
            None if harness["signed_in"] == false => {
                say(Note, format!("{name}: {shown}, not signed in"));
            }
            None => say(Good, format!("{name}: {shown}")),
        }
        harnesses.push(json!({ "name": name, "version": version.and_then(plain),
            "usable": works, "signed_in": harness["signed_in"].as_bool() }));
    }
    if !usable {
        let text = "no coding agent that Sei can use is installed; see `sei provider list`";
        say(Bad, text.into());
    }

    let report = json!({
        "report": 1, "sei": version,
        "system": { "name": system(|n| n.sysname()), "release": system(|n| n.release()),
            "machine": system(|n| n.machine()) },
        "settings": settings, "service": running, "database": database, "harnesses": harnesses,
    });
    Checked { findings, report }
}

/// A version or a word as it is, and nothing for anything else.
fn plain(text: &str) -> Option<&str> {
    let fits = |c: char| c.is_ascii_alphanumeric() || ".-+_".contains(c);
    (!text.is_empty() && text.len() <= 64 && text.chars().all(fits)).then_some(text)
}
