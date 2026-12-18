//! MyInstants soundboard integration.
//!
//! Fetches sound buttons from https://www.myinstants.com/ (via its search
//! page HTML), exposing a paginated, searchable soundboard in Discord. The
//! selected audio is downloaded, optionally run through an ffmpeg effect, and
//! played in the user's voice channel — similar to how `/speak` works, but
//! using the memes/sounds hosted on MyInstants instead of TTS.

use regex::Regex;

/// A single sound result: either a remote MyInstants URL or a local upload.
#[derive(Clone, Debug)]
pub struct SoundItem {
    pub title: String,
    /// Remote HTTP URL or local file path.
    pub url: String,
    /// Stable key used to persist favorites (`local:<id>` or `remote:<url>`).
    pub key: String,
    /// Local upload row id when this is a guild-local sound.
    pub local_id: Option<i64>,
    /// Whether the current user marked this sound as favorite.
    pub favorite: bool,
}

/// A soundboard session: the search results plus pagination/effect state.
/// Stored in `Data` so component-button interactions can resolve it.
#[derive(Clone, Debug)]
pub struct SoundboardSession {
    pub query: String,
    pub items: Vec<SoundItem>,
    pub page: usize,
    pub effect: String,
    pub guild_id: u64,
    /// Discord user who created this ephemeral soundboard session.
    pub user_id: u64,
    /// When the session was created, used to expire stale sessions so they
    /// don't accumulate in memory if the user never interacts again.
    pub created_at: std::time::Instant,
}

/// How long a soundboard session may live before it is considered stale and
/// eligible for eviction (in case the user never interacts with the buttons).
pub const SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Maximum number of sessions kept in memory at once.
pub const MAX_SESSIONS: usize = 25;

/// Results shown per page in the Discord embed.
pub const PAGE_SIZE: usize = 5;

const BASE_URL: &str = "https://www.myinstants.com";

