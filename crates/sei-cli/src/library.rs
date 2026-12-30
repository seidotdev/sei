//! `sei project files`: what the user keeps with a project.
use crate::{by_a_person, call, fail, line};
use data_encoding::{BASE64, HEXLOWER};
use sei_types::library::{PIECE, WHOLE, kept_out};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

#[derive(clap::Subcommand)]
pub enum Library {
    /// Every file with its newest version, and what the project's work delivered.
    List {
        project_id: String,
        /// Also the earlier versions, and what is left of those that were taken out.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Keep files, or all that is in a folder, as they are now. A file that was kept before gets a new
    /// version if it changed. Left out are links, places for keys, `.git` and `node_modules`.
    Add {
        project_id: String,
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Put them into this folder of the library.
        #[arg(long, value_name = "FOLDER")]
        to: Option<String>,
    },
    /// Write a version to this machine, or all that is in a folder of the library. Nothing that is
    /// there already is written over.
    Save {
        project_id: String,
        /// A path as `list` shows it, `<path>@<version>`, or the reference.
        #[arg(value_name = "FILE")]
        file: String,
        /// Into this folder, instead of the one you are in.
        #[arg(long, value_name = "PATH")]
        to: Option<PathBuf>,
    },
    /// Take out one version, or without a version all of them. Tasks that work from it wait until you
    /// choose another.
    Remove {
        project_id: String,
        #[arg(value_name = "FILE")]
        file: String,
    },
    /// Remove what one version says, or all of them do, everywhere in Sei for good: also from who opened
    /// it. Without an option it only shows what would go.
    Erase {
        project_id: String,
        #[arg(value_name = "FILE")]
        file: String,
        #[command(flatten)]
        step: crate::purge::Step,
    },
}

type Done<T = ()> = Result<T, (u8, String)>;

pub async fn run(home: &Path, action: Library) -> Done {
    match action {
        Library::List {
            project_id,
            all,
            json,
        } => list(home, &project_id, all, json).await,
        Library::Add {
            project_id,
            paths,
            to,
        } => add(home, &project_id, &paths, to).await,
        Library::Save {
            project_id,
            file,
            to,
        } => save(home, &project_id, &file, to).await,
        Library::Remove { project_id, file } => {
            by_a_person().map_err(fail)?;
            let params =
                json!({ "project_id": project_id, "file": named(home, &project_id, &file).await? });
            call(home, "project.remove_file", params, None)
                .await
                .map_err(fail)?;
            println!("taken out; what works from it waits until you choose something else");
            Ok(())
        }
        Library::Erase {
            project_id,
            file,
            step,
        } => {
            let params =
                json!({ "project_id": project_id, "file": named(home, &project_id, &file).await? });
            crate::purge::run(home, "project.erase_file", params, &file, step).await
        }
    }
}

async fn files(home: &Path, project: &str) -> Done<Vec<Value>> {
    let all = call(
        home,
        "project.files",
        json!({ "project_id": project }),
        None,
    )
    .await;
    let mut all = all.map_err(fail)?;
    Ok(all["files"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default())
}

fn text<'a>(of: &'a Value, name: &str) -> &'a str {
    of[name].as_str().unwrap_or_default()
}

/// The reference of `file`: with its version if it names one, and else of the whole file.
async fn named(home: &Path, project: &str, file: &str) -> Done<String> {
    if file.starts_with("fil_") {
        return Ok(file.to_owned());
    }
    let (path, version) = match file.rsplit_once('@') {
        Some((path, version)) => (path, Some(version)),
        None => (file, None),
    };
    let found = files(home, project)
        .await?
        .into_iter()
        .find(|f| f["path"] == path);
    let found =
        found.ok_or_else(|| (2, format!("{file}: there is no such file in the library")))?;
    let id = text(&found, "file")
        .split('@')
        .next()
        .unwrap_or_default()
        .to_owned();
    Ok(version.map_or(id.clone(), |version| format!("{id}@{version}")))
}

async fn list(home: &Path, project: &str, all: bool, as_json: bool) -> Done {
    let found = call(
        home,
        "project.files",
        json!({ "project_id": project }),
        None,
    )
    .await;
    let found = found.map_err(fail)?;
    if as_json {
        println!("{found}");
        return Ok(());
    }
    let mut before = None;
    for one in found["files"].as_array().into_iter().flatten() {
        let first = before.replace(text(one, "path")) != Some(text(one, "path"));
        if !all && (!first || one["state"] != "kept") {
            continue;
        }
        let state = match text(one, "state") {
            "kept" => String::new(),
            state => format!("  {state}"),
        };
        let used = one["used_by"].as_array().map_or(0, Vec::len);
        let used = (used > 0).then(|| format!("  {used} Tasks work from it"));
        println!(
            "{}  {}  {} bytes  {}{state}{}",
            text(one, "file"),
            line(text(one, "path")),
            one["bytes"],
            text(one, "made_at"),
            used.unwrap_or_default()
        );
    }
    for one in found["delivered"].as_array().into_iter().flatten() {
        println!(
            "{}  delivered: {}",
            text(one, "result"),
            line(text(one, "title"))
        );
    }
    Ok(())
}

