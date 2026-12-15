use std::{borrow::Cow, collections::HashSet, sync::Arc};

use jiff::{civil, tz::Offset, Timestamp};

#[cfg(feature = "python")]
use pyo3::{
    prelude::*,
    types::{PyDateTime, PyTzInfo},
};

use quick_xml::{
    escape::resolve_predefined_entity,
    events::{BytesRef, BytesStart},
};
use serde::{Deserialize, Deserializer};

/// Deduplicates the heavily repeated attribute values within a single record.
///
/// Values such as a field's `type`, `dataType` and `errorCode` take only a handful of distinct
/// values across hundreds of thousands of elements, so handing out a shared `Arc<str>` replaces
/// one allocation per occurrence with one per distinct value. One interner is used per parsed
/// record so that no synchronisation is needed between threads.
#[derive(Default)]
pub(crate) struct Interner {
    seen: HashSet<Arc<str>>,
}

impl Interner {
    pub(crate) fn intern(&mut self, value: &str) -> Arc<str> {
        let value = unescape_attribute(value);

        if let Some(existing) = self.seen.get(value.as_ref()) {
            return existing.clone();
        }

        let shared: Arc<str> = Arc::from(value.as_ref());
        self.seen.insert(shared.clone());

        shared
    }

    pub(crate) fn intern_optional(&mut self, value: &str) -> Option<Arc<str>> {
        if value.is_empty() {
            None
        } else {
            Some(self.intern(value))
        }
    }
}

/// Resolve entity references in an attribute value.
///
/// quick-xml exposes attribute values with their references intact, so they have to be resolved
/// before the value is stored. A value with no `&` is returned borrowed, so the overwhelmingly
/// common case does not allocate. A value quick-xml cannot unescape is kept verbatim rather than
/// rejected, matching how unresolvable references are handled in text content.
pub(crate) fn unescape_attribute(value: &str) -> Cow<'_, str> {
    if !value.contains('&') {
        return Cow::Borrowed(value);
    }

    quick_xml::escape::unescape(value).unwrap_or(Cow::Borrowed(value))
}

/// Convert an attribute into an owned `String`, resolving any entity references.
pub(crate) fn attribute_string(value: &str) -> String {
    unescape_attribute(value).into_owned()
}

pub(crate) fn decode_error(e: impl std::fmt::Display) -> crate::errors::Error {
    crate::errors::Error::ParsingError(format!("Text decoding error: {}", e))
}

/// Append the resolved form of a `&...;` reference to the text being accumulated.
///
/// quick-xml reports references as their own events, so text content has to be reassembled from
/// the surrounding [`Event::Text`](quick_xml::events::Event::Text) events and these. A reference
/// that cannot be resolved is kept verbatim rather than dropped, so no input is silently lost.
///
/// # Errors
///
/// [`Error::ParsingError`](crate::errors::Error::ParsingError) if a character reference such as
/// `&#xZZ;` does not name a valid character.
///
/// # Example
///
/// ```
/// use prelude_xml_parser::push_general_ref;
/// use quick_xml::events::BytesRef;
///
/// let mut text = String::from("a ");
/// push_general_ref(&mut text, &BytesRef::new("amp")).unwrap();
/// push_general_ref(&mut text, &BytesRef::new("#x3C")).unwrap();
/// push_general_ref(&mut text, &BytesRef::new("custom")).unwrap();
///
/// assert_eq!(text, "a &<&custom;");
/// assert!(push_general_ref(&mut text, &BytesRef::new("#xZZ")).is_err());
/// ```
pub fn push_general_ref(
    text: &mut String,
    reference: &BytesRef<'_>,
) -> Result<(), crate::errors::Error> {
    if let Some(character) = reference.resolve_char_ref().map_err(decode_error)? {
        text.push(character);
        return Ok(());
    }

    let name = reference.xml10_content();

    match resolve_predefined_entity(&name) {
        Some(resolved) => text.push_str(resolved),
        None => {
            text.push('&');
            text.push_str(&name);
            text.push(';');
        }
    }

    Ok(())
}

/// Take the accumulated text, trimmed, leaving the buffer empty for the next element.
///
/// Trimming happens once over the fully reassembled text rather than per fragment, so whitespace
/// that sits next to a reference survives.
pub(crate) fn take_trimmed(text: &mut String) -> String {
    if text.trim().len() == text.len() {
        return std::mem::take(text);
    }

    let trimmed = text.trim().to_string();
    text.clear();

    trimmed
}

