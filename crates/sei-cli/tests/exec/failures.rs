//! What the next try of a Task is told about those before it.
use super::race::{Track, sh, track};
use super::tasks::{create, run, tasks};
use super::*;
use serde_json::{Value, json};

fn list(t: &Track, args: &[&str]) -> Vec<Value> {
    let (code, all, said) = tasks(&t.home, &[&["failures"], args, &["--json"]].concat());
    assert_eq!(code, 0, "{said}");
    all.as_array().unwrap().clone()
}

/// What of it the next try is told, newest first, each by its last word.
fn told(all: &[Value]) -> Vec<&str> {
    let told = all.iter().filter(|one| one["not_told"].is_null());
    told.map(|one| {
        one["says"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .last()
            .unwrap()
    })
    .collect()
}

fn last_prompt(t: &Track) -> String {
    let sent = sent(&t.home.join("turns.log"));
    let last = sent.iter().rfind(|s| s.starts_with("prompt:"));
    last.unwrap().to_owned()
}

const EARLIER: &str = "went wrong in earlier tries";

#[test]
fn the_next_try_is_told_the_newest_failures_that_still_say_something() {
    let (_dir, t, _up) = track("2");
    // Each run writes the next word, and the check fails with it, unless it says otherwise.
    let words = [
        "alpha", "beta", "beta", "gone", "gamma", "delta", "good", "epsilon", "zeta",
    ];
    let check = "read word <why; echo \"try $(grep -c x n): $word\"; test $word != gone || exit 127; test $word = good";
    fs::write(t.demo.join("words"), words.join("\n")).unwrap();
    fs::write(t.demo.join("tests/strict.sh"), check).unwrap();
    sh(&t.demo, "git add .; git commit -qm words");
    let next = "echo x >>n; sed -n \"$(grep -c x n)p\" words >why";
    let objective = format!("fake:web {}", json!([{ "sh": next }]));
    let args = ["--objective", &objective, "--verify", "sh tests/strict.sh"];
    let new = |title| create(&t.home, &t.project, &[&args[..], &[title]].concat());
    let task = new("Say it");
    let go = |more: &[&str]| run(&t.home, &task, more).0;
    assert_eq!(go(&[]), 1);
    assert!(!last_prompt(&t).contains(EARLIER));
    for _ in 0..5 {
        assert_eq!(go(&[]), 1);
    }
    let all = list(&t, &[&task]);
    assert_eq!(told(&all), ["delta", "gamma", "beta"], "{all:?}");
    let why = |nth: usize| all[nth]["not_told"].as_str().unwrap_or_default();
    assert!(why(2).contains("did not really run"), "{all:?}");
    assert!(
        why(4).contains("the same") && why(5).contains("newer"),
        "{all:?}"
    );
    // It was told what was there when it began.
    let prompt = last_prompt(&t);
    let at = |word: &str| prompt.rfind(&format!(": {word}"));
    assert!(
        at("gamma") < at("beta") && at("beta") < at("alpha"),
        "{prompt}"
    );
    assert!(
        at("gamma").is_some() && at("delta").is_none() && at("gone").is_none(),
        "{prompt}"
    );
    assert!(prompt.contains(all[1]["id"].as_str().unwrap()), "{prompt}");

    // The user knows better, about one of them or all.
    let id = |nth: usize| all[nth]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        told(&list(&t, &[&task, "--ignore", &id(0)])),
        ["gamma", "beta", "alpha"]
    );
    list(
        &t,
        &[&task, "--correct", &id(1), "--says", "The disk was full."],
    );
    let (code, _, said) = tasks(&t.home, &["failures", &task, "--ignore", "evt_other"]);
    assert!(code != 0 && said.contains("no such failure"), "{said}");
    assert_eq!(go(&[]), 0);
    let prompt = last_prompt(&t);
    assert!(
        prompt.contains("The user says about this: The disk was full.")
            && !prompt.contains(": delta"),
        "{prompt}"
    );

    // The check passed since then, so nothing of that counts now.
    assert_eq!(told(&list(&t, &[&task])), [""; 0]);
    assert_eq!(go(&[]), 1);
    assert!(!last_prompt(&t).contains(EARLIER));
    assert_eq!(told(&list(&t, &[&task])), ["epsilon"]);

    // Neither what begins anew nor another Task hears of it.
    assert_eq!(go(&["--fresh-context", "try another way"]), 1);
    assert!(!last_prompt(&t).contains(EARLIER));
    assert_eq!(told(&list(&t, &[&task])), ["zeta"]);
    assert!(list(&t, &[&new("Another")]).is_empty());
}
