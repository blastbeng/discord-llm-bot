//! Pure helpers for utility commands (`/poll`, `/remind`, `/define`).
//!
//! Keeping parsing, validation and cache logic here makes it testable without
//! Discord, SQLite or network access.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MAX_POLL_QUESTION_CHARS: usize = 200;
pub const MAX_POLL_OPTION_CHARS: usize = 100;
pub const MAX_POLL_OPTIONS: usize = 10;
pub const MIN_POLL_OPTIONS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseDurationError {
    Empty,
    InvalidUnit,
    Overflow,
}

/// Parse a compact duration such as `30s`, `10m`, `2h`, `1d` or `1h30m`.
/// Whitespace between components is ignored. A bare number without a unit is
/// rejected so callers can return a clear validation error.
pub fn parse_duration(input: &str) -> Result<u64, ParseDurationError> {
    let mut total: u64 = 0;
    let mut current: u64 = 0;
    let mut has_number = false;
    let mut saw_component = false;

    for ch in input.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if let Some(digit) = ch.to_digit(10) {
            has_number = true;
            current = current
                .checked_mul(10)
                .and_then(|value| value.checked_add(u64::from(digit)))
                .ok_or(ParseDurationError::Overflow)?;
            continue;
        }
        if !has_number {
            return Err(ParseDurationError::InvalidUnit);
        }
        let unit_secs = match ch.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            _ => return Err(ParseDurationError::InvalidUnit),
        };
        let component = current
            .checked_mul(unit_secs)
            .ok_or(ParseDurationError::Overflow)?;
        total = total
            .checked_add(component)
            .ok_or(ParseDurationError::Overflow)?;
        current = 0;
        has_number = false;
        saw_component = true;
    }

    if has_number {
        return Err(ParseDurationError::InvalidUnit);
    }
    if !saw_component {
        return Err(ParseDurationError::Empty);
    }
    Ok(total)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleParseError {
    Invalid,
    Past,
    TooFar,
}

pub const SCHEDULE_MAX_AHEAD_SECS: i64 = 5 * 365 * 24 * 60 * 60;

/// Parse a schedule time into a Unix timestamp. Accepted forms:
/// - relative compact duration (`30m`, `2h`, `1d`, `1h30m`) from `now`;
/// - RFC 3339 (`2026-01-02T15:04:00Z` or with offset);
/// - local date/time `YYYY-MM-DD HH:MM[:SS]` in `offset_minutes` from UTC;
/// - local time `HH:MM` (next occurrence) in `offset_minutes`.
pub fn parse_schedule_time(
    input: &str,
    now: i64,
    offset_minutes: i64,
) -> Result<i64, ScheduleParseError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ScheduleParseError::Invalid);
    }
    if let Ok(secs) = parse_duration(trimmed) {
        if secs == 0 {
            return Err(ScheduleParseError::Past);
        }
        let target = now.saturating_add(secs as i64);
        if target.saturating_sub(now) > SCHEDULE_MAX_AHEAD_SECS {
            return Err(ScheduleParseError::TooFar);
        }
        return Ok(target);
    }
    let timestamp = if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        dt.timestamp()
    } else {
        let offset = chrono::FixedOffset::east_opt((offset_minutes as i32) * 60)
            .ok_or(ScheduleParseError::Invalid)?;
        let naive = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M")
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
            .or_else(|_| chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M"));
        if let Ok(naive) = naive {
            naive
                .and_local_timezone(offset)
                .single()
                .ok_or(ScheduleParseError::Invalid)?
                .timestamp()
        } else if let Ok(time) = chrono::NaiveTime::parse_from_str(trimmed, "%H:%M") {
            let now_local = chrono::DateTime::from_timestamp(now, 0)
                .ok_or(ScheduleParseError::Invalid)?
                .with_timezone(&offset)
                .naive_local();
            let mut date = now_local.date();
            let mut candidate = date.and_time(time);
            if candidate <= now_local {
                date = date.succ_opt().ok_or(ScheduleParseError::Invalid)?;
                candidate = date.and_time(time);
            }
            candidate
                .and_local_timezone(offset)
                .single()
                .ok_or(ScheduleParseError::Invalid)?
                .timestamp()
        } else {
            return Err(ScheduleParseError::Invalid);
        }
    };
    if timestamp <= now {
        return Err(ScheduleParseError::Past);
    }
    if timestamp.saturating_sub(now) > SCHEDULE_MAX_AHEAD_SECS {
        return Err(ScheduleParseError::TooFar);
    }
    Ok(timestamp)
}

