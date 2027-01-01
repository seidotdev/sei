//! Which plugins the projects have, and what the user decided about each.
use super::{
    Result, StoreError, StorePool,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use sei_types::{
    id::{HookId, PhysicalSessionId, PluginId, ProjectId},
    store::{
        HarnessCheck, Plugin, PluginBinding, PluginCall, PluginCallView, PluginContent,
        PluginDecision, PluginHook, PluginOutcome, PluginStore, StoreResult,
    },
};
use std::collections::{BTreeMap, BTreeSet};

fn read(row: &Row<'_>) -> Result<Plugin> {
    let id = |n| row.get::<_, String>(n);
    let content = PluginContent {
        package: row.get(2)?,
        source: row.get(3)?,
        publisher: row.get(4)?,
        version: row.get(5)?,
        digest: row.get(6)?,
        manifest: serde_json::from_str(&row.get::<_, String>(7)?)?,
        asks: serde_json::from_str(&row.get::<_, String>(8)?)?,
    };
    Ok(Plugin {
        id: id(0)?.parse().map_err(|_| StoreError::Reconcile)?,
        project: id(1)?.parse().map_err(|_| StoreError::Reconcile)?,
        content,
        generation: row.get(9)?,
        installed_at: row.get(10)?,
        follows: row.get(11)?,
    })
}

/// Those there are now that `also` is true of.
fn some(db: &Connection, also: &str, of: &str) -> Result<Vec<Plugin>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT p.id,p.project_id,p.package,p.source,p.publisher,p.version,p.digest,p.manifest_json,
                (SELECT d.asks_json FROM plugin_decisions d WHERE d.plugin_id=p.id AND d.digest=p.digest
                 ORDER BY d.id DESC LIMIT 1),p.generation,p.installed_at,p.follows
         FROM plugins p WHERE p.removed_at IS NULL AND {also} ORDER BY p.project_id,p.package"
    ))?;
    let mut rows = query.query([of])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        all.push(read(row)?);
    }
    Ok(all)
}

fn known(tx: &Transaction<'_>, project: ProjectId) -> Result<()> {
    let known = "SELECT 1 FROM projects WHERE id=? AND deleted_at IS NULL";
    match tx.prepare(known)?.exists([project.to_string()])? {
        true => Ok(()),
        false => Err(StoreError::CannotRun("there is no such project")),
    }
}

fn decided(
    tx: &Transaction<'_>,
    project: ProjectId,
    content: &PluginContent,
    plugin: Option<PluginId>,
) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO plugin_decisions(project_id,plugin_id,package,version,source,publisher,digest,approved,asks_json,decided_at)
             VALUES(?,?,?,?,?,?,?,?,?,{NOW})"
        ),
        (
            project.to_string(),
            plugin.map(|id| id.to_string()),
            &content.package,
            &content.version,
            &content.source,
            &content.publisher,
            &content.digest,
            plugin.is_some(),
            serde_json::to_string(&content.asks)?,
        ),
    )?;
    Ok(())
}

fn take_away(tx: &Transaction<'_>, id: PluginId) -> Result<()> {
    let gone = tx.execute(
        &format!(
            "UPDATE plugins SET removed_at={NOW},generation=generation+1 WHERE id=? AND removed_at IS NULL"
        ),
        [id.to_string()],
    )?;
    if gone == 0 {
        return Err(StoreError::CannotRun("there is no such plugin"));
    }
    super::flows::orphaned(tx, &id.to_string())
}

