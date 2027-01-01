//! Which version of Sei the machines have that run Sessions for this Space, and how each one comes to
//! another: one after the other, and only where somebody at that machine agreed to it. The machine
//! decides whether it takes what is named here. See [`super::there`].
use super::*;
use crate::remote::{Ask, Bringing, is_lost, parsed};
use crate::update::{Does, Side, Stage, Step, Version};
use sei_store::HostStore;
use sei_types::{
    id::HostId,
    store::{HostFacts, HostView},
};

/// So long after a machine said no it is not asked again.
const AGAIN: i64 = 10 * 60 * 1000;
/// So long after it was told to change, a person hears that it did not connect. That proves nothing
/// against the version.
const LATE: i64 = 30 * 60 * 1000;

struct Machine {
    id: HostId,
    /// What its step is kept under.
    key: String,
    view: HostView,
    facts: HostFacts,
    side: Side,
    up: bool,
}

fn side(facts: &HostFacts) -> Side {
    Side {
        version: facts.version.clone(),
        build: facts.build.clone(),
        protocol: facts.protocol,
    }
}

async fn machines(shared: &Shared) -> Result<Vec<Machine>, SeiError> {
    let all = shared.store.hosts().await?.into_iter();
    let others = all.filter(|view| !view.here).filter_map(|view| {
        let (id, facts) = (view.host_id?, view.facts.clone()?);
        Some(Machine {
            id,
            key: id.to_string(),
            side: side(&facts),
            up: shared.hosts.is_up(id),
            view,
            facts,
        })
    });
    Ok(others.collect())
}

/// What the machine that says `said` may do for this Space, by all that is known now.
pub(in crate::daemon) fn judge(updates: &Updates, said: &HostFacts) -> HostFacts {
    let (mut facts, its) = (said.clone(), side(said));
    let state = match updates.known() {
        Ok(state) => state,
        Err(e) => {
            facts.refused.get_or_insert(e.to_string());
            return facts;
        }
    };
    match state.works(&Side::own(), &its) {
        Ok(Does::All) => {}
        Ok(Does::Only(names)) => facts.harnesses.retain(|name, _| names.contains(name)),
        Err(why) => {
            facts.refused.get_or_insert(why);
        }
    }
    let limits = its.build.as_ref().map(|build| state.limits(build));
    for limit in limits.unwrap_or_default() {
        if let Limit::Run(name) = limit {
            facts.harnesses.remove(name);
        }
    }
    facts
}

/// Whether the machine was told to go on with another version, and did not come back yet.
pub(in crate::daemon) fn leaves(updates: &Updates, host: HostId) -> bool {
    let state = updates.state().unwrap_or_default();
    let step = state.fleet.get(&host.to_string());
    step.is_some_and(|step| step.stage == Stage::Changing)
}

/// How far each machine is, by its ID.
pub(in crate::daemon) fn steps(updates: &Updates) -> std::collections::BTreeMap<String, Step> {
    updates.state().unwrap_or_default().fleet
}

/// A person decided whether it gets work, so that stays when this is through with it.
pub(in crate::daemon) fn drained(updates: &Updates, host: HostId) -> Result<(), SeiError> {
    let key = host.to_string();
    if !steps(updates).get(&key).is_some_and(|step| step.drained) {
        return Ok(());
    }
    updates.change(|state| {
        if let Some(step) = state.fleet.get_mut(&key) {
            step.drained = false;
        }
    })
}

/// `version` for this machine, if that is newer than what it has and works with this Space as it is.
fn target(state: &State, machine: &Machine, version: &str) -> Option<Side> {
    let platform = format!("{}-{}", machine.facts.os, machine.facts.arch);
    let build = state.builds.get(version)?.get(&platform)?;
    let to = Side {
        version: version.into(),
        build: Some(build.clone()),
        protocol: 0,
    };
    let newer = Version::read(version)? > Version::read(state.named(&machine.side))?;
    let good = !state.withdrawn(build) && state.works(&Side::own(), &to).is_ok();
    (newer && good).then_some(to)
}

/// Why it takes no version from here, if it does not.
fn may(machine: &Machine) -> Result<(), String> {
    let updates = &machine.facts.updates;
    match &updates.why {
        _ if !machine.up => Err("it is not connected".into()),
        Some(why) => Err(why.clone()),
        None if !updates.allowed => Err(
            "nobody at that machine agreed that it takes the versions of this Space; `sei worker \
             allow-updates` there does"
                .into(),
        ),
        None => Ok(()),
    }
}

pub(super) enum Order {
    /// This Space can change first: whoever works for it now also does so after.
    Space,
    /// Some machines have to have the new version before.
    Machines,
    /// These would stop to work for it, and cannot have the new version before.
    Stuck(Vec<String>),
}

