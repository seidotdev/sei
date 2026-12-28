use super::{Result, maintenance::Maintenance, migrate};
use std::{collections::BTreeMap, fs, path::Path};

/// Columns whose values the schema itself lists, so nothing a person or a model wrote is in one.
const STATES: [(&str, &str); 20] = [
    ("agents", "kind"),
    ("agents", "status"),
    ("agent_queue_items", "status"),
    ("connectors", "kind"),
    ("connectors", "status"),
    ("coordination_duties", "status"),
    ("effect_receipts", "state"),
    ("gates", "kind"),
    ("gates", "status"),
    ("paired_devices", "device_kind"),
    ("physical_sessions", "status"),
    ("projects", "kind"),
    ("run_attempts", "reason"),
    ("run_steps", "phase"),
    ("runs", "outcome"),
    ("usage_attempts", "usage_status"),
    ("work_items", "kind"),
    ("work_items", "lifecycle"),
    ("work_items", "plan_status"),
    ("workspaces", "triage_status"),
];

/// What a Space's database is like, in numbers and words that Sei made up.
#[derive(Debug, Default, serde::Serialize)]
pub struct Census {
    /// Nothing if there is no database yet.
    pub format: Option<i64>,
    pub supported_format: i64,
    pub database_bytes: u64,
    pub log_bytes: u64,
    pub free_bytes: u64,
    /// How much has to be free before a purge can rewrite the database.
    pub purge_needs_bytes: u64,
    /// Such as `runs.outcome=failed`.
    pub counts: BTreeMap<String, i64>,
}

/// Look at the Space at `home` without changing it, also while it is served. The second part is
/// why this program cannot serve it, if it cannot; then the numbers are what could be found out.
pub(super) fn take(home: &Path) -> Result<(Census, Option<super::StoreError>)> {
    let refused = super::StorePool::inspect(home).err();
    // It is opened only by a path without links.
    let home = sei_os::fs::full(home).unwrap_or_else(|_| home.into());
    let path = home.join("sei.db");
    let mut census = Census {
        supported_format: migrate::DATABASE_VERSION,
        ..Census::default()
    };
    let Ok(file) = fs::metadata(&path) else {
        return Ok((census, refused));
    };
    let status = Maintenance::new(path.clone(), migrate::RESERVE).status()?;
    census.database_bytes = file.len();
    census.log_bytes = status.wal_bytes;
    census.free_bytes = status.free_bytes;
    census.purge_needs_bytes = migrate::RESERVE + 2 * file.len();
    let Ok(db) = migrate::read_only(&path) else {
        return Ok((census, refused));
    };
    census.format = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .ok();
    if refused.is_some() {
        return Ok((census, refused));
    }
    for (table, column) in STATES {
        // An earlier format may lack one.
        let Ok(mut query) = db.prepare(&format!(
            "SELECT COALESCE({column},'none'),count(*) FROM {table} GROUP BY 1"
        )) else {
            continue;
        };
        let rows = query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?;
        for row in rows {
            let (state, count) = row?;
            census
                .counts
                .insert(format!("{table}.{column}={state}"), count);
        }
    }
    Ok((census, None))
}
