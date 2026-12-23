//! Files that go with a message.
use crate::{fail, line};
use data_encoding::BASE64;
use serde_json::{Value, json};
use std::path::Path;

const MOST: u64 = 20 << 20;
const PIECE: usize = 1 << 20;

/// Hand over the files that go with a message. `evt_…#1` names one of an earlier message.
pub async fn hand_over(home: &Path, named: &[String]) -> Result<Value, (u8, String)> {
    let mut all = Vec::new();
    if named.is_empty() {
        return Ok(json!(all));
    }
    let mut connection = crate::open(home).await.map_err(fail)?;
    for one in named {
        let (event, n) = one.split_once('#').unwrap_or((one, "0"));
        if let (Ok(event), Ok(n)) = (event.parse::<sei_types::id::EventId>(), n.parse::<usize>()) {
            all.push(json!({ "event": event, "n": n }));
            continue;
        }
        let path = Path::new(one);
        let cannot = |why: &dyn std::fmt::Display| (2, format!("{one}: {why}"));
        let about = std::fs::metadata(path).map_err(|e| cannot(&e))?;
        if !about.is_file() {
            return Err(cannot(&"not a file"));
        }
        if about.len() > MOST {
            return Err(cannot(&"a file may have up to 20 MB"));
        }
        let data = std::fs::read(path).map_err(|e| cannot(&e))?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut part = Value::Null;
        let mut taken = Value::Null;
        for at in (0..data.len().max(1)).step_by(PIECE) {
            let end = data.len().min(at + PIECE);
            let piece = json!({ "name": name, "part": part, "offset": at,
                "data": BASE64.encode(&data[at..end]), "last": end == data.len() });
            taken = connection
                .call("attachment.put", piece)
                .await
                .map_err(fail)?;
            part = taken["part"].clone();
        }
        if taken["redacted"] == true {
            eprintln!(
                "a secret was removed from {}; the harness gets it without",
                line(&name)
            );
        }
        all.push(json!({ "upload": taken["upload"] }));
    }
    Ok(json!(all))
}

/// The names of the files of a message, and which are gone.
pub fn names(files: &Value) -> Option<String> {
    let names: Vec<String> = (files.as_array()?.iter())
        .filter(|file| file["name"].is_string())
        .map(|file| {
            let name = line(file["name"].as_str().unwrap_or_default());
            match file["blob_sha256"].is_null() {
                true => format!("{name} (gone)"),
                false => name,
            }
        })
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}
