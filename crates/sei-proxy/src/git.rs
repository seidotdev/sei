//! What a push over smart HTTP would change, and what the host says became of it.

/// The one change of one ref that a push asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Push {
    /// The full name, such as `refs/heads/main`.
    pub name: String,
    /// What the ref is at, all zeros when there is none yet.
    pub old: String,
    pub new: String,
    /// The report comes in the first band of several.
    bands: bool,
}

const MAX_COMMANDS: usize = 16 * 1024;

/// Read the start of a push. `None` when it goes on. Whatever is more than one plain change of
/// one ref is refused, so that nothing travels along unseen.
pub fn push(start: &[u8]) -> Result<Option<Push>, &'static str> {
    let mut rest = start;
    let mut push = None;
    loop {
        let line = match line(&mut rest)? {
            None if start.len() > MAX_COMMANDS => return Err("the push has too many commands"),
            None => return Ok(None),
            Some(Line::Data(line)) => line,
            Some(Line::Flush) => return push.map(Some).ok_or("the push changes nothing"),
            Some(Line::Mark) => return Err("the push has a form Sei does not know"),
        };
        if push.is_some() {
            return Err("push one branch at a time");
        }
        let line =
            std::str::from_utf8(line).map_err(|_| "the push has a form Sei does not know")?;
        let (command, can) = line.split_once('\0').unwrap_or((line, ""));
        let mut words = command.trim_end_matches('\n').splitn(3, ' ');
        let (Some(old), Some(new), Some(name)) = (words.next(), words.next(), words.next()) else {
            return Err("the push has a form Sei does not know");
        };
        if !id(old) || !id(new) || !name.starts_with("refs/") || name.contains(char::is_control) {
            return Err("the push has a form Sei does not know");
        }
        if new.bytes().all(|b| b == b'0') {
            return Err("a push may not delete a branch or tag");
        }
        // They can ask the host for more, such as a merge.
        if can.split(' ').any(|can| can == "push-options") {
            return Err("a push may not carry options");
        }
        push = Some(Push {
            name: name.into(),
            old: old.into(),
            new: new.into(),
            bands: can
                .split(' ')
                .any(|can| can == "side-band-64k" || can == "side-band"),
        });
    }
}

impl Push {
    pub fn creates(&self) -> bool {
        self.old.bytes().all(|b| b == b'0')
    }

    /// What a complete answer says of it: done, or why not. `None` when it does not say.
    pub fn report(&self, answer: &[u8]) -> Option<Result<(), String>> {
        let mut banded = Vec::new();
        let mut rest = answer;
        while self.bands
            && let Ok(Some(Line::Data(line))) = line(&mut rest)
        {
            if let [1, data @ ..] = line {
                banded.extend_from_slice(data);
            }
        }
        let mut rest = if self.bands { &banded[..] } else { answer };
        while let Ok(Some(Line::Data(line))) = line(&mut rest) {
            let said = String::from_utf8_lossy(line);
            let said = said.trim_end_matches('\n');
            if let Some(why) = said.strip_prefix("unpack ").filter(|why| *why != "ok") {
                return Some(Err(why.into()));
            }
            if said.strip_prefix("ok ") == Some(&self.name) {
                return Some(Ok(()));
            }
            let not = (said.strip_prefix("ng ")).and_then(|said| said.strip_prefix(&*self.name));
            if let Some(why) = not.and_then(|why| why.strip_prefix(' ')) {
                return Some(Err(why.into()));
            }
        }
        None
    }
}

/// An answer to a push that Git shows to whoever made it, and that fails the push.
pub fn refusal(why: &str) -> Vec<u8> {
    let why: String = why.chars().take(800).collect();
    format!("{:04x}\u{3}{why}\n0000", why.len() + 6).into_bytes()
}

/// Where the ref `name` is now, by a host's complete list for a push. `None` when it is not there.
pub fn at(list: &[u8], name: &str) -> Result<Option<String>, &'static str> {
    const NOT: &str = "the host's list of branches is not complete";
    let mut rest = list;
    if !matches!(line(&mut rest)?, Some(Line::Data(l)) if l.starts_with(b"# service=git-receive-pack"))
        || !matches!(line(&mut rest)?, Some(Line::Flush))
    {
        return Err(NOT);
    }
    let mut found = None;
    loop {
        match line(&mut rest)? {
            Some(Line::Flush) => return Ok(found),
            Some(Line::Data(line)) => {
                let line = String::from_utf8_lossy(line);
                let one = line.split('\0').next().unwrap_or_default();
                if let Some((at, of)) = one.trim_end_matches('\n').split_once(' ')
                    && of == name
                    && id(at)
                {
                    found = Some(at.to_owned());
                }
            }
            _ => return Err(NOT),
        }
    }
}

fn id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

enum Line<'a> {
    Data(&'a [u8]),
    Flush,
    Mark,
}

/// Take the next line off `rest`; `None` when it is not all there.
fn line<'a>(rest: &mut &'a [u8]) -> Result<Option<Line<'a>>, &'static str> {
    let Some(length) = rest.get(..4) else {
        return Ok(None);
    };
    let length = (std::str::from_utf8(length).ok())
        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|hex| usize::from_str_radix(hex, 16).ok())
        .ok_or("this is not Git's format")?;
    let line = match length {
        0 => Line::Flush,
        1..4 => Line::Mark,
        _ => match rest.get(4..length) {
            Some(data) => Line::Data(data),
            None => return Ok(None),
        },
    };
    *rest = &rest[length.max(4)..];
    Ok(Some(line))
}
