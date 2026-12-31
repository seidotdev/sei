//! A person changes what a Task or a Goal says. Every run keeps the text that it began with.
use super::{Result, StoreError, duties, graph, patrols, project::NOW, race, runs::against, ways};
use rusqlite::Transaction;
use sei_types::store::Wording;

pub(super) fn edit(tx: &Transaction<'_>, id: &str, new: &Wording) -> Result<()> {
    let cancelling = graph::cancelling("w.id");
    let alike = "all candidates of a race have the same text, so it stays as it is";
    let mut reasons = vec![
        (
            "w.lifecycle NOT IN ('open','completing')",
            "it is closed; `sei tasks copy` makes a new Task of it",
        ),
        (cancelling.as_str(), graph::CANCELLING),
        (race::IS.0, alike),
        (race::UNPICKED.0, alike),
        ways::APART,
    ];
    if new.verify.is_some() {
        reasons.push((
            "w.kind='goal' OR w.execution_mode='wake_bot'",
            "only a Task that delivers something has a check of its own",
        ));
    }
    if new.verify.is_some() {
        reasons.push(("w.way='reads'", ways::READS_ONLY));
    }
    if new.ongoing.is_some() {
        reasons.push((
            "w.kind<>'goal' OR w.lifecycle<>'open'",
            "only an open Goal can go on without an end",
        ));
    }
    if new.review.is_some() {
        reasons.push((
            "w.execution_mode='wake_bot'",
            "nobody accepts what a check does, so there is nothing to review",
        ));
    }
    if let Some(why) = against(tx, id, &reasons)? {
        return Err(StoreError::CannotRun(why));
    }
    if (new.title.as_ref()).is_some_and(|title| title.trim().is_empty()) {
        return Err(StoreError::InvalidEvent);
    }
    let some = |text: &Option<String>| text.clone().filter(|text| !text.is_empty());
    let verify = new.verify.as_ref().map(ToString::to_string);
    let says = tx.execute(
        &format!(
            "UPDATE work_items SET title=coalesce(?2,title),objective_md=iif(?3,?4,objective_md),
               done_when_md=iif(?5,?6,done_when_md),verifier_json=coalesce(?7,verifier_json),updated_at={NOW}
             WHERE id=?1 AND (title,objective_md,done_when_md,verifier_json) IS NOT
               (coalesce(?2,title),iif(?3,?4,objective_md),iif(?5,?6,done_when_md),coalesce(?7,verifier_json))"
        ),
        rusqlite::params![
            id,
            new.title.as_deref().map(str::trim),
            new.objective.is_some(),
            some(&new.objective),
            new.done_when.is_some(),
            some(&new.done_when),
            verify,
        ],
    )? > 0;
    let mut kept = race::load(tx, id)?;
    let ends = new.ongoing.is_some_and(|ongoing| ongoing != kept.ongoing);
    if ends {
        kept.ongoing = !kept.ongoing;
        // What somebody said of it was about a Goal of the other kind.
        kept.reviews.clear();
        race::store(tx, id, &kept)?;
    }
    let asks = new
        .review
        .is_some_and(|review| review != kept.review || kept.review_from.is_some());
    if asks {
        kept.review = new.review == Some(true);
        kept.review_from = None;
        race::store(tx, id, &kept)?;
    }
    if says || ends {
        reworded(tx, id, says, ends)?;
    }
    if asks {
        duties::changed(tx, id, "whether it needs a review")?;
        graph::settle_task(tx, id)?;
    }
    Ok(())
}

fn reworded(tx: &Transaction<'_>, id: &str, says: bool, ends: bool) -> Result<()> {
    tx.execute("UPDATE work_items SET revision=revision+1 WHERE id=?", [id])?;
    if says {
        // Its parts were made of what it said until now, so somebody has to look at them together.
        tx.execute(
            "UPDATE work_items SET review=1 WHERE id=?1 AND EXISTS(SELECT 1 FROM work_items c WHERE c.parent_id=?1)",
            [id],
        )?;
        patrols::reworded(tx, id)?;
        duties::changed(tx, id, "what it says")?;
    }
    if ends {
        duties::changed(tx, id, "whether it ever ends")?;
    }
    Ok(())
}
