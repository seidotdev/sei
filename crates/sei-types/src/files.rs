//! The Markdown files that say how a Bot works, and how one of them takes in others. What may be
//! read is looked up again for each file: that one refers to another gives no right to it.
use serde::Serialize;

/// How the owner wants the Bot to work.
pub const RULES: &str = "AGENTS.md";
/// What the Bot is for. This is its specialty under another name.
pub const SOUL: &str = "SOUL.md";
/// Its notes, and `memory/<topic>.md` those of one topic.
pub const MEMORY: &str = "MEMORY.md";
pub const TOPICS: &str = "memory/";
/// Files that belong to no Bot. Each Bot needs to be let read one.
pub const SHARED: &str = "shared/";
/// Longest single file, and most that a Bot is told of them before each turn, in bytes.
pub const LONGEST: usize = 32_000;
/// How many files a Bot can have, and how many can be shared.
pub const MOST: i64 = 200;

/// Whether files can have this name on every system that a Space runs on.
pub fn named(path: &str) -> Result<(), &'static str> {
    let bad = |part: &str| {
        let stem = part.split('.').next().unwrap_or_default().to_lowercase();
        let numbered = |name| {
            let rest = stem.strip_prefix(name);
            rest.is_some_and(|n: &str| n.len() == 1 && n != "0" && n.as_bytes()[0].is_ascii_digit())
        };
        part.is_empty()
            || part.starts_with(['.', '~', ' '])
            || part.ends_with(['.', ' '])
            || part.contains(|c: char| c.is_control() || "\\<>:\"|?*@".contains(c))
            || ["con", "prn", "aux", "nul"].contains(&stem.as_str())
            || numbered("com")
            || numbered("lpt")
    };
    if path.len() > 200 || path.split('/').count() > 8 || path.split('/').any(bad) {
        return Err("that is not the name of a file in the folder of a Bot");
    }
    if !path.ends_with(".md") {
        return Err("a file of a Bot is Markdown, so its name ends in .md");
    }
    let core = [RULES, SOUL, MEMORY].iter();
    if core
        .clone()
        .any(|name| path != *name && path.eq_ignore_ascii_case(name))
    {
        return Err("AGENTS.md, SOUL.md and MEMORY.md are written in capitals");
    }
    Ok(())
}

/// Whether what this file says counts only in the version that the owner looked at.
pub fn skill(path: &str) -> bool {
    path.strip_prefix(SHARED)
        .unwrap_or(path)
        .starts_with("skills/")
}

/// What a line takes in, if it is nothing but `@name.md`, or `@name.md@3` for one version of it.
fn reference(line: &str) -> Option<(&str, Option<i64>)> {
    let name = line.trim().strip_prefix('@')?;
    if name.ends_with(".md") {
        return Some((name, None));
    }
    let (name, version) = name.rsplit_once('@')?;
    let version = version.parse().ok().filter(|n| *n > 0)?;
    name.ends_with(".md").then_some((name, Some(version)))
}

/// One file as it is found for a reader that may read it.
pub struct Found {
    pub version: i64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InRules {
    pub path: String,
    pub version: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LeftOut {
    pub path: String,
    pub why: String,
}

/// The rules as a Bot is told them.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Rules {
    #[serde(skip)]
    pub text: String,
    pub files: Vec<InRules>,
    pub left_out: Vec<LeftOut>,
}

impl Rules {
    /// Put the file together with all that it takes in. `find` says why it does not have one.
    pub fn put_together<E>(
        path: &str,
        first: Found,
        find: &mut impl FnMut(&str, Option<i64>) -> Result<Result<Found, String>, E>,
    ) -> Result<Self, E> {
        let mut all = Self::default();
        all.take_in(path, first, &mut vec![path.to_owned()], find)?;
        Ok(all)
    }

    fn take_in<E>(
        &mut self,
        path: &str,
        file: Found,
        open: &mut Vec<String>,
        find: &mut impl FnMut(&str, Option<i64>) -> Result<Result<Found, String>, E>,
    ) -> Result<(), E> {
        self.files.push(InRules {
            path: path.to_owned(),
            version: file.version,
        });
        let mut in_code = false;
        for line in file.text.lines() {
            in_code ^= line.trim_start().starts_with("```");
            let Some((name, version)) = reference(line).filter(|_| !in_code) else {
                self.text.push_str(line);
                self.text.push('\n');
                continue;
            };
            let found = if let Err(why) = named(name) {
                Err(why.to_owned())
            } else if open.iter().any(|path| path == name) {
                Err("it takes in itself".into())
            } else if self.files.iter().any(|file| file.path == name) {
                // Once is enough.
                continue;
            } else if path.starts_with(SHARED) && !name.starts_with(SHARED) {
                Err("a shared file only takes in shared ones".into())
            } else {
                find(name, version)?
            };
            let why = match found {
                Ok(found) if self.text.len() + found.text.len() > LONGEST => {
                    "there is no room for it".into()
                }
                Ok(found) => {
                    open.push(name.to_owned());
                    self.take_in(name, found, open, find)?;
                    open.pop();
                    continue;
                }
                Err(why) => why,
            };
            self.text
                .push_str(&format!("({name} is not here: {why})\n"));
            self.left_out.push(LeftOut {
                path: name.to_owned(),
                why,
            });
        }
        Ok(())
    }
}

/// What the head of a skill says it is for.
pub fn description(text: &str) -> Option<String> {
    let head = text.strip_prefix("---")?.split("\n---").next()?;
    let line = (head.lines()).find_map(|line| line.trim_end().strip_prefix("description:"))?;
    let said = line.trim().trim_matches(['"', '\'']);
    let said: String = said.chars().filter(|c| !c.is_control()).take(300).collect();
    (!said.is_empty()).then_some(said)
}

/// What the owner does with a file. `base` is the version that was looked at, 0 if there was none.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case", tag = "change")]
pub enum FileChange {
    Write {
        text: String,
        base: i64,
    },
    Delete {
        base: i64,
    },
    /// As it was in that version. This is a new version too.
    Restore {
        version: i64,
        base: i64,
    },
    /// Let this Bot read it: always the newest version, or only this one.
    Share {
        version: Option<i64>,
    },
    Unshare,
}

/// One version of a file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BotFile {
    pub path: String,
    /// 0 if there never was one.
    pub version: i64,
    /// Nothing: it was deleted.
    pub text: Option<String>,
    pub made_at: Option<String>,
    pub source: serde_json::Value,
}

