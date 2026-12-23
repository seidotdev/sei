//! What Feishu and Lark put into their WebSocket: one message of Protocol Buffers, the only one that
//! Sei ever reads or writes.

/// Longest that is read, and most headers of one.
const LONGEST: usize = 16 * 1024 * 1024;
const HEADERS: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Frame {
    pub sequence: u64,
    pub log: u64,
    pub service: u64,
    /// 0 is about the connection, and 1 something that happened.
    pub method: u64,
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
    pub log_new: String,
}

impl Frame {
    pub fn header(&self, name: &str) -> &str {
        let found = self.headers.iter().find(|(key, _)| key == name);
        found.map_or("", |(_, value)| value)
    }

    pub fn write(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let numbers = [self.sequence, self.log, self.service, self.method];
        for (field, n) in (1..).zip(numbers) {
            number(&mut out, field << 3);
            number(&mut out, n);
        }
        for (key, value) in &self.headers {
            let mut header = Vec::new();
            bytes(&mut header, 1, key.as_bytes());
            bytes(&mut header, 2, value.as_bytes());
            bytes(&mut out, 5, &header);
        }
        if !self.payload.is_empty() {
            bytes(&mut out, 8, &self.payload);
        }
        if !self.log_new.is_empty() {
            bytes(&mut out, 9, self.log_new.as_bytes());
        }
        out
    }

    /// `None` if it is no such message.
    pub fn read(mut from: &[u8]) -> Option<Self> {
        let mut frame = Self::default();
        if from.len() > LONGEST {
            return None;
        }
        while !from.is_empty() {
            match next(&mut from)? {
                (1, Part::Number(n)) => frame.sequence = n,
                (2, Part::Number(n)) => frame.log = n,
                (3, Part::Number(n)) => frame.service = n,
                (4, Part::Number(n)) => frame.method = n,
                (5, Part::Bytes(mut header)) => {
                    let (mut key, mut value) = Default::default();
                    while !header.is_empty() {
                        match next(&mut header)? {
                            (1, Part::Bytes(text)) => key = String::from_utf8(text.into()).ok()?,
                            (2, Part::Bytes(text)) => {
                                value = String::from_utf8(text.into()).ok()?
                            }
                            _ => {}
                        }
                    }
                    if frame.headers.len() == HEADERS {
                        return None;
                    }
                    frame.headers.push((key, value));
                }
                (8, Part::Bytes(payload)) => frame.payload = payload.into(),
                (9, Part::Bytes(text)) => frame.log_new = String::from_utf8(text.into()).ok()?,
                (1..=5 | 8 | 9, _) => return None,
                _ => {}
            }
        }
        Some(frame)
    }
}

fn number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn bytes(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    number(out, field << 3 | 2);
    number(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

enum Part<'a> {
    Number(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn next<'a>(from: &mut &'a [u8]) -> Option<(u64, Part<'a>)> {
    let tag = varint(from)?;
    let part = match tag & 7 {
        0 => Part::Number(varint(from)?),
        1 => from.split_off(..8).map(|_| Part::Fixed)?,
        2 => {
            let long = usize::try_from(varint(from)?).ok()?;
            Part::Bytes(from.split_off(..long)?)
        }
        5 => from.split_off(..4).map(|_| Part::Fixed)?,
        _ => return None,
    };
    (tag >> 3 != 0).then_some((tag >> 3, part))
}

fn varint(from: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for place in 0..10 {
        let byte = *from.split_off_first()?;
        // The tenth has room for one bit only.
        if place == 9 && byte > 1 {
            return None;
        }
        n |= u64::from(byte & 0x7f) << (place * 7);
        if byte < 0x80 {
            return Some(n);
        }
    }
    None
}

#[cfg(test)]
#[test]
fn a_frame_is_read_as_it_was_written_and_nothing_else_is_one() {
    let frame = Frame {
        sequence: u64::MAX,
        log: 1 << 63,
        service: 449_087,
        method: 1,
        headers: vec![("type".into(), "event".into()), ("sum".into(), "1".into())],
        payload: b"{}".into(),
        log_new: "log-1".into(),
    };
    let mut written = frame.write();
    assert_eq!(Frame::read(&written), Some(frame));
    // What is not known is passed over: a number, 8 bytes, 2 bytes with their length, and 4.
    written.extend([15 << 3, 1, 0x81, 1, 1, 2, 3, 4, 5, 6, 7, 8]);
    written.extend([0x8a, 1, 2, 0xaa, 0xbb, 0x95, 1, 1, 2, 3, 4]);
    let read = Frame::read(&written).unwrap();
    assert_eq!((read.service, read.header("type")), (449_087, "event"));

    let endless = [&[8][..], &[0x81; 10], &[1]].concat();
    let too_large = [&[8][..], &[0x80; 9], &[2]].concat();
    for wrong in [
        &[8, 0x80][..],
        &endless,
        &too_large,
        &[0x42, 0x20, 1, 2],
        &[12 << 3 | 1, 1, 2, 3],
        &[15 << 3 | 3],
        &[0, 1],
        &[1 << 3 | 2, 1, 0x41],
        &[0x2a, 4, 0x0a, 2, 0xff, 0xfe],
        &frame_with(HEADERS + 1),
    ] {
        assert_eq!(Frame::read(wrong), None, "{wrong:?}");
    }
    assert!(Frame::read(&frame_with(HEADERS)).is_some());
}

#[cfg(test)]
fn frame_with(headers: usize) -> Vec<u8> {
    let headers = vec![Default::default(); headers];
    Frame {
        headers,
        ..Frame::default()
    }
    .write()
}