fn install(tx: &Transaction<'_>, project: ProjectId, new: &PluginContent) -> Result<Plugin> {
    known(tx, project)?;
    let here = some(tx, "p.project_id=?", &project.to_string())?;
    let there = here.into_iter().find(|p| p.content.package == new.package);
    let id = match there {
        Some(there) if there.content.digest == new.digest => return Ok(there),
        Some(there) if new.continues(&there.content) => {
            tx.execute(
                "UPDATE plugins SET version=?,digest=?,manifest_json=?,generation=generation+1 WHERE id=?",
                (
                    &new.version,
                    &new.digest,
                    new.manifest.to_string(),
                    there.id.to_string(),
                ),
            )?;
            super::flows::handed_on(tx, &there)?;
            there.id
        }
        // Somebody else's with the same name, for all that is known. It inherits nothing.
        there => {
            if let Some(there) = there {
                take_away(tx, there.id)?;
            }
            let id: PluginId = new_id("plg_");
            tx.execute(
                &format!(
                    "INSERT INTO plugins(id,project_id,package,source,publisher,version,digest,manifest_json,installed_at)
                     VALUES(?,?,?,?,?,?,?,?,{NOW})"
                ),
                (
                    id.to_string(),
                    project.to_string(),
                    &new.package,
                    &new.source,
                    &new.publisher,
                    &new.version,
                    &new.digest,
                    new.manifest.to_string(),
                ),
            )?;
            id
        }
    };
    decided(tx, project, new, Some(id))?;
    no_circle(tx, project)?;
    let mut now = some(tx, "p.id=?", &id.to_string())?;
    now.pop().ok_or(StoreError::Reconcile)
}

/// The numbers of a version such as 1.12.0.
fn numbers(version: &str) -> Option<Vec<u64>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

/// Everything of `plugin` that the user decided and that does not hold right now.
fn broken(tx: &Transaction<'_>, project: ProjectId, plugin: PluginId) -> Result<BTreeSet<String>> {
    let id = plugin.to_string();
    let bound = bindings(tx, Some(project))?.into_iter();
    let bound = bound.filter(|one| one.plugin == plugin && one.broken.is_some());
    let mut all: BTreeSet<String> = bound.map(|one| one.capability).collect();
    let hooks = hooks(tx, "h.plugin_id", &id)?.into_iter();
    all.extend(hooks.filter(|one| one.broken.is_some()).map(|one| one.hook));
    let rules = super::flows::rules(tx, "r.plugin_id", &id)?.into_iter();
    all.extend(
        rules
            .filter(|one| one.broken.is_some())
            .map(|one| one.rule.workflow),
    );
    let requests = super::requests::some(tx, "q.plugin_id", &id)?.into_iter();
    all.extend(
        requests
            .filter(|one| one.broken.is_some())
            .map(|one| one.request),
    );
    Ok(all)
}

fn update(tx: &Transaction<'_>, project: ProjectId, new: &PluginContent) -> Result<Plugin> {
    let ask =
        |why: String| StoreError::Refused(format!("{why}, so look at it and approve it yourself"));
    let here = some(tx, "p.project_id=?", &project.to_string())?;
    let there = (here.into_iter())
        .find(|p| p.content.package == new.package)
        .ok_or_else(|| ask("the project does not have this plugin".into()))?;
    if there.content.digest == new.digest {
        return Ok(there);
    }
    if !there.follows {
        return Err(ask(
            "you did not say that later versions may take its place".into(),
        ));
    }
    if !new.continues(&there.content) {
        return Err(ask(
            "it is not signed by the same author for the same source".into(),
        ));
    }
    // An earlier one can have a fault that was repaired since.
    let later = match (numbers(&new.version), numbers(&there.content.version)) {
        (Some(new), Some(old)) => new > old,
        _ => false,
    };
    if !later {
        return Err(ask(format!(
            "{} is not known to be later than {}",
            new.version, there.content.version
        )));
    }
    if approved(tx, project, &new.digest)?.is_some() {
        return Err(ask("you decided about exactly this package before".into()));
    }
    if let Some(more) = new.asks.difference(&there.content.asks).next() {
        return Err(ask(format!("it wants more than before: {more}")));
    }
    let before = broken(tx, project, there.id)?;
    let now = install(tx, project, new)?;
    if let Some(gone) = broken(tx, project, there.id)?.difference(&before).next() {
        return Err(ask(format!("it no longer has {gone} as you chose it")));
    }
    Ok(now)
}