/// Compute the next run after `previous_run_at` for a supported recurrence
/// (`daily` or `weekly`), skipping any missed occurrences up to `now`.
/// Returns `None` for one-shot (`none`) or unknown recurrences.
pub fn next_recurrence_run(previous_run_at: i64, recurrence: &str, now: i64) -> Option<i64> {
    let step = match recurrence {
        "daily" => 24 * 60 * 60,
        "weekly" => 7 * 24 * 60 * 60,
        _ => return None,
    };
    let mut next = previous_run_at.saturating_add(step);
    while next <= now {
        next = next.saturating_add(step);
    }
    Some(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollValidationError {
    QuestionEmpty,
    QuestionTooLong,
    TooFewOptions,
    TooManyOptions,
    OptionTooLong,
}

/// Split poll options supplied as a single slash-command string. Users may
/// separate options with `|`, `;` or newlines.
pub fn parse_poll_options(raw: &str) -> Vec<String> {
    raw.split(['|', ';', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Validate poll question/options against Discord embed/button limits.
pub fn validate_poll(
    question: &str,
    raw_options: &str,
) -> Result<Vec<String>, PollValidationError> {
    let question = question.trim();
    if question.is_empty() {
        return Err(PollValidationError::QuestionEmpty);
    }
    if question.chars().count() > MAX_POLL_QUESTION_CHARS {
        return Err(PollValidationError::QuestionTooLong);
    }
    let options = parse_poll_options(raw_options);
    if options.len() < MIN_POLL_OPTIONS {
        return Err(PollValidationError::TooFewOptions);
    }
    if options.len() > MAX_POLL_OPTIONS {
        return Err(PollValidationError::TooManyOptions);
    }
    if options
        .iter()
        .any(|option| option.chars().count() > MAX_POLL_OPTION_CHARS)
    {
        return Err(PollValidationError::OptionTooLong);
    }
    Ok(options)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionEntry {
    pub part_of_speech: String,
    pub definition: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub word: String,
    pub phonetic: Option<String>,
    pub entries: Vec<DefinitionEntry>,
}

/// Extract a compact definition (word, optional phonetic and up to three
/// meanings) from a dictionaryapi.dev JSON response.
pub fn parse_definition_response(json: &Value) -> Option<Definition> {
    let entries = json.as_array()?;
    for entry in entries {
        let Some(word) = entry.get("word").and_then(Value::as_str) else {
            continue;
        };
        let phonetic = entry
            .get("phonetic")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                entry
                    .get("phonetics")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items.iter().find_map(|item| {
                            item.get("text")
                                .and_then(Value::as_str)
                                .filter(|text| !text.trim().is_empty())
                                .map(ToOwned::to_owned)
                        })
                    })
            });

        let mut meanings = Vec::new();
        for meaning in entry
            .get("meanings")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let part_of_speech = meaning
                .get("partOfSpeech")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            for definition in meaning
                .get("definitions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(text) = definition.get("definition").and_then(Value::as_str) {
                    let text = text.trim();
                    if !text.is_empty() {
                        meanings.push(DefinitionEntry {
                            part_of_speech: part_of_speech.clone(),
                            definition: text.to_string(),
                        });
                    }
                }
                if meanings.len() >= 3 {
                    break;
                }
            }
            if meanings.len() >= 3 {
                break;
            }
        }
        if !meanings.is_empty() {
            return Some(Definition {
                word: word.trim().to_string(),
                phonetic,
                entries: meanings,
            });
        }
    }
    None
}