/// Who has to change first, so that no machine that works for this Space stops to. A machine that is
/// away holds up nobody.
pub(super) async fn order(shared: &Shared, ready: &Release) -> Result<Order, SeiError> {
    let state = shared.updates.state()?;
    let own = Side::own();
    let new = Side {
        version: ready.version.clone(),
        build: Some(ready.build.clone()),
        protocol: 0,
    };
    let (mut first, mut stuck) = (false, Vec::new());
    for machine in machines(shared).await? {
        let its = &machine.side;
        if !machine.up || state.works(&own, its).is_err() || state.works(&new, its).is_ok() {
            continue;
        }
        let to = target(&state, &machine, &ready.version);
        let failed = |to: &Side| {
            let step = state.fleet.get(&machine.key);
            step.is_some_and(|s| s.stage == Stage::Failed && Some(&s.build) == to.build.as_ref())
        };
        let can = to.is_some_and(|to| !failed(&to) && state.works(&new, &to).is_ok());
        match can && may(&machine).is_ok() {
            true => first = true,
            false => stuck.push(machine.view.name),
        }
    }
    Ok(match stuck.is_empty() {
        false => Order::Stuck(stuck),
        true if first => Order::Machines,
        true => Order::Space,
    })
}

/// Which version the machines are to have: that of this Space, or the one that waits here if they go
/// first.
async fn goal(shared: &Shared, state: &State) -> Result<String, SeiError> {
    if let Some(ready) = &state.ready
        && shared.updates.policy(state) == Policy::Auto
        && agreed(state, ready).is_ok()
        && matches!(order(shared, ready).await?, Order::Machines)
    {
        return Ok(ready.version.clone());
    }
    Ok(state.named(&Side::own()).to_owned())
}

fn set(updates: &Updates, key: &str, f: impl FnOnce(&mut Step)) -> Result<(), SeiError> {
    updates.change(|state| {
        if let Some(step) = state.fleet.get_mut(key) {
            f(step);
        }
    })
}

/// Have it get work again, if it got none only for this.
async fn undrain(shared: &Arc<Shared>, machine: &Machine) -> Result<(), SeiError> {
    let step = steps(&shared.updates).remove(&machine.key);
    if step.is_some_and(|step| step.drained) {
        shared.store.drain(machine.id, false).await?;
        set(&shared.updates, &machine.key, |step| step.drained = false)?;
        hosts::look_again(shared).await;
    }
    Ok(())
}

async fn done_with(shared: &Arc<Shared>, machine: &Machine) -> Result<(), SeiError> {
    undrain(shared, machine).await?;
    (shared.updates).change(|state| drop(state.fleet.remove(&machine.key)))
}

/// Take in what the machines that connected since have now.
async fn settle(shared: &Arc<Shared>, all: &[Machine]) -> Result<(), SeiError> {
    let updates = &shared.updates;
    for (key, step) in steps(updates) {
        let Some(machine) = all.iter().find(|machine| machine.key == key) else {
            updates.change(|state| drop(state.fleet.remove(&key)))?;
            continue;
        };
        let has = machine.up && machine.side.build.as_ref() == Some(&step.build);
        if step.stage != Stage::Changing {
            if has {
                done_with(shared, machine).await?;
            }
            continue;
        }
        let anew = shared.hosts.since(machine.id) > Some(step.since_ms);
        if has && anew && machine.view.online {
            done_with(shared, machine).await?;
        } else if anew && !has {
            undrain(shared, machine).await?;
            let why = machine.facts.updates.went_back.clone();
            let why = why.unwrap_or_else(|| {
                let version = &machine.facts.version;
                format!("it came back with version {version}, and does not say why")
            });
            set(updates, &key, |step| {
                (step.stage, step.why, step.late) = (Stage::Failed, Some(why), false);
            })?;
        } else if !step.late && now_ms() - step.since_ms >= updates.paced(LATE) {
            set(updates, &key, |step| step.late = true)?;
        }
    }
    Ok(())
}

/// Whether nothing speaks against `build` on one more machine.
fn trusted(state: &State, all: &[Machine], build: &str) -> bool {
    let bad = |step: &Step| step.build == build && (step.stage == Stage::Failed || step.late);
    let runs = |m: &Machine| m.view.online && m.side.build.as_deref() == Some(build);
    !state.fleet.values().any(bad) || all.iter().any(runs)
}