fn approved(db: &Connection, project: ProjectId, digest: &str) -> Result<Option<bool>> {
    Ok(db
        .query_row(
            "SELECT approved FROM plugin_decisions WHERE project_id=? AND digest=? ORDER BY id DESC LIMIT 1",
            (project.to_string(), digest),
            |r| r.get(0),
        )
        .optional()?)
}

/// The user does not want this any more. What is installed can only be removed.
fn unwanted(tx: &Transaction<'_>, project: ProjectId, digest: &str) -> Result<()> {
    let here = some(tx, "p.project_id=?", &project.to_string())?;
    if here.iter().any(|one| one.content.digest == digest) {
        return Err(StoreError::CannotRun(
            "this version is installed; put another one in its place first, or remove the plugin",
        ));
    }
    super::flows::unwanted(tx, project, digest)
}

fn bindings(db: &Connection, project: Option<ProjectId>) -> Result<Vec<PluginBinding>> {
    let mut query = db.prepare_cached(
        "SELECT b.project_id,b.capability,b.version,b.plugin_id,b.bound_at,p.package,p.removed_at IS NULL,
                p.manifest_json->('$.provides.'||json_quote(b.capability)||'.version'),
                p.manifest_json->('$.harnesses.'||json_quote(substr(b.capability,8))||'.version'),
                b.capability LIKE 'plugin/%'
         FROM plugin_bindings b JOIN plugins p ON p.id=b.plugin_id
         WHERE ?1 IS NULL OR b.project_id=?1 ORDER BY 1,2,3",
    )?;
    let mut rows = query.query([project.map(|id| id.to_string())])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        let id = |n| row.get::<_, String>(n);
        let version: u32 = row.get(2)?;
        let harness: bool = row.get(9)?;
        let there: Option<u32> = row
            .get::<_, Option<String>>(if harness { 8 } else { 7 })?
            .and_then(|v| v.parse().ok());
        let broken = match (row.get(6)?, there == Some(version)) {
            (true, true) => None,
            (true, false) => Some("no longer offers this"),
            (false, _) => Some("was removed"),
        };
        let package = id(5)?;
        all.push(PluginBinding {
            project: id(0)?.parse().map_err(|_| StoreError::Reconcile)?,
            capability: row.get(1)?,
            version,
            plugin: id(3)?.parse().map_err(|_| StoreError::Reconcile)?,
            bound_at: row.get(4)?,
            broken: broken.map(|why| {
                format!(
                    "{package}, which the user chose for it, {why}. The user has to choose again"
                )
            }),
        });
    }
    Ok(all)
}

/// Refuse what would have a plugin wait for itself.
fn no_circle(tx: &Transaction<'_>, project: ProjectId) -> Result<()> {
    let bound = bindings(tx, Some(project))?;
    let mut leads: BTreeMap<PluginId, Vec<PluginId>> = BTreeMap::new();
    for plugin in some(tx, "p.project_id=?", &project.to_string())? {
        let needs = plugin.content.manifest["needs"].as_object();
        let to = needs.into_iter().flatten().filter_map(|(name, version)| {
            let from = |b: &&PluginBinding| b.capability == *name && *version == b.version;
            bound.iter().find(from).map(|b| b.plugin)
        });
        leads.insert(plugin.id, to.collect());
    }
    // Take away what waits for nothing that is left. Whatever stays is in or before a circle.
    while let Some(free) = (leads.iter())
        .find(|(_, to)| !to.iter().any(|to| leads.contains_key(to)))
        .map(|(id, _)| *id)
    {
        leads.remove(&free);
    }
    match leads.is_empty() {
        true => Ok(()),
        false => Err(StoreError::CannotRun(
            "with this, a plugin would need itself in the end; choose another one for it",
        )),
    }
}