/// Search MyInstants for sounds matching `query`.
///
/// Fetches the search results page and parses each sound button (title + mp3
/// URL). Returns them in page order. On any network/parse failure returns an
/// error string for the user.
pub async fn search(query: &str) -> Result<Vec<SoundItem>, String> {
    let encoded = urlencoding::encode(query);
    let url = format!("{}/en/search/?name={}", BASE_URL, encoded);

    let client = crate::http::client_with_timeout(15);

    let html = client
        .get(&url)
        .header("User-Agent", "Mozilla/5.0 (discord-llm-bot soundboard)")
        .send()
        .await
        .map_err(|e| format!("Failed to reach MyInstants: {}", e))?
        .text()
        .await
        .map_err(|e| format!("Failed to read MyInstants response: {}", e))?;

    // Each sound appears as a <div class="instant"> block containing a
    // play('/media/sounds/xxx.mp3', ...) button and an instant-link title.
    let mp3_re = Regex::new(r#"onclick="play\('([^']+)'"#).unwrap();
    let title_re = Regex::new(r#"class="instant-link[^"]*">([^<]+)</a>"#).unwrap();

    let urls: Vec<String> = mp3_re
        .captures_iter(&html)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect();
    let titles: Vec<String> = title_re
        .captures_iter(&html)
        .filter_map(|c| {
            c.get(1)
                .map(|m| decode_entities(m.as_str()).trim().to_string())
        })
        .collect();

    // The two lists should be 1:1 per sound block; guard against a mismatch
    // (e.g. partial parse) by truncating to the shorter.
    let mut items = Vec::new();
    for (url, title) in urls.into_iter().zip(titles) {
        if title.is_empty() {
            continue;
        }
        let full_url = if url.starts_with("http") {
            url
        } else {
            format!("{}{}", BASE_URL, url)
        };
        let key = format!("remote:{}", full_url);
        items.push(SoundItem {
            title,
            url: full_url,
            key,
            local_id: None,
            favorite: false,
        });
    }

    if items.is_empty() {
        return Err("No sounds found for that search on MyInstants.".to_string());
    }
    Ok(items)
}

/// Build a local soundboard item for a stored upload.
pub fn local_item(id: i64, name: String, file_path: String) -> SoundItem {
    SoundItem {
        title: name,
        url: file_path,
        key: format!("local:{}", id),
        local_id: Some(id),
        favorite: false,
    }
}

/// Mark favorites and move them to the top, preserving the relative order of
/// both favorite and non-favorite results.
pub fn apply_favorites(items: &mut [SoundItem], favorites: &[String]) {
    for item in items.iter_mut() {
        item.favorite = favorites.iter().any(|key| key == &item.key);
    }
    items.sort_by_key(|item| !item.favorite);
}

/// Detect a supported audio container from its magic bytes.
pub fn detect_audio_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes.starts_with(b"fLaC") {
        Some("flac")
    } else if bytes.starts_with(b"OggS") {
        Some("ogg")
    } else if bytes.starts_with(b"RIFF") {
        Some("wav")
    } else if bytes.starts_with(b"ID3") || (bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0) {
        Some("mp3")
    } else {
        None
    }
}

/// Validate/normalize a soundboard upload name (1-60 visible characters).
pub fn sanitize_upload_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 60 {
        return None;
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Whether a soundboard session is past its TTL.
pub fn session_expired(session: &SoundboardSession, now: std::time::Instant) -> bool {
    now.duration_since(session.created_at) >= SESSION_TTL
}

/// Clamp the requested page and return `(page, start, end, total_pages)` for
/// rendering a soundboard view.
pub fn page_bounds(total: usize, page: usize) -> (usize, usize, usize, usize) {
    let total_pages = total.div_ceil(PAGE_SIZE).max(1);
    let page = page.min(total_pages - 1);
    let start = page * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(total);
    (page, start, end, total_pages)
}

/// Decode the most common HTML entities (named and numeric) found in
/// MyInstants titles.
fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        if let Some(end) = after.find(';') {
            let entity = &after[1..end];
            let decoded = match entity {
                "amp" => Some("&".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" => Some("'".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "nbsp" => Some(" ".to_string()),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string())
                }
                _ if entity.starts_with('#') => entity[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string()),
                _ => None,
            };
            if let Some(decoded) = decoded {
                out.push_str(&decoded);
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_named_and_numeric_entities() {
        assert_eq!(
            decode_entities("Rock &amp; Roll &#39;n&#x27; &#8212; &#x1F600;"),
            "Rock & Roll 'n' — 😀"
        );
        assert_eq!(decode_entities("A &unknown; B"), "A &unknown; B");
    }

    #[test]
    fn page_bounds_clamp_to_available_pages() {
        assert_eq!(page_bounds(0, 5), (0, 0, 0, 1));
        assert_eq!(page_bounds(12, 0), (0, 0, 5, 3));
        assert_eq!(page_bounds(12, 2), (2, 10, 12, 3));
        assert_eq!(page_bounds(12, 99), (2, 10, 12, 3));
    }

    #[test]
    fn favorites_are_sorted_first() {
        let mut items = vec![
            SoundItem {
                title: "a".to_string(),
                url: "u1".to_string(),
                key: "remote:u1".to_string(),
                local_id: None,
                favorite: false,
            },
            SoundItem {
                title: "b".to_string(),
                url: "u2".to_string(),
                key: "local:2".to_string(),
                local_id: Some(2),
                favorite: false,
            },
        ];
        apply_favorites(&mut items, &["local:2".to_string()]);
        assert_eq!(items[0].title, "b");
        assert!(items[0].favorite);
        assert!(!items[1].favorite);
    }

    #[test]
    fn detects_audio_magic_and_validates_upload_names() {
        assert_eq!(detect_audio_extension(b"ID3\x04--"), Some("mp3"));
        assert_eq!(detect_audio_extension(b"OggSxxxx"), Some("ogg"));
        assert_eq!(detect_audio_extension(b"RIFFxxxx"), Some("wav"));
        assert_eq!(detect_audio_extension(b"fLaCxxxx"), Some("flac"));
        assert_eq!(detect_audio_extension(b"<html>"), None);
        assert_eq!(sanitize_upload_name("  Hello  ").as_deref(), Some("Hello"));
        assert!(sanitize_upload_name("   ").is_none());
        assert!(sanitize_upload_name(&"x".repeat(61)).is_none());
    }

    #[test]
    fn expired_sessions_are_detected() {
        let started = std::time::Instant::now();
        let session = SoundboardSession {
            query: "q".to_string(),
            items: Vec::new(),
            page: 0,
            effect: "none".to_string(),
            guild_id: 1,
            user_id: 2,
            created_at: started,
        };
        assert!(!session_expired(
            &session,
            started + std::time::Duration::from_secs(60)
        ));
        assert!(session_expired(&session, started + SESSION_TTL));
    }
}
