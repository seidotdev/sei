//! `sei trace`: where the time and the tokens went.
use serde_json::Value;

fn seconds(ms: i64) -> String {
    format!("{:.1}s", ms as f64 / 1000.0)
}

pub fn show(found: &Value) {
    let all = found["traces"].as_array().map_or(&[][..], Vec::as_slice);
    if all.is_empty() {
        println!("no turns yet");
    }
    for (i, trace) in all.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let text = |key: &str| trace[key].as_str().unwrap_or_default().to_owned();
        let of = [text("run_id"), text("session_id")];
        println!("trace {}  {}", text("trace_id"), of.join(" ").trim());
        let spans = trace["spans"].as_array().map_or(&[][..], Vec::as_slice);
        let began = spans.iter().filter_map(|s| s["start_ms"].as_i64()).min();
        below(spans, None, 1, began.unwrap_or_default());
        if trace["archived"] == true {
            println!("  what each tool did is in the archive, so it is not listed");
        }
    }
}

/// The spans under `parent`. One whose parent is not here is at the top.
fn below(spans: &[Value], parent: Option<&str>, depth: usize, began: i64) {
    let here = |id: &str| spans.iter().any(|span| span["span_id"] == id);
    for span in spans {
        let its = span["parent_id"].as_str().filter(|id| here(id));
        if its != parent {
            continue;
        }
        println!("{:indent$}{}", "", row(span, began), indent = depth * 2);
        if let Some(id) = span["span_id"].as_str().filter(|_| depth < 8) {
            below(spans, Some(id), depth + 1, began);
        }
    }
}

fn row(span: &Value, began: i64) -> String {
    let start = span["start_ms"].as_i64().unwrap_or_default();
    let mut row = crate::line(span["kind"].as_str().unwrap_or_default());
    if let Some(name) = span["name"].as_str() {
        row.push_str(&format!(" {}", crate::line(name)));
    }
    row.push_str(&format!("  +{}", seconds(start - began)));
    match span["end_ms"].as_i64() {
        Some(end) => row.push_str(&format!("  {}", seconds(end - start))),
        None => row.push_str("  no end seen"),
    }
    if let Some(outcome) = span["outcome"]
        .as_str()
        .filter(|o| !["ended", "succeeded"].contains(o))
    {
        row.push_str(&format!("  {outcome}"));
    }
    if let Some([all, failed]) = span["calls"].as_array().map(Vec::as_slice) {
        row.push_str(&format!("  {all} calls"));
        if *failed != 0 {
            row.push_str(&format!(", {failed} failed"));
        }
    }
    let used = &span["used"];
    let n = |key: &str| used[key].as_i64();
    if let Some(input) = n("input_tokens") {
        row.push_str(&format!("  in {input}"));
        if let Some(cached) = n("cached_tokens").filter(|n| *n > 0) {
            row.push_str(&format!(" ({cached} cached)"));
        }
    }
    if let Some(output) = n("output_tokens") {
        row.push_str(&format!("  out {output}"));
    }
    if let Some(cost) = n("cost_microusd") {
        row.push_str(&format!("  about ${:.4}", cost as f64 / 1e6));
    }
    row
}

#[derive(clap::Subcommand)]
pub enum Debug {
    /// Go through a Session's stored history again, also when it is archived: whether it is
    /// unchanged and complete, and whether each run ended as Sei's rules say. No model is asked,
    /// nothing runs, and nothing is written.
    Replay {
        /// A Session or Bot by ID or name.
        session: String,
        #[arg(long)]
        json: bool,
    },
}

pub async fn debug(home: &std::path::Path, action: Debug) -> Result<(), (u8, String)> {
    let Debug::Replay { session, json } = action;
    let params = serde_json::json!({ "target": session });
    let found = crate::call(home, "debug.replay", params, None).await;
    let found = found.map_err(crate::fail)?;
    match json {
        true => println!("{found}"),
        false => replayed(&found),
    }
    match found["verdict"].as_str() {
        Some("different") => Err((1, "the history is not as it was written".into())),
        _ => Ok(()),
    }
}

fn replayed(found: &Value) {
    let list = |key: &str| found[key].as_array().cloned().unwrap_or_default();
    let said = match found["verdict"].as_str() {
        Some("same") => "complete and unchanged",
        Some("incomplete") => "unchanged as far as it is still there",
        _ => "not as it was written",
    };
    let digest = found["digest"].as_str().unwrap_or_default();
    println!("{} events, {said}\ndigest {digest}", found["events"]);
    for turn in list("turns") {
        let text = |key: &str| turn[key].as_str().unwrap_or_default().to_owned();
        let mut row = format!(
            "  {}  events {}-{}  tool calls {}",
            text("turn"),
            turn["events"][0],
            turn["events"][1],
            turn["tool_calls"]
        );
        match turn["outcome"].as_str() {
            Some(outcome) => row.push_str(&format!("  {outcome}")),
            None => row.push_str("  no end on record"),
        }
        if let Some(check) = turn["check"].as_str() {
            row.push_str(&format!("  check {check}"));
        }
        if let Some(run) = turn["run"][1].as_str() {
            row.push_str(&format!("  run {run}"));
        }
        println!("{row}");
    }
    for gap in list("gaps") {
        let why = gap["why"].as_str().unwrap_or_default();
        println!("  events {}-{} are {why}", gap["from"], gap["to"]);
    }
    for fault in list("faults") {
        let what = crate::line(fault["what"].as_str().unwrap_or_default());
        println!("  event {}: {what}", fault["at"]);
    }
}

#[derive(clap::Subcommand)]
pub enum Corpus {
    /// Write finished work of this Space to a file, one example per line, and what was left out to
    /// another beside it. Known secrets and the path of your home folder are replaced; everything
    /// else is as it was said, so read it before you pass it on. A later purge does not reach it.
    Export {
        /// `eval`: a question and the answer that counted. `sft`: whole conversations with their
        /// tool calls. `dpo`: from races, the answer you picked and one you did not.
        #[arg(long, value_parser = ["eval", "sft", "dpo"])]
        format: String,
        /// Only this project, by ID.
        #[arg(long, value_name = "ID")]
        project: Option<String>,
        /// The folder for both files.
        #[arg(long, default_value = ".")]
        out: std::path::PathBuf,
        #[arg(long)]
        json: bool,
    },
}

pub async fn corpus(home: &std::path::Path, action: Corpus) -> Result<(), (u8, String)> {
    let Corpus::Export {
        format,
        project,
        out,
        json,
    } = action;
    let out = std::path::absolute(&out).map_err(|e| (1, format!("{}: {e}", out.display())))?;
    let params = serde_json::json!({ "format": format, "project_id": project, "out": out });
    let made = crate::call(home, "corpus.export", params, None).await;
    let made = made.map_err(crate::fail)?;
    if json {
        println!("{made}");
        return Ok(());
    }
    let path = crate::line(made["path"].as_str().unwrap_or_default());
    println!("{path}  {} examples", made["meta"]["rows"]);
    for (why, n) in made["meta"]["left_out"].as_object().into_iter().flatten() {
        println!("  left out  {n}  {}", why.replace('_', " "));
    }
    for how in ["dropped", "changed"] {
        for (what, n) in made["meta"]["lost"][how].as_object().into_iter().flatten() {
            println!("  {how}  {n}  {}", what.replace('_', " "));
        }
    }
    Ok(())
}