fn bind(
    tx: &Transaction<'_>,
    plugin: PluginId,
    capability: &str,
    version: u32,
    instead: bool,
) -> Result<()> {
    let plugin = (some(tx, "p.id=?", &plugin.to_string())?.pop())
        .ok_or(StoreError::CannotRun("there is no such plugin"))?;
    let offers = match capability.strip_prefix("plugin/") {
        Some(harness) => &plugin.content.manifest["harnesses"][harness],
        None => &plugin.content.manifest["provides"][capability],
    };
    if offers["version"] != version {
        return Err(StoreError::CannotRun("that plugin does not offer this"));
    }
    let project = plugin.project;
    let there = (bindings(tx, Some(project))?.into_iter())
        .find(|b| (b.capability.as_str(), b.version) == (capability, version));
    if !instead && there.is_some_and(|there| there.plugin != plugin.id) {
        return Err(StoreError::CannotRun(
            "the project gets this from another plugin; say that this one takes its place",
        ));
    }
    tx.execute(
        &format!(
            "INSERT INTO plugin_bindings(project_id,capability,version,plugin_id,bound_at) VALUES(?,?,?,?,{NOW})
             ON CONFLICT DO UPDATE SET plugin_id=excluded.plugin_id,bound_at=excluded.bound_at"
        ),
        (
            project.to_string(),
            capability,
            version,
            plugin.id.to_string(),
        ),
    )?;
    no_circle(tx, project)
}

fn hooks(db: &Connection, also: &str, of: &str) -> Result<Vec<PluginHook>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT h.id,h.plugin_id,p.package,p.generation,h.hook,h.version,h.vetoes,h.acts_json,h.created_at,p.removed_at IS NULL,
                p.manifest_json->('$.hooks.'||json_quote(h.hook))
         FROM plugin_hooks h JOIN plugins p ON p.id=h.plugin_id WHERE h.ended_at IS NULL AND {also}=? ORDER BY h.id"
    ))?;
    let mut rows = query.query([of])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        let id = |n| row.get::<_, String>(n);
        let (version, vetoes): (u32, bool) = (row.get(5)?, row.get(6)?);
        let acts: std::collections::BTreeSet<String> = serde_json::from_str(&id(7)?)?;
        let now: Option<String> = row.get(10)?;
        let now: serde_json::Value = serde_json::from_str(now.as_deref().unwrap_or("null"))?;
        let on = now["on"].as_array();
        let covers = |act: &String| on.is_some_and(|on| on.iter().any(|one| one == act.as_str()));
        let same = now["version"] == version
            && (now["does"] == "veto") == vetoes
            && acts.iter().all(covers);
        all.push(PluginHook {
            id: id(0)?.parse().map_err(|_| StoreError::Reconcile)?,
            plugin: id(1)?.parse().map_err(|_| StoreError::Reconcile)?,
            package: row.get(2)?,
            generation: row.get(3)?,
            hook: row.get(4)?,
            version,
            vetoes,
            acts,
            created_at: row.get(8)?,
            broken: match (row.get(9)?, same) {
                (true, true) => None,
                (true, false) => Some("the plugin no longer does this as you approved it".into()),
                (false, _) => Some("the plugin was removed".into()),
            },
        });
    }
    Ok(all)
}

fn harness_checks(db: &Connection, harness: &str) -> Result<Vec<HarnessCheck>> {
    let mut query = db.prepare_cached(
        "SELECT print,missing_json,checked_at FROM harness_checks WHERE harness=? ORDER BY checked_at DESC",
    )?;
    let mut rows = query.query([harness])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        all.push(HarnessCheck {
            print: row.get(0)?,
            missing: serde_json::from_str(&row.get::<_, String>(1)?)?,
            checked_at: row.get(2)?,
        });
    }
    Ok(all)
}