/// A file that a Bot has, or may read.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileView {
    pub path: String,
    /// The version that counts for this Bot.
    pub version: i64,
    pub bytes: usize,
    /// A shared one that the owner let it read in just this version.
    pub fixed: bool,
    /// There is a newer version, which does not count for this Bot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer: Option<i64>,
    /// What a skill is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Of a shared file: the Bots that may read it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub read_by: Vec<String>,
}

/// The folder in which the owner edits the files with any editor.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FolderView {
    /// None: there is no such folder.
    pub path: Option<String>,
    /// Folders that did not belong to this state of the Space. Sei does not read them.
    pub aside: Vec<String>,
    /// So many files there wait for an answer of the owner.
    pub waits: usize,
    /// What Sei cannot read as a file of a Bot.
    pub odd: Vec<LeftOut>,
}

/// All files of one Bot, or the shared ones.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Files {
    pub files: Vec<FileView>,
    /// What of them goes before each turn.
    pub rules: Rules,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, convert::Infallible};

    fn together(files: &[(&str, &str)]) -> Rules {
        let files: HashMap<_, _> = files.iter().copied().collect();
        let found = |name: &str, version: i64| Found {
            version,
            text: files[name].into(),
        };
        let mut find = |name: &str, version: Option<i64>| {
            Ok::<_, Infallible>(match files.contains_key(name) {
                true => Ok(found(name, version.unwrap_or(9))),
                false => Err("there is no such file".into()),
            })
        };
        let Ok(rules) = Rules::put_together(RULES, found(RULES, 1), &mut find);
        rules
    }

    fn why(rules: &Rules) -> Vec<(&str, &str)> {
        let all = rules.left_out.iter();
        all.map(|one| (one.path.as_str(), one.why.as_str()))
            .collect()
    }

    #[test]
    fn a_file_takes_in_others_once_and_nothing_from_elsewhere() {
        let rules = together(&[
            (
                RULES,
                "Be brief.\n@style.md\n  @shared/team.md@4\nAsk @sei or @a.md first.\n```\n@style.md\n```\n@style.md\n",
            ),
            ("style.md", "Short words.\n@more.md"),
            ("more.md", "No jargon."),
            ("shared/team.md", "Team rules."),
        ]);
        assert_eq!(
            rules.text,
            "Be brief.\nShort words.\nNo jargon.\nTeam rules.\nAsk @sei or @a.md first.\n```\n@style.md\n```\n"
        );
        let files = rules.files.iter().map(|f| (f.path.as_str(), f.version));
        let files: Vec<_> = files.collect();
        assert_eq!(
            files,
            [
                (RULES, 1),
                ("style.md", 9),
                ("more.md", 9),
                ("shared/team.md", 4)
            ]
        );
        assert_eq!(why(&rules), []);

        let no = "that is not the name of a file in the folder of a Bot";
        let out = "@../other/AGENTS.md\n@/etc/notes.md\n@~/.claude/CLAUDE.md\n@a\\b.md\n@./x.md\n@nul.md\n@gone.md";
        let rules = together(&[(RULES, out)]);
        let mut expected: Vec<_> = out.lines().map(|line| (&line[1..], no)).collect();
        expected[6].1 = "there is no such file";
        assert_eq!(why(&rules), expected);

        let round = [
            (RULES, "@a.md\n@shared/x.md"),
            ("a.md", "A\n@b.md"),
            ("b.md", "B\n@a.md\n@AGENTS.md"),
            ("shared/x.md", "X\n@a.md\n@b.md"),
            ("shared/y.md", "Y"),
        ];
        let rules = together(&round);
        let itself = "it takes in itself";
        assert_eq!(why(&rules), [("a.md", itself), (RULES, itself)]);
        let rules = together(&[(RULES, "@shared/x.md"), round[3], round[1]]);
        let only = "a shared file only takes in shared ones";
        assert_eq!(why(&rules), [("a.md", only), ("b.md", only)]);
    }

    #[test]
    fn what_does_not_fit_is_named_and_never_cut() {
        let long = "x".repeat(LONGEST - 100);
        let rules = together(&[
            (RULES, "@long.md\n@long2.md\n@s.md"),
            ("long.md", &long),
            ("long2.md", &long),
            ("s.md", "end"),
        ]);
        assert_eq!(why(&rules), [("long2.md", "there is no room for it")]);
        assert!(rules.text.contains(&long) && rules.text.ends_with("end\n"));
    }

    #[test]
    fn a_skill_says_what_it_is_for() {
        let text = "---\nname: x\ndescription: \"Write release notes\"\n---\nbody\ndescription: no";
        assert_eq!(description(text).unwrap(), "Write release notes");
        assert_eq!(description("description: no"), None);
        assert!(skill("skills/x/SKILL.md") && skill("shared/skills/x/SKILL.md"));
        assert!(!skill("shared/x.md") && named("Agents.md").is_err());
    }
}
