//! Files that the user keeps with a project. What works from one works from exactly that version,
//! until somebody chooses another, and stops where that one is not there any more.
use super::{Result, StoreError, StorePool, inputs, project::NOW, project::authorize, results};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params_from_iter};
use sei_types::{
    id::{AgentId, PhysicalSessionId, ProjectId},
    library::{FILES, LibraryFile, TOGETHER, WHOLE, kept_out},
    store::{LibraryStore, StoreCaller, StoreResult},
};

const NONE: StoreError = StoreError::CannotRun(
    "there is no such file in the project's library, or it was taken out or erased",
);
const ALL: &str = "SELECT f.id||'@'||f.version,f.path,f.version,f.sha256,f.bytes,f.state,f.source,f.made_at,
      (SELECT json_group_array(i.work_item_id) FROM work_inputs i WHERE i.artifact_id=f.id AND i.version=f.version)
    FROM library_files f";

fn row(r: &Row<'_>) -> rusqlite::Result<LibraryFile> {
    let used_by: String = r.get(8)?;
    Ok(LibraryFile {
        file: r.get(0)?,
        path: r.get(1)?,
        version: r.get(2)?,
        sha256: r.get(3)?,
        bytes: r.get(4)?,
        state: r.get(5)?,
        from: r.get(6)?,
        made_at: r.get(7)?,
        used_by: serde_json::from_str(&used_by).unwrap_or_default(),
    })
}

/// Whether a reference is to one of these.
pub(super) fn is(result: &str) -> bool {
    result.starts_with("fil_")
}

/// The input `i` of the Task `of` is one of these, and can be read. `read` says when a Bot's own
/// choice counts.
pub(super) fn counts(of: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM library_files f JOIN projects p ON p.id=f.project_id WHERE f.id=i.artifact_id
           AND f.version=i.version AND f.sha256=i.digest AND f.state='kept' AND f.project_id={of}.project_id
           AND (i.by_bot=0 OR {}))",
        results::READ
    )
}

/// The version that `file` names, if the project still keeps it.
pub(super) fn kept(db: &Connection, project: &str, file: &str) -> Result<Option<LibraryFile>> {
    let (id, version) = inputs::named(file)?;
    let sql = format!("{ALL} WHERE f.project_id=? AND f.id=? AND f.version=? AND f.state='kept'");
    Ok(db
        .prepare_cached(&sql)?
        .query_row((project, id, version), row)
        .optional()?)
}