/// Go on with the machines, as far as that is possible now.
pub(super) async fn drive(shared: &Arc<Shared>) -> Result<(), SeiError> {
    let updates = &shared.updates;
    let all = machines(shared).await?;
    if updates.offline() || all.is_empty() && steps(updates).is_empty() {
        return Ok(());
    }
    settle(shared, &all).await?;
    let state = updates.state()?;
    let auto = updates.policy(&state) == Policy::Auto && updates.stops(&state).is_empty();
    let begun = all
        .iter()
        .filter_map(|m| Some((m, state.fleet.get(&m.key)?)));
    let mut begun: Vec<_> = begun.collect();
    begun.sort_by_key(|(_, step)| (!step.asked, step.since_ms));
    if begun
        .iter()
        .any(|(_, step)| step.stage == Stage::Changing && !step.late)
    {
        return Ok(());
    }
    for (machine, step) in begun {
        if !machine.up || matches!(step.stage, Stage::Changing | Stage::Failed) {
            continue;
        }
        let same = |to: Side| to.build.as_ref() == Some(&step.build);
        let wanted = step.asked || auto && trusted(&state, &all, &step.build);
        if !wanted || !target(&state, machine, &step.version).is_some_and(same) {
            done_with(shared, machine).await?;
        } else if go_on(shared, machine, step).await? {
            return Ok(());
        }
    }
    if !auto {
        return Ok(());
    }
    let version = goal(shared, &state).await?;
    for machine in &all {
        let Some(to) = target(&state, machine, &version).filter(|_| may(machine).is_ok()) else {
            continue;
        };
        let build = to.build.expect("a target has one");
        let step = state.fleet.get(&machine.key);
        let begun = step.is_some_and(|s| s.stage != Stage::Failed || s.build == build);
        if begun || !trusted(&state, &all, &build) {
            continue;
        }
        let step = new(machine, &version, &build, false);
        updates.change(|state| state.fleet.insert(machine.key.clone(), step.clone()))?;
        if go_on(shared, machine, &step).await? {
            return Ok(());
        }
    }
    Ok(())
}

fn new(machine: &Machine, version: &str, build: &str, asked: bool) -> Step {
    Step {
        name: machine.view.name.clone(),
        build: build.into(),
        version: version.into(),
        stage: Stage::Wanted,
        since_ms: now_ms(),
        why: None,
        drained: false,
        asked,
        late: false,
    }
}

/// The next thing for this one. `true`: no other one is begun meanwhile.
async fn go_on(shared: &Arc<Shared>, machine: &Machine, step: &Step) -> Result<bool, SeiError> {
    let updates = &shared.updates;
    let (key, build) = (&machine.key, step.build.clone());
    let remote = shared.remote(machine.id);
    let not = |why: String| {
        set(updates, key, |step| {
            (step.stage, step.since_ms, step.why) = (Stage::Wanted, now_ms(), Some(why));
        })
    };
    if step.stage == Stage::Wanted {
        let rested = (0..updates.paced(AGAIN)).contains(&(now_ms() - step.since_ms));
        if step.why.is_some() && rested {
            return Ok(false);
        }
        let said = match may(machine) {
            Ok(()) => (remote
                .ask(&Ask::Prepare {
                    build: build.clone(),
                })
                .await)
                .and_then(parsed::<Bringing>)
                .unwrap_or_else(|e| Bringing::Not(e.to_string())),
            Err(why) => Bringing::Not(why),
        };
        match said {
            Bringing::Going => return Ok(true),
            Bringing::Not(why) => return not(why).map(|()| false),
            Bringing::There => set(updates, key, |step| {
                (step.stage, step.why) = (Stage::Prepared, None);
            })?,
        }
    }
    let gets_none = machine.view.drained_at.is_some();
    if busy(shared, machine.id).await? {
        if gets_none {
            return Ok(step.drained);
        }
        if !step.asked && !covered(shared, machine).await? {
            set(updates, key, |step| {
                step.stage = Stage::Waits;
                step.why = Some(
                    "something runs there that no other machine could go on with, so it waits for the \
                     end of that"
                        .into(),
                );
            })?;
            return Ok(false);
        }
        // First that it is only for this, so that it gets work again whatever happens.
        set(updates, key, |step| {
            (step.stage, step.why, step.drained) = (Stage::Prepared, None, true);
        })?;
        shared.store.drain(machine.id, true).await?;
        hosts::look_again(shared).await;
        return Ok(true);
    }
    {
        let Ok(_busy) = updates.busy.try_lock() else {
            return Ok(true);
        };
        // What was signed when this began may not hold any more.
        look(updates, None).await?;
    }
    let same = |to: Side| to.build.as_ref() == Some(&build);
    if !target(&updates.state()?, machine, &step.version).is_some_and(same) {
        return done_with(shared, machine).await.map(|()| false);
    }
    // From here on its work waits for it, as when it is away for a moment, and goes nowhere else.
    shared.store.host_down(Some(machine.id)).await?;
    let stays = async || {
        if let Some(device) = machine.view.device_id {
            shared.store.host_up(device, &machine.facts).await?;
        }
        hosts::look_again(shared).await;
        Ok::<_, SeiError>(())
    };
    if busy(shared, machine.id).await? {
        return stays().await.map(|()| true);
    }
    set(updates, key, |step| {
        (step.stage, step.since_ms, step.why) = (Stage::Changing, now_ms(), None);
    })?;
    match remote.ask(&Ask::Change { build }).await {
        Err(e) if !is_lost(&e) => {
            not(e.to_string())?;
            undrain(shared, machine).await?;
            stays().await?;
        }
        // It may have heard that or not. What it has when it connects again says so.
        _ => {}
    }
    Ok(true)
}

