//! `sei doctor`: is this machine fit for work, and a report to share if it is not.
use crate::line;
use sei_control::doctor::{Finding, check};
use serde_json::json;
use std::path::{Path, PathBuf};

pub async fn run(
    home: &Path,
    bundle: Option<Option<PathBuf>>,
    json: bool,
) -> Result<(), (u8, String)> {
    // It is about this machine, whichever Space the other commands use.
    let (service, unreached) = match sei_link::local::connect(home, false, None).await {
        Ok(None) => (None, None),
        Ok(Some(mut service)) => match service.call("daemon.status", json!({})).await {
            Ok(status) => (Some(status), None),
            Err(e) => (None, Some(e.to_string())),
        },
        Err(e) => (None, Some(e.to_string())),
    };
    let mut checked = check(home, env!("CARGO_PKG_VERSION"), service.as_ref()).await;
    if let Some(why) = unreached {
        checked.report["service"] = json!({ "running": null, "reached": false });
        (checked.findings).push((Finding::Bad, format!("service: it cannot be asked: {why}")));
    }
    let bad = checked
        .findings
        .iter()
        .any(|(f, _)| matches!(f, Finding::Bad));
    if json {
        println!("{}", checked.report);
    } else {
        println!("Sei {} on this machine", env!("CARGO_PKG_VERSION"));
        for (finding, text) in &checked.findings {
            let sign = match finding {
                Finding::Good => "ok",
                Finding::Note => "- ",
                Finding::Bad => "! ",
            };
            println!("{sign} {}", line(text));
        }
    }
    if let Some(to) = bundle {
        let now = std::time::UNIX_EPOCH
            .elapsed()
            .unwrap_or_default()
            .as_secs();
        let to = to.unwrap_or_else(|| format!("sei-doctor-{now}.json").into());
        sei_link::identity::write_private(&to, &checked.report, false)
            .map_err(|e| (1, format!("{}: {e}", to.display())))?;
        eprintln!(
            "Wrote {}. It has versions, numbers and states, and nothing you wrote. Look through it \
             before you share it; Sei sends it nowhere.",
            to.display()
        );
    }
    match bad {
        true => Err((1, "something needs your attention".into())),
        false => Ok(()),
    }
}
