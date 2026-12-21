use thiserror::Error;

#[derive(Debug, Error)]
#[error("a device label must contain visible text")]
pub struct EmptyLabel;

/// Return a single-line device label that fits in 64 UTF-8 bytes.
pub fn sanitize_device_label(input: &str) -> Result<String, EmptyLabel> {
    let mut label = String::new();
    let mut space = false;
    for c in input.chars() {
        if c.is_control()
            || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        {
            continue;
        }
        if c.is_whitespace() {
            space = !label.is_empty();
            continue;
        }
        if label.len() + usize::from(space) + c.len_utf8() > 64 {
            break;
        }
        if space {
            label.push(' ');
            space = false;
        }
        label.push(c);
    }
    if label.is_empty() {
        Err(EmptyLabel)
    } else {
        Ok(label)
    }
}

/// SHA-256 of the RFC 8785 representation, encoded as lowercase hexadecimal.
pub fn canonical_content_sha256(value: &serde_json::Value) -> Result<String, serde_json::Error> {
    use sha2::{Digest, Sha256};
    let canonical = serde_jcs::to_vec(value)?;
    Ok(format!("{:x}", Sha256::digest(canonical)))
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct DiaryDate(time::Date);

#[derive(Debug, Error)]
#[error("expected a calendar date in YYYY-MM-DD format")]
pub struct InvalidDate;

impl std::str::FromStr for DiaryDate {
    type Err = InvalidDate;
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let bytes = input.as_bytes();
        if bytes.len() != 10
            || bytes.iter().enumerate().any(|(i, b)| match i {
                4 | 7 => *b != b'-',
                _ => !b.is_ascii_digit(),
            })
        {
            return Err(InvalidDate);
        }
        let year = input[..4].parse().map_err(|_| InvalidDate)?;
        let month: u8 = input[5..7].parse().map_err(|_| InvalidDate)?;
        let day = input[8..].parse().map_err(|_| InvalidDate)?;
        time::Date::from_calendar_date(year, month.try_into().map_err(|_| InvalidDate)?, day)
            .map(Self)
            .map_err(|_| InvalidDate)
    }
}

impl std::fmt::Display for DiaryDate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}",
            self.0.year(),
            self.0.month() as u8,
            self.0.day()
        )
    }
}

impl TryFrom<String> for DiaryDate {
    type Error = InvalidDate;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<DiaryDate> for String {
    fn from(date: DiaryDate) -> Self {
        date.to_string()
    }
}
