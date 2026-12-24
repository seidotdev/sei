//! Copies made from history, which can be thrown away and made again: the search index and the
//! daily Markdown mirrors. When one falls behind or fails, history itself is not affected.
use sei_store::{MirrorStore, SearchIndex, sqlite::SearchDb, sqlite::StorePool};
use sei_types::{
    error::SeiError,
    id::ProjectId,
    store::{DiaryMatch, DiarySearch},
};
use std::num::NonZeroU32;

pub struct Derived {
    store: StorePool,
    /// The user's IANA zone, which decides where a day ends.
    pub zone: String,
    /// Opened when first needed. One at a time: two writers would only repeat each other's work.
    index: tokio::sync::Mutex<Option<SearchDb>>,
}

/// The zone this machine is set to.
pub fn system_zone() -> String {
    let zone = jiff::tz::TimeZone::system();
    zone.iana_name().unwrap_or("UTC").to_owned()
}

impl Derived {
    pub fn new(store: StorePool, zone: String) -> Self {
        Self {
            store,
            zone,
            index: tokio::sync::Mutex::default(),
        }
    }

    /// Run `f` on the index. One that fails is opened anew the next time.
    async fn with<T>(
        &self,
        f: impl AsyncFnOnce(&SearchDb) -> Result<T, SeiError>,
    ) -> Result<T, SeiError> {
        let mut index = self.index.lock().await;
        let db = match index.take() {
            Some(db) => db,
            None => {
                let (store, zone) = (self.store.clone(), self.zone.clone());
                tokio::task::spawn_blocking(move || SearchDb::open(&store, &zone))
                    .await
                    .expect("opening the index does not panic")?
            }
        };
        let done = f(&db).await?;
        *index = Some(db);
        Ok(done)
    }

    /// Follow history. Call it after a purge is finished in the store: the index drops the
    /// purged text and truncates its own WAL. Returns whether nothing is left to do.
    pub async fn catch_up(&self) -> bool {
        // `false`: someone reads the index, so the next round clears what was purged from it.
        let indexed = self.with(async |db| db.collect_purges().await).await;
        let indexed = indexed.unwrap_or_else(|e| {
            crate::log!("sei: the search index is behind: {}", e.message);
            false
        });
        match self.store.catch_up_mirrors(&self.zone).await {
            Ok(failed) => {
                let all = failed.is_empty();
                for (bot, e) in failed {
                    crate::log!("sei: the diary mirror of {bot} is behind: {}", e.message);
                }
                indexed && all
            }
            Err(e) => {
                crate::log!("sei: diary mirrors are behind: {}", e.message);
                false
            }
        }
    }

    /// What may match among the results shared in a project. The store decides on each.
    pub async fn results(&self, project: ProjectId, query: &str) -> Result<Vec<String>, SeiError> {
        // shortcut: looks at the newest 500 matches only; page through the index when a project
        // has that many for one search.
        let most = NonZeroU32::new(500).expect("not zero");
        self.with(async |db| {
            db.flush().await?;
            db.search_results(project, query, most).await
        })
        .await
    }

    /// Search everything stored so far.
    pub async fn search(&self, search: &DiarySearch) -> Result<Vec<DiaryMatch>, SeiError> {
        self.with(async |db| {
            db.flush().await?;
            db.search_all(search).await
        })
        .await
    }
}
