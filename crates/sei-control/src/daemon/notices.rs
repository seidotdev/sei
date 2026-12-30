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

/// What is worth a notice now. Its text is made when it goes out.
pub(super) enum Notice {
    Stopped,
    One(String),
    Many(Vec<String>),
}

impl Notice {
    /// What it says, as the cards are now. None if nobody has to hear of it any more.
    pub(super) fn told(&self, cards: &[FeedCard], stopped: bool) -> Option<Value> {
        let open = |id: &String| cards.iter().find(|card| card.card_id == *id);
        match self {
            Self::Stopped => stopped.then(|| json!({ "kind": "stopped" })),
            Self::One(id) => open(id).map(one),
            Self::Many(ids) => {
                let cards: Vec<_> = ids.iter().filter_map(open).collect();
                (!cards.is_empty()).then(|| many(&cards))
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Pace {
    /// The version of each card that somebody was told about, or that waits to be told.
    known: HashMap<String, String>,
    /// Since when each of them waits.
    waiting: BTreeMap<String, tokio::time::Instant>,
    /// Those that were told one by one, and when.
    told: Vec<(String, tokio::time::Instant)>,
    stopped: bool,
    /// The projects of which nobody wants to hear what is merely done.
    pub(super) quiet: Vec<String>,
}

fn one(card: &FeedCard) -> Value {
    json!({ "kind": "card", "card_id": card.card_id, "version": card.version, "card_kind": card.kind, "title": card.title,
        "urgent": card.urgent(), "blocks": card.blocks })
}

fn many(cards: &[&FeedCard]) -> Value {
    let named: Vec<_> = cards.iter().take(NAMED).map(|card| one(card)).collect();
    json!({ "kind": "summary", "count": cards.len(), "cards": named,
        "blocks": cards.iter().map(|card| card.blocks).sum::<i64>() })
}

impl Pace {
    /// One that goes on where another daemon stopped.
    pub(super) fn from(kept: &Value) -> Self {
        let known = serde_json::from_value(kept["known"].clone());
        Self {
            known: known.unwrap_or_default(),
            stopped: kept["stopped"] == true,
            ..Self::default()
        }
    }

    /// What was told, without what still waits.
    pub(super) fn kept(&self) -> Value {
        let known: BTreeMap<_, _> = (self.known.iter())
            .filter(|(id, _)| !self.waiting.contains_key(*id))
            .collect();
        json!({ "known": known, "stopped": self.stopped })
    }

    /// This one did not get out, so it is due again.
    pub(super) fn undo(&mut self, notice: &Notice) {
        match notice {
            Notice::Stopped => self.stopped = false,
            Notice::One(id) => {
                self.known.remove(id);
                self.told.retain(|(told, _)| told != id);
            }
            Notice::Many(ids) => ids.iter().for_each(|id| drop(self.known.remove(id))),
        }
    }

    /// What to say `now`. `here` is a listener on the Space's own machine.
    pub(super) fn due(
        &mut self,
        now: tokio::time::Instant,
        mode: Presence,
        here: bool,
        stopped: bool,
        cards: &[FeedCard],
    ) -> Vec<Notice> {
        let mut said = Vec::new();
        if stopped && !self.stopped {
            said.push(Notice::Stopped);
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
            // It counts as told, so that it does not come up once they do want to hear of it.
            if done
                && card
                    .project_id
                    .as_ref()
                    .is_some_and(|id| self.quiet.contains(id))
            {
                continue;
            }
            if card.urgent() {
                self.waiting.remove(&card.card_id);
                said.push(Notice::One(card.card_id.clone()));
            } else {
                self.waiting.entry(card.card_id.clone()).or_insert(now);
            }
        }
        let Some(first) = self.waiting.values().min().copied() else {
            return said;
        };
        let waiting: Vec<String> = (cards.iter())
            .filter(|card| self.waiting.contains_key(&card.card_id))
            .map(|card| card.card_id.clone())
            .collect();
        self.told.retain(|(_, at)| now.duration_since(*at) < MINUTE);
        let late = |limit| now.duration_since(first) >= limit;
        let calm = self.told.len() + waiting.len() <= EACH;
        match mode {
            // They look at another screen already.
            Presence::Active if !here => return said,
            Presence::Quiet if !late(QUIET) => return said,
            Presence::Active | Presence::Away if calm => {
                self.told.extend(waiting.iter().map(|id| (id.clone(), now)));
                said.extend(waiting.into_iter().map(Notice::One));
            }
            Presence::Active | Presence::Away if !late(TOGETHER) => return said,
            _ => said.push(Notice::Many(waiting)),
        }
        self.waiting.clear();
        said
    }

    fn next(
        &mut self,
        now: tokio::time::Instant,
        mode: Presence,
        here: bool,
        stopped: bool,
        cards: &[FeedCard],
    ) -> Vec<Value> {
        let due = self.due(now, mode, here, stopped, cards);
        (due.iter())
            .filter_map(|notice| notice.told(cards, stopped))
            .collect()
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
            let quiet = view.store.quiet_projects().await?;
            Ok::<_, SeiError>((cards, mode, stopped, list, quiet))
        };
        let (cards, mode, stopped, list, quiet) = match looked.await {
            Ok(looked) => looked,
            Err(e) => return reply(&mut write, id, Err(e)).await.is_ok(),
        };
        let now = tokio::time::Instant::now();
        pace.quiet = quiet;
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

    #[test]
    fn a_quiet_project_tells_only_of_what_waits() {
        let of = |id: &str, kind: &str, project: &str| FeedCard {
            project_id: Some(project.into()),
            ..card(id, kind, false)
        };
        let mut cards = vec![
            of("a", "done", "quiet"),
            of("b", "gate", "quiet"),
            of("c", "done", "other"),
        ];
        let mut pace = Pace {
            quiet: vec!["quiet".into()],
            ..Pace::default()
        };
        let mut now = tokio::time::Instant::now();
        let mut next = |quiet: &[&str], cards: &[FeedCard]| {
            now += Duration::from_secs(600);
            pace.quiet = quiet.iter().map(|id| (*id).into()).collect();
            pace.next(now, Presence::Away, false, false, cards).len()
        };
        assert_eq!(next(&["quiet"], &cards), 2);
        // What was not told then is not told later, but what comes is.
        assert_eq!(next(&[], &cards), 0);
        cards.push(of("d", "done", "quiet"));
        assert_eq!(next(&[], &cards), 1);
    }

    #[test]
    fn what_did_not_get_out_is_due_again_and_what_did_is_not_even_for_another_daemon() {
        let now = tokio::time::Instant::now();
        let later = now + Duration::from_secs(1);
        let mut cards = vec![card("a", "gate", false), card("b", "gate", false)];
        let mut pace = Pace::default();
        let due = pace.due(now, Presence::Away, false, true, &cards);
        assert_eq!(due.len(), 3);
        // The first of them went out.
        due[1..].iter().for_each(|notice| pace.undo(notice));
        let kept = pace.kept();
        for mut pace in [pace, Pace::from(&kept)] {
            let again = pace.due(later, Presence::Away, false, true, &cards);
            assert_eq!(again.len(), 2);
            again.iter().for_each(|notice| pace.undo(notice));
            due[..1].iter().for_each(|notice| pace.undo(notice));
            assert_eq!(
                pace.due(later, Presence::Away, false, true, &cards).len(),
                3
            );
        }
        // What waits to be told as one still does for the next daemon.
        let mut pace = Pace::default();
        assert!(
            pace.due(now, Presence::Quiet, false, false, &cards)
                .is_empty()
        );
        assert_eq!(pace.kept()["known"], json!({}));

        // Answered while it waited behind others, nobody has to hear of it.
        let many = Notice::Many(vec!["a".into(), "b".into()]);
        cards.remove(0);
        assert!(due[1].told(&cards, true).is_none());
        assert!(due[2].told(&cards, true).is_some());
        assert_eq!(many.told(&cards, true).unwrap()["count"], 1);
        assert!(many.told(&[], true).is_none());
        assert!(due[0].told(&cards, false).is_none());
    }
}