/// Walk an element's attributes once, handing each raw key and its borrowed value to `visit`.
///
/// Matching on the raw key bytes lets callers pull out the attributes they care about without
/// building an intermediate map, which matters because this runs for every element in the file.
pub(crate) fn visit_attributes<'a>(
    e: &'a BytesStart<'a>,
    mut visit: impl FnMut(&'a str, &'a str),
) -> Result<(), crate::errors::Error> {
    for attr in e.attributes() {
        let attr = attr
            .map_err(|e| crate::errors::Error::ParsingError(format!("Attribute error: {}", e)))?;

        let Cow::Borrowed(value) = attr.value else {
            return Err(crate::errors::Error::ParsingError(
                "Attribute value was not borrowed from the source".to_string(),
            ));
        };

        visit(attr.key.into_inner(), value);
    }

    Ok(())
}

/// Parse an attribute that carries a datetime, treating an empty string as absent but reporting an
/// unparsable value as an error.
pub(crate) fn checked_datetime(s: &str) -> Result<Option<Timestamp>, crate::errors::Error> {
    if s.is_empty() {
        Ok(None)
    } else {
        parse_datetime(s).map(Some)
    }
}

/// Take an attribute that must be present, reporting its absence as an error.
pub(crate) fn required_attribute(
    value: Option<&str>,
    name: &str,
) -> Result<String, crate::errors::Error> {
    match value {
        Some(value) => Ok(attribute_string(value)),
        None => Err(crate::errors::Error::ParsingError(format!(
            "Missing {}",
            name
        ))),
    }
}

/// Convert an attribute into an owned `String`, treating an empty string as absent.
pub(crate) fn optional_string(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(attribute_string(s))
    }
}

fn two_digits(tens: u8, ones: u8) -> Option<u32> {
    if !tens.is_ascii_digit() || !ones.is_ascii_digit() {
        return None;
    }

    Some(u32::from(tens - b'0') * 10 + u32::from(ones - b'0'))
}

/// Fast path for the only datetime shape Prelude emits: `YYYY-MM-DD HH:MM:SS ±HHMM`.
///
/// Returns `None` when the input does not match that exact shape so the caller can fall back to
/// the general jiff parsers.
fn parse_prelude_datetime(s: &str) -> Option<Timestamp> {
    let Ok(b) = <&[u8; 25]>::try_from(s.as_bytes()) else {
        return None;
    };

    if b[4] != b'-' || b[7] != b'-' || b[10] != b' ' || b[13] != b':' || b[16] != b':' {
        return None;
    }

    let offset_sign = match (b[19], b[20]) {
        (b' ', b'+') => 1i32,
        (b' ', b'-') => -1i32,
        _ => return None,
    };

    let year = two_digits(b[0], b[1])? * 100 + two_digits(b[2], b[3])?;
    let month = two_digits(b[5], b[6])?;
    let day = two_digits(b[8], b[9])?;
    let hour = two_digits(b[11], b[12])?;
    let minute = two_digits(b[14], b[15])?;
    let second = two_digits(b[17], b[18])?;
    let offset_hours = two_digits(b[21], b[22])?;
    let offset_minutes = two_digits(b[23], b[24])?;

    let offset_seconds = offset_sign * (offset_hours * 3600 + offset_minutes * 60) as i32;
    let offset = Offset::from_seconds(offset_seconds).ok()?;

    let datetime = civil::DateTime::new(
        year as i16,
        month as i8,
        day as i8,
        hour as i8,
        minute as i8,
        second as i8,
        0,
    )
    .ok()?;

    offset.to_timestamp(datetime).ok()
}

/// Parse a Prelude datetime attribute, trying the common fixed-shape fast path before falling back
/// to the general jiff format parsers.
pub(crate) fn parse_datetime(s: &str) -> Result<Timestamp, crate::errors::Error> {
    if let Some(dt) = parse_prelude_datetime(s) {
        Ok(dt)
    } else if let Ok(dt) = Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", s) {
        Ok(dt)
    } else if let Ok(dt) = Timestamp::strptime("%Y-%m-%dT%H:%M:%S%z", s) {
        Ok(dt)
    } else if let Ok(dt) = s.parse::<Timestamp>() {
        Ok(dt)
    } else if let Ok(dt) = Timestamp::strptime("%d-%b-%Y %H:%M:%S %z", s) {
        Ok(dt)
    } else if let Ok(dt) = Timestamp::strptime("%d-%b-%Y %H:%M %z", s) {
        Ok(dt)
    } else {
        Err(crate::errors::Error::ParsingError(format!(
            "Invalid datetime format: {}",
            s
        )))
    }
}