fn add_hook(tx: &Transaction<'_>, plugin: PluginId, hook: &str) -> Result<PluginHook> {
    let there = (some(tx, "p.id=?", &plugin.to_string())?.pop())
        .ok_or(StoreError::CannotRun("there is no such plugin"))?;
    let does = &there.content.manifest["hooks"][hook];
    let Some(version) = does["version"].as_u64() else {
        return Err(StoreError::CannotRun("that plugin has no such hook"));
    };
    // What was there before may be of an earlier version, and the user just looked at this one.
    tx.execute(
        &format!("UPDATE plugin_hooks SET ended_at={NOW} WHERE plugin_id=? AND hook=? AND ended_at IS NULL"),
        (plugin.to_string(), hook),
    )?;
    let id: HookId = new_id("hok_");
    tx.execute(
        &format!(
            "INSERT INTO plugin_hooks(id,plugin_id,hook,version,vetoes,acts_json,created_at) VALUES(?,?,?,?,?,?,{NOW})"
        ),
        (
            id.to_string(),
            plugin.to_string(),
            hook,
            version as i64,
            does["does"] == "veto",
            does["on"].to_string(),
        ),
    )?;
    (hooks(tx, "h.id", &id.to_string())?.pop()).ok_or(StoreError::Reconcile)
}

/// `ended` is for a call that comes to nothing.
fn note(tx: &Transaction<'_>, call: &PluginCall, refused: Option<&str>) -> Result<i64> {
    let ended = if refused.is_some() { NOW } else { "NULL" };
    Ok(tx.query_row(
        &format!(
            "INSERT INTO plugin_calls(project_id,parent_id,plugin_id,generation,capability,version,session_id,why,outcome,began_at,ended_at)
             VALUES(?,?,?,?,?,?,?,?,?,{NOW},{ended}) RETURNING id"
        ),
        (
            call.project.to_string(),
            call.parent,
            call.plugin.map(|(id, _)| id.to_string()),
            call.plugin.map(|(_, generation)| generation),
            &call.capability,
            call.version,
            call.session.map(|id| id.agent().to_string()),
            refused,
            refused.map(|_| "refused"),
        ),
        |r| r.get(0),
    )?)
}

fn ended(tx: &Transaction<'_>, id: i64, outcome: PluginOutcome, why: Option<&str>) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE plugin_calls SET outcome=?,why=?,ended_at={NOW} WHERE id=? AND ended_at IS NULL"
        ),
        (serde_json::to_value(outcome)?.as_str(), why, id),
    )?;
    Ok(())
}

impl PluginStore for StorePool {
    async fn plugins(&self, project: Option<ProjectId>) -> StoreResult<Vec<Plugin>> {
        self.reading(move |db| match project {
            Some(project) => some(db, "p.project_id=?", &project.to_string()),
            None => some(db, "''=?", ""),
        })
        .await
    }

    async fn plugin_decisions(&self, project: ProjectId) -> StoreResult<Vec<PluginDecision>> {
        self.reading(move |db| {
            let mut query = db.prepare(
                "SELECT package,version,source,publisher,digest,approved,asks_json,decided_at
                 FROM plugin_decisions WHERE project_id=? ORDER BY id",
            )?;
            let rows = query.query_map([project.to_string()], |r| {
                let decision = PluginDecision {
                    package: r.get(0)?,
                    version: r.get(1)?,
                    source: r.get(2)?,
                    publisher: r.get(3)?,
                    digest: r.get(4)?,
                    approved: r.get(5)?,
                    asks: Default::default(),
                    decided_at: r.get(7)?,
                };
                Ok((decision, r.get::<_, String>(6)?))
            })?;
            rows.map(|row| {
                let (decision, asks) = row?;
                let asks = serde_json::from_str(&asks)?;
                Ok(PluginDecision { asks, ..decision })
            })
            .collect()
        })
        .await
    }

