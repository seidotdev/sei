//! Which Sessions have a loaded vendor runtime, and when an idle one is released.
//!
//! Each Session has one slot with one gate. A turn, a restore, a stop and an unload all take
//! the gate, so a Session never has two runtimes and nobody meets one halfway through leaving.
use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::OwnedMutexGuard, time::Instant};

/// How long a runtime may sit idle.
pub const IDLE: Duration = Duration::from_secs(30 * 60);
/// How often idle runtimes are looked for.
pub const SWEEP: Duration = Duration::from_secs(60);

/// Work a runtime still has after its turn ended, such as a background command. While there
/// is any, the runtime stays.
pub struct Hold(Mutex<Held>);

struct Held {
    count: usize,
    released: Instant,
    /// Kept until the work ends, such as the turn's share of the checkout lock.
    guard: Option<Box<dyn Any + Send>>,
}

impl Default for Hold {
    fn default() -> Self {
        Self(Mutex::new(Held {
            count: 0,
            released: Instant::now(),
            guard: None,
        }))
    }
}

impl Hold {
    pub fn set(&self, count: usize) {
        let mut held = self.0.lock().unwrap();
        if count == 0 && held.count > 0 {
            held.released = Instant::now();
            held.guard = None;
        }
        held.count = count;
    }

    pub fn count(&self) -> usize {
        self.0.lock().unwrap().count
    }

    /// Keep `guard` for as long as there is work; dropped at once when there is none.
    pub fn keep(&self, guard: impl Any + Send) {
        let mut held = self.0.lock().unwrap();
        held.guard = (held.count > 0).then(|| Box::new(guard) as Box<dyn Any + Send>);
    }
}

pub struct Loaded<R> {
    pub runtime: R,
    pub hold: Arc<Hold>,
}

struct State<R> {
    loaded: Option<Loaded<R>>,
    /// When the gate was last released with a runtime loaded.
    idle_since: Instant,
}

/// The slots of one daemon, keyed by Session.
pub struct Slots<K, R> {
    slots: Mutex<HashMap<K, Arc<tokio::sync::Mutex<State<R>>>>>,
}

impl<K, R> Default for Slots<K, R> {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
        }
    }
}

/// The gate of one Session's slot.
pub struct Lease<R> {
    state: OwnedMutexGuard<State<R>>,
    /// Whether idle time starts over when the gate is released.
    used: bool,
}

impl<R> Lease<R> {
    pub fn loaded(&mut self) -> &mut Option<Loaded<R>> {
        &mut self.state.loaded
    }
}

impl<R> Drop for Lease<R> {
    fn drop(&mut self) {
        if self.used {
            self.state.idle_since = Instant::now();
        }
    }
}