fn add(
    tx: &Transaction<'_>,
    project: &str,
    (path, from): (&str, Option<&str>),
    (sha256, bytes): (&str, i64),
) -> Result<LibraryFile> {
    if let Some(why) = kept_out(path) {
        return Err(StoreError::Refused(format!("{path}: {why}")));
    }
    if !(0..=WHOLE as i64).contains(&bytes) {
        return Err(StoreError::CannotRun("a file may have up to 20 MB"));
    }
    let open = "SELECT 1 FROM projects WHERE id=? AND deleted_at IS NULL AND archived_at IS NULL";
    if !tx.prepare_cached(open)?.exists([project])? {
        return Err(StoreError::CannotRun(
            "there is no such project, or it is archived",
        ));
    }
    let newest: Option<LibraryFile> = tx
        .prepare_cached(&format!(
            "{ALL} WHERE f.project_id=? AND f.path=? ORDER BY f.version DESC LIMIT 1"
        ))?
        .query_row((project, path), row)
        .optional()?;
    if let Some(same) = (newest.as_ref()).filter(|f| f.state == "kept" && f.sha256 == sha256) {
        return Ok(same.clone());
    }
    let (many, together): (i64, i64) = tx.query_row(
        "SELECT count(DISTINCT path),coalesce(sum(bytes),0) FROM library_files WHERE project_id=? AND state='kept' AND path<>?",
        (project, path),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let own: i64 = tx.query_row(
        "SELECT coalesce(sum(bytes),0) FROM library_files WHERE project_id=? AND state='kept' AND path=?",
        (project, path),
        |r| r.get(0),
    )?;
    if many >= FILES || together + own + bytes > TOGETHER {
        return Err(StoreError::CannotRun(
            "a project keeps up to 10,000 files with 1 GB in all their versions; take some out first, \
             or add what is large as a folder of its own",
        ));
    }
    let id = newest.as_ref().map_or_else(
        || format!("fil_{}", ulid::Ulid::generate()),
        |f| f.file.split('@').next().unwrap_or_default().to_owned(),
    );
    let version = newest.map_or(0, |f| f.version) + 1;
    tx.execute(
        &format!("INSERT INTO library_files(id,project_id,path,version,sha256,bytes,source,made_at) VALUES(?,?,?,?,?,?,?,{NOW})"),
        (&id, project, path, version, sha256, bytes, from),
    )?;
    kept(tx, project, &format!("{id}@{version}"))?.ok_or(StoreError::Reconcile)
}

/// The project whose files this turn may see, and its Task if it may see only what that works from.
fn open_to(
    db: &Connection,
    turn: PhysicalSessionId,
    asked: Option<ProjectId>,
) -> Result<(String, Option<String>)> {
    let refused = match results::readable(db, turn, asked) {
        Ok(project) => return Ok((project.to_string(), None)),
        Err(e) => e,
    };
    let task = results::worked(db, &turn.to_string())?.ok_or(refused)?;
    let of = "SELECT project_id FROM work_items WHERE id=?";
    let project = db.query_row(of, [&task], |r| r.get(0))?;
    Ok((project, Some(task)))
}

fn seen(
    db: &Connection,
    turn: PhysicalSessionId,
    asked: Option<ProjectId>,
) -> Result<Vec<LibraryFile>> {
    let (project, only) = open_to(db, turn, asked)?;
    let mut query = db.prepare_cached(&format!(
        "{ALL} WHERE f.project_id=?1 AND f.state='kept' AND CASE WHEN ?2 IS NULL
             THEN f.version=(SELECT max(n.version) FROM library_files n WHERE n.id=f.id AND n.state='kept')
             ELSE EXISTS(SELECT 1 FROM work_inputs i WHERE i.work_item_id=?2 AND i.artifact_id=f.id AND i.version=f.version) END
         ORDER BY f.path"
    ))?;
    let files = query.query_map((project, only), row)?;
    Ok(files.collect::<rusqlite::Result<_>>()?)
}

/// The agent of this turn reads this version, which is kept so that it can be erased there too.
fn open(
    tx: &Transaction<'_>,
    turn: PhysicalSessionId,
    asked: Option<ProjectId>,
    file: &str,
) -> Result<LibraryFile> {
    let (project, only) = open_to(tx, turn, asked)?;
    let found = kept(tx, &project, file)?.ok_or(NONE)?;
    let given = |task: &String| found.used_by.iter().any(|id| id.to_string() == *task);
    if only.is_some_and(|task| !given(&task)) {
        return Err(NONE);
    }
    let (id, version) = inputs::named(file)?;
    tx.execute(
        "INSERT OR IGNORE INTO library_reads SELECT ?,?,agent_id FROM physical_sessions WHERE id=?",
        (id, version, turn.to_string()),
    )?;
    Ok(found)
}

/// Take a version out, or all of them. What works from one waits. Nothing else reads the bytes, so
/// they go with the next cleanup.
fn remove(tx: &Transaction<'_>, project: &str, file: &str) -> Result<()> {
    let (id, version) = part(file)?;
    let gone = tx.execute(
        "UPDATE library_files SET state='removed',source=NULL WHERE project_id=? AND id=? AND state='kept' AND version=coalesce(?,version)",
        (project, id, version),
    )?;
    if gone == 0 { Err(NONE) } else { Ok(()) }
}

/// `fil_…@2`, or `fil_…` for all its versions.
fn part(file: &str) -> Result<(&str, Option<u32>)> {
    match file.contains('@') {
        true => inputs::named(file).map(|(id, version)| (id, Some(version))),
        false => Ok((file, None)),
    }
}

/// What it takes to erase `file`: its path, its versions, who opened one, and the objects.
pub(super) type Whole = (String, Vec<i64>, Vec<AgentId>, Vec<String>);

pub(super) fn all_of(db: &Connection, project: ProjectId, file: &str) -> Result<Whole> {
    let (id, version) = part(file)?;
    let mut query = db.prepare_cached(
        "SELECT path,version,sha256 FROM library_files WHERE project_id=? AND id=? AND state<>'erased'
           AND version=coalesce(?,version) ORDER BY version",
    )?;
    let of = query.query_map((project.to_string(), id, version), |r| {
        Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
    })?;
    let (mut path, mut versions, mut blobs) = (None, Vec::new(), Vec::new());
    for one in of {
        let (of, version, blob) = one?;
        path = Some(of);
        versions.push(version);
        blobs.push(blob);
    }
    let mut query = db.prepare_cached(
        "SELECT DISTINCT r.agent_id FROM library_reads r JOIN agents a ON a.id=r.agent_id AND a.deleted_at IS NULL
         WHERE r.file_id=? AND r.version=coalesce(?,r.version) ORDER BY 1",
    )?;
    let ids = query.query_map((id, version), |r| r.get::<_, String>(0))?;
    let readers = ids
        .map(|id| id?.parse().map_err(|_| StoreError::Reconcile))
        .collect::<Result<_>>()?;
    Ok((path.ok_or(NONE)?, versions, readers, blobs))
}

pub(super) fn erase(tx: &Transaction<'_>, file: &str, versions: &[i64]) -> Result<()> {
    let (id, _) = part(file)?;
    let marks = vec!["?"; versions.len()].join(",");
    let all = std::iter::once(rusqlite::types::Value::from(id.to_owned()));
    tx.execute(
        &format!("UPDATE library_files SET state='erased',source=NULL WHERE id=? AND version IN ({marks})"),
        params_from_iter(all.chain(versions.iter().map(|&version| version.into()))),
    )?;
    Ok(())
}

impl LibraryStore for StorePool {
    async fn library(&self, project: ProjectId) -> StoreResult<Vec<LibraryFile>> {
        self.reading(move |db| {
            let mut query = db.prepare_cached(&format!(
                "{ALL} WHERE f.project_id=? ORDER BY f.path,f.version DESC"
            ))?;
            let files = query.query_map([project.to_string()], row)?;
            Ok(files.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn library_file(
        &self,
        project: ProjectId,
        file: &str,
    ) -> StoreResult<Option<LibraryFile>> {
        let file = file.to_owned();
        self.reading(move |db| kept(db, &project.to_string(), &file))
            .await
    }

    async fn add_to_library(
        &self,
        caller: &StoreCaller,
        project: ProjectId,
        (path, from): (&str, Option<&str>),
        (sha256, bytes): (&str, i64),
    ) -> StoreResult<LibraryFile> {
        let caller = caller.clone();
        let (path, from, sha256) = (path.to_owned(), from.map(str::to_owned), sha256.to_owned());
        self.queued(move |tx| {
            authorize(tx, &caller)?;
            let what = (&path[..], from.as_deref());
            add(tx, &project.to_string(), what, (&sha256, bytes))
        })
        .await
    }

    async fn remove_from_library(
        &self,
        caller: &StoreCaller,
        project: ProjectId,
        file: &str,
    ) -> StoreResult<()> {
        let (caller, file) = (caller.clone(), file.to_owned());
        self.queued(move |tx| {
            authorize(tx, &caller)?;
            remove(tx, &project.to_string(), &file)
        })
        .await
    }

    async fn library_of_turn(
        &self,
        turn: PhysicalSessionId,
        project: Option<ProjectId>,
    ) -> StoreResult<Vec<LibraryFile>> {
        self.reading(move |db| seen(db, turn, project)).await
    }

    async fn open_from_library(
        &self,
        turn: PhysicalSessionId,
        project: Option<ProjectId>,
        file: &str,
    ) -> StoreResult<LibraryFile> {
        let file = file.to_owned();
        self.queued(move |tx| open(tx, turn, project, &file)).await
    }
}
