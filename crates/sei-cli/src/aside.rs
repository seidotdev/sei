//! Questions that leave no trace. What was asked and answered before is only in this process,
//! which sends it along with the next question.
use crate::{attended, by_a_person, call, fail};
use serde_json::{Value, json};
use std::{io::Write, path::Path};

/// Ask one question, or, at a terminal, one after the other until the input ends. `mode` is
/// `btw` beside a conversation, or `ephemeral` for a question to a Bot apart from its own.
pub async fn ask(
    home: &Path,
    target: &str,
    mode: &str,
    question: Option<String>,
    on: (Option<String>, Option<String>),
    about: Value,
) -> Result<(), (u8, String)> {
    // Another agent has to say where it can be read what it wants to know.
    by_a_person().map_err(fail)?;
    let mut earlier: Vec<[String; 2]> = Vec::new();
    let mut answer = async |question: String| {
        let params = json!({ "target": target, "mode": mode, "question": question,
            "earlier": earlier, "harness": on.0, "model": on.1, "about": about });
        let said: Value = call(home, "agent.ask", params, None).await.map_err(fail)?;
        let said = said["answer"].as_str().unwrap_or_default().to_owned();
        println!("{said}");
        earlier.push([question, said]);
        Ok::<_, (u8, String)>(())
    };
    if let Some(question) = question {
        return answer(question).await;
    }
    if !attended() {
        return Err((2, "say what to ask".into()));
    }
    eprintln!("Nothing asked or answered here is kept. Ctrl+D ends it.");
    loop {
        eprint!("? ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line);
        if read.map_err(|e| (1, e.to_string()))? == 0 {
            return Ok(());
        }
        if line.trim().is_empty() {
            continue;
        }
        // One that got no answer can be asked again.
        if let Err((_, why)) = answer(line.trim().to_owned()).await {
            eprintln!("sei: {why}");
        }
    }
}
