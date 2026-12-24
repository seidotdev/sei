//! What is worth interrupting somebody for, and when. Each listener gets its own notices, since
//! each of them stands for a screen. A card that is gone before its notice went out needs none.
use super::*;
use sei_store::{AttentionStore, StopStore};
use sei_types::store::{FeedCard, Presence};
use std::collections::{BTreeMap, HashMap};

// shortcut: looks again and again; let the store say what changed if many listen at once.
const LOOK: Duration = Duration::from_secs(2);
/// So many in a minute are told one by one. More are told as one.
const EACH: usize = 2;
const MINUTE: Duration = Duration::from_secs(60);
const TOGETHER: Duration = Duration::from_secs(90);
const QUIET: Duration = Duration::from_secs(30 * 60);
const NAMED: usize = 3;

#[derive(Default)]
struct Pace {
    /// The version of each card that somebody was told about, or that waits to be told.
    known: HashMap<String, String>,
    /// Since when each of them waits.
    waiting: BTreeMap<String, tokio::time::Instant>,
    told: Vec<tokio::time::Instant>,
    stopped: bool,
}

fn one(card: &FeedCard) -> Value {
    json!({ "kind": "card", "card_id": card.card_id, "card_kind": card.kind, "title": card.title,
        "urgent": card.urgent(), "blocks": card.blocks })
}

fn many(cards: &[&FeedCard]) -> Value {
    let named: Vec<_> = cards.iter().take(NAMED).map(|card| one(card)).collect();
    json!({ "kind": "summary", "count": cards.len(), "cards": named,
        "blocks": cards.iter().map(|card| card.blocks).sum::<i64>() })
}

impl Pace {
    /// What to say `now`. `here` is a listener on the Space's own machine.
    fn next(
        &mut self,
        now: tokio::time::Instant,
        mode: Presence,
        here: bool,
        stopped: bool,
        cards: &[FeedCard],
    ) -> Vec<Value> {
        let mut said = Vec::new();
        if stopped && !self.stopped {
            said.push(json!({ "kind": "stopped" }));
        }
        self.stopped = stopped;
        let open: HashMap<&str, &FeedCard> = cards
            .iter()
            .map(|card| (card.card_id.as_str(), card))
            .collect();
        self.known.retain(|id, _| open.contains_key(id.as_str()));
        self.waiting.retain(|id, _| open.contains_key(id.as_str()));
        for card in cards {
            let done = card.kind == "done";
            let before = self.known.get(&card.card_id);
            // One that is done is told of once, whatever happens to its Task after that.
            let told = before.is_some_and(|version| done || *version == card.version);
            if told || !(card.needs_you || done) {
                continue;
            }
            self.known
                .insert(card.card_id.clone(), card.version.clone());
            if card.urgent() {
                self.waiting.remove(&card.card_id);
                said.push(one(card));
            } else {
                self.waiting.entry(card.card_id.clone()).or_insert(now);
            }
        }
        let Some(first) = self.waiting.values().min().copied() else {
            return said;
        };
        let waiting: Vec<&FeedCard> = (cards.iter())
            .filter(|card| self.waiting.contains_key(&card.card_id))
            .collect();
        self.told.retain(|at| now.duration_since(*at) < MINUTE);
        let late = |limit| now.duration_since(first) >= limit;
        let calm = self.told.len() + waiting.len() <= EACH;
        match mode {
            // They look at another screen already.
            Presence::Active if !here => return said,
            Presence::Quiet if !late(QUIET) => return said,
            Presence::Active | Presence::Away if calm => {
                self.told.extend(waiting.iter().map(|_| now));
                said.extend(waiting.iter().map(|card| one(card)));
            }
            Presence::Active | Presence::Away if !late(TOGETHER) => return said,
            _ => said.push(many(&waiting)),
        }
        self.waiting.clear();
        said
    }
}