impl<K: Clone + Eq + std::hash::Hash, R> Slots<K, R> {
    /// Wait for the Session's gate. Whoever comes second finds what the first one loaded.
    pub async fn acquire(&self, key: K) -> Lease<R> {
        let slot = self
            .slots
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(State {
                    loaded: None,
                    idle_since: Instant::now(),
                }))
            })
            .clone();
        Lease {
            state: slot.lock_owned().await,
            used: true,
        }
    }

    /// The Session's gate if it has a slot nobody is using. Never waits, never makes a slot,
    /// and does not count as use.
    pub fn try_acquire(&self, key: &K) -> Option<Lease<R>> {
        let slot = self.slots.lock().unwrap().get(key).cloned()?;
        let state = slot.try_lock_owned().ok()?;
        Some(Lease { state, used: false })
    }

    /// Sessions with a slot. Looking loads nothing and resets no clock.
    pub fn keys(&self) -> Vec<K> {
        self.slots.lock().unwrap().keys().cloned().collect()
    }

    /// Release every runtime that has been idle for `idle`, and drop empty slots. `unload`
    /// runs under the gate; it returns the runtime to keep it when it cannot be released
    /// safely. Returns the Sessions unloaded.
    pub async fn sweep<F>(
        &self,
        idle: Duration,
        mut unload: impl FnMut(K, Loaded<R>) -> F,
    ) -> Vec<K>
    where
        F: Future<Output = Result<(), Loaded<R>>>,
    {
        let slots: Vec<_> = {
            let slots = self.slots.lock().unwrap();
            slots.iter().map(|(k, s)| (k.clone(), s.clone())).collect()
        };
        let mut unloaded = Vec::new();
        for (key, slot) in slots {
            // A held gate means a turn, a stop or a restore: in use, so not idle.
            let Ok(mut state) = slot.clone().try_lock_owned() else {
                continue;
            };
            let due = state.loaded.as_ref().is_some_and(|loaded| {
                let held = loaded.hold.0.lock().unwrap();
                held.count == 0 && held.released.max(state.idle_since).elapsed() >= idle
            });
            if due && let Some(loaded) = state.loaded.take() {
                match unload(key.clone(), loaded).await {
                    Ok(()) => unloaded.push(key.clone()),
                    Err(kept) => state.loaded = Some(kept),
                }
            }
            if state.loaded.is_none() {
                let mut slots = self.slots.lock().unwrap();
                // The map, this pass and its guard own the slot. One owner more is someone
                // waiting for the gate, who must find this same slot.
                if Arc::strong_count(&slot) == 3 {
                    slots.remove(&key);
                }
            }
        }
        unloaded
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// Counts how many runtimes one Session has at a time.
    struct Process(Arc<AtomicUsize>);

    impl Process {
        fn start(alive: &Arc<AtomicUsize>) -> Loaded<Self> {
            assert_eq!(
                alive.fetch_add(1, SeqCst),
                0,
                "two runtimes for one Session"
            );
            Loaded {
                runtime: Self(alive.clone()),
                hold: Arc::default(),
            }
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            self.0.fetch_sub(1, SeqCst);
        }
    }

    async fn minutes(n: u64) {
        tokio::time::advance(Duration::from_secs(n * 60)).await;
    }

    async fn stop<K>(_: K, loaded: Loaded<Process>) -> Result<(), Loaded<Process>> {
        drop(loaded);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn idle_unload_releases_20_idle_sessions_and_reclaims_slots_without_closing_events() {
        let slots = Slots::default();
        let alive: Vec<Arc<AtomicUsize>> = (0..20).map(|_| Arc::default()).collect();
        for (n, alive) in alive.iter().enumerate() {
            *slots.acquire(n).await.loaded() = Some(Process::start(alive));
        }
        tokio::time::advance(IDLE - Duration::from_secs(1)).await;
        assert!(slots.sweep(IDLE, stop).await.is_empty());
        // Listing is not use: it neither loads anything nor restarts the clock.
        assert_eq!(slots.keys().len(), 20);
        assert!(slots.try_acquire(&3).unwrap().loaded().is_some());
        tokio::time::advance(Duration::from_secs(1)).await;
        // What cannot be saved stays loaded; nothing else is affected.
        let refused = slots
            .sweep(IDLE, async |n: usize, loaded| {
                if n == 7 {
                    Err(loaded)
                } else {
                    stop(n, loaded).await
                }
            })
            .await;
        assert_eq!(refused.len(), 19);
        assert_eq!(slots.keys(), [7]);
        let running: usize = alive.iter().map(|a| a.load(SeqCst)).sum();
        assert_eq!(running, 1);
        assert_eq!(slots.sweep(IDLE, stop).await, [7]);
        assert!(slots.keys().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn activity_hold_prevents_idle_unload_after_client_detach() {
        let slots = Slots::default();
        let (alive, other) = (Arc::default(), Arc::default());
        let loaded = Process::start(&alive);
        let hold = loaded.hold.clone();
        hold.set(2);
        let guard = Arc::new(());
        hold.keep(guard.clone());
        *slots.acquire("held").await.loaded() = Some(loaded);
        *slots.acquire("idle").await.loaded() = Some(Process::start(&other));
        minutes(45).await;
        assert_eq!(slots.sweep(IDLE, stop).await, ["idle"]);
        hold.set(1);
        assert_eq!(Arc::strong_count(&guard), 2);
        // The clock starts when the last piece of work ends, not when the turn did.
        hold.set(0);
        assert_eq!(Arc::strong_count(&guard), 1);
        minutes(29).await;
        assert!(slots.sweep(IDLE, stop).await.is_empty());
        assert_eq!(alive.load(SeqCst), 1);
        minutes(1).await;
        assert_eq!(slots.sweep(IDLE, stop).await, ["held"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_acquire_during_unload_serializes_cleanly_under_admission_gate() {
        let slots = Arc::new(Slots::<u8, Process>::default());
        let alive: Arc<AtomicUsize> = Arc::default();
        let starts: Arc<AtomicUsize> = Arc::default();
        let sweeper = tokio::spawn({
            let slots = slots.clone();
            async move {
                let mut unloaded = 0;
                loop {
                    let released = slots
                        .sweep(Duration::ZERO, async |_, loaded: Loaded<Process>| {
                            // The old process takes a while to go.
                            tokio::time::sleep(Duration::from_millis(2)).await;
                            drop(loaded);
                            Ok(())
                        })
                        .await;
                    unloaded += released.len();
                    if unloaded >= 20 {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            }
        });
        let mut users = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (slots, alive, starts) = (slots.clone(), alive.clone(), starts.clone());
            users.spawn(async move {
                for _ in 0..200 {
                    let mut lease = slots.acquire(1).await;
                    if lease.loaded().is_none() {
                        starts.fetch_add(1, SeqCst);
                        *lease.loaded() = Some(Process::start(&alive));
                    }
                    tokio::time::sleep(Duration::from_micros(200)).await;
                    assert_eq!(alive.load(SeqCst), 1);
                }
            });
        }
        // `Process::start` panics if a second runtime ever overlaps the first.
        while let Some(user) = users.join_next().await {
            user.unwrap();
        }
        // Keep it loaded for the sweeper until it has unloaded often enough.
        while !sweeper.is_finished() {
            let mut lease = slots.acquire(1).await;
            if lease.loaded().is_none() {
                *lease.loaded() = Some(Process::start(&alive));
            }
            drop(lease);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        sweeper.await.unwrap();
        // Many opens shared far fewer starts.
        assert!(starts.load(SeqCst) < 1600);
    }
}