/// The files below `dir`, by their paths in the library. A link is not followed: it can lead anywhere.
fn below(dir: &Path, name: &str, found: &mut Vec<(PathBuf, String)>) -> std::io::Result<()> {
    let mut entries = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let at = entry.path();
        let own = entry.file_name();
        let path = match name {
            "" => own.to_string_lossy().into_owned(),
            name => format!("{name}/{}", own.to_string_lossy()),
        };
        let kind = entry.file_type()?;
        let why = match kind.is_symlink() {
            true => Some("it is a link"),
            false => kept_out(&path),
        };
        if let Some(why) = why {
            eprintln!("left out {}: {why}", line(&at.to_string_lossy()));
        } else if kind.is_dir() {
            below(&at, &path, found)?;
        } else if kind.is_file() {
            found.push((at, path));
        }
    }
    Ok(())
}

async fn add(home: &Path, project: &str, paths: &[PathBuf], to: Option<String>) -> Done {
    by_a_person().map_err(fail)?;
    let to = to.unwrap_or_default();
    let mut all = Vec::new();
    for path in paths {
        let cannot = |why: std::io::Error| (2, format!("{}: {why}", path.display()));
        let whole = std::path::absolute(path).map_err(cannot)?;
        let name = whole.file_name().unwrap_or_default().to_string_lossy();
        let name = [to.trim_matches('/'), &*name]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        if std::fs::metadata(&whole).map_err(cannot)?.is_dir() {
            below(&whole, &name, &mut all).map_err(cannot)?;
        } else {
            all.push((whole, name));
        }
    }
    let mut connection = crate::open(home).await.map_err(fail)?;
    let mut failed = 0;
    for (at, path) in &all {
        let sent = async {
            let too_large = std::fs::metadata(at).is_ok_and(|about| about.len() > WHOLE as u64);
            if too_large {
                return Err((2, format!("{path}: a file may have up to 20 MB")));
            }
            let data = std::fs::read(at).map_err(|e| (2, format!("{}: {e}", at.display())))?;
            let mut part = Value::Null;
            let mut taken = Value::Null;
            for from in (0..data.len().max(1)).step_by(PIECE) {
                let end = data.len().min(from + PIECE);
                let piece = json!({ "project_id": project, "path": path, "from": at, "part": part,
                    "offset": from, "data": BASE64.encode(&data[from..end]), "last": end == data.len() });
                taken = connection
                    .call("project.put_file", piece)
                    .await
                    .map_err(fail)?;
                part = taken["part"].clone();
            }
            Ok::<_, (u8, String)>(taken)
        };
        match sent.await {
            Ok(kept) => println!("{}  {}", text(&kept, "file"), line(text(&kept, "path"))),
            // The others are kept all the same.
            Err((_, why)) => {
                failed += 1;
                eprintln!("not kept: {}", line(&why));
            }
        }
    }
    match failed {
        0 => Ok(()),
        _ => Err((1, format!("{failed} of {} files were not kept", all.len()))),
    }
}

async fn save(home: &Path, project: &str, file: &str, to: Option<PathBuf>) -> Done {
    let kept = files(home, project).await?;
    let kept: Vec<_> = kept.iter().filter(|f| f["state"] == "kept").collect();
    // Of each the newest comes first.
    let one = kept.iter().find(|f| {
        let version = format!("{}@{}", text(f, "path"), f["version"]);
        f["path"] == file || version == file || text(f, "file") == file
    });
    let folder = format!("{}/", file.trim_end_matches('/'));
    let mut all: Vec<(&Value, &str)> = Vec::new();
    match one {
        Some(one) => all.push((
            one,
            text(one, "path").rsplit('/').next().unwrap_or_default(),
        )),
        None => {
            for one in kept {
                let path = text(one, "path");
                if path.starts_with(&folder) && all.iter().all(|(other, _)| other["path"] != path) {
                    all.push((one, path));
                }
            }
        }
    }
    if all.is_empty() {
        return Err((
            2,
            format!("{file}: there is no such file or folder in the library"),
        ));
    }
    let to = to.unwrap_or_default();
    for (one, path) in all {
        let mut whole = Vec::new();
        loop {
            let params =
                json!({ "project_id": project, "file": one["file"], "offset": whole.len() });
            let piece = call(home, "project.read_file", params, None)
                .await
                .map_err(fail)?;
            let data = BASE64.decode(text(&piece, "data").as_bytes());
            let data = data.map_err(|e| (1, e.to_string()))?;
            let done = data.is_empty();
            whole.extend(data);
            if done || whole.len() as u64 >= one["bytes"].as_u64().unwrap_or_default() {
                break;
            }
        }
        if one["sha256"] != HEXLOWER.encode(&Sha256::digest(&whole)) {
            return Err((
                1,
                format!("{path}: what arrived is not that file; try again"),
            ));
        }
        let at = path.split('/').fold(to.clone(), |at, part| at.join(part));
        let cannot = |why: std::io::Error| (1, format!("{}: {why}", at.display()));
        if let Some(dir) = at.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(cannot)?;
        }
        let mut new = std::fs::File::create_new(&at).map_err(cannot)?;
        new.write_all(&whole).map_err(cannot)?;
        println!("{}", at.display());
    }
    Ok(())
}
