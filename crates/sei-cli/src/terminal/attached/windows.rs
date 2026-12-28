//! The console this command runs in, on Windows.
use super::RESTORE;
use crossterm_winapi::{ConsoleMode, Handle, ScreenBuffer};
use std::{
    io::{self, IsTerminal, Read, Write},
    time::Duration,
};

/// Keys arrive as the sequences that other terminals send.
const KEYS: u32 = 0x0200;
/// Sequences do here what they do in other terminals, and a line feed only goes down.
const SHOWN: u32 = 0x0001 | 0x0004 | 0x0008;

pub fn size() -> Option<(u16, u16)> {
    let at = Handle::output_handle().ok()?;
    // It says where the last column and row are, from zero.
    let last = ScreenBuffer::new(at).info().ok()?.terminal_size();
    let count = |last: i16| u16::try_from(last + 1).ok().filter(|n| *n > 0);
    Some((count(last.width)?, count(last.height)?))
}

/// Passes every key on until dropped, also those that would stop this command.
pub struct Raw([(ConsoleMode, u32); 2]);

impl Raw {
    /// Nothing where there is no console.
    pub fn enter() -> io::Result<Option<Self>> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Ok(None);
        }
        let known = |handle| {
            let mode = ConsoleMode::from(handle);
            mode.mode().map(|before| (mode, before))
        };
        let raw = Self([
            known(Handle::input_handle()?)?,
            known(Handle::output_handle()?)?,
        ]);
        for ((mode, _), new) in raw.0.iter().zip([KEYS, SHOWN]) {
            mode.set_mode(new)?;
        }
        Ok(Some(raw))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = io::stdout().write_all(RESTORE.as_bytes());
        let _ = io::stdout().flush();
        for (mode, before) in &self.0 {
            let _ = mode.set_mode(*before);
        }
    }
}

/// Ctrl-Z alone reads as an end of input from a console, which has none.
pub fn read(keys: &mut [u8], interactive: bool) -> Option<usize> {
    let n = io::stdin().read(keys).ok()?;
    if n > 0 || !interactive {
        return Some(n);
    }
    keys[0] = 0x1a;
    Some(1)
}

/// Says when the console may have another size. Windows tells that only to who reads its events,
/// and the keys would be among them.
pub struct Changed(Option<(u16, u16)>);

impl Changed {
    pub fn new() -> io::Result<Self> {
        Ok(Self(size()))
    }

    pub async fn wait(&mut self) -> Option<()> {
        while size() == self.0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        self.0 = size();
        Some(())
    }
}

/// A console takes nothing but whole characters.
pub struct Out {
    interactive: bool,
    part: Vec<u8>,
}

impl Out {
    pub fn new(interactive: bool) -> Self {
        let part = Vec::new();
        Self { interactive, part }
    }

    pub fn show(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut out = io::stdout().lock();
        match self.interactive {
            true => out.write_all(self.whole(bytes).as_bytes())?,
            false => out.write_all(bytes)?,
        }
        out.flush()
    }

    /// What can be shown now. The start of a character waits for the rest.
    fn whole(&mut self, bytes: &[u8]) -> String {
        self.part.extend(bytes);
        let mut text = String::new();
        let mut part = Vec::new();
        let mut chunks = self.part.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            text.push_str(chunk.valid());
            match std::str::from_utf8(chunk.invalid()) {
                Err(e) if e.error_len().is_none() && chunks.peek().is_none() => {
                    part = chunk.invalid().to_vec();
                }
                Err(_) => text.push(char::REPLACEMENT_CHARACTER),
                Ok(_) => {}
            }
        }
        self.part = part;
        text
    }
}

#[test]
fn a_console_gets_whole_characters_whatever_a_terminal_says() {
    let mut out = Out::new(true);
    let euro = "\u{20ac}".as_bytes();
    let said = [&b"a"[..], &euro[..1], &euro[1..], b"\xff", &euro[..2], b"b"];
    let shown: Vec<_> = said.iter().map(|bytes| out.whole(bytes)).collect();
    assert_eq!(shown, ["a", "", "\u{20ac}", "\u{fffd}", "", "\u{fffd}b"]);
}