/// Tell a client what is worth a notice, until it leaves. One that shows the feed itself also gets
/// the `cards`, at first and each time that they changed.
pub(super) async fn watch(
    stream: &mut UnixStream,
    view: &View,
    id: String,
    params: &Value,
) -> bool {
    let (read, mut write) = stream.split();
    let mut pace = Pace::default();
    let here = matches!(view.caller, Caller::Local(_));
    let mut closing = view.closing.subscribe();
    let mut shown = None;
    loop {
        let looked = async {
            view.still_allowed().await?;
            let cards = feed::cards(view).await?;
            let mode = view.store.presence().await?;
            let list = match params["cards"] == true {
                true => Some(feed::listed(cards.clone(), params)?),
                false => None,
            };
            let stopped = !view.store.stops().await?.is_empty();
            Ok::<_, SeiError>((cards, mode, stopped, list))
        };
        let (cards, mode, stopped, list) = match looked.await {
            Ok(looked) => looked,
            Err(e) => return reply(&mut write, id, Err(e)).await.is_ok(),
        };
        let now = tokio::time::Instant::now();
        let notices = pace.next(now, mode, here, stopped, &cards);
        let changed = list.filter(|list| shown.as_ref() != Some(list));
        shown = changed.clone().or(shown);
        let told = (changed.into_iter().map(|list| ("feed.cards", list)))
            .chain(notices.into_iter().map(|notice| ("feed.notice", notice)));
        for (topic, data) in told {
            let frame = crate::live::Frame {
                topic,
                position: sei_types::envelope::Position::Live {
                    ephemeral: Default::default(),
                },
                data,
            };
            if write_frame(&mut write, &id, frame).await.is_err() {
                return false;
            }
        }
        tokio::select! {
            () = tokio::time::sleep(LOOK) => {}
            () = closed(&read) => return false,
            () = async { let _ = closing.wait_for(|c| *c).await; } => {
                return reply(&mut write, id, Err(shutting_down())).await.is_ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, kind: &str, over_budget: bool) -> FeedCard {
        FeedCard {
            card_id: id.into(),
            kind: kind.into(),
            version: "1".into(),
            needs_you: kind != "done",
            title: id.into(),
            project_id: None,
            work_item_id: None,
            session_id: None,
            lead: None,
            options: Vec::new(),
            details: json!({ "over_budget": over_budget }),
            blocks: 2,
            created_at: String::new(),
        }
    }

    #[test]
    fn urgent_ones_go_out_at_once_and_a_flood_of_others_as_one() {
        use Presence::{Active, Away, Quiet};
        let start = tokio::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut cards = vec![card("a", "gate", false), card("b", "done", false)];
        let mut pace = Pace::default();
        // Two are fine one by one, and nothing is told twice.
        assert_eq!(pace.next(at(0), Away, false, false, &cards).len(), 2);
        assert!(pace.next(at(1), Away, false, false, &cards).is_empty());
        // A done one stays told; another question is a new one.
        cards.iter_mut().for_each(|card| card.version = "2".into());
        cards.extend((0..9).map(|n| card(&format!("f{n}"), "failed", false)));
        assert!(pace.next(at(2), Away, false, false, &cards).is_empty());
        // The flood does not hold back what cannot wait, nor does any mode.
        for (nth, (mode, here)) in [(Away, false), (Quiet, true), (Active, false)]
            .into_iter()
            .enumerate()
        {
            cards.push(card(&format!("u{nth}"), "failed", true));
            let said = pace.next(at(3), mode, here, false, &cards);
            assert_eq!(said.len(), 1, "{mode:?}");
            assert_eq!(said[0]["urgent"], true);
        }
        assert_eq!(
            pace.next(at(4), Quiet, true, true, &cards)[0]["kind"],
            "stopped"
        );
        // One that is answered meanwhile is not told of.
        cards.retain(|card| card.card_id != "f0");
        assert!(pace.next(at(91), Away, false, true, &cards).is_empty());
        // Whoever sits at the machine is not told on another one as well.
        assert!(pace.next(at(92), Active, false, true, &cards).is_empty());
        let said = pace.next(at(92), Away, false, true, &cards);
        assert_eq!(
            (said.len(), &said[0]["count"], &said[0]["blocks"]),
            (1, &json!(9), &json!(18))
        );
        // In quiet mode that takes half an hour.
        cards.push(card("late", "gate", false));
        assert!(pace.next(at(100), Quiet, true, true, &cards).is_empty());
        assert!(pace.next(at(1890), Quiet, true, true, &cards).is_empty());
        assert_eq!(
            pace.next(at(1900), Quiet, true, true, &cards)[0]["count"],
            1
        );
        // If all of them are answered before that, there is nothing to tell.
        cards.push(card("gone", "gate", false));
        assert!(pace.next(at(1901), Quiet, true, true, &cards).is_empty());
        cards.pop();
        assert!(pace.next(at(4000), Quiet, true, true, &cards).is_empty());
    }
}