    async fn install_plugin(
        &self,
        project: ProjectId,
        content: &PluginContent,
    ) -> StoreResult<Plugin> {
        let content = content.clone();
        self.queued(move |tx| install(tx, project, &content)).await
    }

    async fn refuse_plugin(&self, project: ProjectId, content: &PluginContent) -> StoreResult<()> {
        let content = content.clone();
        self.queued(move |tx| {
            known(tx, project)?;
            unwanted(tx, project, &content.digest)?;
            decided(tx, project, &content, None)
        })
        .await
    }

    async fn refuse_version(&self, project: ProjectId, digest: &str) -> StoreResult<()> {
        let digest = digest.to_owned();
        self.queued(move |tx| {
            unwanted(tx, project, &digest)?;
            let noted = tx.execute(
                &format!(
                    "INSERT INTO plugin_decisions(project_id,plugin_id,package,version,source,publisher,digest,approved,asks_json,decided_at)
                     SELECT project_id,NULL,package,version,source,publisher,digest,0,asks_json,{NOW} FROM plugin_decisions
                     WHERE project_id=? AND digest=? ORDER BY id DESC LIMIT 1"
                ),
                (project.to_string(), &digest),
            )?;
            match noted {
                0 => Err(StoreError::CannotRun("this project never had that version")),
                _ => Ok(()),
            }
        })
        .await
    }

    async fn approved_version(
        &self,
        project: ProjectId,
        digest: &str,
    ) -> StoreResult<Option<bool>> {
        let digest = digest.to_owned();
        self.reading(move |db| approved(db, project, &digest)).await
    }