/// Validate a dictionary term: non-empty, at most 64 characters and made of
/// letters/spaces/apostrophes/hyphens only (prevents path/query injection).
pub fn validate_define_term(term: &str) -> Result<String, ()> {
    let trimmed = term.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(());
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_alphabetic() || ch == ' ' || ch == '\'' || ch == '-')
    {
        return Err(());
    }
    Ok(trimmed.to_string())
}

/// Small bounded TTL cache for dictionary lookups.
pub struct DefinitionCache {
    entries: Mutex<HashMap<String, (Definition, Instant)>>,
    ttl: Duration,
    max_entries: usize,
}

impl DefinitionCache {
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    pub fn get(&self, term: &str) -> Option<Definition> {
        let key = term.to_lowercase();
        let mut guard = self.entries.lock().unwrap();
        let (definition, inserted_at) = guard.get(&key)?.clone();
        if inserted_at.elapsed() >= self.ttl {
            guard.remove(&key);
            return None;
        }
        Some(definition)
    }

    pub fn insert(&self, term: &str, definition: Definition) {
        let key = term.to_lowercase();
        let mut guard = self.entries.lock().unwrap();
        if guard.len() >= self.max_entries && !guard.contains_key(&key) {
            guard.retain(|_, (_, inserted_at)| inserted_at.elapsed() < self.ttl);
        }
        if guard.len() >= self.max_entries && !guard.contains_key(&key) {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, (_, inserted_at))| *inserted_at)
                .map(|(key, _)| key.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(key, (definition, Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compact_and_compound_durations() {
        assert_eq!(parse_duration("30s"), Ok(30));
        assert_eq!(parse_duration("10m"), Ok(600));
        assert_eq!(parse_duration("2H"), Ok(7_200));
        assert_eq!(parse_duration("1d"), Ok(86_400));
        assert_eq!(parse_duration("1h 30m"), Ok(5_400));
        assert_eq!(parse_duration("1d2h3m4s"), Ok(93_784));
    }

    #[test]
    fn rejects_invalid_durations() {
        assert_eq!(parse_duration(""), Err(ParseDurationError::Empty));
        assert_eq!(parse_duration("   "), Err(ParseDurationError::Empty));
        assert_eq!(parse_duration("10"), Err(ParseDurationError::InvalidUnit));
        assert_eq!(parse_duration("abc"), Err(ParseDurationError::InvalidUnit));
        assert_eq!(parse_duration("10x"), Err(ParseDurationError::InvalidUnit));
        assert_eq!(
            parse_duration("999999999999999999999999999d"),
            Err(ParseDurationError::Overflow)
        );
    }

    #[test]
    fn parses_schedule_times_and_recurrences() {
        let now = 1_700_000_000i64;
        assert_eq!(parse_schedule_time("30m", now, 60), Ok(now + 1800));
        assert_eq!(
            parse_schedule_time("0s", now, 60),
            Err(ScheduleParseError::Past)
        );
        assert_eq!(
            parse_schedule_time("nonsense", now, 60),
            Err(ScheduleParseError::Invalid)
        );
        // RFC3339 is absolute regardless of the configured offset.
        let rfc = "2026-01-02T15:04:00Z";
        let expected = chrono::DateTime::parse_from_rfc3339(rfc)
            .unwrap()
            .timestamp();
        assert_eq!(parse_schedule_time(rfc, now, 60), Ok(expected));
        // Local date/time uses the UTC+60 offset.
        assert_eq!(
            parse_schedule_time("2026-01-02 15:04", now, 60),
            Ok(expected - 3600)
        );
        // Past absolute timestamps are rejected.
        assert_eq!(
            parse_schedule_time("2020-01-01 00:00", now, 0),
            Err(ScheduleParseError::Past)
        );
        assert_eq!(next_recurrence_run(1000, "daily", 1000), Some(1000 + 86400));
        assert_eq!(
            next_recurrence_run(1000, "weekly", 1000 + 20 * 86400),
            Some(1000 + 21 * 86400)
        );
        assert_eq!(next_recurrence_run(1000, "none", 1000), None);
    }

    #[test]
    fn validates_polls_and_splits_options() {
        let options = validate_poll("Best language?", "Rust | Python\nGo;C").unwrap();
        assert_eq!(options, vec!["Rust", "Python", "Go", "C"]);
        assert_eq!(
            validate_poll("", "a|b"),
            Err(PollValidationError::QuestionEmpty)
        );
        assert_eq!(
            validate_poll("Q", "only-one"),
            Err(PollValidationError::TooFewOptions)
        );
        let too_many = (0..=MAX_POLL_OPTIONS)
            .map(|index| format!("opt{index}"))
            .collect::<Vec<_>>()
            .join("|");
        assert_eq!(
            validate_poll("Q", &too_many),
            Err(PollValidationError::TooManyOptions)
        );
        let long_option = "x".repeat(MAX_POLL_OPTION_CHARS + 1);
        assert_eq!(
            validate_poll("Q", &format!("ok|{long_option}")),
            Err(PollValidationError::OptionTooLong)
        );
        assert_eq!(
            validate_poll(&"q".repeat(MAX_POLL_QUESTION_CHARS + 1), "a|b"),
            Err(PollValidationError::QuestionTooLong)
        );
        assert_eq!(
            parse_poll_options("| ; \n"),
            Vec::<String>::new(),
            "blank segments are ignored"
        );
    }

    #[test]
    fn parses_dictionary_api_payload_and_rejects_invalid() {
        let payload = serde_json::json!([
            {
                "word": "rust",
                "phonetic": "/rʌst/",
                "meanings": [
                    {
                        "partOfSpeech": "noun",
                        "definitions": [
                            {"definition": "A reddish-brown coating."},
                            {"definition": "A fungal plant disease."}
                        ]
                    },
                    {
                        "partOfSpeech": "verb",
                        "definitions": [
                            {"definition": "To oxidize."},
                            {"definition": "Ignored fourth meaning."}
                        ]
                    }
                ]
            }
        ]);
        let parsed = parse_definition_response(&payload).unwrap();
        assert_eq!(parsed.word, "rust");
        assert_eq!(parsed.phonetic.as_deref(), Some("/rʌst/"));
        assert_eq!(parsed.entries.len(), 3);
        assert_eq!(parsed.entries[0].part_of_speech, "noun");
        assert_eq!(parsed.entries[2].definition, "To oxidize.");
        assert!(parse_definition_response(&serde_json::json!({"title": "No"})).is_none());
        assert!(parse_definition_response(&serde_json::json!([])).is_none());
    }

    #[test]
    fn validates_define_terms() {
        assert_eq!(validate_define_term("  hello ").as_deref(), Ok("hello"));
        assert_eq!(
            validate_define_term("well-known").as_deref(),
            Ok("well-known")
        );
        assert!(validate_define_term("").is_err());
        assert!(validate_define_term("two words ok").is_ok());
        assert!(validate_define_term("../etc/passwd").is_err());
        assert!(validate_define_term(&"a".repeat(65)).is_err());
    }

    #[test]
    fn definition_cache_returns_and_evicts() {
        let cache = DefinitionCache::new(Duration::from_secs(60), 2);
        let definition = Definition {
            word: "test".to_string(),
            phonetic: None,
            entries: vec![DefinitionEntry {
                part_of_speech: "noun".to_string(),
                definition: "a trial".to_string(),
            }],
        };
        cache.insert("Test", definition.clone());
        assert_eq!(cache.get("test"), Some(definition.clone()));
        assert!(cache.get("missing").is_none());

        cache.insert("a", definition.clone());
        cache.insert("b", definition);
        // Cache is bounded to two entries and does not grow unbounded.
        assert_eq!(cache.entries.lock().unwrap().len(), 2);
    }
}