pub fn deserialize_empty_string_as_none_datetime<'de, D>(
    deserializer: D,
) -> Result<Option<Timestamp>, D::Error>
where
    D: Deserializer<'de>,
{
    let s: Option<String> = Deserialize::deserialize(deserializer)?;
    match s {
        Some(v) => {
            if v.is_empty() {
                Ok(None)
            } else {
                let dt = if v.ends_with('Z') {
                    v.parse::<Timestamp>().map_err(serde::de::Error::custom)?
                } else {
                    Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", &v)
                        .map_err(serde::de::Error::custom)?
                };
                Ok(Some(dt))
            }
        }
        None => Ok(None),
    }
}

pub fn deserialize_empty_string_as_none<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let s = Option::<String>::deserialize(deserializer)?;
    match s {
        Some(v) if v.is_empty() => Ok(None),
        Some(v) => Ok(Some(v)),
        None => Ok(None),
    }
}

pub fn deserialize_empty_string_as_none_arc<'de, D>(
    deserializer: D,
) -> Result<Option<Arc<str>>, D::Error>
where
    D: Deserializer<'de>,
{
    let s = Option::<String>::deserialize(deserializer)?;
    match s {
        Some(v) if v.is_empty() => Ok(None),
        Some(v) => Ok(Some(Arc::from(v.as_str()))),
        None => Ok(None),
    }
}

#[cfg(feature = "python")]
pub fn to_py_datetime<'py>(
    py: Python<'py>,
    date_time: &Timestamp,
) -> PyResult<Bound<'py, PyDateTime>> {
    let utc = Offset::UTC.to_datetime(*date_time);

    PyDateTime::new(
        py,
        i32::from(utc.year()),
        utc.month() as u8,
        utc.day() as u8,
        utc.hour() as u8,
        utc.minute() as u8,
        utc.second() as u8,
        (utc.subsec_nanosecond() / 1000) as u32,
        Some(&PyTzInfo::utc(py)?.to_owned()),
    )
}

#[cfg(feature = "python")]
pub fn to_py_datetime_option<'py>(
    py: Python<'py>,
    date_time: &Option<Timestamp>,
) -> PyResult<Option<Bound<'py, PyDateTime>>> {
    date_time
        .as_ref()
        .map(|d| to_py_datetime(py, d))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_amp() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("amp")).expect("reference should resolve");

        assert_eq!(text, "&");
    }

    #[test]
    fn resolves_lt() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("lt")).expect("reference should resolve");

        assert_eq!(text, "<");
    }

    #[test]
    fn resolves_gt() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("gt")).expect("reference should resolve");

        assert_eq!(text, ">");
    }

    #[test]
    fn resolves_quot() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("quot")).expect("reference should resolve");

        assert_eq!(text, "\"");
    }

    #[test]
    fn resolves_apos() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("apos")).expect("reference should resolve");

        assert_eq!(text, "'");
    }

    #[test]
    fn resolves_decimal_character_reference() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("#65")).expect("reference should resolve");

        assert_eq!(text, "A");
    }

    #[test]
    fn resolves_hex_character_reference() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("#x42")).expect("reference should resolve");

        assert_eq!(text, "B");
    }

    #[test]
    fn keeps_unresolvable_reference_verbatim() {
        let mut text = String::new();
        push_general_ref(&mut text, &BytesRef::new("unknown")).expect("reference should resolve");

        assert_eq!(text, "&unknown;");
    }

    #[test]
    fn parses_datetime_formats() {
        let expected: Timestamp = "2023-04-15T16:08:00Z".parse().unwrap();

        for input in [
            "2023-04-15 16:08:00 +0000",
            "2023-04-15 18:08:00 +0200",
            "2023-04-15 12:08:00 -0400",
            "2023-04-15T16:08:00+0000",
            "2023-04-15T16:08:00Z",
            "2023-04-15T18:08:00+02:00",
            "15-Apr-2023 16:08:00 +0000",
            "15-APR-2023 16:08:00 +0000",
            "15-Apr-2023 16:08 +0000",
        ] {
            assert_eq!(parse_datetime(input).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn rejects_invalid_datetime() {
        assert!(parse_datetime("2023-02-30 16:08:00 +0000").is_err());
        assert!(parse_datetime("not a date").is_err());
    }

    #[test]
    fn appends_to_existing_text() {
        let mut text = String::from("Tom ");
        push_general_ref(&mut text, &BytesRef::new("amp")).expect("reference should resolve");

        assert_eq!(text, "Tom &");
    }
}
