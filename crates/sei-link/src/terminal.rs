//! What a terminal says and is told, as raw bytes: `mark | surface(16) | flag(1) | bytes`.
use sei_types::id::WorkspaceSurfaceId;

/// The first byte of such a frame. A frame of JSON never starts with it.
pub const MARK: u8 = 2;
const HEADER: usize = 1 + 16 + 1;

/// The largest terminal there is; its screen is held in memory.
const MOST: (u16, u16) = (1000, 500);

#[derive(Debug, PartialEq, Eq)]
pub enum Said<'a> {
    /// Keys, or output.
    Data(&'a [u8]),
    /// Columns and rows.
    Resize(u16, u16),
    /// Some output was left out. This draws what the terminal shows now, from nothing.
    Redraw(&'a [u8]),
    /// Whoever used it is done. The answer comes once all that was typed before has arrived.
    Leave,
}

impl Said<'_> {
    pub fn frame(&self, surface: WorkspaceSurfaceId) -> Vec<u8> {
        let size;
        let (flag, bytes) = match self {
            Self::Data(bytes) => (0, *bytes),
            Self::Resize(cols, rows) => {
                let ([a, b], [c, d]) = (cols.to_be_bytes(), rows.to_be_bytes());
                size = [a, b, c, d];
                (1, &size[..])
            }
            Self::Redraw(bytes) => (2, *bytes),
            Self::Leave => (3, &[][..]),
        };
        let mut frame = Vec::with_capacity(HEADER + bytes.len());
        frame.push(MARK);
        frame.extend(surface.to_bytes());
        frame.push(flag);
        frame.extend(bytes);
        frame
    }
}

/// The nearest size a terminal can have.
pub fn fit(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, MOST.0), rows.clamp(1, MOST.1))
}

/// What a frame says about `surface`. Nothing if it is about another one, or not such a frame.
pub fn parse(surface: WorkspaceSurfaceId, frame: &[u8]) -> Option<Said<'_>> {
    let (header, bytes) = frame.split_first_chunk::<HEADER>()?;
    if header[0] != MARK || header[1..17] != surface.to_bytes() {
        return None;
    }
    match (header[17], bytes) {
        (0, bytes) => Some(Said::Data(bytes)),
        (1, [a, b, c, d]) => {
            let (cols, rows) = (u16::from_be_bytes([*a, *b]), u16::from_be_bytes([*c, *d]));
            let (cols, rows) = fit(cols, rows);
            Some(Said::Resize(cols, rows))
        }
        (2, bytes) => Some(Said::Redraw(bytes)),
        (3, []) => Some(Said::Leave),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_reaches_only_the_terminal_it_names() {
        let id = |last| {
            format!("srf_01KD0000000000000000000{last}")
                .parse()
                .unwrap()
        };
        let (one, other): (WorkspaceSurfaceId, WorkspaceSurfaceId) = (id("001"), id("002"));
        for said in [
            Said::Data(b"\x00\xff{"),
            Said::Resize(80, 24),
            Said::Redraw(b""),
            Said::Leave,
        ] {
            let frame = said.frame(one);
            assert_eq!(parse(one, &frame), Some(said));
            assert_eq!(parse(other, &frame), None);
        }
        let huge = Said::Resize(u16::MAX, 0).frame(one);
        assert_eq!(parse(one, &huge), Some(Said::Resize(1000, 1)));
        let mut unknown = Said::Data(b"x").frame(one);
        unknown[17] = 9;
        assert_eq!(parse(one, &unknown), None);
        assert_eq!(parse(one, &unknown[..5]), None);
    }
}