/// Whether a turn runs there, or something that one left running.
async fn busy(shared: &Shared, host: HostId) -> Result<bool, SeiError> {
    let all = shared.store.hosts().await?;
    if all
        .iter()
        .any(|view| view.host_id == Some(host) && view.running > 0)
    {
        return Ok(true);
    }
    let copies = shared.store.copies(host, Vec::new()).await?;
    let theirs: Vec<_> = copies.into_iter().flat_map(|copy| copy.sessions).collect();
    Ok(shared.slots.keys().into_iter().any(|session| {
        let holds = || {
            let mut lease = shared.slots.try_acquire(&session)?;
            Some((lease.loaded().as_ref()).is_some_and(|loaded| loaded.hold.count() > 0))
        };
        theirs.contains(&session) && holds().unwrap_or(true)
    }))
}

/// Whether some other machine of the same kind can do everything that this one can.
async fn covered(shared: &Shared, machine: &Machine) -> Result<bool, SeiError> {
    let its = &machine.facts;
    let does = |other: &Machine| {
        let facts = &other.facts;
        let kind = (&facts.os, &facts.arch) == (&its.os, &its.arch);
        let names = its
            .harnesses
            .keys()
            .all(|name| facts.harnesses.contains_key(name));
        let free = other.up && other.view.online && other.view.drained_at.is_none();
        other.id != machine.id && free && kind && names && (its.gpus == 0 || facts.gpus > 0)
    };
    if machines(shared).await?.iter().any(does) {
        return Ok(true);
    }
    let all = shared.store.hosts().await?;
    let here = all
        .iter()
        .any(|view| view.here && view.drained_at.is_none());
    let own = (std::env::consts::OS, std::env::consts::ARCH) == (&*its.os, &*its.arch);
    if !here || !own || its.gpus > 0 {
        return Ok(false);
    }
    for name in its.harnesses.keys() {
        let told = program_name(name).and_then(|told| shared.ambient.get(told));
        let has = match &**name {
            "opencode" => shared.providers.opencode(told).is_ok(),
            _ => shared.providers.ready(name, told).await.is_ok(),
        };
        if !has {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A person wants the machine `only`, or all that can, to have the version of this Space.
pub(in crate::daemon) async fn wanted(view: &View, only: Option<HostView>) -> Result<(), SeiError> {
    let updates = &view.updates;
    may_ask(updates, None)?;
    {
        let _busy = alone(updates).await?;
        look(updates, None).await?;
    }
    let state = updates.state()?;
    let version = goal(view, &state).await?;
    let mut asked = false;
    for machine in machines(view).await? {
        if only
            .as_ref()
            .is_some_and(|one| one.host_id != Some(machine.id))
        {
            continue;
        }
        let to = may(&machine).and_then(|()| {
            target(&state, &machine, &version).ok_or_else(|| {
                let has = state.named(&machine.side);
                format!(
                    "it has version {has}, and there is no newer one that fits it and this Space"
                )
            })
        });
        let to = match to {
            Ok(to) => to,
            Err(why) if only.is_some() => {
                return Err(no(format!("{}: {why}", machine.view.name)));
            }
            Err(_) => continue,
        };
        let step = new(
            &machine,
            &version,
            &to.build.expect("a target has one"),
            true,
        );
        asked = true;
        updates.change(|state| match state.fleet.get_mut(&machine.key) {
            // It is on its way already.
            Some(now) if now.build == step.build && now.stage != Stage::Failed => {
                now.asked = true;
                if now.stage == Stage::Wanted {
                    now.why = None;
                }
            }
            Some(now) if now.stage == Stage::Changing => {}
            now => {
                let drained = now.is_some_and(|now| now.drained);
                let step = Step { drained, ..step };
                state.fleet.insert(machine.key.clone(), step);
            }
        })?;
    }
    match asked {
        true => Ok(()),
        false => Err(no(
            "no machine that is connected can take another version now; `sei worker list` says what \
             each one has",
        )),
    }
}
