//! The plugin's side, for one written in Rust.
use crate::{
    request::{Became, Send},
    wire::{Call, FromPlugin, ToPlugin},
};
use serde_json::Value;
use std::io::{self, BufRead, Write};

/// The way to Sei while it waits for this plugin.
pub struct Host<'a> {
    from: &'a mut dyn BufRead,
    to: &'a mut dyn Write,
    asked: u64,
}

/// Do what Sei asks for, once. Give this to `main`:
///
/// ```no_run
/// fn main() -> std::io::Result<()> {
///     sei_plugin::serve(|call, _| Ok(serde_json::json!({ "heard": call.input })))
/// }
/// ```
pub fn serve(work: impl FnOnce(&Call, &mut Host<'_>) -> Result<Value, String>) -> io::Result<()> {
    serve_on(&mut io::stdin().lock(), &mut io::stdout().lock(), work)
}

fn serve_on(
    from: &mut dyn BufRead,
    to: &mut dyn Write,
    work: impl FnOnce(&Call, &mut Host<'_>) -> Result<Value, String>,
) -> io::Result<()> {
    let call = match hear(from)? {
        ToPlugin::Call(call) => call,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Sei did not call",
            ));
        }
    };
    let done = work(&call, &mut Host { from, to, asked: 0 });
    let last = match done {
        Ok(output) => FromPlugin::Done { output },
        Err(why) => FromPlugin::Failed { why },
    };
    say(to, &last)
}

fn hear(from: &mut dyn BufRead) -> io::Result<ToPlugin> {
    let mut line = String::new();
    match from.read_line(&mut line)? {
        0 => Err(io::ErrorKind::UnexpectedEof.into()),
        _ => Ok(serde_json::from_str(&line)?),
    }
}

fn say(to: &mut dyn Write, said: &FromPlugin) -> io::Result<()> {
    serde_json::to_writer(&mut *to, said)?;
    to.write_all(b"\n")?;
    to.flush()
}

impl Host<'_> {
    /// Ask for what another plugin of the project offers. This plugin's manifest has to name it in
    /// `needs`, and the user decides which plugin it comes from.
    pub fn ask(&mut self, capability: &str, version: u32, input: Value) -> Result<Value, String> {
        self.asked += 1;
        let ask = FromPlugin::Ask {
            id: self.asked,
            capability: capability.to_owned(),
            version,
            input,
        };
        self.answer(&ask)
    }

    /// Have one of the requests in the manifest sent. The user has to have allowed it, and Sei adds
    /// the credential. An error means that nothing was sent.
    pub fn send(&mut self, name: &str, input: Value) -> Result<Became, String> {
        self.asked += 1;
        let send = Send {
            name: name.to_owned(),
            input,
        };
        let id = self.asked;
        let became = self.answer(&FromPlugin::Send { id, send })?;
        serde_json::from_value(became).map_err(|e| e.to_string())
    }

    /// What this plugin kept under `key`, and its revision: null and 0 if there is nothing.
    pub fn kept(&mut self, key: &str) -> Result<(Value, i64), String> {
        let (value, revision) = self.note(key, None, None)?;
        Ok((value, revision))
    }

    /// Keep `value` in the place of exactly that revision; null deletes it. An error means that
    /// somebody else was faster, so read it again.
    pub fn keep(&mut self, key: &str, value: Value, revision: i64) -> Result<i64, String> {
        Ok(self.note(key, Some(revision), Some(value))?.1)
    }

    fn note(
        &mut self,
        key: &str,
        revision: Option<i64>,
        value: Option<Value>,
    ) -> Result<(Value, i64), String> {
        self.asked += 1;
        let keep = FromPlugin::Keep {
            id: self.asked,
            key: key.to_owned(),
            revision,
            value,
        };
        let mut said = self.answer(&keep)?;
        let revision = said["revision"].as_i64().ok_or("Sei named no revision")?;
        Ok((said["value"].take(), revision))
    }

    fn answer(&mut self, asked: &FromPlugin) -> Result<Value, String> {
        say(self.to, asked).map_err(|e| e.to_string())?;
        match hear(self.from).map_err(|e| e.to_string())? {
            ToPlugin::Answer { id, output } if id == self.asked => Ok(output),
            ToPlugin::Refused { id, why } if id == self.asked => Err(why),
            _ => Err("Sei answered something else".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_plugin_is_called_asks_and_answers_in_lines_that_other_languages_can_write_too() {
        let heard = "{\"call\":{\"capability\":\"a\",\"version\":1,\"input\":2,\"plugin\":\"/plugin\",\"later\":0}}\n\
                     {\"answer\":{\"id\":1,\"output\":3}}\n{\"refused\":{\"id\":2,\"why\":\"no\"}}\n";
        let mut said = Vec::new();
        serve_on(&mut heard.as_bytes(), &mut said, |call, host| {
            assert_eq!((&call.input, &call.project), (&json!(2), &None));
            assert_eq!(host.ask("b", 1, json!(null)), Ok(json!(3)));
            host.ask("b", 1, json!({}))
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(said).unwrap(),
            "{\"ask\":{\"id\":1,\"capability\":\"b\",\"version\":1,\"input\":null}}\n\
             {\"ask\":{\"id\":2,\"capability\":\"b\",\"version\":1,\"input\":{}}}\n\
             {\"failed\":{\"why\":\"no\"}}\n"
        );
        // It cannot say for which project it asks, nor as whom.
        for more in ["project", "caller"] {
            let ask = json!({ "ask": { "id": 1, "capability": "b", "version": 1, "input": 1, more: "x" } });
            assert!(serde_json::from_value::<FromPlugin>(ask).is_err(), "{more}");
        }
    }
}