    async fn follow_plugin(&self, plugin: PluginId, on: bool) -> StoreResult<()> {
        self.queued(move |tx| {
            let there = some(tx, "p.id=?", &plugin.to_string())?.pop();
            let there = there.ok_or(StoreError::CannotRun("there is no such plugin"))?;
            if on && there.content.publisher.is_none() {
                return Err(StoreError::CannotRun(
                    "it is not signed, so nobody could tell who made a later version",
                ));
            }
            let set = "UPDATE plugins SET follows=? WHERE id=?";
            tx.execute(set, (on, plugin.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn update_plugin(
        &self,
        project: ProjectId,
        content: &PluginContent,
    ) -> StoreResult<Plugin> {
        let content = content.clone();
        self.queued(move |tx| update(tx, project, &content)).await
    }

    async fn may_update_plugin(
        &self,
        project: ProjectId,
        content: &PluginContent,
    ) -> StoreResult<()> {
        let content = content.clone();
        self.queued(move |tx| {
            tx.execute_batch("SAVEPOINT trial")?;
            let can = update(tx, project, &content);
            tx.execute_batch("ROLLBACK TO trial; RELEASE trial")?;
            can.map(drop)
        })
        .await
    }

    async fn plugin_versions(&self) -> StoreResult<Vec<String>> {
        self.reading(|db| {
            let mut query = db.prepare(&format!(
                "SELECT digest FROM plugins WHERE removed_at IS NULL
                 UNION SELECT f.digest FROM plugin_flows f WHERE f.digest IS NOT NULL AND {}",
                super::flows::LIVE
            ))?;
            Ok(query
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn remove_plugin(&self, plugin: PluginId) -> StoreResult<()> {
        self.queued(move |tx| take_away(tx, plugin)).await
    }

    async fn bind_plugin(
        &self,
        plugin: PluginId,
        capability: &str,
        version: u32,
        instead: bool,
    ) -> StoreResult<()> {
        let capability = capability.to_owned();
        self.queued(move |tx| bind(tx, plugin, &capability, version, instead))
            .await
    }

    async fn unbind_plugin(
        &self,
        project: ProjectId,
        capability: &str,
        version: u32,
    ) -> StoreResult<()> {
        let capability = capability.to_owned();
        self.queued(move |tx| {
            let gone = tx.execute(
                "DELETE FROM plugin_bindings WHERE project_id=? AND capability=? AND version=?",
                (project.to_string(), capability, version),
            )?;
            match gone {
                0 => Err(StoreError::CannotRun(
                    "the project gets this from no plugin",
                )),
                _ => Ok(()),
            }
        })
        .await
    }

    async fn plugin_bindings(&self, project: Option<ProjectId>) -> StoreResult<Vec<PluginBinding>> {
        self.reading(move |db| bindings(db, project)).await
    }

    async fn add_plugin_hook(&self, plugin: PluginId, hook: &str) -> StoreResult<PluginHook> {
        let hook = hook.to_owned();
        self.queued(move |tx| add_hook(tx, plugin, &hook)).await
    }

    async fn end_plugin_hook(&self, hook: HookId) -> StoreResult<()> {
        self.queued(move |tx| {
            let ended = tx.execute(
                &format!("UPDATE plugin_hooks SET ended_at={NOW} WHERE id=? AND ended_at IS NULL"),
                [hook.to_string()],
            )?;
            match ended {
                0 => Err(StoreError::CannotRun("there is no such hook")),
                _ => Ok(()),
            }
        })
        .await
    }

    async fn keep_harness_check(
        &self,
        harness: &str,
        print: &str,
        missing: &[String],
    ) -> StoreResult<HarnessCheck> {
        let (harness, print) = (harness.to_owned(), print.to_owned());
        let missing = missing.to_vec();
        self.queued(move |tx| {
            tx.execute(
                &format!(
                    "INSERT INTO harness_checks(harness,print,missing_json,checked_at) VALUES(?,?,?,{NOW})
                     ON CONFLICT DO UPDATE SET missing_json=excluded.missing_json,checked_at=excluded.checked_at,account=NULL"
                ),
                (&harness, &print, serde_json::to_string(&missing)?),
            )?;
            (harness_checks(tx, &harness)?.into_iter())
                .find(|check| check.print == print)
                .ok_or(StoreError::Reconcile)
        })
        .await
    }

    async fn engine_of(&self, harness: &str, native: &str) -> StoreResult<Option<String>> {
        let of = [harness, native].map(str::to_owned);
        self.reading(move |db| {
            // Each binding of a conversation says it anew, so the last one counts.
            let last = db.query_row(
                "SELECT engine FROM physical_sessions WHERE provider=?1 AND native_session_id=?2
                 ORDER BY rowid DESC LIMIT 1",
                of.each_ref(),
                |r| r.get(0),
            );
            Ok(last.optional()?.flatten())
        })
        .await
    }

    async fn keep_engine(&self, of: PhysicalSessionId, engine: Option<&str>) -> StoreResult<()> {
        let engine = engine.map(str::to_owned);
        self.queued(move |tx| {
            tx.execute(
                "UPDATE physical_sessions SET engine=?1 WHERE id=?2 AND engine IS NOT ?1",
                (engine, of.to_string()),
            )?;
            Ok(())
        })
        .await
    }

    async fn engines_used(&self) -> StoreResult<Vec<String>> {
        self.reading(|db| {
            // What a conversation was before its last binding is not gone on with, and nobody goes
            // on with most that rested for long.
            let mut query = db.prepare_cached(
                "SELECT DISTINCT p.engine FROM physical_sessions p WHERE p.engine IS NOT NULL
                 AND p.updated_at>strftime('%Y-%m-%dT%H:%M:%fZ','now','-30 days')
                 AND NOT EXISTS(SELECT 1 FROM physical_sessions l WHERE l.agent_id=p.agent_id
                   AND l.ordinal>p.ordinal AND l.native_session_id IS NOT NULL)",
            )?;
            let all = query.query_map([], |r| r.get(0))?;
            Ok(all.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    async fn harness_checks(&self, harness: &str) -> StoreResult<Vec<HarnessCheck>> {
        let harness = harness.to_owned();
        self.reading(move |db| harness_checks(db, &harness)).await
    }

    async fn harness_check_holds(
        &self,
        harness: &str,
        print: &str,
        who: &str,
    ) -> StoreResult<bool> {
        let of = [harness, print, who].map(str::to_owned);
        self.queued(move |tx| {
            let holds = tx.execute(
                "UPDATE harness_checks SET account=?3 WHERE harness=?1 AND print=?2 AND coalesce(account,?3)=?3",
                of.each_ref(),
            )?;
            if holds == 0 {
                tx.execute(
                    "DELETE FROM harness_checks WHERE harness=?1 AND print=?2 AND ?3<>''",
                    of.each_ref(),
                )?;
            }
            Ok(holds > 0)
        })
        .await
    }

    async fn plugin_hooks(&self, project: ProjectId) -> StoreResult<Vec<PluginHook>> {
        self.reading(move |db| hooks(db, "p.project_id", &project.to_string()))
            .await
    }

    async fn begin_plugin_call(&self, call: &PluginCall) -> StoreResult<i64> {
        let call = call.clone();
        self.queued(move |tx| {
            let (plugin, generation) = call.plugin.ok_or(StoreError::Reconcile)?;
            let same = (some(tx, "p.id=?", &plugin.to_string())?.first())
                .is_some_and(|p| (p.generation, p.project) == (generation, call.project));
            match same {
                true => note(tx, &call, None),
                false => Err(StoreError::CannotRun(
                    "this plugin was changed or removed just now",
                )),
            }
        })
        .await
    }

    async fn refuse_plugin_call(&self, call: &PluginCall, why: &str) -> StoreResult<()> {
        let (call, why) = (call.clone(), why.to_owned());
        self.queued(move |tx| note(tx, &call, Some(&why)).map(drop))
            .await
    }

    async fn end_plugin_call(
        &self,
        id: i64,
        outcome: PluginOutcome,
        why: Option<&str>,
    ) -> StoreResult<()> {
        let why = why.map(str::to_owned);
        self.queued(move |tx| ended(tx, id, outcome, why.as_deref()))
            .await
    }

    async fn lose_plugin_calls(&self) -> StoreResult<()> {
        let why = "Sei went down while it was at work";
        self.queued(move |tx| {
            let open = "SELECT id FROM plugin_calls WHERE ended_at IS NULL";
            let ids: Vec<i64> = (tx.prepare(open)?)
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            (ids.into_iter()).try_for_each(|id| ended(tx, id, PluginOutcome::Unknown, Some(why)))
        })
        .await
    }

    async fn plugin_calls(
        &self,
        project: ProjectId,
        most: u32,
    ) -> StoreResult<Vec<PluginCallView>> {
        self.reading(move |db| {
            let mut query = db.prepare(
                "SELECT id,parent_id,plugin_id,generation,capability,version,session_id,began_at,ended_at,outcome,why
                 FROM plugin_calls WHERE project_id=? ORDER BY id DESC LIMIT ?",
            )?;
            let mut rows = query.query((project.to_string(), most))?;
            let mut all = Vec::new();
            while let Some(row) = rows.next()? {
                let id = |n| row.get::<_, Option<String>>(n);
                let plugin = id(2)?.map(|id| id.parse()).transpose();
                let plugin = plugin.map_err(|_| StoreError::Reconcile)?;
                let session = id(6)?.map(|id| super::session::of(&id)).transpose()?;
                all.push(PluginCallView {
                    id: row.get(0)?,
                    call: PluginCall {
                        project,
                        parent: row.get(1)?,
                        plugin: plugin.zip(row.get(3)?),
                        capability: row.get(4)?,
                        version: row.get(5)?,
                        session,
                    },
                    began_at: row.get(7)?,
                    ended_at: row.get(8)?,
                    outcome: serde_json::from_value(id(9)?.into())?,
                    why: row.get(10)?,
                });
            }
            Ok(all)
        })
        .await
    }
}
