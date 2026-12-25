mod audio_effects;
mod auto_join;
mod database;
mod error;
mod generator;
mod http;
mod lang;
mod llm;
mod llm_chain;
mod metrics;
mod soundboard;
mod tts;
mod utility;

mod voice_capture;
mod voice_eavesdrop;
mod voice_health;
mod voice_mute;
mod voice_timeout;
use error::{BotError, ErrorTracker};
use image::GenericImageView;
use poise::serenity_prelude as serenity;
use poise::serenity_prelude::Mentionable;
use rand::seq::SliceRandom;
use songbird::SerenityInit;
use std::env;
use sysinfo::System;

/// Records the moment the bot process started, used to report uptime in
/// /stats. Initialized once at startup so it reflects real boot time rather
/// than the first time /stats happens to be called.
static BOOT_TIME: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Cached system resource stats (CPU%, RAM%) refreshed periodically in the
/// background so command handlers read the last value instantly instead of
/// blocking ~200ms on CPU sampling. Stored as `(cpu_percent, ram_percent)`.
static SYSTEM_STATS: std::sync::Mutex<Option<(f32, f32)>> = std::sync::Mutex::new(None);

/// Bounded TTL cache for `/define` dictionary API responses.
static DEFINITION_CACHE: std::sync::OnceLock<utility::DefinitionCache> = std::sync::OnceLock::new();

fn definition_cache() -> &'static utility::DefinitionCache {
    DEFINITION_CACHE
        .get_or_init(|| utility::DefinitionCache::new(std::time::Duration::from_secs(3_600), 200))
}

const REMINDER_MIN_SECS: u64 = 5;
const REMINDER_MAX_SECS: u64 = 30 * 24 * 60 * 60;
const REMINDER_MAX_PENDING_PER_USER: i64 = 10;
const POLL_MAX_DURATION_MINUTES: u32 = 7 * 24 * 60;

/// Last voice channel the bot was in before a manual /movebot, per guild.
static PREVIOUS_BOT_CHANNEL: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<u64, u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

const VOICE_ACTION_MUTE: u8 = 0;
const VOICE_ACTION_DEAF: u8 = 1;

type VoiceActionKey = (u64, u64, u8);
type VoiceActionGenerations = std::sync::Mutex<std::collections::HashMap<VoiceActionKey, u64>>;

/// Generations prevent an expired temporary mute/deafen task from undoing a
/// newer manual action performed by a moderator.
static VOICE_ACTION_GENERATIONS: std::sync::LazyLock<VoiceActionGenerations> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn bump_voice_action_generation(guild_id: u64, user_id: u64, kind: u8) -> u64 {
    let mut map = VOICE_ACTION_GENERATIONS.lock().unwrap();
    let entry = map.entry((guild_id, user_id, kind)).or_insert(0);
    *entry = entry.wrapping_add(1);
    *entry
}

fn voice_action_generation_is_current(
    guild_id: u64,
    user_id: u64,
    kind: u8,
    generation: u64,
) -> bool {
    VOICE_ACTION_GENERATIONS
        .lock()
        .unwrap()
        .get(&(guild_id, user_id, kind))
        .copied()
        == Some(generation)
}

/// Per-guild playback volumes (guild id -> 0.0..=1.0), persisted in SQLite.
pub type GuildVolumes = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, f32>>>;

pub const DEFAULT_VOLUME: f32 = 1.0;

pub fn guild_volume(volumes: &GuildVolumes, guild_id: serenity::GuildId) -> f32 {
    volumes
        .lock()
        .unwrap()
        .get(&guild_id.get())
        .copied()
        .unwrap_or(DEFAULT_VOLUME)
}

pub fn set_guild_volume_in_memory(
    volumes: &GuildVolumes,
    guild_id: serenity::GuildId,
    volume: f32,
) {
    volumes
        .lock()
        .unwrap()
        .insert(guild_id.get(), volume.clamp(0.0, 1.0));
}

/// Metadata shown by /nowplaying and /queue, keyed by track UUID string.
#[derive(Clone, Default)]
pub struct TrackMeta {
    pub title: String,
    pub artist: String,
}

const MAX_TRACK_METAS: usize = 500;

#[derive(Default)]
struct TrackMetaStore {
    entries: std::collections::HashMap<String, TrackMeta>,
    order: std::collections::VecDeque<String>,
}

static TRACK_METAS: std::sync::LazyLock<std::sync::Mutex<TrackMetaStore>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(TrackMetaStore::default()));

/// Insert/update metadata evicting only the oldest entry, never clearing the
/// whole map (which would erase metadata for currently-playing/queued tracks).
fn insert_track_meta(store: &mut TrackMetaStore, uuid: String, meta: TrackMeta) {
    if store.entries.insert(uuid.clone(), meta).is_some() {
        return;
    }
    while store.entries.len() > MAX_TRACK_METAS {
        if let Some(oldest) = store.order.pop_front() {
            store.entries.remove(&oldest);
        } else {
            break;
        }
    }
    store.order.push_back(uuid);
}

pub fn register_track_meta(
    track: &songbird::tracks::TrackHandle,
    title: impl Into<String>,
    artist: impl Into<String>,
) {
    let mut store = TRACK_METAS.lock().unwrap();
    insert_track_meta(
        &mut store,
        track.uuid().to_string(),
        TrackMeta {
            title: title.into(),
            artist: artist.into(),
        },
    );
}

pub fn track_meta(track: &songbird::tracks::TrackHandle) -> Option<TrackMeta> {
    TRACK_METAS
        .lock()
        .unwrap()
        .entries
        .get(&track.uuid().to_string())
        .cloned()
}

/// Per-guild loop mode for the audio queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopMode {
    Off,
    Track,
    Queue,
}

impl LoopMode {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "track" | "song" => Some(Self::Track),
            "queue" | "all" => Some(Self::Queue),
            _ => None,
        }
    }
}

static LOOP_MODES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<u64, LoopMode>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static LOOPED_TRACK_PATHS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

static VOICE_RUNTIME_CTX: std::sync::OnceLock<serenity::Context> = std::sync::OnceLock::new();
static VOICE_RUNTIME_VOLUME: std::sync::OnceLock<GuildVolumes> = std::sync::OnceLock::new();

pub fn guild_loop_mode(guild_id: serenity::GuildId) -> LoopMode {
    LOOP_MODES
        .lock()
        .unwrap()
        .get(&guild_id.get())
        .copied()
        .unwrap_or(LoopMode::Off)
}

pub fn set_guild_loop_mode(guild_id: serenity::GuildId, mode: LoopMode) {
    LOOP_MODES.lock().unwrap().insert(guild_id.get(), mode);
    if mode != LoopMode::Queue {
        LOOPED_TRACK_PATHS.lock().unwrap().clear();
    }
}

fn path_is_looped(path: &str) -> bool {
    LOOPED_TRACK_PATHS.lock().unwrap().contains(path)
}

/// Re-enqueue the finished track at the back of the queue while the guild is
/// in queue-loop mode, so the whole queue repeats indefinitely.
struct QueueLoopOnEnd {
    guild_id: u64,
    path: String,
}

#[async_trait::async_trait]
impl songbird::events::EventHandler for QueueLoopOnEnd {
    async fn act(
        &self,
        ctx: &songbird::events::EventContext<'_>,
    ) -> Option<songbird::events::Event> {
        if let songbird::events::EventContext::Track(tracks) = ctx {
            if let Some((state, _)) = tracks.first() {
                if state.playing == songbird::tracks::PlayMode::Stop {
                    return Some(songbird::events::Event::Cancel);
                }
            }
        }
        let guild_id = serenity::GuildId::new(self.guild_id);
        if guild_loop_mode(guild_id) != LoopMode::Queue {
            return Some(songbird::events::Event::Cancel);
        }
        let Some(runtime_ctx) = VOICE_RUNTIME_CTX.get().cloned() else {
            return Some(songbird::events::Event::Cancel);
        };
        let Some(volume) = VOICE_RUNTIME_VOLUME.get().cloned() else {
            return Some(songbird::events::Event::Cancel);
        };
        let path = self.path.clone();
        LOOPED_TRACK_PATHS.lock().unwrap().insert(path.clone());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            if guild_loop_mode(guild_id) != LoopMode::Queue {
                return;
            }
            let Some(manager) = songbird::get(&runtime_ctx).await else {
                return;
            };
            let Some(handler_lock) = manager.get(guild_id) else {
                return;
            };
            let mut handler = handler_lock.lock().await;
            let source = songbird::input::File::new(path.clone());
            let track =
                enqueue_with_volume(&runtime_ctx, &mut handler, source.into(), &volume, guild_id)
                    .await;
            register_track_meta_with_path(&track, playback_title(&path), "Loop", &path, guild_id);
            log::debug!("loop queue: re-enqueued {}", path);
        });
        Some(songbird::events::Event::Cancel)
    }
}

/// Register track metadata and attach the queue-loop handler for local files.
pub fn register_track_meta_with_path(
    track: &songbird::tracks::TrackHandle,
    title: impl Into<String>,
    artist: impl Into<String>,
    path: &str,
    guild_id: serenity::GuildId,
) {
    register_track_meta(track, title, artist);
    if is_temp_audio_path(path) || path.starts_with("audios/") || path.contains("/soundboard/") {
        let _ = track.add_event(
            songbird::events::Event::Track(songbird::events::TrackEvent::End),
            QueueLoopOnEnd {
                guild_id: guild_id.get(),
                path: path.to_string(),
            },
        );
    }
}

/// Remove a temporary audio file when its track ends (or errors) only if no
/// active Play button still references it. Keeping the file alive while a Play
/// token exists lets the replay button work after the first playback; the token
/// registration schedules the final cleanup when the token expires.
struct TempFileCleanup(String);

/// Delete a temporary audio file unless an active Play token points at it.
async fn cleanup_temp_audio_if_unreferenced(path: &str) {
    if !is_temp_audio_path(path) {
        return;
    }
    if path_has_active_play_token(path) {
        log::debug!(
            "cleanup: keeping temporary audio {} for active Play token",
            path
        );
        return;
    }
    if path_is_looped(path) {
        log::debug!("cleanup: keeping temporary audio {} for queue loop", path);
        return;
    }
    match tokio::fs::remove_file(path).await {
        Ok(_) => log::debug!("cleanup: removed temporary audio {}", path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("cleanup: failed to remove temporary audio {}: {}", path, e),
    }
}

#[async_trait::async_trait]
impl songbird::events::EventHandler for TempFileCleanup {
    async fn act(
        &self,
        _ctx: &songbird::events::EventContext<'_>,
    ) -> Option<songbird::events::Event> {
        let path = self.0.clone();
        tokio::spawn(async move {
            // Very short clips can end before the command attaches its Play
            // button token; wait briefly before deciding to delete.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            cleanup_temp_audio_if_unreferenced(&path).await;
        });
        Some(songbird::events::Event::Cancel)
    }
}

/// Persistent cache files (audios/ and TTS soundboard cache) must never be
/// deleted on track end; everything else in TMP_DIR is temporary.
pub fn is_temp_audio_path(path: &str) -> bool {
    !path.starts_with("audios/") && !path.contains("/soundboard/")
}

pub fn attach_temp_cleanup(track: &songbird::tracks::TrackHandle, path: &str) {
    if !is_temp_audio_path(path) {
        return;
    }
    let _ = track.add_event(
        songbird::events::Event::Track(songbird::events::TrackEvent::End),
        TempFileCleanup(path.to_string()),
    );
    let _ = track.add_event(
        songbird::events::Event::Track(songbird::events::TrackEvent::Error),
        TempFileCleanup(path.to_string()),
    );
}

/// Whether a file's age makes it eligible for periodic orphan cleanup.
fn should_remove_by_age(age: std::time::Duration, max_age: std::time::Duration) -> bool {
    age >= max_age
}

fn temp_max_age() -> std::time::Duration {
    let hours: u64 = env::var("TMP_MAX_AGE_HOURS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(24);
    std::time::Duration::from_secs(hours * 3600)
}

fn audio_cache_max_age() -> Option<std::time::Duration> {
    let days: u64 = env::var("AUDIO_CACHE_MAX_AGE_DAYS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    if days == 0 {
        None
    } else {
        Some(std::time::Duration::from_secs(days * 24 * 3600))
    }
}

fn audio_cache_max_files() -> usize {
    env::var("AUDIO_CACHE_MAX_FILES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(5000)
}

/// Remove old files under `root` (recursively), skipping files still
/// referenced by an active Play token. Returns the number of deleted files.
async fn cleanup_dir_by_age(root: &std::path::Path, max_age: std::time::Duration) -> usize {
    let mut removed = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let age = std::time::SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default();
            if !should_remove_by_age(age, max_age) {
                continue;
            }
            let path_str = path.to_string_lossy().to_string();
            if path_has_active_play_token(&path_str) {
                continue;
            }
            if tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Enforce an optional age limit and file-count cap on `audios/` without
/// touching files currently referenced by a Play token.
async fn cleanup_audio_cache_once(max_age: Option<std::time::Duration>, max_files: usize) -> usize {
    let mut removed = 0usize;
    if let Some(max_age) = max_age {
        removed += cleanup_dir_by_age(std::path::Path::new("audios"), max_age).await;
    }
    if max_files > 0 {
        let mut entries = match tokio::fs::read_dir("audios").await {
            Ok(e) => e,
            Err(_) => return removed,
        };
        let mut files: Vec<(std::path::PathBuf, std::time::SystemTime)> = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "mp3") {
                let modified = entry
                    .metadata()
                    .await
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                files.push((path, modified));
            }
        }
        if files.len() > max_files {
            files.sort_by_key(|(_, t)| *t);
            let to_remove = files.len() - max_files;
            for (path, _) in files.into_iter().take(to_remove) {
                let path_str = path.to_string_lossy().to_string();
                if path_has_active_play_token(&path_str) {
                    continue;
                }
                if tokio::fs::remove_file(&path).await.is_ok() {
                    removed += 1;
                }
            }
        }
    }
    removed
}

/// Background periodic cleanup for orphaned temporary and cached audio.
async fn cleanup_orphan_files_loop() {
    let interval_secs: u64 = env::var("TMP_CLEANUP_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v| *v >= 60)
        .unwrap_or(3600);
    loop {
        {
            let now = std::time::Instant::now();
            let mut tokens = PLAY_TOKENS.lock().unwrap();
            prune_play_tokens(&mut tokens, now);
        }
        let temp_dir = env::var("TMP_DIR").unwrap_or_else(|_| "/tmp/discord-llm-bot".to_string());
        if tokio::fs::metadata(&temp_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            let removed = cleanup_dir_by_age(std::path::Path::new(&temp_dir), temp_max_age()).await;
            if removed > 0 {
                log::info!(
                    "cleanup: removed {} orphan temp file(s) from {}",
                    removed,
                    temp_dir
                );
            }
        }
        let removed_audio =
            cleanup_audio_cache_once(audio_cache_max_age(), audio_cache_max_files()).await;
        if removed_audio > 0 {
            log::info!("cleanup: removed {} old audio cache file(s)", removed_audio);
        }
        tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
    }
}

/// Schedule a long fallback deletion so a generated temp file that is never
/// played (or whose track never fires End) cannot leak forever.
pub fn schedule_temp_fallback_cleanup(path: &str, secs: u64) {
    if !is_temp_audio_path(path) {
        return;
    }
    let path = path.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
        let _ = tokio::fs::remove_file(&path).await;
    });
}

/// Resolve the optional voice/effect options shared by all TTS commands.
/// Returns the concrete voice and effect names, or a language error key.
async fn resolve_voice_and_effect(
    voice: Option<String>,
    effect: Option<String>,
    default_voice: &str,
) -> Result<(String, String), &'static str> {
    let voice = voice.unwrap_or_else(|| default_voice.to_string());
    let effect = effect.unwrap_or_else(|| "none".to_string());
    let voice_is_random = voice == "random";
    let effect_is_random = effect == "random";
    let actual_voice = if voice_is_random {
        tts::pick_random_voice().await
    } else {
        voice
    };
    // Effects apply ONLY to the built-in Google voice unless the user
    // explicitly names both voice and effect.
    let actual_voice = if (voice_is_random && effect != "none") || effect_is_random {
        "Google".to_string()
    } else {
        actual_voice
    };
    if !tts::is_valid_voice(&actual_voice) {
        return Err("invalid_voice");
    }
    let actual_effect = if effect_is_random {
        crate::audio_effects::random_effect().to_string()
    } else {
        effect
    };
    if !crate::audio_effects::is_valid_effect(&actual_effect) {
        return Err("invalid_effect");
    }
    Ok((actual_voice, actual_effect))
}

/// Map a per-request temp TTS filename
/// (`tts_<uuid>_<voice>[_<effect>]_<hash>.mp3`, plus legacy
/// `tts_<voice>[_<effect>]_<hash>.mp3`) back to the permanent plain cache path
/// `audios/<voice>_<hash>.mp3` used by the Play button fallback.
fn permanent_cache_path_from_temp(temp_path: &str) -> Option<String> {
    let filename = std::path::Path::new(temp_path).file_name()?.to_str()?;
    let rest = filename.strip_prefix("tts_")?;
    let after_prefix = match rest.split_once('_') {
        Some((first, remainder))
            if first.len() == 32 && first.chars().all(|c| c.is_ascii_hexdigit()) =>
        {
            remainder
        }
        _ => rest,
    };
    let stem = after_prefix.strip_suffix(".mp3")?;
    let (before_hash, hash) = stem.rsplit_once('_')?;
    if hash.len() != 32 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let voice = ["_chipmunk", "_demon", "_woman"]
        .iter()
        .find_map(|effect| before_hash.strip_suffix(effect))
        .unwrap_or(before_hash);
    Some(format!("audios/{}_{}.mp3", voice, hash))
}

/// Strict check for a plain (no effect, no clone) Google cache file:
/// `Google_<32 hex>.mp3`. Legacy effect files and clone files are rejected.
fn is_plain_google_cache_file(path: &str) -> bool {
    let Some(filename) = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    let Some(stem) = filename.strip_suffix(".mp3") else {
        return false;
    };
    let Some((voice, hash)) = stem.rsplit_once('_') else {
        return false;
    };
    voice == "Google" && hash.len() == 32 && hash.chars().all(|c| c.is_ascii_hexdigit())
}

/// Standard Play/Stop button row used by every TTS reply.
fn playback_components(path: &str) -> Vec<serenity::CreateActionRow> {
    vec![serenity::CreateActionRow::Buttons(vec![
        serenity::CreateButton::new(format!("play:{}", register_play_token(path)))
            .label("Play")
            .style(serenity::ButtonStyle::Success),
        serenity::CreateButton::new("stop")
            .label("Stop")
            .style(serenity::ButtonStyle::Danger),
    ])]
}

/// Play/Stop row for a stream or yt-dlp source. Replaying a stream rebuilds
/// the lazy input from the URL instead of looking for a local file.
fn stream_playback_components(
    url: &str,
    kind: &str,
    title: &str,
) -> Vec<serenity::CreateActionRow> {
    vec![serenity::CreateActionRow::Buttons(vec![
        serenity::CreateButton::new(format!(
            "play:{}",
            register_stream_play_token(url, kind, title)
        ))
        .label("Play")
        .style(serenity::ButtonStyle::Success),
        serenity::CreateButton::new("stop")
            .label("Stop")
            .style(serenity::ButtonStyle::Danger),
    ])]
}

/// Play a local audio file through the centralized pipeline: self-demute/
/// self-untimeout handling, guild volume, temp-file cleanup and track metadata.
/// Shared by every playback path (TTS commands, cached audio, auto-join and
/// eavesdrop) so cleanup/metadata never diverge between callers.
pub async fn play_file_with_metadata(
    ctx: &serenity::Context,
    handler: &mut songbird::Call,
    volume: &GuildVolumes,
    guild_id: serenity::GuildId,
    file_path: &str,
    title: impl Into<String>,
    voice: &str,
) -> songbird::tracks::TrackHandle {
    let source = songbird::input::File::new(file_path.to_string());
    let track = play_with_volume(ctx, handler, source.into(), volume, guild_id).await;
    attach_temp_cleanup(&track, file_path);
    register_track_meta_with_path(&track, title, voice, file_path, guild_id);
    track
}

/// Errors that can prevent a TTS/audio reply from being delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TtsPlaybackError {
    NotReady,
    MissingFile,
}

/// Generate TTS for a command and report failures by editing the reply.
async fn generate_tts_or_report(
    ctx: Context<'_>,
    reply: &poise::ReplyHandle<'_>,
    text: &str,
    voice: &str,
    effect: &str,
) -> Option<tts::TtsResult> {
    let lang = ctx_lang(ctx).await;
    match tts::get_or_generate_tts_with_effect(text, voice, effect).await {
        Ok(result) => Some(result),
        Err(e) => {
            log::error!("TTS generation failed: {}", e);
            ctx.data().error_tracker.record_error(&BotError::tts_error(
                &e.to_string(),
                voice,
                false,
            ));
            let error_msg = &lang.tts_error_google;
            reply_edit(ctx, reply, error_msg.to_string()).await;
            None
        }
    }
}

struct PlaybackReport<'a> {
    file_path: &'a str,
    display_text: &'a str,
    title: &'a str,
    voice: &'a str,
    fallback_used: Option<&'a (String, String)>,
}

/// Build the "playing" reply content, appending the optional fallback note.
fn build_playing_message(
    lang: &lang::Lang,
    display_text: &str,
    voice: &str,
    fallback_used: Option<&(String, String)>,
) -> String {
    let mut content = lang
        .playing
        .replacen("{}", display_text, 1)
        .replacen("{}", voice, 1);
    if let Some((clone_name, reason)) = fallback_used {
        content.push_str("\n\n");
        content.push_str(
            &lang
                .tts_clone_fallback
                .replacen("{}", clone_name, 1)
                .replacen("{}", reason, 1),
        );
    }
    content
}

/// Play a file and update the ephemeral command reply with the playing message
/// and Play/Stop buttons. Reply-edit errors are cosmetic and never propagate.
async fn play_file_and_report(
    ctx: Context<'_>,
    reply: &poise::ReplyHandle<'_>,
    guild_id: serenity::GuildId,
    handler_lock: &std::sync::Arc<tokio::sync::Mutex<songbird::Call>>,
    info: PlaybackReport<'_>,
) -> Result<(), TtsPlaybackError> {
    let lang = ctx_lang(ctx).await;
    let mut handler = handler_lock.lock().await;
    if handler.current_channel().is_none() {
        return Err(TtsPlaybackError::NotReady);
    }
    log::info!("Playing audio file: {}", info.file_path);
    if !tokio::fs::try_exists(info.file_path).await.unwrap_or(false) {
        log::error!("TTS file does not exist: {}", info.file_path);
        return Err(TtsPlaybackError::MissingFile);
    }
    let _track = play_file_with_metadata(
        ctx.serenity_context(),
        &mut handler,
        &ctx.data().volume,
        guild_id,
        info.file_path,
        info.title,
        info.voice,
    )
    .await;
    log::info!("Audio playback started in guild {}", guild_id);

    let components = playback_components(info.file_path);
    let content = build_playing_message(&lang, info.display_text, info.voice, info.fallback_used);

    // Use match instead of ? so that an expired/invalid interaction token
    // doesn't propagate to on_error as "Unknown interaction" — the audio
    // already played successfully, so a failed message update is cosmetic.
    match reply
        .edit(
            ctx,
            poise::CreateReply::default()
                .content(content)
                .components(components)
                .ephemeral(true),
        )
        .await
    {
        Ok(_) => {}
        Err(e) => {
            let e_str = e.to_string();
            if e_str.contains("Unknown interaction") || e_str.contains("already been acknowledged")
            {
                log::debug!(
                    "reply.edit failed (interaction expired, audio already played): {}",
                    e_str
                );
            } else {
                log::warn!("reply.edit failed: {}", e_str);
            }
        }
    }
    Ok(())
}

async fn report_playback_error(
    ctx: Context<'_>,
    reply: &poise::ReplyHandle<'_>,
    error: TtsPlaybackError,
) {
    let lang = ctx_lang(ctx).await;
    let message = match error {
        TtsPlaybackError::NotReady => lang.bot_not_ready.to_string(),
        TtsPlaybackError::MissingFile => lang.tts_error.to_string(),
    };
    reply_edit(ctx, reply, message).await;
}

/// Deliver a generated TTS result: play it with the shared pipeline, attach
/// cleanup and metadata, and report errors by editing the command reply.
async fn play_tts_result(
    ctx: Context<'_>,
    reply: &poise::ReplyHandle<'_>,
    guild_id: serenity::GuildId,
    handler_lock: &std::sync::Arc<tokio::sync::Mutex<songbird::Call>>,
    tts_result: &tts::TtsResult,
    display_text: &str,
    title: &str,
) {
    let result = play_file_and_report(
        ctx,
        reply,
        guild_id,
        handler_lock,
        PlaybackReport {
            file_path: &tts_result.file_path,
            display_text,
            title,
            voice: &tts_result.actual_voice,
            fallback_used: tts_result.fallback_used.as_ref(),
        },
    )
    .await;
    if let Err(error) = result {
        report_playback_error(ctx, reply, error).await;
    }
}

/// Deliver a plain audio file (no TTS generation) through the same pipeline.
#[allow(clippy::too_many_arguments)]
async fn play_file_reply(
    ctx: Context<'_>,
    reply: &poise::ReplyHandle<'_>,
    guild_id: serenity::GuildId,
    handler_lock: &std::sync::Arc<tokio::sync::Mutex<songbird::Call>>,
    file_path: &str,
    display_text: &str,
    title: &str,
    voice: &str,
) {
    let result = play_file_and_report(
        ctx,
        reply,
        guild_id,
        handler_lock,
        PlaybackReport {
            file_path,
            display_text,
            title,
            voice,
            fallback_used: None,
        },
    )
    .await;
    if let Err(error) = result {
        report_playback_error(ctx, reply, error).await;
    }
}

/// Wait up to ~2.5s for the voice connection to become active.
async fn wait_for_voice_connection(
    handler_lock: &std::sync::Arc<tokio::sync::Mutex<songbird::Call>>,
) -> bool {
    for _ in 0..5 {
        let handler = handler_lock.lock().await;
        if handler.current_channel().is_some() {
            return true;
        }
        drop(handler);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    false
}

/// Play an audio file through Songbird's built-in FFmpeg decoder.
/// Returns an error string if the bot is not connected or no handler is found,
/// so callers can inform the user instead of silently failing.
async fn play_audio_with_ffmpeg_pipe(
    ctx: &Context<'_>,
    file_path: &str,
    _voice: &str,
) -> Result<(), Error> {
    log::info!("play_audio_with_ffmpeg_pipe: playing {}", file_path);

    let guild_id = ctx.guild_id().unwrap();
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;

    let handler_lock = manager
        .get(guild_id)
        .ok_or("No voice handler found for guild")?;
    let mut handler = handler_lock.lock().await;

    if handler.current_channel().is_none() {
        log::warn!("play_audio_with_ffmpeg_pipe: bot not connected to any channel");
        return Err("Bot not connected to any channel".into());
    }

    // Create the audio source only after confirming the bot is connected,
    // so we don't open a file handle that's immediately dropped on error.
    let title = std::path::Path::new(file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Audio");
    let _track = play_file_with_metadata(
        ctx.serenity_context(),
        &mut handler,
        &ctx.data().volume,
        guild_id,
        file_path,
        title.to_string(),
        "Custom Audio",
    )
    .await;
    log::info!("Audio playback started for guild {}", guild_id);
    Ok(())
}

// ============================================================================
// Enhanced File Validation (like Python's check_image_with_pil)
// ============================================================================

/// Validates image bytes using the image crate (mimics Python's check_image_with_pil).
/// Returns `Ok(dimensions)` on success, or `Err(reason)` if the image is invalid
/// or too small for a Discord avatar (minimum 128x128 pixels).
fn validate_image_bytes(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    match image::load_from_memory(bytes) {
        Ok(image) => {
            let (w, h) = image.dimensions();
            log::info!("Image validated: {}x{} pixels", w, h);
            if w < 128 || h < 128 {
                log::warn!("Image too small for avatar: {}x{} (minimum 128x128)", w, h);
                return Err("too_small");
            }
            Ok((w, h))
        }
        Err(e) => {
            log::warn!("Image validation failed: could not decode image: {}", e);
            Err("invalid")
        }
    }
}

// ============================================================================
// Smart Voice Client Management (ports Python's connect_bot_by_voice_client)
// ============================================================================

#[derive(Debug)]
// Data stored in the bot's context
pub struct Data {
    pub db_pool: sqlx::SqlitePool,
    pub lang: lang::Lang,
    pub error_tracker: ErrorTracker,
    pub volume: GuildVolumes,
    /// Whether the bot automatically joins voice channels when a user joins
    /// (and switches/leaves according to the auto-join rules). Config: AUTO_JOIN_VOICE.
    pub auto_join_enabled: bool,
    /// Whether to speak a (humorous) welcome phrase when auto-joining/welcoming.
    /// Config: AUTO_JOIN_WELCOME.
    pub auto_join_welcome: bool,
    /// Whether to speak an insulting goodbye phrase when a user leaves the
    /// bot's voice channel. Config: AUTO_JOIN_GOODBYE.
    pub auto_join_goodbye: bool,
    /// Shared auto-join state for the "here I am" announcement (enable flag +
    /// per-channel throttle), shared with the background scanner loop so both
    /// owners stay in sync. Config: AUTO_JOIN_HERE_I_AM.
    pub auto_join_shared: std::sync::Arc<auto_join::AutoJoinShared>,
    /// Per-channel timestamp of the last spoken welcome phrase, used to throttle
    /// so multiple rapid joins don't trigger an LLM call each time. Keyed by
    /// channel id so different channels get independent throttling.
    pub last_welcome:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, std::time::Instant>>>,
    /// Per-channel timestamp of the last spoken goodbye phrase. Same throttling
    /// rationale as `last_welcome`.
    pub last_goodbye:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, std::time::Instant>>>,
    /// Active /soundboard sessions keyed by a short session id, so the
    /// pagination/play component buttons can resolve the stored search results.
    pub soundboard_sessions: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, soundboard::SoundboardSession>>,
    >,
    /// Channel where every bot command invocation is logged. Config: COMMAND_LOG_CHANNEL_ID.
    pub command_log_channel_id: Option<serenity::ChannelId>,
    /// Per-guild timestamps for the configurable TTS/LLM cooldowns.
    pub last_tts_at:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, std::time::Instant>>>,
    pub last_llm_at:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, std::time::Instant>>>,
    /// Last text channel each user was active in, keyed by (guild_id, user_id)
    /// with value (channel_id, last_seen). Used to show context-menu pickers in
    /// a channel the user is actually looking at instead of a voice channel's
    /// built-in text chat.
    pub active_text_channels: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<(u64, u64), (u64, std::time::Instant)>>,
    >,
}

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Context<'a> = poise::Context<'a, Data, Error>;

/// Fetch the current top Steam games and set the bot's "Playing" activity to a
/// random one. Returns true if a presence was set successfully.
///
/// Uses a dedicated client with a short timeout so an unreachable SteamSpy
/// fails fast and lets the caller fall back to a default presence, instead of
/// hanging on the shared no-timeout TTS client.
async fn update_presence_from_steam(ctx: &serenity::Context) -> bool {
    let url = "https://steamspy.com/api.php?request=top100in2weeks";
    let client = crate::http::client_with_timeout(10);
    match client.get(url).send().await {
        Ok(resp) => match resp.json::<serde_json::Value>().await {
            Ok(json) => {
                if let Some(obj) = json.as_object() {
                    let games: Vec<String> = obj
                        .values()
                        .filter_map(|v| v["name"].as_str().map(|s| s.to_string()))
                        .collect();
                    if let Some(game) = games.choose(&mut rand::thread_rng()) {
                        log::info!("change_presence_loop - setting game: {}", game);
                        let activity = serenity::ActivityData::playing(game.clone());
                        ctx.set_activity(Some(activity));
                        return true;
                    }
                    log::warn!("change_presence_loop - SteamSpy returned no games");
                }
            }
            Err(e) => log::error!("change_presence_loop - failed to parse JSON: {}", e),
        },
        Err(e) => log::error!(
            "change_presence_loop - failed to fetch from steamspy: {}",
            e
        ),
    }
    false
}

/// Periodically update the bot's presence (a random top Steam game). Runs the
/// first update immediately at startup so the bot never sits without a
/// presence waiting for the first 6-hour tick. If SteamSpy is unreachable or
/// returns nothing, fall back to a stable, meaningful default presence so the
/// bot still shows something instead of appearing offline.
async fn change_presence_loop(ctx: serenity::Context) {
    // Run once immediately, then keep the same 6-hour cadence.
    if !update_presence_from_steam(&ctx).await {
        log::warn!("change_presence_loop - SteamSpy unavailable, using fallback presence");
        let activity = serenity::ActivityData::playing("with /help");
        ctx.set_activity(Some(activity));
    }

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 60 * 60));
    loop {
        interval.tick().await;
        if !update_presence_from_steam(&ctx).await {
            log::warn!("change_presence_loop - SteamSpy unavailable, keeping current presence");
        }
    }
}

/// Periodically sample CPU/RAM usage and cache it in SYSTEM_STATS, so command
/// handlers don't block ~200ms on CPU sampling for every reply.
async fn sample_system_stats_loop() {
    let mut sys = System::new_all();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
    loop {
        interval.tick().await;
        // Two refreshes with a short delay are needed for a meaningful CPU delta.
        sys.refresh_cpu();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        sys.refresh_cpu();
        let cpu = sys.global_cpu_info().cpu_usage();
        let total = sys.total_memory();
        let used = sys.used_memory();
        let ram = if total > 0 {
            (used as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        *SYSTEM_STATS.lock().unwrap() = Some((cpu, ram as f32));
    }
}

async fn get_queue_message(lang: &lang::Lang) -> String {
    let (cpu_usage, ram_usage) = SYSTEM_STATS.lock().unwrap().unwrap_or((0.0, 0.0));
    log::debug!(
        "get_queue_message: CPU {:.1}%, RAM {:.2}%",
        cpu_usage,
        ram_usage
    );

    // Format comprehensive queue message with all metrics for user visibility (like Python's get_queue_message)
    lang.queue_overload
        .replacen("{:.1}", &format!("{:.1}", cpu_usage), 1)
        .replacen("{:.2}", &format!("{:.2}", ram_usage), 1)
}

async fn check_permissions(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    if ctx.guild_id().is_none() {
        return Err(lang.guild_not_found.as_str().into());
    }
    let channel_id = {
        let guild = ctx.guild().ok_or(lang.guild_not_found.as_str())?;
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
            .ok_or(lang.must_be_in_voice.as_str())?
    };
    log::debug!(
        "check_permissions: user {} in channel {}",
        ctx.author().id,
        channel_id
    );

    let channel = channel_id.to_channel(ctx.http()).await?;
    if let serenity::Channel::Guild(guild_channel) = channel {
        #[allow(deprecated)]
        let perms =
            guild_channel.permissions_for_user(ctx.cache(), ctx.cache().current_user().id)?;
        if !perms.speak() || !perms.connect() {
            log::warn!(
                "check_permissions: bot lacks speak/connect permission in channel {}",
                channel_id
            );
            return Err(lang.user_no_permission.as_str().into());
        }
    }
    Ok(())
}

/// Check only speak permission (for stop/leave commands that don't need to connect)
async fn check_speak_permission(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    if ctx.guild_id().is_none() {
        return Err(lang.guild_not_found.as_str().into());
    }
    let channel_id = {
        let guild = ctx.guild().ok_or(lang.guild_not_found.as_str())?;
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
            .ok_or(lang.must_be_in_voice.as_str())?
    };
    log::debug!(
        "check_speak_permission: user {} in channel {}",
        ctx.author().id,
        channel_id
    );

    let channel = channel_id.to_channel(ctx.http()).await?;
    if let serenity::Channel::Guild(guild_channel) = channel {
        #[allow(deprecated)]
        let perms =
            guild_channel.permissions_for_user(ctx.cache(), ctx.cache().current_user().id)?;
        if !perms.speak() {
            log::warn!(
                "check_speak_permission: bot lacks speak permission in channel {}",
                channel_id
            );
            return Err(lang.user_no_permission.as_str().into());
        }
    }
    Ok(())
}

/// Send an ephemeral error reply when the interaction has not been answered yet.
/// Never propagates an interaction acknowledgement error to `on_error`.
async fn reply_error(ctx: Context<'_>, message: impl Into<String>) {
    let msg = message.into();
    if let Err(e) = ctx
        .send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await
    {
        let e_str = e.to_string();
        if e_str.contains("already been acknowledged") || e_str.contains("Unknown interaction") {
            log::debug!("reply_error: interaction already closed: {}", e_str);
        } else {
            log::error!("reply_error: failed to send error reply: {}", e_str);
        }
    }
}

/// Edit an already sent reply with a user-facing message. Failures are logged
/// instead of propagated because the interaction token may have expired.
async fn reply_edit(ctx: Context<'_>, reply: &poise::ReplyHandle<'_>, message: impl Into<String>) {
    let msg = message.into();
    if let Err(e) = reply
        .edit(
            ctx,
            poise::CreateReply::default().content(msg).ephemeral(true),
        )
        .await
    {
        let e_str = e.to_string();
        if e_str.contains("already been acknowledged") || e_str.contains("Unknown interaction") {
            log::debug!("reply_edit: interaction expired: {}", e_str);
        } else {
            log::warn!("reply_edit: failed to edit reply: {}", e_str);
        }
    }
}

/// Verify that the invoking user is an administrator of the current guild.
/// Returns a user-facing error message when the check cannot be completed.
async fn require_guild_admin(ctx: Context<'_>) -> std::result::Result<(), String> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        return Err(lang.guild_not_found.clone());
    };
    let member = match guild_id.member(ctx.http(), ctx.author().id).await {
        Ok(member) => member,
        Err(e) => {
            log::warn!("require_guild_admin: member lookup failed: {}", e);
            return Err(lang.discord_api_error.clone());
        }
    };
    #[allow(deprecated)]
    match member.permissions(ctx) {
        Ok(perms) if perms.administrator() => Ok(()),
        Ok(_) => Err(lang.admin_only.clone()),
        Err(e) => {
            log::warn!("require_guild_admin: permission lookup failed: {}", e);
            Err(lang.discord_api_error.clone())
        }
    }
}

/// Rebuild a voice connection that songbird still reports as alive but whose
/// websocket is dead (see [`voice_health`]). Only acts when the session is
/// stale *and* nothing is playing, so ongoing audio is never cut. Returns
/// `true` when a fresh connection was established.
pub async fn refresh_voice_if_stale(
    manager: &songbird::Songbird,
    guild_id: serenity::GuildId,
    channel_id: serenity::ChannelId,
) -> bool {
    if !voice_health::needs_refresh(guild_id.get()) {
        return false;
    }
    let idle = manager.get(guild_id).is_some_and(|h| {
        h.try_lock()
            .map(|g| g.queue().current().is_none())
            .unwrap_or(false)
    });
    if !idle {
        return false;
    }

    log::warn!(
        "voice: recycling stale session in guild {} (channel {}) before playback",
        guild_id,
        channel_id
    );
    match tokio::time::timeout(std::time::Duration::from_secs(8), manager.remove(guild_id)).await {
        Ok(Ok(())) => {}
        other => log::warn!("voice: recycle: remove failed or timed out: {:?}", other),
    }
    match manager.join(guild_id, channel_id).await {
        Ok(_) => {
            voice_health::note_join(guild_id.get());
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            log::info!("voice: fresh session established in guild {}", guild_id);
            true
        }
        Err(e) => {
            log::error!("voice: recycle: rejoin failed: {:?}", e);
            false
        }
    }
}

/// Outcome of the channel-selection logic before connecting the bot.
///
/// Pure decision function (see [`decide_voice_connect`]) so the policy can be
/// unit-tested without a live Discord/Songbird session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceConnectDecision {
    /// The bot is already in the requested channel.
    AlreadyInTarget,
    /// The bot is in a different channel but the invoking member is there:
    /// keep the bot where it is and play in that channel.
    KeepCurrent,
    /// The bot is playing in another channel and the invoking member is not
    /// in it: never interrupt/steal playback, report busy instead.
    Busy,
    /// Join the requested channel (leaving the current one if needed).
    Connect,
}

fn decide_voice_connect(
    bot_channel: Option<u64>,
    target_channel: u64,
    is_playing: bool,
    member_in_bot_channel: bool,
) -> VoiceConnectDecision {
    match bot_channel {
        Some(current) if current == target_channel => VoiceConnectDecision::AlreadyInTarget,
        Some(_) if member_in_bot_channel => VoiceConnectDecision::KeepCurrent,
        Some(_) if is_playing => VoiceConnectDecision::Busy,
        _ => VoiceConnectDecision::Connect,
    }
}

/// Typed error returned by [`connect_bot_by_voice_client`].
#[derive(Debug)]
enum VoiceConnectError {
    /// The bot is playing in another voice channel: the command must not
    /// interrupt that playback nor play in the wrong channel.
    BotBusy(String),
    /// Any other connection/setup error, already formatted for display.
    Failed(String),
}

impl VoiceConnectError {
    fn message(&self) -> &str {
        match self {
            Self::BotBusy(msg) | Self::Failed(msg) => msg,
        }
    }
}

impl std::fmt::Display for VoiceConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for VoiceConnectError {}

async fn connect_bot_by_voice_client(
    ctx: Context<'_>,
    channel_id: serenity::ChannelId,
    member_id: serenity::UserId,
) -> Result<(), VoiceConnectError> {
    let lang = ctx_lang(ctx).await;
    let guild_id = ctx
        .guild_id()
        .ok_or_else(|| VoiceConnectError::Failed(lang.guild_not_found.clone()))?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or_else(|| VoiceConnectError::Failed("Songbird not registered".to_string()))?;

    // Check if the bot has speak permission in the target channel (like Python's connect_bot_by_voice_client)
    let channel = channel_id
        .to_channel(ctx.http())
        .await
        .map_err(|e| VoiceConnectError::Failed(e.to_string()))?;
    if let serenity::Channel::Guild(guild_channel) = channel {
        #[allow(deprecated)]
        let perms = guild_channel
            .permissions_for_user(ctx.cache(), ctx.cache().current_user().id)
            .map_err(|e| VoiceConnectError::Failed(e.to_string()))?;
        if !perms.speak() {
            log::warn!(
                "connect_bot_by_voice_client: bot lacks speak permission in channel {}",
                channel_id
            );
            return Err(VoiceConnectError::Failed(lang.disagio.clone()));
        }
    }

    // Smart channel switching (ports Python's connect_bot_by_voice_client logic):
    // 1. If bot is already in the target channel, stay put
    // 2. If the invoking member is already in the bot's current channel, keep
    //    the bot there instead of switching (so it doesn't abandon users)
    // 3. If the bot is playing in another channel and the member is not there,
    //    return a typed Busy error instead of interrupting/wrong-channel audio
    // 4. Otherwise leave the current channel and join the target one
    if let Some(handler_lock) = manager.get(guild_id) {
        let (bot_channel, is_playing) = {
            let handler = handler_lock.lock().await;
            (
                handler.current_channel().map(|c| c.0.get()),
                handler.queue().current().is_some(),
            )
        };

        if let Some(bot_channel) = bot_channel {
            let member_in_bot_channel = if bot_channel == channel_id.get() {
                true
            } else {
                let bot_channel_id = serenity::ChannelId::new(bot_channel);
                match bot_channel_id.to_channel(ctx.http()).await {
                    Ok(serenity::Channel::Guild(bot_guild_channel)) => bot_guild_channel
                        .members(ctx.cache())
                        .unwrap_or_default()
                        .iter()
                        .any(|m| m.user.id == member_id),
                    _ => false,
                }
            };

            match decide_voice_connect(
                Some(bot_channel),
                channel_id.get(),
                is_playing,
                member_in_bot_channel,
            ) {
                VoiceConnectDecision::AlreadyInTarget => {
                    // Bot is already in the target channel. It may still be a zombie
                    // session (dead voice websocket), so recycle it if stale before
                    // deciding that there is nothing to do.
                    if refresh_voice_if_stale(&manager, guild_id, channel_id).await {
                        return Ok(());
                    }
                    log::info!(
                        "connect_bot_by_voice_client: bot already in channel {}",
                        channel_id
                    );
                    return Ok(());
                }
                VoiceConnectDecision::KeepCurrent => {
                    log::info!(
                        "connect_bot_by_voice_client: member {} is in bot's current channel {}, keeping bot there",
                        member_id, bot_channel
                    );
                    return Ok(());
                }
                VoiceConnectDecision::Busy => {
                    log::info!(
                        "connect_bot_by_voice_client: bot is playing in channel {} (requested {}), refusing to interrupt",
                        bot_channel, channel_id
                    );
                    return Err(VoiceConnectError::BotBusy(
                        lang.bot_busy_other_channel.clone(),
                    ));
                }
                VoiceConnectDecision::Connect => {
                    log::info!(
                        "connect_bot_by_voice_client: leaving current channel to join {}",
                        channel_id
                    );
                    {
                        let mut handler = handler_lock.lock().await;
                        let _ = handler.leave().await;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            }
        }
    }

    log::info!(
        "connect_bot_by_voice_client: joining channel {}",
        channel_id
    );
    let _handler_lock = manager
        .join(guild_id, channel_id)
        .await
        .map_err(|e| VoiceConnectError::Failed(e.to_string()))?;
    voice_health::note_join(guild_id.get());
    // Wait for connection to establish
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    Ok(())
}

/// Connect for a playback command (speak/random/ask/translate/joke): on error
/// (including Busy in another channel) sends a localized reply and returns
/// `false` so the caller can stop before generating/playing anything.
async fn connect_for_playback(
    ctx: Context<'_>,
    channel_id: serenity::ChannelId,
) -> Result<bool, Error> {
    match connect_bot_by_voice_client(ctx, channel_id, ctx.author().id).await {
        Ok(()) => Ok(true),
        Err(e) => {
            log::warn!(
                "connect_for_playback: cannot connect for user {} in channel {}: {}",
                ctx.author().id,
                channel_id,
                e
            );
            ctx.send(
                poise::CreateReply::default()
                    .content(e.to_string())
                    .ephemeral(true),
            )
            .await?;
            Ok(false)
        }
    }
}

async fn voice_autocomplete(_ctx: Context<'_>, current: &str) -> Vec<serenity::AutocompleteChoice> {
    // Built-ins first, then cloned voices. Clones are ALWAYS offered in the
    // picker under their PLAIN name (filtered by what the user typed):
    // selecting one is an explicit opt-in, so /random and every
    // default/automatic path still stay Google-only.
    // Discord hard limit: 25 autocomplete choices.
    const MAX_CHOICES: usize = 25;
    let mut choices: Vec<serenity::AutocompleteChoice> = Vec::new();
    let cur = current.to_lowercase();

    let builtin: Vec<&str> = tts::AVAILABLE_VOICES
        .iter()
        .chain(std::iter::once(&"random"))
        .copied()
        .collect();
    for v in builtin {
        if v.to_lowercase().contains(&cur) {
            choices.push(serenity::AutocompleteChoice::new(
                v.to_string(),
                v.to_string(),
            ));
        }
    }
    if let Ok(voices) = tts::list_cloned_voices().await {
        for v in voices.iter() {
            if choices.len() >= MAX_CHOICES {
                break;
            }
            if cur.is_empty() || v.name.to_lowercase().contains(&cur) {
                choices.push(serenity::AutocompleteChoice::new(
                    v.name.clone(),
                    v.name.clone(),
                ));
            }
        }
    }
    choices.truncate(MAX_CHOICES);
    choices
}

/// Centralized playback entry point. Every audio playback path must go
/// through this instead of calling `handler.play_only(source)` directly:
/// it first self-demutes the bot if a server admin voice-muted it (see
/// [`crate::voice_mute`]), then self-removes the bot's timeout if a server
/// admin timed it out (see [`crate::voice_timeout`]), then plays the source
/// and applies the stored volume so the bot respects the level set by
/// /volume across all tracks.
pub async fn play_with_volume(
    ctx: &serenity::Context,
    handler: &mut songbird::Call,
    source: songbird::input::Input,
    volume: &GuildVolumes,
    guild_id: serenity::GuildId,
) -> songbird::tracks::TrackHandle {
    crate::voice_health::note_activity(guild_id.get());
    crate::voice_health::install_diagnostics(handler, guild_id.get());
    crate::voice_mute::ensure_bot_not_muted(ctx, guild_id).await;
    crate::voice_timeout::ensure_bot_not_timed_out(ctx, guild_id).await;
    let track_handle = handler.play_only(source.into());
    // Apply the guild's stored volume level and loop policy to the new track.
    let vol = guild_volume(volume, guild_id);
    let _ = track_handle.set_volume(vol);
    match guild_loop_mode(guild_id) {
        LoopMode::Track => {
            let _ = track_handle.enable_loop();
        }
        LoopMode::Off | LoopMode::Queue => {
            let _ = track_handle.disable_loop();
        }
    }
    track_handle
}

/// Enqueue a source instead of replacing the current track (used by /play).
pub async fn enqueue_with_volume(
    ctx: &serenity::Context,
    handler: &mut songbird::Call,
    source: songbird::input::Input,
    volume: &GuildVolumes,
    guild_id: serenity::GuildId,
) -> songbird::tracks::TrackHandle {
    crate::voice_health::note_activity(guild_id.get());
    crate::voice_health::install_diagnostics(handler, guild_id.get());
    crate::voice_mute::ensure_bot_not_muted(ctx, guild_id).await;
    crate::voice_timeout::ensure_bot_not_timed_out(ctx, guild_id).await;
    let track_handle = handler.enqueue(source.into()).await;
    let vol = guild_volume(volume, guild_id);
    let _ = track_handle.set_volume(vol);
    if guild_loop_mode(guild_id) == LoopMode::Track {
        let _ = track_handle.enable_loop();
    }
    track_handle
}

async fn effect_autocomplete(
    _ctx: Context<'_>,
    current: &str,
) -> Vec<serenity::AutocompleteChoice> {
    // AVAILABLE_EFFECTS already includes "random"; no need to append it again.
    crate::audio_effects::AVAILABLE_EFFECTS
        .iter()
        .filter(|e| e.to_lowercase().contains(&current.to_lowercase()))
        .map(|e| {
            let name = e.to_string();
            serenity::AutocompleteChoice::new(name.clone(), name)
        })
        .collect()
}

/// Join channel.
#[poise::command(slash_command, user_cooldown = 5)]
async fn join(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] join command invoked by user {}",
        guild_id,
        ctx.author().id
    );
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let Some(channel_id) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.must_be_in_voice.clone()).await;
        return Ok(());
    };
    ctx.defer_ephemeral().await?;

    match connect_bot_by_voice_client(ctx, channel_id, ctx.author().id).await {
        Ok(_) => {
            // Check if the bot actually ended up in the user's channel.
            // connect_bot_by_voice_client may keep the bot in a different
            // channel (e.g. it was playing, or the member was already in
            // the bot's channel), so we must verify the actual channel.
            let manager = songbird::get(ctx.serenity_context())
                .await
                .ok_or("Songbird not registered")?;
            let bot_in_user_channel = manager.get(guild_id).is_some_and(|h| {
                h.try_lock().ok().is_some_and(|guard| {
                    guard
                        .current_channel()
                        .is_some_and(|c| c.0.get() == channel_id.get())
                })
            });

            let message = if bot_in_user_channel {
                lang.join_success_to_self
                    .replacen("{}", &ctx.author().id.mention().to_string(), 1)
            } else {
                lang.join_success.clone()
            };
            ctx.send(
                poise::CreateReply::default()
                    .content(&message)
                    .ephemeral(true),
            )
            .await?;

            // The bot just entered the channel — announce its arrival with an
            // arrogant/insulting phrase (skipped when disabled, throttled, or
            // when the LLM misbehaves; and never announced twice when the bot
            // was already in the user's channel).
            if bot_in_user_channel {
                auto_join::speak_here_i_am(
                    ctx.serenity_context(),
                    ctx.data(),
                    guild_id,
                    channel_id,
                )
                .await;
            }
        }
        Err(e) => {
            log::error!("Failed to join voice channel: {:?}", e);
            let msg = match &e {
                VoiceConnectError::BotBusy(m) => m.clone(),
                VoiceConnectError::Failed(_) => lang.join_error.clone(),
            };
            ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                .await?;
        }
    }
    Ok(())
}

/// Leave channel
#[poise::command(slash_command, user_cooldown = 5)]
async fn leave(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] leave command invoked by user {}",
        guild_id,
        ctx.author().id
    );
    if let Err(e) = check_speak_permission(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    ctx.defer_ephemeral().await?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    if manager.get(guild_id).is_some() {
        let _ = manager.remove(guild_id).await;
        // Keep the background scanner from immediately re-joining the channel
        // after a manual /leave.
        auto_join::note_manual_leave(ctx.data(), guild_id).await;
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.leave_success)
                .ephemeral(true),
        )
        .await?;
    } else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
    }
    Ok(())
}

/// Stop playback.
#[poise::command(slash_command, user_cooldown = 5)]
async fn stop(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] stop command invoked by user {}",
        guild_id,
        ctx.author().id
    );
    if let Err(e) = check_speak_permission(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    ctx.defer_ephemeral().await?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    if let Some(handler) = manager.get(guild_id) {
        let mut handler = handler.lock().await;
        handler.stop();
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.stop_success)
                .ephemeral(true),
        )
        .await?;
    } else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
    }
    Ok(())
}

/// Repeat a sentence
#[poise::command(slash_command, user_cooldown = 1)]
async fn speak(
    ctx: Context<'_>,
    #[description = "The sentence to repeat"] text: String,
    #[description = "Voice to use (default: Google, or random)"]
    #[autocomplete = "voice_autocomplete"]
    voice: Option<String>,
    #[description = "Audio effect (default: none)"]
    #[autocomplete = "effect_autocomplete"]
    effect: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!("[GUILDID : {}] speak command invoked by user {} with text: {:?}, voice: {:?}, effect: {:?}", ctx.guild_id().unwrap(), ctx.author().id, text, voice, effect);
    if !check_guild_cooldown(ctx, false).await {
        return Ok(());
    }
    let (actual_voice, actual_effect) =
        match resolve_voice_and_effect(voice, effect, "Google").await {
            Ok(v) => v,
            Err("invalid_voice") => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_voice)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
            Err(_) => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_effect)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        };

    // Google TTS has a ~200 character limit; longer text silently fails or
    // returns truncated audio. Reject early with a clear user-facing message.
    if text.chars().count() > 200 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.text_too_long)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let Some(channel_id) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.must_be_in_voice.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] speak - text: {}, voice: {}, effect: {}",
        guild_id,
        text,
        actual_voice,
        actual_effect
    );
    ctx.defer_ephemeral().await?;
    if !connect_for_playback(ctx, channel_id).await? {
        return Ok(());
    }
    let queue_msg = get_queue_message(&lang).await;
    let initial_msg = ctx
        .data()
        .lang
        .generating_audio
        .replacen("{}", &text, 1)
        .replacen("{}", &queue_msg, 1);
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(initial_msg)
                .ephemeral(true),
        )
        .await?;

    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
        return Ok(());
    }

    let Some(tts_result) =
        generate_tts_or_report(ctx, &reply, &text, &actual_voice, &actual_effect).await
    else {
        return Ok(());
    };

    if let Err(e) = database::insert_sentence(&ctx.data().db_pool, &text).await {
        log::error!("Failed to insert sentence into database: {}", e);
    }

    log::info!("TTS file path: {}", tts_result.file_path);
    play_tts_result(
        ctx,
        &reply,
        guild_id,
        &handler_lock,
        &tts_result,
        &text,
        &text,
    )
    .await;

    Ok(())
}

/// Say a random sentence
#[poise::command(slash_command, user_cooldown = 1)]
async fn random(
    ctx: Context<'_>,
    #[description = "Voice to use (default: random between Google and cloned voices)"]
    #[autocomplete = "voice_autocomplete"]
    voice: Option<String>,
    #[description = "Text to search for"] text: Option<String>,
    #[description = "Audio effect (default: none)"]
    #[autocomplete = "effect_autocomplete"]
    effect: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!("[GUILDID : {}] random command invoked by user {} with voice: {:?}, text: {:?}, effect: {:?}", ctx.guild_id().unwrap(), ctx.author().id, voice, text, effect);
    if !check_guild_cooldown(ctx, false).await {
        return Ok(());
    }

    // Track whether the user explicitly specified a voice or effect.
    // The cached-MP3 shortcut below must only trigger when no effect will be
    // applied, because a cached file was generated without any effect filter.
    // With no effect selected /random defaults to "none", so the shortcut
    // fires for plain speech (a random voice with no effect).
    let voice_explicitly_set = voice.is_some();
    // /random picks a RANDOM voice when the user does not select one.
    let (actual_voice, actual_effect) =
        match resolve_voice_and_effect(voice, effect, "random").await {
            Ok(v) => v,
            Err("invalid_voice") => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_voice)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
            Err(_) => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_effect)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        };

    // Validate search text length (if provided) — the resulting sentence from
    // the database is already bounded, but an excessively long search query
    // is still wasteful and likely a user mistake.
    if let Some(t) = &text {
        if t.chars().count() > 200 {
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.text_too_long)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    }

    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let Some(channel_id) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.must_be_in_voice.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] random - voice: {}, text: {:?}",
        guild_id,
        actual_voice,
        text
    );
    ctx.defer_ephemeral().await?;
    if !connect_for_playback(ctx, channel_id).await? {
        return Ok(());
    }

    // When no voice is explicitly specified and SAVE_MP3_ON_DISK is true,
    // try to pick a random MP3 directly from the audios/ folder
    let save_mp3 = std::env::var("SAVE_MP3_ON_DISK")
        .unwrap_or_else(|_| "false".to_string())
        .to_lowercase()
        == "true";

    let mut cached_audio_path: Option<String> = None;
    // The cached-MP3 shortcut only makes sense when there is NO search text.
    // When the user passes a text to search, they expect a matching sentence
    // from the database — picking an unrelated random cached file would be
    // logically wrong (the audio wouldn't match their query).
    let has_search = text.as_ref().is_some_and(|t| !t.trim().is_empty());
    // The shortcut serves Google-voice files only (clone files are excluded
    // below), so it must not fire when /random picked a cloned voice.
    let voice_is_builtin = tts::AVAILABLE_VOICES.contains(&actual_voice.as_str());
    if !voice_explicitly_set
        && voice_is_builtin
        && actual_effect == "none"
        && save_mp3
        && !has_search
    {
        log::info!(
            "random: no voice/effect/search and SAVE_MP3_ON_DISK=true, scanning audios/ folder"
        );
        if let Ok(mut entries) = tokio::fs::read_dir("audios").await {
            let mut mp3_files = Vec::new();
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "mp3") {
                    if let Some(s) = path.to_str() {
                        // This shortcut only serves plain Google cache files
                        // named exactly "Google_<32-hex>.mp3"; effect variants
                        // ("Google_demon_<hash>.mp3") and clone files are
                        // excluded by the strict name check.
                        if is_plain_google_cache_file(s) {
                            mp3_files.push(s.to_string());
                        }
                    }
                }
            }
            if !mp3_files.is_empty() {
                let mut rng = rand::thread_rng();
                let chosen = mp3_files.choose(&mut rng).unwrap().clone();
                log::info!("random: picked cached MP3: {}", chosen);
                cached_audio_path = Some(chosen);
            } else {
                log::info!("random: no MP3 files found in audios/, falling back to Google TTS");
            }
        }
    }

    let queue_msg = get_queue_message(&lang).await;
    let initial_msg = ctx
        .data()
        .lang
        .searching_random
        .replacen("{}", &queue_msg, 1);
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(initial_msg)
                .ephemeral(true),
        )
        .await?;

    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
        return Ok(());
    }

    // If we found a cached MP3, play it directly without TTS generation
    if let Some(audio_path) = &cached_audio_path {
        // Derive a human-readable voice name from the filename token.
        // Filenames follow the pattern {voice_token}_[effect_]_{hash}.mp3
        // — extract the token and reverse-lookup the voice name for display.
        let voice_name = std::path::Path::new(audio_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("cached")
            .split('_')
            .next()
            .map(tts::get_voice_name_from_token)
            .unwrap_or_else(|| "Unknown".to_string());
        // Try to recover the original sentence text from ID3 tags.
        // Falls back to "Cached audio" if the file has no ID3 lyrics
        // (e.g., generated before ID3 tagging was added, or corrupted).
        let sentence_label =
            tts::read_id3_lyrics(audio_path).unwrap_or_else(|| "Cached audio".to_string());
        log::info!("Playing cached audio file: {}", audio_path);
        play_file_reply(
            ctx,
            &reply,
            guild_id,
            &handler_lock,
            audio_path,
            &sentence_label,
            &sentence_label,
            &voice_name,
        )
        .await;
        return Ok(());
    }

    // No cached audio found, fall back to normal TTS generation from database
    // sentences. Sampling happens in SQL (LIMIT 1) instead of loading all rows.
    let random_sentence = if let Some(t) = &text {
        if !t.trim().is_empty() {
            database::select_random_like_sentence(&ctx.data().db_pool, t).await?
        } else {
            database::select_random_sentence(&ctx.data().db_pool).await?
        }
    } else {
        database::select_random_sentence(&ctx.data().db_pool).await?
    };

    let Some(random_sentence) = random_sentence else {
        let msg = if let Some(t) = &text {
            if !t.trim().is_empty() {
                lang.no_sentence_with_text.replacen("{}", t, 1)
            } else {
                lang.no_sentence.clone()
            }
        } else {
            lang.no_sentence.clone()
        };
        reply_edit(ctx, &reply, (msg).to_string()).await;
        return Ok(());
    };

    // Record that this sentence was spoken (increments its usage_count). This
    // keeps the least-used-first ordering meaningful so the background
    // generator and /random don't keep landing on the same sentences.
    if let Err(e) = database::insert_sentence(&ctx.data().db_pool, &random_sentence).await {
        log::error!("random: failed to record sentence usage: {}", e);
    }

    // Google TTS silently fails or truncates on text longer than ~200 chars.
    // Database sentences are normally bounded, but /ask and /translate
    // responses can exceed this. Truncate only the spoken text.
    let tts_text: String = if random_sentence.chars().count() > 200 {
        let truncated: String = random_sentence.chars().take(200).collect();
        format!("{truncated}...")
    } else {
        random_sentence.clone()
    };

    let Some(tts_result) =
        generate_tts_or_report(ctx, &reply, &tts_text, &actual_voice, &actual_effect).await
    else {
        return Ok(());
    };
    log::info!("TTS file path: {}", tts_result.file_path);
    play_tts_result(
        ctx,
        &reply,
        guild_id,
        &handler_lock,
        &tts_result,
        &tts_text,
        &tts_text,
    )
    .await;

    Ok(())
}

/// Ask the AI a question
#[poise::command(slash_command, user_cooldown = 10)]
async fn ask(
    ctx: Context<'_>,
    #[description = "Question to ask"] text: String,
    #[description = "Voice to use (default: Google, or random)"]
    #[autocomplete = "voice_autocomplete"]
    voice: Option<String>,
    #[description = "Audio effect (default: none)"]
    #[autocomplete = "effect_autocomplete"]
    effect: Option<String>,
    #[description = "Reply with text only, without TTS/voice (default: false)"] text_only: Option<
        bool,
    >,
    #[description = "Use web search to enrich the answer (default: true)"] web_search: Option<bool>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] ask command invoked by user {} with text: {:?}",
        ctx.guild_id().unwrap(),
        ctx.author().id,
        text
    );
    if !check_guild_cooldown(ctx, true).await {
        return Ok(());
    }

    // Check if LLM is configured before doing anything else
    if !llm::is_configured() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.ask_not_configured)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let (actual_voice, actual_effect) =
        match resolve_voice_and_effect(voice, effect, "Google").await {
            Ok(v) => v,
            Err("invalid_voice") => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_voice)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
            Err(_) => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_effect)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        };

    if text.chars().count() > 500 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.ask_text_too_long)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let text_only = text_only.unwrap_or(false);
    let allow_web_search = web_search.unwrap_or(true);
    let channel_id = if text_only {
        None
    } else {
        let Some(channel_id) = ctx.guild().and_then(|guild| {
            guild
                .voice_states
                .get(&ctx.author().id)
                .and_then(|vs| vs.channel_id)
        }) else {
            reply_error(ctx, lang.must_be_in_voice.clone()).await;
            return Ok(());
        };
        Some(channel_id)
    };
    ctx.defer_ephemeral().await?;
    if let Some(channel_id) = channel_id {
        if !connect_for_playback(ctx, channel_id).await? {
            return Ok(());
        }
    }

    // Get the bot's current effective name for the LLM system prompt
    // (guild nickname, then global name, then username — never hardcoded).
    let bot_nickname = ctx
        .guild()
        .and_then(|g| {
            g.members
                .get(&ctx.cache().current_user().id)
                .and_then(|m| m.nick.clone())
        })
        .or_else(|| ctx.cache().current_user().global_name.clone())
        .unwrap_or_else(|| ctx.cache().current_user().name.clone());

    // Sample a bounded set of sentences for personality context.
    let db_sentences = llm::fetch_random_sentences(&ctx.data().db_pool, 30)
        .await
        .unwrap_or_default();

    // Fetch persistent conversation history for this guild so the LLM has
    // context that survives restarts.
    let history_rows = database::load_conversation_history(&ctx.data().db_pool, guild_id.get(), 20)
        .await
        .unwrap_or_else(|e| {
            log::warn!("ask: failed to load conversation history: {}", e);
            Vec::new()
        });
    let llm_history: Vec<llm::ConversationMessage> = history_rows
        .into_iter()
        .map(|(role, content)| llm::ConversationMessage { role, content })
        .collect();

    let queue_msg = get_queue_message(&lang).await;
    let initial_msg = ctx
        .data()
        .lang
        .ask_generating
        .replacen("{}", &text, 1)
        .replacen("{}", &queue_msg, 1);
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(initial_msg)
                .ephemeral(true),
        )
        .await?;

    // Query the LLM with database context and conversation history.
    let lang_code = ctx_lang_code(ctx).await;
    let llm_response = match llm::ask(
        &text,
        &db_sentences,
        &bot_nickname,
        &llm_history,
        allow_web_search,
        &lang_code,
    )
    .await
    {
        Ok(response) => response,
        Err(e) => {
            log::error!("[GUILDID : {}] ask - LLM failed: {}", guild_id, e);
            ctx.data()
                .error_tracker
                .record_error(&BotError::api_error("llm", &e, None));
            reply_edit(ctx, &reply, lang.ask_error.to_string()).await;
            return Ok(());
        }
    };

    // The LLM refused the request (JSON "refused" flag or refusal boilerplate).
    // Never speak the refusal boilerplate — tell the user in chat instead and
    // stop before TTS-generation, playback, or persistence.
    if llm::is_refusal_error(&llm_response) {
        log::warn!(
            "[GUILDID : {}] ask - LLM refused the request, not speaking it",
            guild_id
        );
        reply_edit(ctx, &reply, lang.ask_refused.to_string()).await;
        return Ok(());
    }

    log::info!(
        "[GUILDID : {}] ask - LLM response: {:?}",
        guild_id,
        llm_response
    );

    // Save the LLM response as a sentence in the database (like /speak does)
    if let Err(e) = database::insert_sentence(&ctx.data().db_pool, &llm_response).await {
        log::error!("Failed to insert LLM response into database: {}", e);
    }

    // Persist the user question and LLM response in conversation history so
    // the LLM has context across restarts. Keep only the newest 20 messages.
    if let Err(e) = database::append_conversation_messages(
        &ctx.data().db_pool,
        guild_id.get(),
        &[
            ("user", text.as_str()),
            ("assistant", llm_response.as_str()),
        ],
        20,
    )
    .await
    {
        log::error!("ask: failed to persist conversation history: {}", e);
    }

    // Text-only mode: return the answer in chat without requiring or touching
    // voice/TTS playback.
    if text_only {
        reply_edit(ctx, &reply, llm_response.clone()).await;
        return Ok(());
    }

    // Generate TTS for the LLM response (same flow as /speak)
    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
        return Ok(());
    }

    // Google TTS silently fails or truncates on text longer than ~200 chars.
    // The LLM response can be up to 500 chars, so truncate only the spoken
    // text while keeping the full response in the displayed message.
    let tts_text: String = if llm_response.chars().count() > 200 {
        let truncated: String = llm_response.chars().take(200).collect();
        format!("{truncated}...")
    } else {
        llm_response.clone()
    };

    let Some(tts_result) =
        generate_tts_or_report(ctx, &reply, &tts_text, &actual_voice, &actual_effect).await
    else {
        return Ok(());
    };
    log::info!("ask: TTS file path: {}", tts_result.file_path);
    play_tts_result(
        ctx,
        &reply,
        guild_id,
        &handler_lock,
        &tts_result,
        &llm_response,
        &llm_response,
    )
    .await;

    Ok(())
}

/// Translate text and speak it via TTS
#[poise::command(slash_command, user_cooldown = 10)]
async fn translate(
    ctx: Context<'_>,
    #[description = "Text to translate"] text: String,
    #[description = "Target language (e.g. en, it, fr, de, es)"] target_lang: String,
    #[description = "Voice to use (default: Google, or random)"]
    #[autocomplete = "voice_autocomplete"]
    voice: Option<String>,
    #[description = "Audio effect (default: none)"]
    #[autocomplete = "effect_autocomplete"]
    effect: Option<String>,
    #[description = "Reply with text only, without TTS/voice (default: false)"] text_only: Option<
        bool,
    >,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] translate command invoked by user {} with text: {:?}, target_lang: {}",
        ctx.guild_id().unwrap(),
        ctx.author().id,
        text,
        target_lang
    );
    if !check_guild_cooldown(ctx, true).await {
        return Ok(());
    }

    // Check if LLM is configured before doing anything else
    if !llm::is_configured() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.ask_not_configured)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let (actual_voice, actual_effect) =
        match resolve_voice_and_effect(voice, effect, "Google").await {
            Ok(v) => v,
            Err("invalid_voice") => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_voice)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
            Err(_) => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_effect)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        };

    if text.chars().count() > 500 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.ask_text_too_long)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let text_only = text_only.unwrap_or(false);
    let channel_id = if text_only {
        None
    } else {
        let Some(channel_id) = ctx.guild().and_then(|guild| {
            guild
                .voice_states
                .get(&ctx.author().id)
                .and_then(|vs| vs.channel_id)
        }) else {
            reply_error(ctx, lang.must_be_in_voice.clone()).await;
            return Ok(());
        };
        Some(channel_id)
    };
    ctx.defer_ephemeral().await?;
    if let Some(channel_id) = channel_id {
        if !connect_for_playback(ctx, channel_id).await? {
            return Ok(());
        }
    }

    let queue_msg = get_queue_message(&lang).await;
    let initial_msg = if text_only {
        ctx.data()
            .lang
            .translating
            .replacen("{}", &text, 1)
            .replacen("{}", &target_lang, 1)
            .replacen("{}", "", 1)
    } else {
        ctx.data()
            .lang
            .translating
            .replacen("{}", &text, 1)
            .replacen("{}", &target_lang, 1)
            .replacen("{}", &queue_msg, 1)
    };
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(initial_msg)
                .ephemeral(true),
        )
        .await?;

    // Use the LLM to translate the text
    let lang_code = ctx_lang_code(ctx).await;
    let translated = match llm::translate(&text, &target_lang, &lang_code).await {
        Ok(response) => response,
        Err(e) => {
            log::error!("[GUILDID : {}] translate - LLM failed: {}", guild_id, e);
            ctx.data()
                .error_tracker
                .record_error(&BotError::api_error("llm", &e, None));
            reply_edit(ctx, &reply, lang.ask_error.to_string()).await;
            return Ok(());
        }
    };

    log::info!(
        "[GUILDID : {}] translate - result: {:?}",
        guild_id,
        translated
    );

    // Save the translated text as a sentence in the database
    if let Err(e) = database::insert_sentence(&ctx.data().db_pool, &translated).await {
        log::error!("Failed to insert translated text into database: {}", e);
    }

    if text_only {
        let content = ctx
            .data()
            .lang
            .translate_result
            .replacen("{}", &target_lang, 1)
            .replacen("{}", &translated, 1);
        reply_edit(ctx, &reply, content).await;
        return Ok(());
    }

    // Generate TTS for the translated text
    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
        return Ok(());
    }

    // Google TTS silently fails or truncates on text longer than ~200 chars.
    // Truncate only the spoken text, keeping the full translation in the
    // displayed message (consistent with /random and /joke).
    let tts_text: String = if translated.chars().count() > 200 {
        let truncated: String = translated.chars().take(200).collect();
        format!("{truncated}...")
    } else {
        translated.clone()
    };

    let Some(tts_result) =
        generate_tts_or_report(ctx, &reply, &tts_text, &actual_voice, &actual_effect).await
    else {
        return Ok(());
    };
    log::info!("translate: TTS file path: {}", tts_result.file_path);
    play_tts_result(
        ctx,
        &reply,
        guild_id,
        &handler_lock,
        &tts_result,
        &translated,
        &translated,
    )
    .await;

    Ok(())
}

/// Tell a random joke fetched from JokeAPI (free, no API key needed).
#[poise::command(slash_command, user_cooldown = 10)]
async fn joke(
    ctx: Context<'_>,
    #[description = "Voice to use (default: Google, or random)"]
    #[autocomplete = "voice_autocomplete"]
    voice: Option<String>,
    #[description = "Audio effect (default: none)"]
    #[autocomplete = "effect_autocomplete"]
    effect: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] joke command invoked by user {}",
        ctx.guild_id().unwrap(),
        ctx.author().id
    );
    if !check_guild_cooldown(ctx, false).await {
        return Ok(());
    }

    let (actual_voice, actual_effect) =
        match resolve_voice_and_effect(voice, effect, "Google").await {
            Ok(v) => v,
            Err("invalid_voice") => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_voice)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
            Err(_) => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.invalid_effect)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        };

    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let Some(channel_id) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.must_be_in_voice.clone()).await;
        return Ok(());
    };
    ctx.defer_ephemeral().await?;
    if !connect_for_playback(ctx, channel_id).await? {
        return Ok(());
    }

    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(&lang.processing)
                .ephemeral(true),
        )
        .await?;

    // Fetch a joke from JokeAPI (free, no API key needed). JokeAPI has no
    // Italian jokes, so fetch English ones and translate to the configured
    // language via the LLM when needed (see below).
    // Filter out nsfw, religious, political, racist, sexist, explicit categories
    let joke_url = "https://v2.jokeapi.dev/joke/Any?lang=en&safe-mode&type=twopart&format=json";
    let joke_client = crate::http::client_with_timeout(15);
    let mut joke_text = match joke_client.get(joke_url).send().await {
        Ok(resp) => {
            if !resp.status().is_success() {
                log::error!("joke: JokeAPI returned status {}", resp.status());
                reply_edit(ctx, &reply, lang.joke_error.to_string()).await;
                return Ok(());
            }
            match resp.json::<serde_json::Value>().await {
                Ok(json) => {
                    // JokeAPI returns either:
                    // {"type":"twopart","setup":"...","delivery":"..."}
                    // {"type":"single","joke":"..."}
                    if json
                        .get("error")
                        .is_some_and(|e| e.as_bool().unwrap_or(false))
                    {
                        log::error!("joke: JokeAPI returned error: {:?}", json);
                        reply_edit(ctx, &reply, lang.joke_error.to_string()).await;
                        return Ok(());
                    }
                    let setup = json.get("setup").and_then(|s| s.as_str()).unwrap_or("");
                    let delivery = json.get("delivery").and_then(|d| d.as_str()).unwrap_or("");
                    let single = json.get("joke").and_then(|j| j.as_str()).unwrap_or("");
                    if !setup.is_empty() && !delivery.is_empty() {
                        format!("{}. {}", setup, delivery)
                    } else if !single.is_empty() {
                        single.to_string()
                    } else {
                        log::error!("joke: JokeAPI returned unexpected format: {:?}", json);
                        reply_edit(ctx, &reply, lang.joke_error.to_string()).await;
                        return Ok(());
                    }
                }
                Err(e) => {
                    log::error!("joke: failed to parse JokeAPI response: {}", e);
                    reply_edit(ctx, &reply, lang.joke_error.to_string()).await;
                    return Ok(());
                }
            }
        }
        Err(e) => {
            log::error!("joke: failed to fetch from JokeAPI: {}", e);
            reply_edit(ctx, &reply, lang.joke_error.to_string()).await;
            return Ok(());
        }
    };

    log::info!(
        "[GUILDID : {}] joke: fetched joke ({} chars)",
        guild_id,
        joke_text.len()
    );

    // JokeAPI only serves English + a few non-Italian languages. When the
    // configured language isn't English, translate the joke via the LLM so it
    // matches the guild language (falls back to the English joke if no LLM is
    // configured).
    let lang_code = ctx_lang_code(ctx).await;
    if lang_code != "eng" && llm::is_configured() {
        match llm::translate(&joke_text, "it", &lang_code).await {
            Ok(translated) => {
                log::info!(
                    "[GUILDID : {}] joke: translated to {} ({} chars)",
                    guild_id,
                    lang_code,
                    translated.len()
                );
                joke_text = translated;
            }
            Err(e) => log::warn!(
                "[GUILDID : {}] joke: failed to translate joke: {}",
                guild_id,
                e
            ),
        }
    }

    // Save the joke as a sentence in the database
    if let Err(e) = database::insert_sentence(&ctx.data().db_pool, &joke_text).await {
        log::error!("Failed to insert joke into database: {}", e);
    }

    // Google TTS silently fails or truncates on text longer than ~200 chars.
    // Jokes (especially setup + delivery) can exceed this, so truncate only
    // the spoken text to a safe length while keeping the full joke in the DB.
    let tts_text: String = if joke_text.chars().count() > 200 {
        let truncated: String = joke_text.chars().take(200).collect();
        format!("{truncated}...")
    } else {
        joke_text.clone()
    };

    // Generate TTS and play it
    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_edit(ctx, &reply, lang.bot_not_ready.to_string()).await;
        return Ok(());
    }

    let Some(tts_result) =
        generate_tts_or_report(ctx, &reply, &tts_text, &actual_voice, &actual_effect).await
    else {
        return Ok(());
    };
    log::info!("joke: TTS file path: {}", tts_result.file_path);
    play_tts_result(
        ctx,
        &reply,
        guild_id,
        &handler_lock,
        &tts_result,
        &tts_text,
        &tts_text,
    )
    .await;

    Ok(())
}

fn uptime_string() -> String {
    let boot = BOOT_TIME.get_or_init(std::time::Instant::now);
    let elapsed = boot.elapsed();
    let hours = elapsed.as_secs() / 3600;
    let mins = (elapsed.as_secs() % 3600) / 60;
    format!("{}h {}m", hours, mins)
}

fn last_call_label(lang: &lang::Lang, timestamp: u64) -> String {
    match metrics::age_seconds(timestamp) {
        None => lang.health_never.clone(),
        Some(secs) => lang.health_ago.replacen("{}", &secs.to_string(), 1),
    }
}

/// Show bot latency (database round-trip and Discord REST gateway lookup).
#[poise::command(slash_command, user_cooldown = 3)]
async fn ping(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let db_start = std::time::Instant::now();
    let db_ok = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&ctx.data().db_pool)
        .await
        .is_ok();
    let db_ms = db_start.elapsed().as_millis();
    let api_start = std::time::Instant::now();
    let api_ok = ctx.serenity_context().http.get_gateway().await.is_ok();
    let api_ms = api_start.elapsed().as_millis();
    let db_status = if db_ok {
        lang.health_ok.as_str()
    } else {
        lang.health_down.as_str()
    };
    let api_status = if api_ok {
        lang.health_ok.as_str()
    } else {
        lang.health_down.as_str()
    };
    let content = format!(
        "**{}**\n{}\n{}\n{}: {}",
        lang.ping_title,
        lang.ping_db
            .replacen("{}", &db_ms.to_string(), 1)
            .replacen("{}", db_status, 1),
        lang.ping_api
            .replacen("{}", &api_ms.to_string(), 1)
            .replacen("{}", api_status, 1),
        lang.stats_uptime,
        uptime_string()
    );
    ctx.send(
        poise::CreateReply::default()
            .content(content)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Show component health and runtime metrics without reading the logs.
#[poise::command(slash_command, user_cooldown = 5)]
async fn health(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;

    let db_start = std::time::Instant::now();
    let db_ok = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sentences")
        .fetch_one(&ctx.data().db_pool)
        .await
        .is_ok();
    let db_ms = db_start.elapsed().as_millis();
    let db_label = format!(
        "{} ({} ms)",
        if db_ok {
            lang.health_ok.as_str()
        } else {
            lang.health_down.as_str()
        },
        db_ms
    );

    let songbird_ready = songbird::get(ctx.serenity_context()).await.is_some();
    let mut queue_tracks: Option<usize> = None;
    if songbird_ready {
        if let Some(guild_id) = ctx.guild_id() {
            if let Some(manager) = songbird::get(ctx.serenity_context()).await {
                if let Some(handler_lock) = manager.get(guild_id) {
                    let handler = handler_lock.lock().await;
                    queue_tracks = Some(handler.queue().current_queue().len());
                }
            }
        }
    }
    let voice_label = format!(
        "{}{}",
        if songbird_ready {
            lang.health_ok.as_str()
        } else {
            lang.health_down.as_str()
        },
        queue_tracks
            .map(|count| format!("\n{}: {}", lang.health_queue, count))
            .unwrap_or_default()
    );

    let llm_label = if llm::is_configured() {
        let resting = llm::resting_report();
        if resting.is_empty() {
            format!(
                "{} — {} {}",
                lang.health_ok,
                llm::chain_len(),
                lang.model_label
            )
        } else {
            format!(
                "{} — {} {}\n{}",
                lang.health_ok,
                llm::chain_len(),
                lang.model_label,
                resting
            )
        }
    } else {
        lang.not_configured.clone()
    };

    let m = metrics::global();
    let metrics_label = format!(
        "{}\n{}\n{}",
        lang.health_commands_fmt
            .replacen("{}", &m.commands().to_string(), 1)
            .replacen("{}", &m.command_failures().to_string(), 1),
        lang.health_tts_fmt
            .replacen("{}", &m.tts_requests().to_string(), 1)
            .replacen("{}", &m.tts_cache_hits().to_string(), 1)
            .replacen("{}", &m.tts_failures().to_string(), 1),
        lang.health_llm_fmt
            .replacen("{}", &m.llm_requests().to_string(), 1)
            .replacen("{}", &m.llm_failures().to_string(), 1)
    );

    let breakdown = ctx.data().error_tracker.breakdown_summary();
    let errors_label = if breakdown.is_empty() {
        ctx.data().error_tracker.total_count().to_string()
    } else {
        format!(
            "{}\n{}",
            ctx.data().error_tracker.total_count(),
            clip_label(&breakdown, 1024)
        )
    };

    let embed = serenity::CreateEmbed::new()
        .title(&lang.health_title)
        .color(if db_ok && songbird_ready {
            0x57F287
        } else {
            0xED4245
        })
        .field(&lang.health_db, db_label, true)
        .field(&lang.health_voice, voice_label, true)
        .field(&lang.health_llm, llm_label, false)
        .field(
            &lang.health_last_llm,
            last_call_label(&lang, m.last_llm_at()),
            true,
        )
        .field(
            &lang.health_last_tts,
            last_call_label(&lang, m.last_tts_at()),
            true,
        )
        .field(&lang.health_metrics, metrics_label, false)
        .field(&lang.health_errors, errors_label, false)
        .timestamp(serenity::Timestamp::now());
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Show bot statistics: database, cache, system resources, and uptime.
#[poise::command(slash_command, user_cooldown = 10)]
async fn stats(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] stats command invoked by user {}",
        ctx.guild_id().unwrap(),
        ctx.author().id
    );
    ctx.defer_ephemeral().await?;

    // Database statistics
    let db_stats = database::get_db_statistics(&ctx.data().db_pool)
        .await
        .unwrap_or_else(|e| format!("Error: {}", e));

    // TTS cache size (count MP3 files in audios/ directory)
    let cache_info: String = match tokio::fs::read_dir("audios").await {
        Ok(mut entries) => {
            let mut count = 0u64;
            let mut size_bytes: u64 = 0;
            while let Ok(Some(entry)) = entries.next_entry().await {
                if entry.path().extension().is_some_and(|ext| ext == "mp3") {
                    count += 1;
                    if let Ok(meta) = entry.metadata().await {
                        size_bytes += meta.len();
                    }
                }
            }
            let size_mb = size_bytes as f64 / (1024.0 * 1024.0);
            format!("{} files ({:.1} MB)", count, size_mb)
        }
        Err(_) => "N/A".to_string(),
    };

    // System resources — read the cached values from the background sampler
    // (sample_system_stats_loop) instead of sampling inline, so /stats doesn't
    // block ~200ms on CPU sampling for every invocation.
    let (cpu_usage, ram_usage) = SYSTEM_STATS.lock().unwrap().unwrap_or((0.0, 0.0));

    // Uptime — based on the module-level BOOT_TIME set once at startup.
    let uptime = uptime_string();

    // LLM status
    let llm_status = if llm::is_configured() {
        // The chain: how many models (or provider surfaces) the bot may ask,
        // plus the ones currently resting after repeated failures.
        let count = llm::chain_len();
        let mut status = format!("{} {}", count, lang.model_label);
        let resting = llm::resting_report();
        if !resting.is_empty() {
            status.push_str(&format!("\n{resting}"));
        }
        status
    } else {
        lang.not_configured.clone()
    };

    let mut embed = serenity::CreateEmbed::new()
        .title(&lang.stats_title)
        .color(0x57F287)
        .field(&lang.stats_database, db_stats, false)
        .field(&lang.stats_cache, cache_info, true)
        .field(&lang.stats_uptime, uptime, true)
        .field(&lang.stats_cpu, format!("{:.1}%", cpu_usage), true)
        .field(&lang.stats_ram, format!("{:.1}%", ram_usage), true)
        .field(&lang.stats_llm, llm_status, true)
        .field(
            &lang.stats_errors,
            ctx.data().error_tracker.total_count().to_string(),
            true,
        );
    let breakdown = ctx.data().error_tracker.breakdown_summary();
    if !breakdown.is_empty() {
        embed = embed.field(
            &lang.stats_error_breakdown,
            clip_label(&breakdown, 1024),
            false,
        );
    }
    let recent: Vec<String> = ctx
        .data()
        .error_tracker
        .get_recent_errors(24)
        .into_iter()
        .rev()
        .take(5)
        .map(|(_ts, err)| clip_label(&format!("[{}] {}", err.kind(), err), 180))
        .collect();
    if !recent.is_empty() {
        embed = embed.field(&lang.stats_recent_errors, recent.join("\n"), false);
    }

    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Show help for all bot commands with interactive category buttons.
#[poise::command(slash_command, user_cooldown = 5)]
async fn help(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;

    let embed = serenity::CreateEmbed::new()
        .title(&lang.help_title)
        .description(&lang.help_description)
        .color(0x5865F2);

    let components = vec![serenity::CreateActionRow::Buttons(vec![
        serenity::CreateButton::new("help:voice")
            .label(&lang.help_button_voice)
            .style(serenity::ButtonStyle::Primary),
        serenity::CreateButton::new("help:ai")
            .label(&lang.help_button_ai)
            .style(serenity::ButtonStyle::Primary),
        serenity::CreateButton::new("help:admin")
            .label(&lang.help_button_admin)
            .style(serenity::ButtonStyle::Secondary),
        serenity::CreateButton::new("help:all")
            .label(&lang.help_button_all)
            .style(serenity::ButtonStyle::Success),
    ])];

    ctx.send(
        poise::CreateReply::default()
            .embed(embed)
            .components(components)
            .ephemeral(true),
    )
    .await?;

    Ok(())
}

/// Owner identity for voice cloning interactions. Discord users are namespaced
/// so the same voice name can exist per-user without collisions.
fn vc_owner(user_id: serenity::UserId) -> String {
    format!("discord:{}", user_id)
}

/// Create a cloned voice from an audio sample (MP3/WAV, 10-30s of speech).
#[poise::command(slash_command, user_cooldown = 10)]
async fn createvoice(
    ctx: Context<'_>,
    #[description = "Name of the voice to create (A-Z, 0-9, _ -)"] name: String,
    #[description = "Audio file with 10-30 seconds of clean voice (MP3 or WAV)"]
    sample: serenity::Attachment,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] createvoice invoked by user {} name={}",
        ctx.guild_id().unwrap(),
        ctx.author().id,
        name
    );

    if !tts::voiceclone_configured() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_not_configured)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if !tts::is_valid_clone_name(name.trim()) {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_invalid_name)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    ctx.defer_ephemeral().await?;
    let size = sample.size;
    if !(4_000..=12_000_000).contains(&size) {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_sample_invalid)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    match sample.download().await {
        Ok(bytes) => {
            use base64::Engine as _;
            let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            match tts::create_cloned_voice(name.trim(), &vc_owner(ctx.author().id), &audio_b64)
                .await
            {
                Ok(()) => {
                    let msg = lang.vc_created.replacen("{}", name.trim(), 1).replacen(
                        "{}",
                        name.trim(),
                        1,
                    );
                    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                        .await?;
                }
                Err(e) => {
                    let msg = if e.contains("already exists") {
                        lang.vc_exists.replacen("{}", name.trim(), 1)
                    } else if e.contains("could not decode")
                        || e.contains("too short")
                        || e.contains("between 4KB")
                    {
                        lang.vc_sample_invalid.clone()
                    } else if e.contains("invalid voice name") {
                        lang.vc_invalid_name.clone()
                    } else {
                        lang.vc_error.replacen("{}", &e, 1)
                    };
                    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                        .await?;
                }
            }
        }
        Err(e) => {
            log::error!("createvoice: sample download failed: {}", e);
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.vc_sample_invalid)
                    .ephemeral(true),
            )
            .await?;
        }
    }
    Ok(())
}

/// List all cloned voices registered on fish.audio.
#[poise::command(slash_command, user_cooldown = 5)]
async fn myvoices(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] myvoices invoked by user {}",
        ctx.guild_id().unwrap(),
        ctx.author().id
    );
    if !tts::voiceclone_configured() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_not_configured)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let voices = tts::list_cloned_voices().await.unwrap_or_default();
    if voices.is_empty() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_list_empty)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let me = vc_owner(ctx.author().id);
    let lines: Vec<String> = voices
        .iter()
        .map(|v| {
            let badge = if v.owner == me { "🟢" } else { "⚪" };
            format!("{} **{}** — `--voice {}`", badge, v.name, v.name)
        })
        .collect();
    let body = format!(
        "{}\n🟢 = tua (your own) / ⚪ = other users",
        lines.join("\n")
    );
    ctx.send(poise::CreateReply::default().content(body).ephemeral(true))
        .await?;
    Ok(())
}

/// Delete a previously cloned voice.
#[poise::command(slash_command, user_cooldown = 5)]
async fn deletevoice(
    ctx: Context<'_>,
    #[description = "Name of the voice to delete"] name: String,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] deletevoice invoked by user {} name={}",
        ctx.guild_id().unwrap(),
        ctx.author().id,
        name
    );
    if !tts::voiceclone_configured() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_not_configured)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let name = name.trim();
    // Verify the voice exists and belongs to the requester (admins may delete
    // anything; regular users only their own voices).
    let admin_id = env::var("ADMIN_ID").unwrap_or_default();
    let is_admin = ctx.author().id.to_string() == admin_id;
    let voices = tts::list_cloned_voices().await.unwrap_or_default();
    match voices.iter().find(|v| v.name == name) {
        None => {
            let msg = lang.vc_not_found.replacen("{}", name, 1);
            ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                .await?;
        }
        Some(v) => {
            if !is_admin && v.owner != vc_owner(ctx.author().id) {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.vc_owner_mismatch)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
            match tts::delete_cloned_voice(name, &v.owner).await {
                Ok(()) => {
                    let msg = lang.vc_deleted.replacen("{}", name, 1);
                    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                        .await?;
                }
                Err(e) => {
                    let msg = lang.vc_error.replacen("{}", &e, 1);
                    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                        .await?;
                }
            }
        }
    }
    Ok(())
}

/// Single authorization rule for `/clone`: the Discord guild owner or the
/// configured `ADMIN_ID`. No application-owner gate is layered on top, so the
/// documented "server owner" policy is the only one enforced.
fn is_clone_owner(
    author_id: serenity::UserId,
    guild_owner_id: serenity::UserId,
    configured_admin: Option<u64>,
) -> bool {
    author_id == guild_owner_id || configured_admin == Some(author_id.get())
}

/// Owner-only live voice-clone command.
///
/// Records the target user (who must be in the bot's voice channel) via
/// songbird's voice-receive until enough speech is captured, then forwards the
/// sample to fish.audio. Overwrites an existing voice of the same name.
/// Hidden from `/help` (`hide_in_help`) and from the Discord picker for
/// non-administrators (`default_member_permissions`); the body enforces the
/// single owner rule from [`is_clone_owner`].
#[poise::command(
    slash_command,
    user_cooldown = 10,
    hide_in_help,
    default_member_permissions = "ADMINISTRATOR"
)]
async fn clone(
    ctx: Context<'_>,
    #[description = "User to record"] user: serenity::UserId,
    #[description = "Name of the voice to save (overwrites if it exists)"] name: String,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] clone (live) invoked by user {} target={} name={}",
        ctx.guild_id().unwrap(),
        ctx.author().id,
        user,
        name
    );

    if !tts::voiceclone_configured() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_not_configured)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    // The CacheRef from ctx.guild() is !Send — extract what we need in this
    // scope and drop the guard before further awaits.
    let configured_admin = env::var("ADMIN_ID")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok());
    let (is_owner, target_channel): (bool, Option<u64>) = {
        let guild = ctx.guild().ok_or(lang.guild_not_found.as_str())?;
        let tc = guild
            .voice_states
            .get(&user)
            .and_then(|vs| vs.channel_id)
            .map(|c| c.get());
        let owner = is_clone_owner(ctx.author().id, guild.owner_id, configured_admin);
        (owner, tc)
    };
    if !is_owner {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_clone_not_owner)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let name = name.trim().to_string();
    if !tts::is_valid_clone_name(&name) {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_invalid_name)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    // The bot must be connected to a voice channel.
    let guild_id = ctx.guild_id().unwrap();
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.vc_clone_no_voice)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };

    // The target must be in the SAME channel the bot is connected to.
    let bot_channel: Option<u64> = handler_lock
        .try_lock()
        .ok()
        .and_then(|h| h.current_channel())
        .map(|c| c.0.get());
    match (bot_channel, target_channel) {
        (Some(bc), Some(tc)) if bc == tc => {}
        _ => {
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.vc_clone_user_not_in_channel)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    }

    ctx.defer_ephemeral().await?;

    // Register capture handlers on the driver. Voice receive requires the
    // decode config so ticks deliver PCM (not just packets). Hold the capture
    // lock across installation and the whole detached session so eavesdrop
    // cannot remove our handlers (and vice versa).
    let capture_guard = voice_capture::CAPTURE_LOCK.lock().await;
    let reply_message: Option<serenity::Message>;
    let sink: std::sync::Arc<voice_capture::RecordSink>;
    {
        let mut handler = handler_lock.lock().await;
        let cfg = {
            let mut c = handler.config().clone();
            c.decode_mode =
                songbird::driver::DecodeMode::Decode(songbird::driver::DecodeConfig::default());
            c
        };
        handler.set_config(cfg);

        let ssrc_map: voice_capture::SsrcMap = Default::default();
        sink = std::sync::Arc::new(voice_capture::RecordSink {
            samples: std::sync::Mutex::new(Vec::new()),
            done: std::sync::atomic::AtomicBool::new(false),
            deadline: std::time::Instant::now()
                + std::time::Duration::from_secs(voice_capture::MAX_RECORD_SECS),
        });

        handler.add_global_event(
            songbird::events::Event::Core(songbird::events::CoreEvent::SpeakingStateUpdate),
            voice_capture::SsrcTracker {
                map: ssrc_map.clone(),
            },
        );
        handler.add_global_event(
            songbird::events::Event::Core(songbird::events::CoreEvent::VoiceTick),
            voice_capture::CaptureHandler {
                target_user: user.get(),
                sink: sink.clone(),
                ssrc_map,
            },
        );

        // Notify the invoker and let the background recorder finish.
        let display_name = user.mention().to_string();
        let msg = lang
            .vc_clone_recording
            .replacen("{}", &display_name, 1)
            .replacen(
                "{}",
                &format!("{}", voice_capture::TARGET_SPEECH_SECS as u32),
                1,
            );
        let reply = ctx
            .send(poise::CreateReply::default().content(msg).ephemeral(true))
            .await?;
        // Grab the underlying message so the detached recorder task can edit
        // it with plain serenity (poise's ReplyHandle borrows the interaction).
        reply_message = match reply.message().await {
            Ok(m) => Some(m.into_owned()),
            Err(_) => None,
        };
    }
    // Spawn the recorder AFTER the Call guard is dropped (handler moved into
    // the task while nothing borrows it).
    let owner = vc_owner(ctx.author().id);
    let ctx_handle = ctx.serenity_context().clone();
    let name_clone = name.clone();
    let target_display = user.mention().to_string();
    tokio::spawn(async move {
        voice_capture_finish(
            ctx_handle,
            reply_message,
            handler_lock,
            sink,
            name_clone,
            owner,
            guild_id,
            target_display,
            capture_guard,
        )
        .await;
    });
    Ok(())
}

/// Background recorder loop: waits until the sink has enough speech (or the
/// deadline hits), then encodes + uploads the sample to fish.audio
/// fish.audio, reporting progress to the invoker's ephemeral reply.
#[allow(clippy::too_many_arguments)]
async fn voice_capture_finish(
    ctx: serenity::Context,
    reply_msg: Option<serenity::Message>,
    handler_lock: std::sync::Arc<tokio::sync::Mutex<songbird::Call>>,
    sink: std::sync::Arc<voice_capture::RecordSink>,
    voice_name: String,
    owner: String,
    guild_id: serenity::GuildId,
    target_display: String,
    _capture_guard: tokio::sync::MutexGuard<'static, ()>,
) {
    let target = voice_capture::TARGET_SPEECH_SECS;
    // The finish task only needs the vc_clone_* strings; rebuild Lang from the
    // process-wide LANG env (same as Lang::new()).
    let lang = lang::Lang::new();
    log::info!(
        "clone: recorder started for '{}' (target {:.0}s speech, max {}s wall)",
        voice_name,
        target,
        voice_capture::MAX_RECORD_SECS
    );

    let mut last_reported = 0.0f32;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        if sink.done.load(std::sync::atomic::Ordering::Relaxed)
            || std::time::Instant::now() >= sink.deadline
        {
            break;
        }
        let captured = sink.speech_secs();
        // Log the first sign of capture so "nothing happens" failures are
        // diagnosable: if this never fires, no decoded PCM is reaching the
        // sink (SSRC mapping or decode-mode problem).
        if captured > 0.0 && last_reported == 0.0 {
            log::info!(
                "clone: first audio captured for '{}' ({:.1}s so far)",
                voice_name,
                captured
            );
        }
        if captured >= target {
            log::info!(
                "clone: speech target reached for '{}' ({:.1}s), stopping capture",
                voice_name,
                captured
            );
            break;
        }
        if captured - last_reported >= 10.0 {
            last_reported = captured;
            log::info!(
                "clone: progress for '{}': {:.0}s / {:.0}s",
                voice_name,
                captured,
                target
            );
            // vc_clone_progress placeholders, in order: {:.0} captured secs,
            // {} target secs, {} display name.
            let msg = lang
                .vc_clone_progress
                .replacen("{:.0}", &format!("{:.0}", captured), 1)
                .replacen("{}", &format!("{}", target as u32), 1)
                .replacen("{}", &target_display, 1);
            // Ephemeral interaction responses can't be re-edited after the
            // token window; edit the original reply message instead (visible
            // as a normal message — acceptable for recorder progress).
            if let Some(mut m) = reply_msg.clone() {
                let _ = m
                    .edit(&ctx, serenity::EditMessage::new().content(msg))
                    .await;
            }
        }
    }

    // Stop capturing whatever happened.
    sink.done.store(true, std::sync::atomic::Ordering::Relaxed);
    {
        let mut handler = handler_lock.lock().await;
        handler.remove_all_global_events();
        // Global handler removal is all-or-nothing in songbird 0.6: restore
        // the diagnostics owned by playback right away.
        voice_health::reset_diagnostics(guild_id.get());
        voice_health::install_diagnostics(&mut handler, guild_id.get());
        // Restore the cheaper default decode mode.
        let mut cfg = handler.config().clone();
        cfg.decode_mode = songbird::driver::DecodeMode::Decrypt;
        handler.set_config(cfg);
    }

    let samples = sink.samples.lock().unwrap().clone();
    log::info!(
        "clone: capture finished for '{}': {:.1}s of audio ({} samples)",
        voice_name,
        samples.len() as f32 / 48000.0,
        samples.len()
    );
    if !voice_capture::has_speech(&samples) {
        log::warn!("clone: has_speech gate REJECTED the sample for '{}' (<5s loud audio captured — was the target actually speaking?)", voice_name);
        let msg = lang.vc_clone_no_speech.clone();
        edit_or_post(&ctx, &reply_msg, guild_id, msg).await;
        return;
    }

    let captured = samples.len() as f32 / 48000.0;
    let msg = lang
        .vc_clone_done
        .replacen("{:.1}", &format!("{:.1}", captured), 1)
        .replacen("{}", &voice_name, 1);
    edit_or_post(&ctx, &reply_msg, guild_id, msg).await;

    // 48kHz ticks → 24kHz MP3 for fish.audio.
    let mp3 = match voice_capture::encode_samples_to_mp3(&samples, 48000) {
        Ok(m) => m,
        Err(e) => {
            log::error!("clone: mp3 encode failed: {}", e);
            let msg = lang.vc_clone_failed.replacen("{}", &e, 1);
            edit_or_post(&ctx, &reply_msg, guild_id, msg).await;
            return;
        }
    };
    log::info!(
        "clone: sample encoded for '{}' ({} bytes mp3), uploading to fish.audio",
        voice_name,
        mp3.len()
    );

    use base64::Engine as _;
    let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&mp3);
    // Overwrite semantics: the create API replaces an existing same-name voice.
    match tts::create_cloned_voice(&voice_name, &owner, &audio_b64).await {
        Ok(()) => {
            log::info!(
                "clone: live recording cloned into voice '{}' (guild {})",
                voice_name,
                guild_id
            );
            let msg = lang
                .vc_created
                .replacen("{}", &voice_name, 1)
                .replacen("{}", &voice_name, 1);
            edit_or_post(&ctx, &reply_msg, guild_id, msg).await;
        }
        Err(e) => {
            log::error!("clone: fish.audio create failed: {}", e);
            let msg = lang.vc_clone_failed.replacen("{}", &e, 1);
            edit_or_post(&ctx, &reply_msg, guild_id, msg).await;
        }
    }
}

/// Edit the original reply message if available; otherwise post to the
/// command channel. Used from the detached recorder task (poise's
/// ReplyHandle borrows the interaction and can't be moved into 'static).
/// The channel fallback matters: the ephemeral reply's message fetch can fail
/// (interaction token expiry), and silently dropping progress/results made
/// /clone look like it "did nothing".
async fn edit_or_post(
    ctx: &serenity::Context,
    reply_msg: &Option<serenity::Message>,
    guild_id: serenity::GuildId,
    msg: String,
) {
    if let Some(mut m) = reply_msg.clone() {
        if m.edit(ctx, serenity::EditMessage::new().content(&msg))
            .await
            .is_ok()
        {
            return;
        }
        log::warn!(
            "clone: failed to edit the original reply message; falling back to a channel message"
        );
    }
    // Resolve the channel id synchronously and drop the cache guard before
    // any await: CacheRef borrows cache internals and is !Send, which would
    // poison the whole recorder future for tokio::spawn.
    let text_channel_id = ctx.cache.guild(guild_id).and_then(|guild| {
        guild
            .channels
            .iter()
            .find(|(_, c)| matches!(c.kind, serenity::ChannelType::Text))
            .map(|(id, _)| *id)
    });
    if let Some(id) = text_channel_id {
        let _ = id.say(ctx, &msg).await;
        return;
    }
    log::error!("clone: could not deliver message anywhere (no reply message and no text channel found): {}", msg);
}

/// Set the bot's playback volume (0-100)
#[poise::command(slash_command, user_cooldown = 5)]
async fn volume(
    ctx: Context<'_>,
    #[description = "Volume level (0-100, default: 100)"] level: Option<i64>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] volume command invoked by user {}",
        ctx.guild_id().unwrap(),
        ctx.author().id
    );
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().unwrap();
    let level = level.unwrap_or(100).clamp(0, 100);

    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.not_connected)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let handler = handler_lock.lock().await;

    // Songbird 0.6: set volume on the current playing track, and store it
    // per-guild so future tracks inherit the same volume level.
    // Volume is 0.0-1.0, Discord users think in 0-100.
    let volume = level as f32 / 100.0;
    if let Some(track) = handler.queue().current() {
        let _ = track.set_volume(volume);
    }
    set_guild_volume_in_memory(&ctx.data().volume, guild_id, volume);
    if let Err(e) = database::set_guild_volume(&ctx.data().db_pool, guild_id.get(), volume).await {
        log::warn!(
            "volume: failed to persist volume for guild {}: {}",
            guild_id,
            e
        );
    }
    log::info!(
        "[GUILDID : {}] volume set to {}% ({})",
        guild_id,
        level,
        volume
    );

    let msg = ctx
        .data()
        .lang
        .volume_set
        .replacen("{}", &level.to_string(), 1);
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Audio playback from the input audio
#[poise::command(slash_command, user_cooldown = 5)]
async fn audio(
    ctx: Context<'_>,
    #[description = "Audio file (mp3, wav, ogg, m4a, flac)"] audio: serenity::Attachment,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] audio command invoked by user {} with filename: {}",
        guild_id,
        ctx.author().id,
        audio.filename
    );

    // Run all lightweight validation before acknowledging the interaction so a
    // failure can be reported with a normal reply instead of leaving the user
    // stuck on a stale "processing" message.
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }

    let allowed_extensions = ["mp3", "wav", "ogg", "m4a", "flac"];
    let ext = audio
        .filename
        .split('.')
        .next_back()
        .unwrap_or("")
        .to_lowercase();
    if !allowed_extensions.contains(&ext.as_str()) {
        reply_error(ctx, lang.invalid_extension.clone()).await;
        return Ok(());
    }

    // Reject oversized attachments before downloading to prevent memory/disk
    // exhaustion. The limit is configurable via MAX_AUDIO_FILE_SIZE_MB (default 25).
    let max_size_mb: u64 = env::var("MAX_AUDIO_FILE_SIZE_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(25);
    let max_size_bytes = max_size_mb * 1024 * 1024;
    if u64::from(audio.size) > max_size_bytes {
        log::warn!(
            "[GUILDID : {}] audio - file too large: {} bytes (limit {})",
            guild_id,
            audio.size,
            max_size_bytes
        );
        let msg = ctx
            .data()
            .lang
            .file_too_large
            .replacen("{}", &max_size_mb.to_string(), 1);
        reply_error(ctx, msg).await;
        return Ok(());
    }

    let Some(channel_id) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.must_be_in_voice.clone()).await;
        return Ok(());
    };

    ctx.defer_ephemeral().await?;
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(&lang.processing)
                .ephemeral(true),
        )
        .await?;

    // Smart voice connection: never interrupt playback in another channel and
    // never play in the wrong channel — report Busy instead.
    if let Err(e) = connect_bot_by_voice_client(ctx, channel_id, ctx.author().id).await {
        log::warn!(
            "[GUILDID : {}] audio - voice connect failed: {}",
            guild_id,
            e
        );
        reply_edit(ctx, &reply, e.to_string()).await;
        return Ok(());
    }

    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
        return Ok(());
    }

    log::info!(
        "[GUILDID : {}] audio - filename: {}",
        guild_id,
        audio.filename
    );

    // Compute queue metrics once and reuse for both the initial and final message
    // so the user sees consistent values (sysinfo CPU/RAM can fluctuate between calls).
    let queue_status = get_queue_message(&lang).await;

    let temp_dir = std::env::var("TMP_DIR").unwrap_or_else(|_| "/tmp/discord-llm-bot".to_string());
    let safe_filename = std::path::Path::new(&audio.filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.mp3");
    // Prefix with a UUID to prevent concurrent uploads with the same filename
    // from overwriting each other's temp file while playback is in progress.
    let file_path = format!("{}/{}_{}", temp_dir, uuid::Uuid::new_v4(), safe_filename);

    // Download the attachment with proper error handling. Use the shared
    // IPv4-only client and enforce the size cap while streaming as well as on
    // the declared size (above).
    let download_client = crate::http::client_with_timeout(30);
    let bytes = match download_client.get(&audio.url).send().await {
        Ok(resp) => {
            let declared = resp.content_length();
            if declared.is_some_and(|len| len as usize > max_size_bytes as usize) {
                log::warn!(
                    "[GUILDID : {}] audio - content-length exceeds limit: {:?}",
                    guild_id,
                    declared
                );
                let msg =
                    ctx.data()
                        .lang
                        .file_too_large
                        .replacen("{}", &max_size_mb.to_string(), 1);
                reply_edit(ctx, &reply, msg).await;
                return Ok(());
            }
            match read_response_capped(resp, max_size_bytes as usize).await {
                Ok(b) => b,
                Err("too_large") => {
                    let msg =
                        ctx.data()
                            .lang
                            .file_too_large
                            .replacen("{}", &max_size_mb.to_string(), 1);
                    reply_edit(ctx, &reply, msg).await;
                    return Ok(());
                }
                Err(_) => {
                    log::error!(
                        "[GUILDID : {}] audio - failed to read attachment bytes",
                        guild_id
                    );
                    reply_edit(ctx, &reply, lang.audio_download_failed.clone()).await;
                    return Ok(());
                }
            }
        }
        Err(e) => {
            log::error!(
                "[GUILDID : {}] audio - failed to download attachment: {}",
                guild_id,
                e
            );
            reply_edit(ctx, &reply, lang.audio_download_failed.clone()).await;
            return Ok(());
        }
    };

    if bytes.is_empty() {
        log::warn!(
            "[GUILDID : {}] audio - downloaded attachment is empty",
            guild_id
        );
        reply_edit(ctx, &reply, lang.audio_download_failed.clone()).await;
        return Ok(());
    }

    if let Err(e) = tokio::fs::create_dir_all(&temp_dir).await {
        log::error!(
            "[GUILDID : {}] audio - failed to create temp dir {}: {}",
            guild_id,
            temp_dir,
            e
        );
        reply_edit(ctx, &reply, lang.audio_download_failed.clone()).await;
        return Ok(());
    }
    if let Err(e) = tokio::fs::write(&file_path, &bytes).await {
        log::error!(
            "[GUILDID : {}] audio - failed to write temp file {}: {}",
            guild_id,
            file_path,
            e
        );
        reply_edit(ctx, &reply, lang.audio_download_failed.clone()).await;
        return Ok(());
    }

    // Register cleanup immediately after the file exists so a playback
    // failure can never leave an orphan in TMP_DIR.
    schedule_temp_fallback_cleanup(&file_path, 6 * 60 * 60);

    // Play audio using Songbird's built-in FFmpeg decoder
    if let Err(e) = play_audio_with_ffmpeg_pipe(&ctx, &file_path, "Custom Audio").await {
        log::error!("[GUILDID : {}] audio - playback failed: {}", guild_id, e);
        cleanup_temp_audio_if_unreferenced(&file_path).await;
        reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
        return Ok(());
    }

    log::info!("Audio playback started in guild {}", guild_id);

    let components = playback_components(&file_path);

    // Edit the reply with Play/Stop buttons. Use match instead of ? so
    // that an expired interaction token doesn't propagate to on_error
    // as "Unknown interaction" — the audio already played successfully.
    let response_content = format!("{}{}", lang.audio_playback, queue_status);

    match reply
        .edit(
            ctx,
            poise::CreateReply::default()
                .content(&response_content)
                .components(components)
                .ephemeral(true),
        )
        .await
    {
        Ok(_) => {}
        Err(e) => {
            let e_str = e.to_string();
            if e_str.contains("Unknown interaction") || e_str.contains("already been acknowledged")
            {
                log::debug!(
                    "audio: reply.edit failed (interaction expired, audio already played): {}",
                    e_str
                );
            } else {
                log::warn!("audio: reply.edit failed: {}", e_str);
            }
        }
    }

    Ok(())
}

/// Build the embed + button row for the current page of a soundboard session.
/// Shared by the /soundboard command and the pagination component handler.
fn soundboard_view(
    session: &soundboard::SoundboardSession,
    session_id: &str,
    lang: &lang::Lang,
) -> (serenity::CreateEmbed, Vec<serenity::CreateActionRow>) {
    let total = session.items.len();
    let (page, start, end, total_pages) = soundboard::page_bounds(total, session.page);

    let mut desc = String::new();
    for (i, item) in session.items[start..end].iter().enumerate() {
        let star = if item.favorite { "⭐ " } else { "" };
        desc.push_str(&format!("**{}.** {}{}\n", i + 1, star, item.title));
    }
    desc.push_str(
        &lang
            .sb_results_footer
            .replacen("{}", &(start + 1).to_string(), 1)
            .replacen("{}", &end.to_string(), 1)
            .replacen("{}", &total.to_string(), 1)
            .replacen("{}", &(page + 1).to_string(), 1)
            .replacen("{}", &total_pages.to_string(), 1),
    );

    let effect_label = if session.effect == "none" {
        lang.sb_effect_none.clone()
    } else {
        session.effect.clone()
    };
    desc.push_str(&format!(
        "\n{}",
        lang.sb_effect_label.replacen("{}", &effect_label, 1)
    ));

    let embed = serenity::CreateEmbed::new()
        .title(format!("🔊 Soundboard: {}", session.query))
        .description(desc)
        .color(0x5865F2);

    // Sound buttons (one per result on this page).
    let mut sound_buttons = Vec::new();
    for i in start..end {
        let label = if session.items[i].title.chars().count() > 80 {
            let s: String = session.items[i].title.chars().take(80).collect();
            format!("{}…", s)
        } else {
            session.items[i].title.clone()
        };
        sound_buttons.push(
            serenity::CreateButton::new(format!("sb:play:{}:{}", session_id, i))
                .label(label)
                .style(serenity::ButtonStyle::Primary),
        );
    }

    // Favorite toggles (one per result on this page).
    let mut fav_buttons = Vec::new();
    for i in start..end {
        let number = i - start + 1;
        let (label, style) = if session.items[i].favorite {
            (
                lang.sb_fav_button.replacen("{}", &number.to_string(), 1),
                serenity::ButtonStyle::Success,
            )
        } else {
            (
                lang.sb_unfav_button.replacen("{}", &number.to_string(), 1),
                serenity::ButtonStyle::Secondary,
            )
        };
        fav_buttons.push(
            serenity::CreateButton::new(format!("sb:fav:{}:{}", session_id, i))
                .label(label)
                .style(style),
        );
    }

    // Navigation row (prev / page indicator / next / close).
    let prev = serenity::CreateButton::new(format!("sb:prev:{}", session_id))
        .label(&lang.sb_prev_button)
        .style(serenity::ButtonStyle::Secondary)
        .disabled(page == 0);
    let next = serenity::CreateButton::new(format!("sb:next:{}", session_id))
        .label(&lang.sb_next_button)
        .style(serenity::ButtonStyle::Secondary)
        .disabled(page + 1 >= total_pages);
    let close = serenity::CreateButton::new(format!("sb:close:{}", session_id))
        .label(&lang.sb_close_button)
        .style(serenity::ButtonStyle::Danger);

    let rows = vec![
        serenity::CreateActionRow::Buttons(sound_buttons),
        serenity::CreateActionRow::Buttons(fav_buttons),
        serenity::CreateActionRow::Buttons(vec![prev, next, close]),
    ];

    (embed, rows)
}

/// Soundboard: search MyInstants sounds and play one in voice.
#[poise::command(slash_command, user_cooldown = 5)]
async fn soundboard(
    ctx: Context<'_>,
    #[description = "What to search on MyInstants (required)"] search: String,
    #[description = "Audio effect (optional, default: none)"]
    #[autocomplete = "effect_autocomplete"]
    effect: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] soundboard command invoked by user {} with search: {:?}, effect: {:?}",
        ctx.guild_id().unwrap(),
        ctx.author().id,
        search,
        effect
    );

    if search.trim().is_empty() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.sb_search_required)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if search.trim().chars().count() > 200 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.sb_query_too_long)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let guild_id = ctx.guild_id().unwrap().get();
    let effect = match effect {
        Some(effect) => effect,
        None => database::get_soundboard_last_effect(
            &ctx.data().db_pool,
            guild_id,
            ctx.author().id.get(),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "none".to_string()),
    };
    let actual_effect = if effect == "random" {
        crate::audio_effects::random_effect().to_string()
    } else {
        effect
    };
    if !crate::audio_effects::is_valid_effect(&actual_effect) {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.invalid_effect)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if let Err(e) = database::set_soundboard_last_effect(
        &ctx.data().db_pool,
        guild_id,
        ctx.author().id.get(),
        &actual_effect,
    )
    .await
    {
        log::warn!("soundboard: failed to persist last effect: {}", e);
    }

    ctx.defer_ephemeral().await?;

    // Merge guild-local uploads matching the query with MyInstants results.
    let query_lower = search.trim().to_lowercase();
    let mut items: Vec<soundboard::SoundItem> = Vec::new();
    if let Ok(uploads) = database::list_soundboard_uploads(&ctx.data().db_pool, guild_id).await {
        for upload in uploads {
            if upload.name.to_lowercase().contains(&query_lower) {
                items.push(soundboard::local_item(
                    upload.id,
                    upload.name,
                    upload.file_path,
                ));
            }
        }
    }
    match soundboard::search(search.trim()).await {
        Ok(remote) => items.extend(remote),
        Err(e) => {
            if items.is_empty() {
                ctx.send(
                    poise::CreateReply::default()
                        .content(format!("⚠️ {}", e))
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        }
    }
    if items.is_empty() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.sb_no_sounds)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let favorites =
        database::list_soundboard_favorites(&ctx.data().db_pool, guild_id, ctx.author().id.get())
            .await
            .unwrap_or_default();
    soundboard::apply_favorites(&mut items, &favorites);

    let session_id = format!("{}", uuid::Uuid::new_v4().simple());
    let session = soundboard::SoundboardSession {
        query: search.trim().to_string(),
        items,
        page: 0,
        effect: actual_effect,
        guild_id,
        user_id: ctx.author().id.get(),
        created_at: std::time::Instant::now(),
    };
    {
        let mut sessions = ctx.data().soundboard_sessions.lock().unwrap();
        let now = std::time::Instant::now();
        // Evict stale sessions (user never interacted), then if we're still at
        // capacity evict the oldest so memory stays bounded.
        sessions.retain(|_, s| now.duration_since(s.created_at) < soundboard::SESSION_TTL);
        if sessions.len() >= soundboard::MAX_SESSIONS {
            if let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone())
            {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(session_id.clone(), session);
    }

    let (embed, rows) = {
        let sessions = ctx.data().soundboard_sessions.lock().unwrap();
        let session = sessions.get(&session_id).unwrap();
        soundboard_view(session, &session_id, &lang)
    };

    ctx.send(
        poise::CreateReply::default()
            .embed(embed)
            .components(rows)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Upload a local audio file to this server's soundboard.
#[poise::command(slash_command, rename = "soundupload", user_cooldown = 5)]
async fn sound_upload(
    ctx: Context<'_>,
    #[description = "Audio file (mp3, wav, ogg, flac)"] audio: serenity::Attachment,
    #[description = "Optional sound name (default: file name)"] name: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let max_mb: u64 = env::var("SOUNDBOARD_UPLOAD_MAX_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let max_bytes = (max_mb as usize).saturating_mul(1024 * 1024);
    if audio.size as usize > max_bytes {
        reply_error(
            ctx,
            lang.sb_upload_too_large
                .replacen("{}", &max_mb.to_string(), 1),
        )
        .await;
        return Ok(());
    }
    let raw_name = match name {
        Some(value) => value,
        None => std::path::Path::new(&audio.filename)
            .file_stem()
            .and_then(|v| v.to_str())
            .unwrap_or("")
            .to_string(),
    };
    let Some(sound_name) = soundboard::sanitize_upload_name(&raw_name) else {
        reply_error(ctx, lang.sb_upload_name_invalid.clone()).await;
        return Ok(());
    };
    ctx.defer_ephemeral().await?;
    let client = crate::http::client_with_timeout(30);
    let bytes = match client.get(&audio.url).send().await {
        Ok(resp) if resp.status().is_success() => match read_response_capped(resp, max_bytes).await
        {
            Ok(bytes) => bytes,
            Err("too_large") => {
                reply_error(
                    ctx,
                    lang.sb_upload_too_large
                        .replacen("{}", &max_mb.to_string(), 1),
                )
                .await;
                return Ok(());
            }
            Err(_) => {
                reply_error(
                    ctx,
                    lang.sb_upload_failed.replacen("{}", "download failed", 1),
                )
                .await;
                return Ok(());
            }
        },
        Ok(resp) => {
            reply_error(
                ctx,
                lang.sb_upload_failed
                    .replacen("{}", &resp.status().to_string(), 1),
            )
            .await;
            return Ok(());
        }
        Err(e) => {
            reply_error(ctx, lang.sb_upload_failed.replacen("{}", &e.to_string(), 1)).await;
            return Ok(());
        }
    };
    let Some(ext) = soundboard::detect_audio_extension(&bytes) else {
        reply_error(ctx, lang.sb_upload_empty.clone()).await;
        return Ok(());
    };
    let upload_root =
        env::var("SOUNDBOARD_UPLOAD_DIR").unwrap_or_else(|_| "config/soundboard".to_string());
    let guild_dir = format!("{}/{}", upload_root, guild_id.get());
    if let Err(e) = tokio::fs::create_dir_all(&guild_dir).await {
        reply_error(ctx, lang.sb_upload_failed.replacen("{}", &e.to_string(), 1)).await;
        return Ok(());
    }
    let file_path = format!("{}/{}.{}", guild_dir, uuid::Uuid::new_v4().simple(), ext);
    if let Err(e) = tokio::fs::write(&file_path, &bytes).await {
        reply_error(ctx, lang.sb_upload_failed.replacen("{}", &e.to_string(), 1)).await;
        return Ok(());
    }
    if let Ok(Some(old_path)) =
        database::delete_soundboard_upload(&ctx.data().db_pool, guild_id.get(), &sound_name).await
    {
        if old_path != file_path && !path_has_active_play_token(&old_path) {
            let _ = tokio::fs::remove_file(&old_path).await;
        }
    }
    if let Err(e) = database::upsert_soundboard_upload(
        &ctx.data().db_pool,
        guild_id.get(),
        &sound_name,
        &file_path,
        ctx.author().id.get(),
        now_unix(),
    )
    .await
    {
        let _ = tokio::fs::remove_file(&file_path).await;
        reply_error(ctx, lang.sb_upload_failed.replacen("{}", &e.to_string(), 1)).await;
        return Ok(());
    }
    ctx.send(
        poise::CreateReply::default()
            .content(lang.sb_upload_saved.replacen("{}", &sound_name, 1))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Preview a soundboard sound (with an optional effect) as an audio attachment.
#[poise::command(slash_command, rename = "soundpreview", user_cooldown = 5)]
async fn sound_preview(
    ctx: Context<'_>,
    #[description = "Sound name or MyInstants search"] search: String,
    #[description = "Audio effect (default: your last effect)"] effect: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let search = search.trim();
    if search.is_empty() || search.chars().count() > 200 {
        reply_error(ctx, lang.sb_search_required.clone()).await;
        return Ok(());
    }
    let effect = match effect {
        Some(value) => value,
        None => database::get_soundboard_last_effect(
            &ctx.data().db_pool,
            guild_id.get(),
            ctx.author().id.get(),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "none".to_string()),
    };
    let actual_effect = if effect == "random" {
        crate::audio_effects::random_effect().to_string()
    } else {
        effect
    };
    if !crate::audio_effects::is_valid_effect(&actual_effect) {
        reply_error(ctx, lang.invalid_effect.clone()).await;
        return Ok(());
    }
    let _ = database::set_soundboard_last_effect(
        &ctx.data().db_pool,
        guild_id.get(),
        ctx.author().id.get(),
        &actual_effect,
    )
    .await;
    ctx.defer_ephemeral().await?;

    let query_lower = search.to_lowercase();
    let mut title: Option<String> = None;
    let mut bytes: Option<Vec<u8>> = None;
    if let Ok(uploads) =
        database::list_soundboard_uploads(&ctx.data().db_pool, guild_id.get()).await
    {
        if let Some(upload) = uploads
            .into_iter()
            .find(|u| u.name.to_lowercase().contains(&query_lower))
        {
            match tokio::fs::read(&upload.file_path).await {
                Ok(data) => {
                    title = Some(upload.name);
                    bytes = Some(data);
                }
                Err(e) => {
                    reply_error(
                        ctx,
                        lang.sb_preview_failed.replacen("{}", &e.to_string(), 1),
                    )
                    .await;
                    return Ok(());
                }
            }
        }
    }
    if bytes.is_none() {
        if let Ok(items) = soundboard::search(search).await {
            if let Some(item) = items.into_iter().next() {
                let client = crate::http::client_with_timeout(20);
                match client
                    .get(&item.url)
                    .header("User-Agent", "Mozilla/5.0 (discord-llm-bot soundboard)")
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => {
                        if let Ok(data) = read_response_capped(resp, 8 * 1024 * 1024).await {
                            title = Some(item.title);
                            bytes = Some(data);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let Some(bytes) = bytes else {
        reply_error(ctx, lang.sb_no_sounds.clone()).await;
        return Ok(());
    };
    let title = title.unwrap_or_else(|| search.to_string());
    let temp_dir = env::var("TMP_DIR").unwrap_or_else(|_| "/tmp/discord-llm-bot".to_string());
    let _ = tokio::fs::create_dir_all(&temp_dir).await;
    let ext = soundboard::detect_audio_extension(&bytes).unwrap_or("mp3");
    let base_path = format!(
        "{}/sb_prev_{}.{}",
        temp_dir,
        uuid::Uuid::new_v4().simple(),
        ext
    );
    if let Err(e) = tokio::fs::write(&base_path, &bytes).await {
        reply_error(
            ctx,
            lang.sb_preview_failed.replacen("{}", &e.to_string(), 1),
        )
        .await;
        return Ok(());
    }
    let out_path = if actual_effect == "none" {
        base_path.clone()
    } else {
        let out = format!(
            "{}/sb_prev_eff_{}.mp3",
            temp_dir,
            uuid::Uuid::new_v4().simple()
        );
        match crate::audio_effects::compress_and_save_mp3_with_effect(bytes, &out, &actual_effect)
            .await
        {
            Ok(_) => {
                let _ = tokio::fs::remove_file(&base_path).await;
                out
            }
            Err(e) => {
                reply_error(
                    ctx,
                    lang.sb_preview_failed.replacen("{}", &e.to_string(), 1),
                )
                .await;
                return Ok(());
            }
        }
    };
    let effect_label = if actual_effect == "none" {
        lang.sb_effect_none.clone()
    } else {
        actual_effect.clone()
    };
    let attachment = serenity::CreateAttachment::path(&out_path).await?;
    let content =
        lang.sb_preview_caption
            .replacen("{}", &title, 1)
            .replacen("{}", &effect_label, 1);
    ctx.send(
        poise::CreateReply::default()
            .content(content)
            .attachment(attachment)
            .ephemeral(true),
    )
    .await?;
    schedule_temp_fallback_cleanup(&out_path, 10 * 60);
    Ok(())
}

/// Show soundboard cache statistics or clean cached files (admin only).
#[poise::command(slash_command, rename = "soundcleanup", user_cooldown = 5)]
async fn sound_cleanup(
    ctx: Context<'_>,
    #[description = "Remove cached files older than N hours (0 = all unused; omit for stats)"]
    older_than_hours: Option<u64>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        reply_error(ctx, lang.access_admin_only.clone()).await;
        return Ok(());
    }
    let temp_dir = env::var("TMP_DIR").unwrap_or_else(|_| "/tmp/discord-llm-bot".to_string());
    let cache_dir = format!("{}/soundboard", temp_dir);
    if let Some(hours) = older_than_hours {
        let mut entries = match tokio::fs::read_dir(&cache_dir).await {
            Ok(e) => e,
            Err(_) => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(
                            lang.sb_cleanup_stats
                                .replacen("{}", "0", 1)
                                .replacen("{:.1}", "0.0", 1),
                        )
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        };
        let cutoff = std::time::Duration::from_secs(hours.saturating_mul(3600));
        let mut removed = 0u64;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let meta = match entry.metadata().await {
                Ok(m) if m.is_file() => m,
                _ => continue,
            };
            let path_str = path.to_string_lossy().to_string();
            if path_has_active_play_token(&path_str) || path_is_looped(&path_str) {
                continue;
            }
            let age = std::time::SystemTime::now()
                .duration_since(meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH))
                .unwrap_or_default();
            if hours > 0 && age < cutoff {
                continue;
            }
            if tokio::fs::remove_file(&path).await.is_ok() {
                removed += 1;
            }
        }
        let (files, _bytes) = soundboard_cache_stats(&cache_dir).await;
        let message = lang
            .sb_cleanup_removed
            .replacen("{}", &removed.to_string(), 1)
            .replacen("{}", &files.to_string(), 1);
        ctx.send(
            poise::CreateReply::default()
                .content(message)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let (files, bytes) = soundboard_cache_stats(&cache_dir).await;
    let mb = bytes as f64 / (1024.0 * 1024.0);
    let message = lang
        .sb_cleanup_stats
        .replacen("{}", &files.to_string(), 1)
        .replacen("{:.1}", &format!("{:.1}", mb), 1);
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Return `(file_count, total_bytes)` for a directory (ignored on error).
async fn soundboard_cache_stats(dir: &str) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(e) => e,
        Err(_) => return (0, 0),
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Ok(meta) = entry.metadata().await {
            if meta.is_file() {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    (files, bytes)
}

/// Download a MyInstants sound and play it in the user's voice channel, with
/// an optional ffmpeg effect applied. Returns a user-facing message on success
/// or an error string on failure.
async fn play_soundboard_item(
    ctx: &serenity::Context,
    data: &Data,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
    url: &str,
    effect: &str,
    local_id: Option<i64>,
) -> Result<String, String> {
    let lang = lang_for_guild(data, Some(guild_id)).await;
    // Resolve the user's current voice channel.
    let channel_id = ctx
        .cache
        .guild(guild_id)
        .and_then(|g| g.voice_states.get(&user_id).and_then(|vs| vs.channel_id))
        .ok_or_else(|| lang.must_be_in_voice.clone())?;

    // Verify the bot has connect + speak permission in the target channel so a
    // permission failure gives a clear message instead of a silent failed join.
    let has_perms = match channel_id.to_channel(ctx).await {
        Ok(serenity::Channel::Guild(gc)) =>
        {
            #[allow(deprecated)]
            gc.permissions_for_user(&ctx.cache, ctx.cache.current_user().id)
                .map(|p| p.connect() && p.speak())
                .unwrap_or(false)
        }
        _ => false,
    };
    if !has_perms {
        return Err(lang.sb_no_permission.clone());
    }

    // Connect the bot: join if disconnected, or switch if alone (never abandon
    // other members). Mirror the smart behaviour of connect_bot_by_voice_client.
    let manager = songbird::get(ctx)
        .await
        .ok_or("Songbird not registered".to_string())?;
    let bot_channel = {
        let mut current = None;
        if let Some(handler) = manager.get(guild_id) {
            let h = handler.lock().await;
            current = h
                .current_channel()
                .map(|c| serenity::ChannelId::new(c.0.get()));
        }
        current
    };
    match bot_channel {
        Some(c) if c == channel_id => {
            // Already there: rebuild the connection first if it is a zombie.
            refresh_voice_if_stale(&manager, guild_id, channel_id).await;
        }
        Some(c) => {
            let humans = ctx
                .cache
                .guild(guild_id)
                .map(|g| {
                    g.voice_states
                        .values()
                        .filter(|vs| {
                            vs.channel_id == Some(c) && vs.user_id != ctx.cache.current_user().id
                        })
                        .count()
                })
                .unwrap_or(0);
            if humans > 0 {
                return Err(lang.sb_busy.clone());
            }
            // Switch channels.
            if let Some(handler) = manager.get(guild_id) {
                let mut h = handler.lock().await;
                let _ = h.leave().await;
                drop(h);
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            let _ = manager.join(guild_id, channel_id).await;
            voice_health::note_join(guild_id.get());
        }
        None => {
            let _ = manager.join(guild_id, channel_id).await;
            voice_health::note_join(guild_id.get());
        }
    }

    // Wait for the voice connection to establish.
    let connected = match manager.get(guild_id) {
        Some(handler) => wait_for_voice_connection(&handler).await,
        None => false,
    };
    if !connected {
        return Err(lang.sb_connect_failed.clone());
    }

    // Local uploads are read from their persistent path; remote MyInstants
    // sounds are cached in TMP_DIR/soundboard so repeated plays are instant.
    // Effects are always applied on-the-fly to a temporary file.
    let temp_dir = std::env::var("TMP_DIR").unwrap_or_else(|_| "/tmp/discord-llm-bot".to_string());
    let (play_path, is_temp, source_label) = if let Some(upload_id) = local_id {
        let local_path = url.to_string();
        if !tokio::fs::try_exists(&local_path).await.unwrap_or(false) {
            return Err(lang.file_expired.clone());
        }
        let _ = database::increment_soundboard_upload_plays(&data.db_pool, upload_id).await;
        if effect == "none" {
            (local_path, false, "Local")
        } else {
            let temp_path = format!("{}/sb_eff_{}.mp3", temp_dir, uuid::Uuid::new_v4().simple());
            let bytes = tokio::fs::read(&local_path)
                .await
                .map_err(|e| lang.sb_read_failed.replacen("{}", &e.to_string(), 1))?;
            crate::audio_effects::compress_and_save_mp3_with_effect(bytes, &temp_path, effect)
                .await
                .map_err(|e| {
                    lang.sb_apply_effect_failed
                        .replacen("{}", &e.to_string(), 1)
                })?;
            (temp_path, true, "Local")
        }
    } else {
        let cache_dir = format!("{}/soundboard", temp_dir);
        tokio::fs::create_dir_all(&cache_dir)
            .await
            .map_err(|e| lang.sb_cache_failed.replacen("{}", &e.to_string(), 1))?;
        let url_hash = format!("{:x}", md5::compute(url.as_bytes()));
        let cache_path = format!("{}/{}.mp3", cache_dir, url_hash);

        // Ensure the plain audio is cached (download only on a cache miss, or when
        // the cached entry is not real audio — e.g. an error page a previous build
        // cached when the download was blocked).
        if !is_cached_audio(&cache_path).await {
            let client = crate::http::client_with_timeout(20);
            let resp = client
                .get(url)
                // MyInstants sits behind Cloudflare: the bare reqwest UA gets a 403
                // HTML block page instead of the mp3. The search request works
                // with this same UA, so send it here too.
                .header("User-Agent", "Mozilla/5.0 (discord-llm-bot soundboard)")
                .send()
                .await
                .map_err(|e| lang.sb_download_failed.replacen("{}", &e.to_string(), 1))?;
            let status = resp.status();
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| lang.sb_read_failed.replacen("{}", &e.to_string(), 1))?
                .to_vec();
            if !status.is_success() || !looks_like_audio(&bytes) {
                // Never cache a failed download — a cached block page would poison
                // every future click of this sound.
                let hint = if bytes.starts_with(b"<") {
                    lang.sb_download_refused_hint.as_str()
                } else {
                    ""
                };
                return Err(lang
                    .sb_download_http
                    .replacen("{}", &status.as_u16().to_string(), 1)
                    .replacen("{}", hint, 1));
            }
            tokio::fs::write(&cache_path, &bytes)
                .await
                .map_err(|e| lang.sb_read_failed.replacen("{}", &e.to_string(), 1))?;
            // Keep the cache bounded by removing the oldest files if it grows too large.
            cap_soundboard_cache(&cache_dir, 150).await;
        }

        if effect == "none" {
            (cache_path, false, "MyInstants")
        } else {
            let temp_path = format!(
                "{}/sb_eff_{}_{}.mp3",
                temp_dir,
                uuid::Uuid::new_v4().simple(),
                url_hash
            );
            let bytes = tokio::fs::read(&cache_path)
                .await
                .map_err(|e| lang.sb_read_failed.replacen("{}", &e.to_string(), 1))?;
            crate::audio_effects::compress_and_save_mp3_with_effect(bytes, &temp_path, effect)
                .await
                .map_err(|e| {
                    lang.sb_apply_effect_failed
                        .replacen("{}", &e.to_string(), 1)
                })?;
            (temp_path, true, "MyInstants")
        }
    };

    // Play with the guild's stored volume.
    let handler = manager
        .get(guild_id)
        .ok_or_else(|| lang.sb_connect_failed.clone())?;
    {
        let mut h = handler.lock().await;
        if h.current_channel().is_none() {
            return Err(lang.sb_bot_disconnected.clone());
        }
        let _track = play_file_with_metadata(
            ctx,
            &mut h,
            &data.volume,
            guild_id,
            &play_path,
            "Soundboard",
            source_label,
        )
        .await;
        if is_temp {
            schedule_temp_fallback_cleanup(&play_path, 6 * 60 * 60);
        }
    }

    Ok(lang.sb_playing.clone())
}

/// Whether the cached sound file exists AND starts with a real audio
/// signature. Cache entries that are not audio (e.g. a Cloudflare block page
/// saved by an older build) report false so they get re-downloaded.
async fn is_cached_audio(path: &str) -> bool {
    use tokio::io::AsyncReadExt;
    let Ok(mut f) = tokio::fs::File::open(path).await else {
        return false;
    };
    let mut magic = [0u8; 4];
    match f.read_exact(&mut magic).await {
        Ok(_) => looks_like_audio(&magic),
        Err(_) => false,
    }
}

/// Cheap magic-byte check for the audio formats MyInstants may serve (mp3 via
/// an ID3 tag or a raw MPEG frame, plus wav/ogg/flac just in case).
fn looks_like_audio(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    bytes.starts_with(b"ID3")
        || (bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0)
        || bytes.starts_with(b"RIFF")
        || bytes.starts_with(b"OggS")
        || bytes.starts_with(b"fLaC")
}

/// Keep the soundboard download cache bounded: if it exceeds `max_files`,
/// remove the oldest files until it's back within the cap.
async fn cap_soundboard_cache(cache_dir: &str, max_files: usize) {
    let mut entries = match tokio::fs::read_dir(cache_dir).await {
        Ok(e) => e,
        Err(_) => return,
    };
    let mut files = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "mp3") {
            let modified = entry
                .metadata()
                .await
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            files.push((path, modified));
        }
    }
    if files.len() <= max_files {
        return;
    }
    // Oldest first, then remove the excess.
    files.sort_by_key(|(_, t)| *t);
    let to_remove = files.len() - max_files;
    for (path, _) in files.into_iter().take(to_remove) {
        let _ = tokio::fs::remove_file(path).await;
    }
}

/// Toggle voice eavesdropping for this guild (persisted in SQLite) and reply
/// with a localized message.
async fn toggle_eavesdrop(ctx: Context<'_>, enable: bool) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    ctx.defer_ephemeral().await?;
    let action = if enable { "enable" } else { "disable" };
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] {} eavesdrop command invoked by user {}",
        guild_id,
        action,
        ctx.author().id
    );

    // Voice recording/eavesdropping is privacy-sensitive: only server
    // owner/admins may turn it on or off.
    if !is_server_admin(ctx, guild_id).await {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.access_admin_only)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    match voice_eavesdrop::set_enabled_for_guild(&ctx.data().db_pool, guild_id.get(), enable).await
    {
        Ok(_) => {
            log::info!(
                "[GUILDID : {}] eavesdrop {} persisted by user {}",
                guild_id,
                action,
                ctx.author().id
            );
            let msg = if enable {
                &lang.eavesdrop_enabled
            } else {
                &lang.eavesdrop_disabled
            };
            ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                .await?;
        }
        Err(e) => {
            log::error!(
                "[GUILDID : {}] eavesdrop {} failed: {}",
                guild_id,
                action,
                e
            );
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.eavesdrop_not_ready)
                    .ephemeral(true),
            )
            .await?;
        }
    }
    Ok(())
}

/// Disable voice eavesdropping (server admins only).
#[poise::command(slash_command, user_cooldown = 5)]
async fn disable(ctx: Context<'_>) -> Result<(), Error> {
    toggle_eavesdrop(ctx, false).await
}

/// Enable voice eavesdropping (server admins only).
#[poise::command(slash_command, user_cooldown = 5)]
async fn enable(ctx: Context<'_>) -> Result<(), Error> {
    toggle_eavesdrop(ctx, true).await
}

/// Show or change voice eavesdropping state.
#[poise::command(slash_command, user_cooldown = 5)]
async fn eavesdrop(
    ctx: Context<'_>,
    #[description = "status, on o off (default: status)"] action: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let action = action.unwrap_or_else(|| "status".to_string());
    match action.trim().to_lowercase().as_str() {
        "on" | "enable" => toggle_eavesdrop(ctx, true).await,
        "off" | "disable" => toggle_eavesdrop(ctx, false).await,
        _ => {
            let Some(guild_id) = ctx.guild_id() else {
                reply_error(ctx, lang.guild_not_found.clone()).await;
                return Ok(());
            };
            let msg =
                match voice_eavesdrop::is_enabled_for_guild(&ctx.data().db_pool, guild_id.get())
                    .await
                {
                    Ok(true) => lang.eavesdrop_status_on.clone(),
                    Ok(false) => lang.eavesdrop_status_off.clone(),
                    Err(_) => lang.eavesdrop_not_ready.clone(),
                };
            ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                .await?;
            Ok(())
        }
    }
}

/// Exclude/re-include a voice channel from eavesdrop or list exclusions (admin only).
#[poise::command(slash_command, rename = "eavesdrop-exclude", user_cooldown = 3)]
async fn eavesdrop_exclude(
    ctx: Context<'_>,
    #[description = "Voice channel to exclude or re-include (omitted = list)"]
    #[channel_types("Voice")]
    channel: Option<serenity::GuildChannel>,
    #[description = "true to exclude, false to re-include (default: true)"] exclude: Option<bool>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.access_admin_only)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    match channel {
        Some(ch) => {
            let do_exclude = exclude.unwrap_or(true);
            let result = if do_exclude {
                database::add_eavesdrop_excluded_channel(
                    &ctx.data().db_pool,
                    guild_id.get(),
                    ch.id.get(),
                )
                .await
            } else {
                database::remove_eavesdrop_excluded_channel(
                    &ctx.data().db_pool,
                    guild_id.get(),
                    ch.id.get(),
                )
                .await
            };
            match result {
                Ok(_) => {
                    log::info!(
                        "[GUILDID : {}] eavesdrop channel {} {} by user {}",
                        guild_id,
                        ch.id,
                        if do_exclude {
                            "excluded"
                        } else {
                            "re-included"
                        },
                        ctx.author().id
                    );
                    let template = if do_exclude {
                        &lang.eavesdrop_exclude_added
                    } else {
                        &lang.eavesdrop_exclude_removed
                    };
                    let msg = template.replacen("{}", &format!("<#{}>", ch.id), 1);
                    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
                        .await?;
                }
                Err(e) => {
                    log::error!("eavesdrop-exclude: database error: {}", e);
                    ctx.send(
                        poise::CreateReply::default()
                            .content(lang.access_error.replacen("{}", &e.to_string(), 1))
                            .ephemeral(true),
                    )
                    .await?;
                }
            }
        }
        None => {
            let ids =
                database::list_eavesdrop_excluded_channels(&ctx.data().db_pool, guild_id.get())
                    .await
                    .unwrap_or_default();
            if ids.is_empty() {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.eavesdrop_exclude_none)
                        .ephemeral(true),
                )
                .await?;
            } else {
                let list = ids
                    .iter()
                    .map(|id| format!("<#{}>", id))
                    .collect::<Vec<_>>()
                    .join("\n");
                let embed = serenity::CreateEmbed::new()
                    .title(&lang.eavesdrop_exclude_list_title)
                    .color(0x5865F2)
                    .description(list);
                ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
                    .await?;
            }
        }
    }
    Ok(())
}

/// Manage your temporary voice room (owner or server admin).
#[poise::command(slash_command, user_cooldown = 2)]
async fn tempvoice(
    ctx: Context<'_>,
    #[description = "Action: rename, lock, unlock, limit, kick, delete"] action: String,
    #[description = "New room name (for rename)"] name: Option<String>,
    #[description = "User limit 0-99 (for limit)"] limit: Option<u16>,
    #[description = "User to kick (for kick)"] user: Option<serenity::User>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let Some(channel_id) = ctx.guild().and_then(|g| {
        g.voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.temp_voice_not_in_room.clone()).await;
        return Ok(());
    };
    let Some(info) = auto_join::temp_voice_channel_info(channel_id.get()) else {
        reply_error(ctx, lang.temp_voice_not_in_room.clone()).await;
        return Ok(());
    };
    if info.guild_id != guild_id.get() {
        reply_error(ctx, lang.temp_voice_not_in_room.clone()).await;
        return Ok(());
    }
    let is_admin = is_server_admin(ctx, guild_id).await;
    if info.owner_id != ctx.author().id.get() && !is_admin {
        reply_error(ctx, lang.temp_voice_owner_only.clone()).await;
        return Ok(());
    }

    let action = action.trim().to_lowercase();
    let result: Result<String, String> = match action.as_str() {
        "rename" => {
            if !bot_has_guild_permissions(
                ctx.serenity_context(),
                guild_id,
                serenity::Permissions::MANAGE_CHANNELS,
            )
            .await
            {
                Err(lang.member_missing_permissions.clone())
            } else {
                let new_name = name.unwrap_or_default().trim().to_string();
                if new_name.is_empty() || new_name.chars().count() > 90 {
                    Err(lang.temp_voice_name_too_long.clone())
                } else {
                    let edit =
                        serenity::builder::EditChannel::new().name(format!("🔊 {}", new_name));
                    match channel_id.edit(ctx.http(), edit).await {
                        Ok(_) => Ok(lang.temp_voice_renamed.replacen("{}", &new_name, 1)),
                        Err(e) => Err(lang.member_action_failed.replacen("{}", &e.to_string(), 1)),
                    }
                }
            }
        }
        "lock" | "unlock" => {
            if !bot_has_guild_permissions(
                ctx.serenity_context(),
                guild_id,
                serenity::Permissions::MANAGE_CHANNELS,
            )
            .await
            {
                Err(lang.member_missing_permissions.clone())
            } else {
                use serenity::model::channel::PermissionOverwrite;
                use serenity::model::channel::PermissionOverwriteType;
                let overwrites = if action == "lock" {
                    vec![
                        PermissionOverwrite {
                            allow: serenity::Permissions::empty(),
                            deny: serenity::Permissions::CONNECT,
                            kind: PermissionOverwriteType::Role(serenity::RoleId::new(
                                guild_id.get(),
                            )),
                        },
                        PermissionOverwrite {
                            allow: serenity::Permissions::CONNECT
                                | serenity::Permissions::VIEW_CHANNEL,
                            deny: serenity::Permissions::empty(),
                            kind: PermissionOverwriteType::Member(serenity::UserId::new(
                                info.owner_id,
                            )),
                        },
                    ]
                } else {
                    Vec::new()
                };
                let edit = serenity::builder::EditChannel::new().permissions(overwrites);
                match channel_id.edit(ctx.http(), edit).await {
                    Ok(_) => Ok(if action == "lock" {
                        lang.temp_voice_locked.clone()
                    } else {
                        lang.temp_voice_unlocked.clone()
                    }),
                    Err(e) => Err(lang.member_action_failed.replacen("{}", &e.to_string(), 1)),
                }
            }
        }
        "limit" => {
            if !bot_has_guild_permissions(
                ctx.serenity_context(),
                guild_id,
                serenity::Permissions::MANAGE_CHANNELS,
            )
            .await
            {
                Err(lang.member_missing_permissions.clone())
            } else {
                let value = limit.unwrap_or(0).min(99);
                let edit = serenity::builder::EditChannel::new().user_limit(u32::from(value));
                match channel_id.edit(ctx.http(), edit).await {
                    Ok(_) => Ok(lang
                        .temp_voice_limit_set
                        .replacen("{}", &value.to_string(), 1)),
                    Err(e) => Err(lang.member_action_failed.replacen("{}", &e.to_string(), 1)),
                }
            }
        }
        "kick" => {
            if !bot_has_guild_permissions(
                ctx.serenity_context(),
                guild_id,
                serenity::Permissions::MOVE_MEMBERS,
            )
            .await
            {
                Err(lang.member_missing_permissions.clone())
            } else {
                match user {
                    Some(target) if target.id.get() != info.owner_id => {
                        let in_room = ctx.cache().guild(guild_id).and_then(|g| {
                            g.voice_states.get(&target.id).and_then(|vs| vs.channel_id)
                        }) == Some(channel_id);
                        if !in_room {
                            Err(lang.member_not_in_voice.clone())
                        } else {
                            let edit = serenity::builder::EditMember::new().disconnect_member();
                            match ctx
                                .http()
                                .edit_member(guild_id, target.id, &edit, Some("Temp voice kick"))
                                .await
                            {
                                Ok(_) => Ok(lang.temp_voice_kicked.replacen(
                                    "{}",
                                    &target.mention().to_string(),
                                    1,
                                )),
                                Err(e) => {
                                    Err(lang.member_action_failed.replacen("{}", &e.to_string(), 1))
                                }
                            }
                        }
                    }
                    _ => Err(lang.temp_voice_usage.clone()),
                }
            }
        }
        "delete" => {
            if !bot_has_guild_permissions(
                ctx.serenity_context(),
                guild_id,
                serenity::Permissions::MANAGE_CHANNELS,
            )
            .await
            {
                Err(lang.member_missing_permissions.clone())
            } else {
                auto_join::unregister_temp_voice_channel(channel_id.get());
                if let Err(e) =
                    database::delete_temp_voice_channel(&ctx.data().db_pool, channel_id.get()).await
                {
                    log::warn!("tempvoice: failed to delete DB row: {}", e);
                }
                match channel_id.delete(ctx.http()).await {
                    Ok(_) => Ok(lang.temp_voice_deleted.clone()),
                    Err(e) => Err(lang.member_action_failed.replacen("{}", &e.to_string(), 1)),
                }
            }
        }
        _ => Err(lang.temp_voice_usage.clone()),
    };

    let message = match result {
        Ok(msg) => msg,
        Err(msg) => msg,
    };
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Restart bot.
#[poise::command(slash_command, user_cooldown = 5)]
async fn restart(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] restart command invoked by user {}",
        guild_id,
        ctx.author().id
    );
    let admin_id = env::var("ADMIN_ID").unwrap_or_default();
    let env_guild_id = env::var("GUILD_ID").unwrap_or_default();

    ctx.defer_ephemeral().await?;
    // Create reply early so all subsequent messages edit the deferred response
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(&lang.processing)
                .ephemeral(true),
        )
        .await?;

    if guild_id.to_string() != env_guild_id || ctx.author().id.to_string() != admin_id {
        reply_edit(ctx, &reply, lang.admin_parent_server.clone()).await;
        return Ok(());
    }
    if let Err(msg) = require_guild_admin(ctx).await {
        reply_edit(ctx, &reply, msg).await;
        return Ok(());
    }
    reply_edit(ctx, &reply, lang.restarting.clone()).await;
    // Give Discord time to deliver the interaction response before exiting.
    // Without this delay, std::process::exit(0) may kill the process before
    // the HTTP response reaches Discord, and the user never sees the message.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    std::process::exit(0);
}

/// Rename bot.
#[poise::command(slash_command, user_cooldown = 5)]
async fn rename(
    ctx: Context<'_>,
    #[description = "New bot nickname (max 32 characters)"] name: String,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] rename command invoked by user {} with name: {}",
        guild_id,
        ctx.author().id,
        name
    );

    ctx.defer_ephemeral().await?;
    // Create reply early so all subsequent messages edit the deferred response
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(&lang.processing)
                .ephemeral(true),
        )
        .await?;

    // Verify admin permissions (same check as /restart and /avatar)
    let admin_id = env::var("ADMIN_ID").unwrap_or_default();
    let env_guild_id = env::var("GUILD_ID").unwrap_or_default();
    if guild_id.to_string() != env_guild_id || ctx.author().id.to_string() != admin_id {
        reply_edit(ctx, &reply, lang.admin_parent_server.clone()).await;
        return Ok(());
    }
    if let Err(msg) = require_guild_admin(ctx).await {
        reply_edit(ctx, &reply, msg).await;
        return Ok(());
    }

    if name.chars().count() > 32 {
        reply_edit(ctx, &reply, lang.nickname_too_long.clone()).await;
        return Ok(());
    }
    match guild_id.edit_nickname(ctx.http(), Some(&name)).await {
        Ok(_) => {
            reply_edit(ctx, &reply, lang.nickname_changed.replacen("{}", &name, 1)).await;
        }
        Err(e) => {
            log::error!(
                "[GUILDID : {}] rename - failed to set nickname: {}",
                guild_id,
                e
            );
            reply_edit(ctx, &reply, lang.discord_api_error.clone()).await;
        }
    }
    Ok(())
}

/// Modal opened by the "Rename user" user context-menu command.
#[derive(Debug, poise::Modal)]
#[name = "Rename user"]
struct RenameUserModal {
    #[name = "New nickname"]
    #[placeholder = "Leave empty to remove the nickname (max 32 characters)"]
    #[max_length = 32]
    nickname: Option<String>,
}

/// Compute a guild member's effective permissions from cache, falling back to
/// REST lookups when the cache lacks the guild or member entry.
async fn member_has_guild_permissions(
    ctx: &serenity::Context,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
    required: serenity::Permissions,
) -> bool {
    if let Some(guild) = ctx.cache.guild(guild_id) {
        if guild.owner_id == user_id {
            return true;
        }
        if let Some(member) = guild.members.get(&user_id) {
            if let Some(p) = member.permissions {
                if p.administrator() || p.contains(required) {
                    return true;
                }
            }
            let member_roles: std::collections::HashSet<serenity::RoleId> =
                member.roles.iter().copied().collect();
            let perms: serenity::Permissions = guild
                .roles
                .values()
                .filter(|role| {
                    role.id == serenity::RoleId::new(guild_id.get())
                        || member_roles.contains(&role.id)
                })
                .fold(serenity::Permissions::empty(), |acc, role| {
                    acc | role.permissions
                });
            return perms.administrator() || perms.contains(required);
        }
    }
    match ctx.http.get_guild(guild_id).await {
        Ok(guild) if guild.owner_id == user_id => return true,
        Ok(_) => {}
        Err(e) => log::warn!("member_has_guild_permissions: guild lookup failed: {}", e),
    }
    match ctx.http.get_member(guild_id, user_id).await {
        Ok(member) => {
            if let Some(p) = member.permissions {
                if p.administrator() || p.contains(required) {
                    return true;
                }
            }
            match ctx.http.get_guild_roles(guild_id).await {
                Ok(roles) => {
                    let member_roles: std::collections::HashSet<serenity::RoleId> =
                        member.roles.iter().copied().collect();
                    roles
                        .iter()
                        .filter(|role| {
                            role.id == serenity::RoleId::new(guild_id.get())
                                || member_roles.contains(&role.id)
                        })
                        .any(|role| {
                            role.permissions.administrator() || role.permissions.contains(required)
                        })
                }
                Err(e) => {
                    log::warn!("member_has_guild_permissions: role lookup failed: {}", e);
                    false
                }
            }
        }
        Err(e) => {
            log::warn!("member_has_guild_permissions: member lookup failed: {}", e);
            false
        }
    }
}

/// Whether a guild channel is a normal text chat (as opposed to a voice/stage
/// channel, whose built-in text chat is usually hidden while the user is in
/// voice and is therefore a poor place to show a picker).
fn is_active_chat_channel(kind: serenity::ChannelType) -> bool {
    matches!(
        kind,
        serenity::ChannelType::Text
            | serenity::ChannelType::News
            | serenity::ChannelType::PublicThread
            | serenity::ChannelType::PrivateThread
            | serenity::ChannelType::NewsThread
    )
}

/// Whether the guild's cached channel is a normal text chat channel.
fn cache_active_chat_channel(
    cache: &serenity::Cache,
    guild_id: serenity::GuildId,
    channel_id: serenity::ChannelId,
) -> bool {
    cache
        .guild(guild_id)
        .and_then(|guild| {
            guild
                .channels
                .get(&channel_id)
                .map(|channel| is_active_chat_channel(channel.kind))
        })
        .unwrap_or(false)
}

/// Record that a user was active in a text channel (message, typing, command).
/// Updates the in-memory tracker immediately and persists to SQLite, throttled
/// when the channel did not change recently.
fn note_user_active_channel(
    data: &Data,
    cache: &serenity::Cache,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
    channel_id: serenity::ChannelId,
) {
    if !cache_active_chat_channel(cache, guild_id, channel_id) {
        return;
    }
    let key = (guild_id.get(), user_id.get());
    let now = std::time::Instant::now();
    let should_persist = {
        let Ok(mut guard) = data.active_text_channels.lock() else {
            return;
        };
        let should_persist = match guard.get(&key) {
            Some((known_channel, last_seen))
                if *known_channel == channel_id.get()
                    && now.duration_since(*last_seen)
                        < std::time::Duration::from_secs(300) =>
            {
                false
            }
            _ => true,
        };
        guard.insert(key, (channel_id.get(), now));
        should_persist
    };
    if should_persist {
        let pool = data.db_pool.clone();
        tokio::spawn(async move {
            if let Err(e) = database::save_user_active_channel(
                &pool,
                guild_id.get(),
                user_id.get(),
                channel_id.get(),
            )
            .await
            {
                log::debug!(
                    "note_user_active_channel: failed to persist channel {}: {}",
                    channel_id,
                    e
                );
            }
        });
    }
}

/// Resolve the last text channel a user was active in for a guild, preferring
/// the in-memory tracker and falling back to the persisted database row.
async fn resolve_user_active_channel(
    ctx: &serenity::Context,
    data: &Data,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
) -> Option<serenity::ChannelId> {
    let key = (guild_id.get(), user_id.get());
    let in_memory = data
        .active_text_channels
        .lock()
        .ok()
        .and_then(|guard| guard.get(&key).map(|(channel_id, _)| *channel_id));
    if let Some(channel_id) = in_memory {
        let channel_id = serenity::ChannelId::new(channel_id);
        if cache_active_chat_channel(&ctx.cache, guild_id, channel_id) {
            return Some(channel_id);
        }
    }
    let persisted = database::get_user_active_channel(&data.db_pool, guild_id.get(), user_id.get())
        .await
        .ok()
        .flatten()?;
    let channel_id = serenity::ChannelId::new(persisted);
    cache_active_chat_channel(&ctx.cache, guild_id, channel_id).then_some(channel_id)
}

#[derive(Clone, Copy, Debug)]
struct MoveUserMenuData {
    guild_id: Option<serenity::GuildId>,
    target_id: serenity::UserId,
    invoker_id: Option<serenity::UserId>,
}

/// Parse the custom id of a "Move user" picker. New pickers encode
/// `move_user:<guild_id>:<target_id>:<invoker_id>` so they keep working in
/// DMs and can be restricted to the user who opened the menu. The legacy
/// single-id form `move_user:<target_id>` is still accepted.
fn parse_move_user_custom_id(
    id: &str,
    component_guild_id: Option<serenity::GuildId>,
) -> Option<MoveUserMenuData> {
    let rest = id.strip_prefix("move_user:")?;
    let parts: Vec<&str> = rest.split(':').collect();
    match parts.as_slice() {
        [target] => Some(MoveUserMenuData {
            guild_id: component_guild_id,
            target_id: serenity::UserId::new(target.parse().ok()?),
            invoker_id: None,
        }),
        [guild, target, invoker] => Some(MoveUserMenuData {
            guild_id: Some(serenity::GuildId::new(guild.parse().ok()?)).or(component_guild_id),
            target_id: serenity::UserId::new(target.parse().ok()?),
            invoker_id: Some(serenity::UserId::new(invoker.parse().ok()?)),
        }),
        _ => None,
    }
}

/// Compute the bot's effective guild permissions from cache, falling back to
/// a REST member+roles lookup when the cache lacks its member entry.
async fn bot_has_guild_permissions(
    ctx: &serenity::Context,
    guild_id: serenity::GuildId,
    required: serenity::Permissions,
) -> bool {
    let bot_id = { ctx.cache.current_user().id };
    member_has_guild_permissions(ctx, guild_id, bot_id, required).await
}

/// Map a Discord API error from a member action to a user-friendly language string.
fn member_action_error(lang: &lang::Lang, error: &serenity::Error) -> String {
    let raw = error.to_string();
    let lower = raw.to_lowercase();
    if lower.contains("missing permissions") || lower.contains("50013") {
        lang.member_missing_permissions.clone()
    } else if lower.contains("unknown member") || lower.contains("10007") {
        lang.member_not_found.clone()
    } else if lower.contains("not connected") || lower.contains("not in a voice channel") {
        lang.member_not_in_voice.clone()
    } else {
        lang.member_action_failed.replace("{}", &raw)
    }
}

/// Rename a guild member. An empty/whitespace nickname resets it.
async fn apply_member_nickname(
    http: &serenity::Http,
    lang: &lang::Lang,
    guild_id: serenity::GuildId,
    target_id: serenity::UserId,
    nickname: Option<&str>,
) -> String {
    let trimmed = nickname.unwrap_or("").trim();
    if trimmed.chars().count() > 32 {
        return lang.member_nickname_too_long.clone();
    }

    if let Err(e) = guild_id.member(http, target_id).await {
        log::warn!(
            "nickname: member {} lookup failed in guild {}: {}",
            target_id,
            guild_id,
            e
        );
        return lang.member_not_found.clone();
    }

    let edit = serenity::builder::EditMember::new().nickname(trimmed);
    match http
        .edit_member(guild_id, target_id, &edit, Some("Member nickname change"))
        .await
    {
        Ok(_) => {
            if trimmed.is_empty() {
                lang.member_nickname_reset
                    .replacen("{}", &target_id.mention().to_string(), 1)
            } else {
                lang.member_nickname_changed
                    .replacen("{}", &target_id.mention().to_string(), 1)
                    .replacen("{}", trimmed, 1)
            }
        }
        Err(e) => {
            log::error!(
                "nickname: failed to rename {} in guild {}: {}",
                target_id,
                guild_id,
                e
            );
            member_action_error(lang, &e)
        }
    }
}

/// Move a member connected to a voice channel to another voice channel.
async fn move_member_to_voice(
    cache: &serenity::Cache,
    http: &serenity::Http,
    lang: &lang::Lang,
    guild_id: serenity::GuildId,
    target_id: serenity::UserId,
    channel_id: serenity::ChannelId,
) -> String {
    let (current_channel, destination_name) = {
        let Some(guild) = cache.guild(guild_id) else {
            return lang.guild_not_found.clone();
        };
        let current = guild
            .voice_states
            .get(&target_id)
            .and_then(|vs| vs.channel_id);
        let destination = guild
            .channels
            .get(&channel_id)
            .filter(|channel| channel.kind == serenity::ChannelType::Voice)
            .map(|channel| channel.name.clone());
        (current, destination)
    };

    let Some(current_channel) = current_channel else {
        return lang.member_not_in_voice.clone();
    };
    let Some(destination_name) = destination_name else {
        return lang.member_invalid_voice_channel.clone();
    };
    if current_channel == channel_id {
        return lang.member_already_in_channel.clone();
    }

    let edit = serenity::builder::EditMember::new().voice_channel(channel_id);
    match http
        .edit_member(guild_id, target_id, &edit, Some("Member voice move"))
        .await
    {
        Ok(_) => {
            log::info!(
                "move: moved {} to channel {} in guild {}",
                target_id,
                channel_id,
                guild_id
            );
            lang.member_moved
                .replacen("{}", &target_id.mention().to_string(), 1)
                .replacen("{}", &destination_name, 1)
        }
        Err(e) => {
            log::error!(
                "move: failed to move {} to channel {} in guild {}: {}",
                target_id,
                channel_id,
                guild_id,
                e
            );
            member_action_error(lang, &e)
        }
    }
}

/// Rename any guild member via slash command.
#[poise::command(slash_command, user_cooldown = 2)]
async fn nickname(
    ctx: Context<'_>,
    #[description = "User to rename"] user: serenity::User,
    #[description = "New nickname (empty to remove it)"]
    #[rename = "nickname"]
    #[max_length = 32]
    new_nickname: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] nickname command invoked by user {} on {}: {:?}",
        guild_id,
        ctx.author().id,
        user.id,
        new_nickname
    );
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MANAGE_NICKNAMES,
    )
    .await
    {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_missing_permissions)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let message = apply_member_nickname(
        ctx.http(),
        &lang,
        guild_id,
        user.id,
        new_nickname.as_deref(),
    )
    .await;
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Rename any guild member via user context menu (opens a modal).
#[poise::command(context_menu_command = "Rename user", user_cooldown = 2)]
async fn rename_user(
    ctx: poise::ApplicationContext<'_, Data, Error>,
    user: serenity::User,
) -> Result<(), Error> {
    let lang = lang_for_guild(ctx.data, ctx.guild_id()).await;
    use poise::Modal as _;

    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MANAGE_NICKNAMES,
    )
    .await
    {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_missing_permissions)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let member = match guild_id.member(ctx.http(), user.id).await {
        Ok(member) => member,
        Err(e) => {
            log::warn!(
                "rename_user: member {} lookup failed in guild {}: {}",
                user.id,
                guild_id,
                e
            );
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.member_not_found)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let current = member.nick.unwrap_or_else(|| user.name.clone());
    let defaults = RenameUserModal {
        nickname: Some(current),
    };
    let Some(modal) = RenameUserModal::execute_with_defaults(ctx, defaults).await? else {
        return Ok(());
    };
    let message = apply_member_nickname(
        ctx.http(),
        &lang,
        guild_id,
        user.id,
        modal.nickname.as_deref(),
    )
    .await;
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Move a member connected to voice to another voice channel via slash command.
#[poise::command(slash_command, rename = "move", user_cooldown = 2)]
async fn move_user(
    ctx: Context<'_>,
    #[description = "User to move"] user: serenity::User,
    #[description = "Destination voice channel"]
    #[channel_types("Voice")]
    channel: serenity::GuildChannel,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] move command invoked by user {} on {} -> {}",
        guild_id,
        ctx.author().id,
        user.id,
        channel.id
    );
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MOVE_MEMBERS,
    )
    .await
    {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_missing_permissions)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let message = move_member_to_voice(
        ctx.cache(),
        ctx.http(),
        &lang,
        guild_id,
        user.id,
        channel.id,
    )
    .await;
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Move a member connected to voice via user context menu (shows a channel picker).
#[poise::command(context_menu_command = "Move user", user_cooldown = 2)]
async fn move_user_menu(ctx: Context<'_>, user: serenity::User) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MOVE_MEMBERS,
    )
    .await
    {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_missing_permissions)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let state = {
        ctx.cache().guild(guild_id).map(|guild| {
            let in_voice = guild
                .voice_states
                .get(&user.id)
                .and_then(|vs| vs.channel_id)
                .is_some();
            let has_voice_channels = guild
                .channels
                .values()
                .any(|channel| channel.kind == serenity::ChannelType::Voice);
            (in_voice, has_voice_channels)
        })
    };
    let Some((in_voice, has_voice_channels)) = state else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if !in_voice {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_not_in_voice)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if !has_voice_channels {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_no_voice_channels)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let select = serenity::CreateSelectMenu::new(
        format!(
            "move_user:{}:{}:{}",
            guild_id.get(),
            user.id.get(),
            ctx.author().id.get()
        ),
        serenity::CreateSelectMenuKind::Channel {
            channel_types: Some(vec![serenity::ChannelType::Voice]),
            default_channels: None,
        },
    )
    .placeholder(lang.member_move_select_placeholder.as_str());
    let components = vec![serenity::CreateActionRow::SelectMenu(select)];
    let content = lang
        .member_move_select_channel
        .replacen("{}", &user.mention().to_string(), 1);

    // Context menus opened from the member list of a voice channel are tied
    // to that voice channel: an ephemeral reply lands in its built-in text
    // chat, which is usually hidden while the user is in voice. Prefer the
    // user's last active text channel, then a DM, and only fall back to the
    // interaction channel when neither is available.
    let invoked_from_text_channel = cache_active_chat_channel(
        &ctx.serenity_context().cache,
        guild_id,
        ctx.channel_id(),
    );
    if !invoked_from_text_channel {
        if let Some(active_channel) = resolve_user_active_channel(
            ctx.serenity_context(),
            ctx.data(),
            guild_id,
            ctx.author().id,
        )
        .await
        {
            if active_channel != ctx.channel_id() {
                let picker_content = format!("{} {}", ctx.author().mention(), content);
                match active_channel
                    .send_message(
                        ctx.serenity_context(),
                        serenity::CreateMessage::new()
                            .content(picker_content)
                            .components(components.clone()),
                    )
                    .await
                {
                    Ok(_) => {
                        let info = lang
                            .member_move_picker_sent_in
                            .replacen("{}", &format!("<#{}>", active_channel.get()), 1);
                        ctx.send(
                            poise::CreateReply::default()
                                .content(info)
                                .ephemeral(true),
                        )
                        .await?;
                        return Ok(());
                    }
                    Err(e) => {
                        log::warn!(
                            "move_user_menu: failed to send picker to active channel {} for user {}: {}",
                            active_channel,
                            ctx.author().id,
                            e
                        );
                    }
                }
            }
        }
        match ctx
            .author()
            .id
            .direct_message(
                ctx.serenity_context(),
                serenity::CreateMessage::new()
                    .content(content.clone())
                    .components(components.clone()),
            )
            .await
        {
            Ok(_) => {
                ctx.send(
                    poise::CreateReply::default()
                        .content(&lang.member_move_picker_sent_dm)
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
            Err(e) => {
                log::warn!(
                    "move_user_menu: DM fallback failed for user {}: {}",
                    ctx.author().id,
                    e
                );
            }
        }
    }

    ctx.send(
        poise::CreateReply::default()
            .content(content)
            .components(components)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Disconnect a member from their voice channel.
async fn disconnect_member_from_voice(
    cache: &serenity::Cache,
    http: &serenity::Http,
    lang: &lang::Lang,
    guild_id: serenity::GuildId,
    target_id: serenity::UserId,
) -> String {
    let in_voice = {
        let Some(guild) = cache.guild(guild_id) else {
            return lang.guild_not_found.clone();
        };
        guild
            .voice_states
            .get(&target_id)
            .and_then(|vs| vs.channel_id)
            .is_some()
    };
    if !in_voice {
        return lang.member_not_in_voice.clone();
    }

    let edit = serenity::builder::EditMember::new().disconnect_member();
    match http
        .edit_member(guild_id, target_id, &edit, Some("Member voice disconnect"))
        .await
    {
        Ok(_) => {
            log::info!(
                "disconnect: disconnected {} from voice in guild {}",
                target_id,
                guild_id
            );
            lang.member_disconnected
                .replacen("{}", &target_id.mention().to_string(), 1)
        }
        Err(e) => {
            log::error!(
                "disconnect: failed to disconnect {} in guild {}: {}",
                target_id,
                guild_id,
                e
            );
            member_action_error(lang, &e)
        }
    }
}

/// Disconnect any guild member from voice via slash command.
#[poise::command(slash_command, rename = "disconnect", user_cooldown = 2)]
async fn disconnect_user(
    ctx: Context<'_>,
    #[description = "User to disconnect"] user: serenity::User,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] disconnect command invoked by user {} on {}",
        guild_id,
        ctx.author().id,
        user.id
    );
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MOVE_MEMBERS,
    )
    .await
    {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_missing_permissions)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let message =
        disconnect_member_from_voice(ctx.cache(), ctx.http(), &lang, guild_id, user.id).await;
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Disconnect any guild member from voice via user context menu.
#[poise::command(context_menu_command = "Disconnect user", user_cooldown = 2)]
async fn disconnect_user_menu(ctx: Context<'_>, user: serenity::User) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] disconnect menu invoked by user {} on {}",
        guild_id,
        ctx.author().id,
        user.id
    );
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MOVE_MEMBERS,
    )
    .await
    {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_missing_permissions)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let message =
        disconnect_member_from_voice(ctx.cache(), ctx.http(), &lang, guild_id, user.id).await;
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Move all members from one voice channel to another (requires confirmation).
#[poise::command(slash_command, rename = "move-all", user_cooldown = 5)]
async fn move_all(
    ctx: Context<'_>,
    #[description = "Source voice channel"]
    #[channel_types("Voice")]
    from: serenity::GuildChannel,
    #[description = "Destination voice channel"]
    #[channel_types("Voice")]
    to: serenity::GuildChannel,
    #[description = "Confirm the operation (true to execute)"] confirm: Option<bool>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] move-all invoked by user {} from {} to {} (confirm: {:?})",
        guild_id,
        ctx.author().id,
        from.id,
        to.id,
        confirm
    );
    if from.id == to.id {
        reply_error(ctx, lang.move_all_same_channel.clone()).await;
        return Ok(());
    }
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MOVE_MEMBERS,
    )
    .await
    {
        reply_error(ctx, lang.member_missing_permissions.clone()).await;
        return Ok(());
    }
    let bot_id = ctx.cache().current_user().id;
    let targets: Option<Vec<serenity::UserId>> = ctx.guild().map(|guild| {
        guild
            .voice_states
            .values()
            .filter(|vs| vs.channel_id == Some(from.id) && vs.user_id != bot_id)
            .map(|vs| vs.user_id)
            .collect()
    });
    let Some(targets) = targets else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if targets.is_empty() {
        reply_error(
            ctx,
            lang.move_all_empty
                .replacen("{}", &format!("<#{}>", from.id), 1),
        )
        .await;
        return Ok(());
    }
    if confirm != Some(true) {
        let msg = lang
            .move_all_confirm_needed
            .replacen("{}", &targets.len().to_string(), 1)
            .replacen("{}", &format!("<#{}>", from.id), 1)
            .replacen("{}", &format!("<#{}>", to.id), 1);
        reply_error(ctx, msg).await;
        return Ok(());
    }

    ctx.defer_ephemeral().await?;
    let mut moved = 0usize;
    let mut skipped = 0usize;
    for (index, target_id) in targets.into_iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let edit = serenity::builder::EditMember::new().voice_channel(to.id);
        match ctx
            .http()
            .edit_member(guild_id, target_id, &edit, Some("Mass voice move"))
            .await
        {
            Ok(_) => moved += 1,
            Err(e) => {
                skipped += 1;
                log::warn!(
                    "move-all: failed to move {} to {} in guild {}: {}",
                    target_id,
                    to.id,
                    guild_id,
                    e
                );
            }
        }
    }
    log::info!(
        "[GUILDID : {}] move-all by user {}: moved {} skipped {} from {} to {}",
        guild_id,
        ctx.author().id,
        moved,
        skipped,
        from.id,
        to.id
    );
    let message = if moved == 0 {
        lang.move_all_no_one_moved
            .replacen("{}", &format!("<#{}>", from.id), 1)
            .replacen("{}", &format!("<#{}>", to.id), 1)
    } else {
        lang.move_all_done
            .replacen("{}", &moved.to_string(), 1)
            .replacen("{}", &format!("<#{}>", from.id), 1)
            .replacen("{}", &format!("<#{}>", to.id), 1)
            .replacen("{}", &skipped.to_string(), 1)
    };
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Server-mute or unmute a member in voice (optional duration).
#[poise::command(slash_command, rename = "voicemute", user_cooldown = 2)]
async fn voicemute(
    ctx: Context<'_>,
    #[description = "User to mute"] user: serenity::User,
    #[description = "true to mute, false to unmute (default: true)"] enabled: Option<bool>,
    #[description = "Optional duration in minutes (1-1440)"] minutes: Option<u64>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let enabled = enabled.unwrap_or(true);
    log::info!(
        "[GUILDID : {}] voicemute invoked by user {} on {} (enabled: {}, minutes: {:?})",
        guild_id,
        ctx.author().id,
        user.id,
        enabled,
        minutes
    );
    if let Some(m) = minutes {
        if !(1..=1440).contains(&m) {
            reply_error(ctx, lang.temp_action_invalid_minutes.clone()).await;
            return Ok(());
        }
    }
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MUTE_MEMBERS,
    )
    .await
    {
        reply_error(ctx, lang.member_missing_permissions.clone()).await;
        return Ok(());
    }
    let in_voice = ctx
        .guild()
        .and_then(|guild| {
            guild
                .voice_states
                .get(&user.id)
                .and_then(|vs| vs.channel_id)
        })
        .is_some();
    if !in_voice {
        reply_error(ctx, lang.member_not_in_voice.clone()).await;
        return Ok(());
    }
    let edit = serenity::builder::EditMember::new().mute(enabled);
    let reason = if enabled {
        "Voice mute"
    } else {
        "Voice unmute"
    };
    if let Err(e) = ctx
        .http()
        .edit_member(guild_id, user.id, &edit, Some(reason))
        .await
    {
        log::error!(
            "voicemute: failed to update {} in guild {}: {}",
            user.id,
            guild_id,
            e
        );
        reply_error(ctx, member_action_error(&lang, &e)).await;
        return Ok(());
    }
    let generation = bump_voice_action_generation(guild_id.get(), user.id.get(), VOICE_ACTION_MUTE);
    let mut message = if enabled {
        lang.member_muted
            .replacen("{}", &user.mention().to_string(), 1)
    } else {
        lang.member_unmuted
            .replacen("{}", &user.mention().to_string(), 1)
    };
    if enabled {
        if let Some(m) = minutes {
            message.push_str(&lang.temp_minutes_suffix.replacen("{}", &m.to_string(), 1));
            let http = ctx.serenity_context().http.clone();
            let target_id = user.id;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(m * 60)).await;
                if !voice_action_generation_is_current(
                    guild_id.get(),
                    target_id.get(),
                    VOICE_ACTION_MUTE,
                    generation,
                ) {
                    return;
                }
                let edit = serenity::builder::EditMember::new().mute(false);
                match http
                    .edit_member(
                        guild_id,
                        target_id,
                        &edit,
                        Some("Temporary voice mute expired"),
                    )
                    .await
                {
                    Ok(_) => log::info!(
                        "voicemute: temporary mute expired for {} in guild {}",
                        target_id,
                        guild_id
                    ),
                    Err(e) => log::warn!(
                        "voicemute: failed to expire mute for {} in guild {}: {}",
                        target_id,
                        guild_id,
                        e
                    ),
                }
            });
        }
    }
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Server-deafen or undeafen a member in voice (optional duration).
#[poise::command(slash_command, rename = "voicedeaf", user_cooldown = 2)]
async fn voicedeaf(
    ctx: Context<'_>,
    #[description = "User to deafen"] user: serenity::User,
    #[description = "true to deafen, false to undeafen (default: true)"] enabled: Option<bool>,
    #[description = "Optional duration in minutes (1-1440)"] minutes: Option<u64>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let enabled = enabled.unwrap_or(true);
    log::info!(
        "[GUILDID : {}] voicedeaf invoked by user {} on {} (enabled: {}, minutes: {:?})",
        guild_id,
        ctx.author().id,
        user.id,
        enabled,
        minutes
    );
    if let Some(m) = minutes {
        if !(1..=1440).contains(&m) {
            reply_error(ctx, lang.temp_action_invalid_minutes.clone()).await;
            return Ok(());
        }
    }
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::DEAFEN_MEMBERS,
    )
    .await
    {
        reply_error(ctx, lang.member_missing_permissions.clone()).await;
        return Ok(());
    }
    let in_voice = ctx
        .guild()
        .and_then(|guild| {
            guild
                .voice_states
                .get(&user.id)
                .and_then(|vs| vs.channel_id)
        })
        .is_some();
    if !in_voice {
        reply_error(ctx, lang.member_not_in_voice.clone()).await;
        return Ok(());
    }
    let edit = serenity::builder::EditMember::new().deafen(enabled);
    let reason = if enabled {
        "Voice deafen"
    } else {
        "Voice undeafen"
    };
    if let Err(e) = ctx
        .http()
        .edit_member(guild_id, user.id, &edit, Some(reason))
        .await
    {
        log::error!(
            "voicedeaf: failed to update {} in guild {}: {}",
            user.id,
            guild_id,
            e
        );
        reply_error(ctx, member_action_error(&lang, &e)).await;
        return Ok(());
    }
    let generation = bump_voice_action_generation(guild_id.get(), user.id.get(), VOICE_ACTION_DEAF);
    let mut message = if enabled {
        lang.member_deafened
            .replacen("{}", &user.mention().to_string(), 1)
    } else {
        lang.member_undeafened
            .replacen("{}", &user.mention().to_string(), 1)
    };
    if enabled {
        if let Some(m) = minutes {
            message.push_str(&lang.temp_minutes_suffix.replacen("{}", &m.to_string(), 1));
            let http = ctx.serenity_context().http.clone();
            let target_id = user.id;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(m * 60)).await;
                if !voice_action_generation_is_current(
                    guild_id.get(),
                    target_id.get(),
                    VOICE_ACTION_DEAF,
                    generation,
                ) {
                    return;
                }
                let edit = serenity::builder::EditMember::new().deafen(false);
                match http
                    .edit_member(
                        guild_id,
                        target_id,
                        &edit,
                        Some("Temporary voice deafen expired"),
                    )
                    .await
                {
                    Ok(_) => log::info!(
                        "voicedeaf: temporary deafen expired for {} in guild {}",
                        target_id,
                        guild_id
                    ),
                    Err(e) => log::warn!(
                        "voicedeaf: failed to expire deafen for {} in guild {}: {}",
                        target_id,
                        guild_id,
                        e
                    ),
                }
            });
        }
    }
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Move the bot to a voice channel, or back to the previous one.
#[poise::command(slash_command, rename = "movebot", user_cooldown = 3)]
async fn movebot(
    ctx: Context<'_>,
    #[description = "Destination voice channel (omitted = return to previous)"]
    #[channel_types("Voice")]
    channel: Option<serenity::GuildChannel>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] movebot invoked by user {} (target: {:?})",
        guild_id,
        ctx.author().id,
        channel.as_ref().map(|c| c.id)
    );
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MOVE_MEMBERS,
    )
    .await
    {
        reply_error(ctx, lang.member_missing_permissions.clone()).await;
        return Ok(());
    }
    let bot_id = ctx.cache().current_user().id;
    let current = ctx
        .guild()
        .and_then(|guild| guild.voice_states.get(&bot_id).and_then(|vs| vs.channel_id));

    let (target_id, target_label, is_return) = match channel {
        Some(ch) => {
            if current == Some(ch.id) {
                reply_error(
                    ctx,
                    lang.movebot_already_there
                        .replacen("{}", &format!("<#{}>", ch.id), 1),
                )
                .await;
                return Ok(());
            }
            if let Some(previous) = current {
                PREVIOUS_BOT_CHANNEL
                    .lock()
                    .unwrap()
                    .insert(guild_id.get(), previous.get());
            }
            (ch.id, format!("<#{}>", ch.id), false)
        }
        None => {
            let Some(previous) = PREVIOUS_BOT_CHANNEL.lock().unwrap().remove(&guild_id.get())
            else {
                reply_error(ctx, lang.movebot_no_previous.clone()).await;
                return Ok(());
            };
            let previous_channel_id = ctx.guild().and_then(|guild| {
                guild
                    .channels
                    .get(&serenity::ChannelId::new(previous))
                    .filter(|ch| ch.kind == serenity::ChannelType::Voice)
                    .map(|ch| ch.id)
            });
            let Some(previous_channel_id) = previous_channel_id else {
                reply_error(ctx, lang.member_invalid_voice_channel.clone()).await;
                return Ok(());
            };
            (
                previous_channel_id,
                format!("<#{}>", previous_channel_id),
                true,
            )
        }
    };

    let edit = serenity::builder::EditMember::new().voice_channel(target_id);
    let reason = if is_return {
        "Return bot to previous voice channel"
    } else {
        "Move bot to voice channel"
    };
    match ctx
        .http()
        .edit_member(guild_id, bot_id, &edit, Some(reason))
        .await
    {
        Ok(_) => {
            let message = if is_return {
                lang.movebot_returned.replacen("{}", &target_label, 1)
            } else {
                lang.movebot_moved.replacen("{}", &target_label, 1)
            };
            ctx.send(
                poise::CreateReply::default()
                    .content(message)
                    .ephemeral(true),
            )
            .await?;
        }
        Err(e) => {
            log::error!(
                "movebot: failed to move bot to {} in guild {}: {}",
                target_id,
                guild_id,
                e
            );
            reply_error(ctx, member_action_error(&lang, &e)).await;
        }
    }
    Ok(())
}

/// Temporarily rename a guild member, restoring the old nickname on expiry.
#[poise::command(slash_command, rename = "tempnick", user_cooldown = 3)]
async fn tempnick(
    ctx: Context<'_>,
    #[description = "User to temporarily rename"] user: serenity::User,
    #[description = "Temporary nickname (1-32 characters)"]
    #[max_length = 32]
    nickname: String,
    #[description = "Duration in minutes (1-1440)"] minutes: u64,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] tempnick invoked by user {} on {} for {} minutes",
        guild_id,
        ctx.author().id,
        user.id,
        minutes
    );
    let trimmed = nickname.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 32 {
        reply_error(ctx, lang.temp_nickname_invalid.clone()).await;
        return Ok(());
    }
    if !(1..=1440).contains(&minutes) {
        reply_error(ctx, lang.temp_action_invalid_minutes.clone()).await;
        return Ok(());
    }
    if !bot_has_guild_permissions(
        ctx.serenity_context(),
        guild_id,
        serenity::Permissions::MANAGE_NICKNAMES,
    )
    .await
    {
        reply_error(ctx, lang.member_missing_permissions.clone()).await;
        return Ok(());
    }
    let original = match ctx.http().get_member(guild_id, user.id).await {
        Ok(member) => member.nick,
        Err(e) => {
            log::warn!(
                "tempnick: member {} lookup failed in guild {}: {}",
                user.id,
                guild_id,
                e
            );
            reply_error(ctx, lang.member_not_found.clone()).await;
            return Ok(());
        }
    };
    let edit = serenity::builder::EditMember::new().nickname(trimmed);
    match ctx
        .http()
        .edit_member(guild_id, user.id, &edit, Some("Temporary nickname"))
        .await
    {
        Ok(_) => {
            let temp_nick = trimmed.to_string();
            let http = ctx.serenity_context().http.clone();
            let target_id = user.id;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(minutes * 60)).await;
                match http.get_member(guild_id, target_id).await {
                    Ok(member) => {
                        let current = member.nick.clone().unwrap_or_default();
                        if current != temp_nick {
                            log::info!(
                                "tempnick: nickname for {} was changed manually, skipping restore",
                                target_id
                            );
                            return;
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "tempnick: failed to fetch {} before restore in guild {}: {}",
                            target_id,
                            guild_id,
                            e
                        );
                    }
                }
                let restore = original.unwrap_or_default();
                let edit = serenity::builder::EditMember::new().nickname(restore);
                match http
                    .edit_member(
                        guild_id,
                        target_id,
                        &edit,
                        Some("Temporary nickname expired"),
                    )
                    .await
                {
                    Ok(_) => log::info!(
                        "tempnick: restored nickname for {} in guild {}",
                        target_id,
                        guild_id
                    ),
                    Err(e) => log::warn!(
                        "tempnick: failed to restore nickname for {} in guild {}: {}",
                        target_id,
                        guild_id,
                        e
                    ),
                }
            });
            let message = lang
                .temp_nickname_done
                .replacen("{}", &user.mention().to_string(), 1)
                .replacen("{}", trimmed, 1)
                .replacen("{}", &minutes.to_string(), 1);
            ctx.send(
                poise::CreateReply::default()
                    .content(message)
                    .ephemeral(true),
            )
            .await?;
        }
        Err(e) => {
            log::error!(
                "tempnick: failed to rename {} in guild {}: {}",
                user.id,
                guild_id,
                e
            );
            reply_error(ctx, member_action_error(&lang, &e)).await;
        }
    }
    Ok(())
}

/// A user or role selected through a Discord mentionable slash option.
#[derive(Debug, Clone)]
enum AccessTarget {
    Member { id: serenity::UserId, name: String },
    Group { id: serenity::RoleId, name: String },
}

impl AccessTarget {
    fn target_type(&self) -> &'static str {
        match self {
            Self::Member { .. } => "user",
            Self::Group { .. } => "role",
        }
    }

    fn id(&self) -> u64 {
        match self {
            Self::Member { id, .. } => id.get(),
            Self::Group { id, .. } => id.get(),
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Member { name, .. } => format!("@{} (utente)", name),
            Self::Group { name, .. } => format!("@{} (ruolo)", name),
        }
    }
}

#[async_trait::async_trait]
impl poise::SlashArgument for AccessTarget {
    async fn extract(
        ctx: &serenity::Context,
        interaction: &serenity::CommandInteraction,
        value: &serenity::ResolvedValue<'_>,
    ) -> Result<Self, poise::SlashArgError> {
        match value {
            serenity::ResolvedValue::User(user, _) => Ok(Self::Member {
                id: user.id,
                name: user.name.clone(),
            }),
            serenity::ResolvedValue::Role(role) => Ok(Self::Group {
                id: role.id,
                name: role.name.clone(),
            }),
            serenity::ResolvedValue::Unresolved(serenity::Unresolved::Mentionable(id)) => {
                if let Some(guild_id) = interaction.guild_id {
                    if let Some(guild) = ctx.cache.guild(guild_id) {
                        let raw = id.get();
                        if let Some(member) = guild.members.get(&serenity::UserId::new(raw)) {
                            return Ok(Self::Member {
                                id: member.user.id,
                                name: member.user.name.clone(),
                            });
                        }
                        if let Some(role) = guild.roles.get(&serenity::RoleId::new(raw)) {
                            return Ok(Self::Group {
                                id: role.id,
                                name: role.name.clone(),
                            });
                        }
                    }
                }
                Err(poise::SlashArgError::new_command_structure_mismatch(
                    "utente o ruolo non trovato nel server",
                ))
            }
            _ => Err(poise::SlashArgError::new_command_structure_mismatch(
                "atteso un utente o un ruolo",
            )),
        }
    }

    fn create(builder: serenity::CreateCommandOption) -> serenity::CreateCommandOption {
        builder.kind(serenity::CommandOptionType::Mentionable)
    }
}

/// Short-lived tokens mapping component custom_ids to local audio paths.
/// Keeping paths out of the custom_id avoids leaking server paths and the
/// Discord 100-character custom_id limit for /audio filenames.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PlayTarget {
    File(String),
    Stream {
        url: String,
        kind: String,
        title: String,
    },
}

struct PlayTokenEntry {
    path: String,
    stream: Option<StreamReplay>,
    created: std::time::Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StreamReplay {
    url: String,
    kind: String,
    title: String,
}

static PLAY_TOKENS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, PlayTokenEntry>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

const PLAY_TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn prune_play_tokens(
    tokens: &mut std::collections::HashMap<String, PlayTokenEntry>,
    now: std::time::Instant,
) {
    tokens.retain(|_, entry| now.duration_since(entry.created) < PLAY_TOKEN_TTL);
}

fn path_has_active_play_token(path: &str) -> bool {
    let now = std::time::Instant::now();
    let mut tokens = PLAY_TOKENS.lock().unwrap();
    prune_play_tokens(&mut tokens, now);
    tokens.values().any(|entry| entry.path == path)
}

fn register_play_token(path: &str) -> String {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let now = std::time::Instant::now();
    {
        let mut tokens = PLAY_TOKENS.lock().unwrap();
        prune_play_tokens(&mut tokens, now);
        tokens.insert(
            token.clone(),
            PlayTokenEntry {
                path: path.to_string(),
                stream: None,
                created: now,
            },
        );
    }
    // Temporary files backing a Play button must outlive track End. Schedule
    // their deletion for when the token expires; if another token still
    // references the path by then, that token's own timer will clean it up.
    if is_temp_audio_path(path) {
        let path = path.to_string();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::time::sleep(PLAY_TOKEN_TTL + std::time::Duration::from_secs(1)).await;
                cleanup_temp_audio_if_unreferenced(&path).await;
            });
        }
    }
    token
}

fn register_stream_play_token(url: &str, kind: &str, title: &str) -> String {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let now = std::time::Instant::now();
    {
        let mut tokens = PLAY_TOKENS.lock().unwrap();
        prune_play_tokens(&mut tokens, now);
        tokens.insert(
            token.clone(),
            PlayTokenEntry {
                path: url.to_string(),
                stream: Some(StreamReplay {
                    url: url.to_string(),
                    kind: kind.to_string(),
                    title: title.to_string(),
                }),
                created: now,
            },
        );
    }
    token
}

fn resolve_play_target(token: &str) -> Option<PlayTarget> {
    let now = std::time::Instant::now();
    let mut tokens = PLAY_TOKENS.lock().unwrap();
    prune_play_tokens(&mut tokens, now);
    let entry = tokens.get(token)?;
    Some(match &entry.stream {
        Some(stream) => PlayTarget::Stream {
            url: stream.url.clone(),
            kind: stream.kind.clone(),
            title: stream.title.clone(),
        },
        None => PlayTarget::File(entry.path.clone()),
    })
}

#[cfg_attr(not(test), allow(dead_code))]
fn resolve_play_token(token: &str) -> Option<String> {
    resolve_play_target(token).map(|target| match target {
        PlayTarget::File(path) => path,
        PlayTarget::Stream { url, .. } => url,
    })
}

/// Send an audit embed to the configured command log channel, if any.
fn spawn_audit_embed(
    data: &Data,
    http: std::sync::Arc<serenity::Http>,
    embed: serenity::CreateEmbed,
) {
    let Some(log_channel_id) = data.command_log_channel_id else {
        return;
    };
    tokio::spawn(async move {
        let message = serenity::CreateMessage::new().embed(embed);
        if let Err(e) = log_channel_id.send_message(&http, message).await {
            log::warn!(
                "audit log: failed to send log to channel {}: {}",
                log_channel_id,
                e
            );
        }
    });
}

/// Resolve a user's display name, preferring the guild member cache (nick /
/// guild-specific data) before the global user cache.
fn member_display_name(
    ctx: &serenity::Context,
    guild_id: Option<serenity::GuildId>,
    user_id: serenity::UserId,
) -> Option<String> {
    if let Some(guild) = guild_id.and_then(|gid| ctx.cache.guild(gid)) {
        if let Some(member) = guild.members.get(&user_id) {
            return Some(member.nick.clone().unwrap_or_else(|| {
                member
                    .user
                    .global_name
                    .clone()
                    .unwrap_or_else(|| member.user.name.clone())
            }));
        }
    }
    ctx.cache
        .user(user_id)
        .map(|u| u.global_name.clone().unwrap_or_else(|| u.name.clone()))
}

/// Build a readable action description for a component interaction (no IDs).
fn component_action_details(
    ctx: &serenity::Context,
    component: &serenity::ComponentInteraction,
    lang: &lang::Lang,
) -> (String, String) {
    let id = component.data.custom_id.as_str();
    if let Some(category) = id.strip_prefix("help:") {
        return (
            lang.audit_action_help.clone(),
            lang.audit_help_category.replacen("{}", category, 1),
        );
    }
    if id == "stop" {
        return (lang.audit_action_stop.clone(), String::new());
    }
    if id.starts_with("play:") {
        return (lang.audit_action_replay.clone(), String::new());
    }
    if let Some(page) = id.strip_prefix("access_page:") {
        return (
            lang.audit_action_access_page.clone(),
            lang.audit_page.replacen("{}", page, 1),
        );
    }
    if let Some((_, option_index)) = parse_poll_custom_id(id) {
        return (
            lang.audit_action_poll_vote.clone(),
            lang.audit_option
                .replacen("{}", &(option_index + 1).to_string(), 1),
        );
    }
    if let Some(sb) = id.strip_prefix("sb:") {
        let parts: Vec<&str> = sb.split(':').collect();
        let action = match parts.first().copied().unwrap_or("") {
            "play" => lang.audit_action_sb_play.clone(),
            "prev" => lang.audit_action_sb_prev.clone(),
            "next" => lang.audit_action_sb_next.clone(),
            "close" => lang.audit_action_sb_close.clone(),
            _ => lang.audit_action_soundboard.clone(),
        };
        return (action, String::new());
    }
    if let Some(menu) = parse_move_user_custom_id(id, component.guild_id) {
        let guild_id = menu.guild_id.or(component.guild_id);
        let destination = match &component.data.kind {
            serenity::ComponentInteractionDataKind::ChannelSelect { values } => {
                values.first().copied().and_then(|cid| {
                    guild_id
                        .and_then(|gid| ctx.cache.guild(gid))
                        .and_then(|guild| {
                            guild.channels.get(&cid).map(|ch| format!("#{}", ch.name))
                        })
                        .or_else(|| Some(lang.audit_selected_channel.clone()))
                })
            }
            _ => None,
        };
        let target = member_display_name(ctx, guild_id, menu.target_id)
            .unwrap_or_else(|| lang.audit_user_fallback.clone());
        let details = match destination {
            Some(channel) => format!("{} → {}", target, channel),
            None => target,
        };
        return (lang.audit_action_move_user.clone(), details);
    }
    (lang.audit_interaction.clone(), String::new())
}

/// Log component interactions (buttons/menus) to the audit channel, including
/// whether the allowlist authorized the interaction.
fn log_component_usage(
    data: &Data,
    lang: &lang::Lang,
    ctx: &serenity::Context,
    component: &serenity::ComponentInteraction,
    allowed: bool,
) {
    let (action, details) = component_action_details(ctx, component, lang);
    let user = &component.user;
    let user_name = component
        .member
        .as_ref()
        .and_then(|m| m.nick.clone())
        .unwrap_or_else(|| {
            member_display_name(ctx, component.guild_id, user.id).unwrap_or_else(|| {
                user.global_name
                    .clone()
                    .unwrap_or_else(|| user.name.clone())
            })
        });
    let channel_label = component
        .channel
        .as_ref()
        .and_then(|ch| ch.name.as_deref())
        .map(|name| format!("#{}", name))
        .unwrap_or_else(|| lang.audit_unknown_channel.clone());
    let (title, colour, outcome) = if allowed {
        (
            lang.audit_interaction_title.clone(),
            0x5865F2,
            lang.audit_outcome_allowed.clone(),
        )
    } else {
        (
            lang.audit_interaction_denied_title.clone(),
            0xED4245,
            lang.audit_outcome_denied.clone(),
        )
    };
    let mut embed = serenity::CreateEmbed::new()
        .title(title)
        .colour(colour)
        .field(&lang.audit_field_user, user_name, false)
        .field(&lang.audit_field_action, action, false)
        .field(&lang.audit_field_outcome, outcome, false)
        .field(&lang.audit_field_channel, channel_label, false)
        .timestamp(serenity::Timestamp::now());
    if !details.is_empty() {
        embed = embed.field(&lang.audit_field_details, details, false);
    }
    spawn_audit_embed(data, ctx.http.clone(), embed);
}

/// Whether a member/user is a configured admin, guild owner, or administrator.
fn is_guild_admin(
    ctx: &serenity::Context,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
    member: Option<&serenity::Member>,
) -> bool {
    if env::var("ADMIN_ID")
        .ok()
        .and_then(|id| id.parse::<u64>().ok())
        == Some(user_id.get())
    {
        return true;
    }
    if let Some(guild) = ctx.cache.guild(guild_id) {
        if guild.owner_id.get() == user_id.get() {
            return true;
        }
        if let Some(member) = member.or_else(|| guild.members.get(&user_id)) {
            if member.permissions.is_some_and(|p| p.administrator()) {
                return true;
            }
            let member_roles: std::collections::HashSet<serenity::RoleId> =
                member.roles.iter().copied().collect();
            if guild
                .roles
                .values()
                .any(|role| member_roles.contains(&role.id) && role.permissions.administrator())
            {
                return true;
            }
        }
    } else if let Some(member) = member {
        if member.permissions.is_some_and(|p| p.administrator()) {
            return true;
        }
    }
    false
}

/// Check the allowlist for a component interaction's invoking user.
async fn component_user_allowed(
    ctx: &serenity::Context,
    data: &Data,
    component: &serenity::ComponentInteraction,
) -> bool {
    let Some(guild_id) = component.guild_id else {
        return false;
    };
    component_user_allowed_in_guild(
        ctx,
        data,
        guild_id,
        component.user.id,
        component.member.as_ref(),
    )
    .await
}

/// Allowlist check for a component interaction using an explicit guild/user.
/// Used for DM interactions where `component.guild_id` is absent and the guild
/// is carried in the custom id instead.
async fn component_user_allowed_in_guild(
    ctx: &serenity::Context,
    data: &Data,
    guild_id: serenity::GuildId,
    user_id: serenity::UserId,
    member: Option<&serenity::Member>,
) -> bool {
    let cached_member = ctx
        .cache
        .guild(guild_id)
        .and_then(|guild| guild.members.get(&user_id).cloned());
    let owned_member = match member {
        Some(member) => Some(member.clone()),
        None => match cached_member {
            Some(cached) => Some(cached),
            None => guild_id.member(&ctx.http, user_id).await.ok(),
        },
    };
    let Some(member) = owned_member else {
        return false;
    };
    if is_guild_admin(ctx, guild_id, user_id, Some(&member)) {
        return true;
    }
    let role_ids: Vec<u64> = member.roles.iter().map(|role| role.get()).collect();
    database::is_bot_user_allowed(&data.db_pool, guild_id.get(), user_id.get(), &role_ids)
        .await
        .unwrap_or(false)
}

/// Format slash command options into readable lines (no IDs).
fn format_resolved_options(options: &[serenity::ResolvedOption<'_>], lang: &lang::Lang) -> String {
    options
        .iter()
        .map(|option| {
            let value = match &option.value {
                serenity::ResolvedValue::String(text) => text.to_string(),
                serenity::ResolvedValue::Integer(value) => value.to_string(),
                serenity::ResolvedValue::Number(value) => value.to_string(),
                serenity::ResolvedValue::Boolean(value) => {
                    if *value {
                        lang.yes_word.clone()
                    } else {
                        lang.no_word.clone()
                    }
                }
                serenity::ResolvedValue::User(user, _) => {
                    format!("@{}", user.global_name.as_deref().unwrap_or(&user.name))
                }
                serenity::ResolvedValue::Role(role) => format!("@{}", role.name),
                serenity::ResolvedValue::Channel(channel) => match &channel.name {
                    Some(name) => format!("#{}", name),
                    None => lang.audit_channel_fallback.clone(),
                },
                serenity::ResolvedValue::Attachment(attachment) => attachment.filename.clone(),
                serenity::ResolvedValue::SubCommand(options)
                | serenity::ResolvedValue::SubCommandGroup(options) => {
                    format_resolved_options(options, lang).replace('\n', ", ")
                }
                _ => "?".to_string(),
            };
            format!("**{}**: {}", option.name, value)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Log every command invocation to the configured audit channel as a readable embed.
async fn log_command_usage(ctx: Context<'_>) {
    let lang = ctx_lang(ctx).await;
    let Some(log_channel_id) = ctx.data().command_log_channel_id else {
        return;
    };

    let (command_name, arguments, target, channel_label) = match ctx {
        Context::Application(app) => {
            if app.interaction_type != poise::CommandInteractionType::Command {
                return;
            }
            let interaction = app.interaction;
            let name = interaction.data.name.clone();
            let command_display = match interaction.data.kind {
                serenity::CommandType::ChatInput => format!("/{}", name),
                _ => name.clone(),
            };
            let arguments = format_resolved_options(&interaction.data.options(), &lang);
            let target = match interaction.data.target() {
                Some(serenity::ResolvedTarget::User(user, _)) => user
                    .global_name
                    .clone()
                    .unwrap_or_else(|| user.name.clone()),
                Some(serenity::ResolvedTarget::Message(message)) => {
                    lang.audit_message_from.replacen(
                        "{}",
                        message
                            .author
                            .global_name
                            .as_deref()
                            .unwrap_or(&message.author.name),
                        1,
                    )
                }
                _ => String::new(),
            };
            let channel_name = application_channel_name(ctx, interaction, &lang);
            (command_display, arguments, target, channel_name)
        }
        Context::Prefix(prefix) => (
            prefix.command.name.clone(),
            String::new(),
            String::new(),
            channel_name_for(ctx, &lang),
        ),
    };

    let author = ctx.author();
    let author_name = author.global_name.as_deref().unwrap_or(&author.name);

    let mut embed = serenity::CreateEmbed::new()
        .title(&lang.audit_command_title)
        .colour(0x5865F2)
        .field(&lang.audit_field_user, author_name, false)
        .field(
            &lang.audit_field_command,
            format!("`{}`", command_name),
            false,
        )
        .field(&lang.audit_field_channel, channel_label, false)
        .timestamp(serenity::Timestamp::now());

    if !target.is_empty() {
        embed = embed.field(&lang.audit_field_target, target, false);
    }
    if !arguments.is_empty() {
        let args = if arguments.chars().count() > 1024 {
            arguments.chars().take(1021).collect::<String>() + "…"
        } else {
            arguments
        };
        embed = embed.field(&lang.audit_field_arguments, args, false);
    }

    let _ = log_channel_id;
    spawn_audit_embed(ctx.data(), ctx.serenity_context().http.clone(), embed);
}

/// Resolve a readable channel label (#name) without exposing numeric IDs.
fn channel_name_for(ctx: Context<'_>, lang: &lang::Lang) -> String {
    if let Some(guild_id) = ctx.guild_id() {
        if let Some(guild) = ctx.cache().guild(guild_id) {
            if let Some(channel) = guild.channels.get(&ctx.channel_id()) {
                return format!("#{}", channel.name);
            }
        }
    } else {
        return lang.audit_direct_message.clone();
    }
    lang.audit_unknown_channel.clone()
}

fn application_channel_name(
    ctx: Context<'_>,
    interaction: &serenity::CommandInteraction,
    lang: &lang::Lang,
) -> String {
    if let Some(name) = interaction
        .channel
        .as_ref()
        .and_then(|channel| channel.name.as_deref())
    {
        return format!("#{}", name);
    }
    channel_name_for(ctx, lang)
}

/// Enforce the optional per-guild TTS or LLM cooldown. Returns `false` when
/// the command should stop (a user-facing cooldown message was already sent).
async fn check_guild_cooldown(ctx: Context<'_>, is_llm: bool) -> bool {
    let Some(guild_id) = ctx.guild_id() else {
        return true;
    };
    let settings = database::load_guild_settings(&ctx.data().db_pool, guild_id.get())
        .await
        .unwrap_or_default();
    let limit = if is_llm {
        settings.llm_cooldown_secs
    } else {
        settings.tts_cooldown_secs
    };
    let Some(limit) = limit else {
        return true;
    };
    let map = if is_llm {
        &ctx.data().last_llm_at
    } else {
        &ctx.data().last_tts_at
    };
    let now = std::time::Instant::now();
    let remaining = {
        let mut guard = map.lock().unwrap();
        if let Some(prev) = guard.get(&guild_id.get()) {
            let elapsed = now.duration_since(*prev).as_secs();
            if elapsed < limit {
                Some(limit - elapsed)
            } else {
                guard.insert(guild_id.get(), now);
                None
            }
        } else {
            guard.insert(guild_id.get(), now);
            None
        }
    };
    if let Some(remaining) = remaining {
        let msg = ctx
            .data()
            .lang
            .cooldown_active
            .replacen("{}", &remaining.to_string(), 1);
        let _ = ctx
            .send(poise::CreateReply::default().content(msg).ephemeral(true))
            .await;
        return false;
    }
    true
}

/// Effective language code for the current guild (per-guild setting with
/// `LANG` env fallback). Used for LLM prompt language.
async fn ctx_lang_code(ctx: Context<'_>) -> String {
    match ctx.guild_id() {
        Some(guild_id) => database::guild_language(&ctx.data().db_pool, guild_id.get()).await,
        None => env::var("LANG").unwrap_or_else(|_| "ita".to_string()),
    }
}

/// Shared language bundle for a guild (per-guild `/settings language` with the
/// global `LANG` env fallback). `None` means DM/no guild.
async fn lang_for_guild(
    data: &Data,
    guild_id: Option<serenity::GuildId>,
) -> std::sync::Arc<lang::Lang> {
    let code = match guild_id {
        Some(guild_id) => database::guild_language(&data.db_pool, guild_id.get()).await,
        None => env::var("LANG").unwrap_or_else(|_| "ita".to_string()),
    };
    lang::Lang::shared_for_code(&code)
}

/// Shared language bundle for the guild of a poise command invocation.
async fn ctx_lang(ctx: Context<'_>) -> std::sync::Arc<lang::Lang> {
    lang_for_guild(ctx.data(), ctx.guild_id()).await
}

/// Whether the invoking user is the server owner, an administrator, or the
/// configured bot admin. This bypasses the allowlist and can use /allow /deny.
async fn is_server_admin(ctx: Context<'_>, guild_id: serenity::GuildId) -> bool {
    let author_id = ctx.author().id;
    let member = ctx.author_member().await;
    is_guild_admin(
        ctx.serenity_context(),
        guild_id,
        author_id,
        member.as_deref(),
    )
}

/// Global poise command check: logs the invocation and enforces the per-guild
/// allowlist managed through /allow and /deny.
async fn command_check(ctx: Context<'_>) -> Result<bool, Error> {
    metrics::global().record_command();
    log_command_usage(ctx).await;

    let Some(guild_id) = ctx.guild_id() else {
        return Ok(false);
    };
    note_user_active_channel(
        ctx.data(),
        &ctx.serenity_context().cache,
        guild_id,
        ctx.author().id,
        ctx.channel_id(),
    );
    let command_name = ctx.command().name.as_str();
    if command_name == "allow" || command_name == "deny" {
        return Ok(true);
    }
    if is_server_admin(ctx, guild_id).await {
        return Ok(true);
    }

    let role_ids: Vec<u64> = ctx
        .author_member()
        .await
        .map(|member| member.roles.iter().map(|role| role.get()).collect())
        .unwrap_or_default();
    let allowed = database::is_bot_user_allowed(
        &ctx.data().db_pool,
        guild_id.get(),
        ctx.author().id.get(),
        &role_ids,
    )
    .await?;
    Ok(allowed)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn format_human_duration(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    if days > 0 {
        format!("{}d {}h", days, hours)
    } else if hours > 0 {
        format!("{}h {}m", hours, minutes)
    } else if minutes > 0 {
        format!("{}m", minutes)
    } else {
        format!("{}s", secs % 60)
    }
}

async fn manage_bot_access(
    ctx: Context<'_>,
    target: AccessTarget,
    grant: bool,
    expires_at: Option<i64>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.access_admin_only)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let action = if grant { "allow" } else { "deny" };
    log::info!(
        "[GUILDID : {}] {} command invoked by user {} on {} (ID: {}, type: {})",
        guild_id,
        action,
        ctx.author().id,
        target.describe(),
        target.id(),
        target.target_type()
    );

    let result = if grant {
        database::allow_bot_target_with_expiry(
            &ctx.data().db_pool,
            guild_id.get(),
            target.id(),
            target.target_type(),
            ctx.author().id.get(),
            expires_at,
        )
        .await
    } else {
        database::deny_bot_target(&ctx.data().db_pool, guild_id.get(), target.id()).await
    };

    let message = match result {
        Ok(true) => {
            let template = if grant {
                &lang.access_allow_added
            } else {
                &lang.access_deny_removed
            };
            let mut msg = template.replacen("{}", &target.describe(), 1);
            if let Some(expires_at) = expires_at {
                let remaining = (expires_at - now_unix()).max(0) as u64;
                msg.push_str(&lang.access_allow_expires_suffix.replacen(
                    "{}",
                    &format_human_duration(remaining),
                    1,
                ));
            }
            msg
        }
        Ok(false) => {
            let template = if grant {
                &lang.access_allow_exists
            } else {
                &lang.access_deny_missing
            };
            template.replacen("{}", &target.describe(), 1)
        }
        Err(e) => {
            log::error!(
                "{}: database error for guild {} target {}: {}",
                action,
                guild_id,
                target.id(),
                e
            );
            lang.access_error.replacen("{}", &e.to_string(), 1)
        }
    };
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Allow a user or role to use the bot on this server, optionally for a
/// limited number of hours.
#[poise::command(slash_command, user_cooldown = 2)]
async fn allow(
    ctx: Context<'_>,
    #[description = "User or role to authorize"] target: AccessTarget,
    #[description = "Duration in hours (optional, empty = permanent)"] duration_hours: Option<u64>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    if let Some(0) = duration_hours {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.allow_duration_zero)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let expires_at =
        duration_hours.map(|hours| now_unix().saturating_add((hours as i64).saturating_mul(3600)));
    manage_bot_access(ctx, target, true, expires_at).await
}

/// Revoke a user's or role's access to the bot on this server.
#[poise::command(slash_command, user_cooldown = 2)]
async fn deny(
    ctx: Context<'_>,
    #[description = "User or role to revoke access from"] target: AccessTarget,
) -> Result<(), Error> {
    manage_bot_access(ctx, target, false, None).await
}

fn user_display_label(
    serenity_ctx: &serenity::Context,
    guild: Option<&serenity::Guild>,
    user_id: u64,
    lang: &lang::Lang,
) -> String {
    let uid = serenity::UserId::new(user_id);
    if let Some(guild) = guild {
        if let Some(member) = guild.members.get(&uid) {
            let name = member.nick.clone().unwrap_or_else(|| {
                member
                    .user
                    .global_name
                    .clone()
                    .unwrap_or_else(|| member.user.name.clone())
            });
            return format!("@{}", name);
        }
    }
    if let Some(user) = serenity_ctx.cache.user(uid) {
        return format!(
            "@{}",
            user.global_name
                .clone()
                .unwrap_or_else(|| user.name.clone())
        );
    }
    lang.access_default_user.clone()
}

const ACCESS_PAGE_SIZE: usize = 8;

async fn build_access_list_page(
    serenity_ctx: &serenity::Context,
    data: &Data,
    guild_id: serenity::GuildId,
    requested_page: usize,
) -> (serenity::CreateEmbed, Vec<serenity::CreateActionRow>, usize) {
    let lang = lang_for_guild(data, Some(guild_id)).await;
    let grants = database::list_bot_access_detailed(&data.db_pool, guild_id.get())
        .await
        .unwrap_or_else(|e| {
            log::error!("access-list: database error for guild {}: {}", guild_id, e);
            Vec::new()
        });
    let total = grants.len();
    let total_pages = if total == 0 {
        1
    } else {
        total.div_ceil(ACCESS_PAGE_SIZE)
    };
    let page = requested_page.min(total_pages.saturating_sub(1));
    let now = now_unix();
    let guild_guard = serenity_ctx.cache.guild(guild_id);
    let guild = guild_guard.as_deref();

    let mut users = Vec::new();
    let mut roles = Vec::new();
    for grant in grants
        .iter()
        .skip(page * ACCESS_PAGE_SIZE)
        .take(ACCESS_PAGE_SIZE)
    {
        let Ok(id) = grant.target_id.parse::<u64>() else {
            continue;
        };
        let label = match grant.target_type.as_str() {
            "user" => user_display_label(serenity_ctx, guild, id, &lang),
            "role" | "everyone" => {
                if id == guild_id.get() {
                    "@everyone".to_string()
                } else {
                    let role_name = guild
                        .and_then(|g| {
                            g.roles
                                .get(&serenity::RoleId::new(id))
                                .map(|r| r.name.clone())
                        })
                        .unwrap_or_else(|| lang.access_default_role.clone());
                    format!("@{}", role_name)
                }
            }
            _ => continue,
        };
        let expiry = match grant.expires_at {
            Some(ts) => {
                let remaining = (ts - now).max(0) as u64;
                lang.access_list_expires_in
                    .replacen("{}", &format_human_duration(remaining), 1)
            }
            None => lang.access_list_never.clone(),
        };
        let added_by = grant
            .added_by
            .parse::<u64>()
            .ok()
            .map(|id| {
                format!(
                    " {}",
                    lang.access_list_added_by.replacen(
                        "{}",
                        &user_display_label(serenity_ctx, guild, id, &lang),
                        1
                    )
                )
            })
            .unwrap_or_default();
        let line = format!("{} — {}{}", label, expiry, added_by);
        if grant.target_type == "user" {
            users.push(line);
        } else {
            roles.push(line);
        }
    }

    let footer = lang
        .access_list_footer
        .replacen("{}", &(page + 1).to_string(), 1)
        .replacen("{}", &total_pages.to_string(), 1);
    let mut embed = serenity::CreateEmbed::new()
        .title(&lang.access_list_title)
        .colour(0x5865F2)
        .footer(serenity::CreateEmbedFooter::new(footer));
    if total == 0 {
        embed = embed.description(&lang.access_list_empty);
    }
    if !users.is_empty() {
        embed = embed.field(
            &lang.access_list_users,
            clip_label(&users.join("\n"), 1024),
            false,
        );
    }
    if !roles.is_empty() {
        embed = embed.field(
            &lang.access_list_roles,
            clip_label(&roles.join("\n"), 1024),
            false,
        );
    }

    let mut components = Vec::new();
    if total_pages > 1 {
        let prev = serenity::CreateButton::new(format!("access_page:{}", page.saturating_sub(1)))
            .label(&lang.access_list_prev)
            .style(serenity::ButtonStyle::Secondary)
            .disabled(page == 0);
        let next =
            serenity::CreateButton::new(format!("access_page:{}", (page + 1).min(total_pages - 1)))
                .label(&lang.access_list_next)
                .style(serenity::ButtonStyle::Secondary)
                .disabled(page + 1 >= total_pages);
        components.push(serenity::CreateActionRow::Buttons(vec![prev, next]));
    }
    (embed, components, page)
}

/// List users and roles currently allowed to use the bot on this server.
#[poise::command(slash_command, rename = "access-list", user_cooldown = 2)]
async fn access_list(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.access_admin_only)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let _ = database::purge_expired_access(&ctx.data().db_pool).await;
    let (embed, components, _) =
        build_access_list_page(ctx.serenity_context(), ctx.data(), guild_id, 0).await;
    ctx.send(
        poise::CreateReply::default()
            .embed(embed)
            .components(components)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Format a playback position as mm:ss.
fn format_duration(d: std::time::Duration) -> String {
    let total = d.as_secs();
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// Filename label used when replaying a file via the Play button.
fn playback_title(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Audio")
        .to_string()
}

/// Truncate a string to at most `max` characters, adding an ellipsis when cut.
fn clip_label(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Human-readable label for a queued track using the stored metadata.
fn track_label(track: &songbird::tracks::TrackHandle) -> String {
    match track_meta(track) {
        Some(meta) if !meta.title.is_empty() => {
            if meta.artist.is_empty() {
                clip_label(&meta.title, 120)
            } else {
                format!(
                    "{} — {}",
                    clip_label(&meta.title, 100),
                    clip_label(&meta.artist, 40)
                )
            }
        }
        _ => "Audio".to_string(),
    }
}

/// Show the current track and the upcoming queue.
#[poise::command(slash_command, user_cooldown = 3)]
async fn queue(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let tracks = {
        let handler = handler_lock.lock().await;
        handler.queue().current_queue()
    };
    if tracks.is_empty() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.queue_empty)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let mut desc = String::new();
    for (i, track) in tracks.iter().take(11).enumerate() {
        let label = track_label(track);
        if i == 0 {
            desc.push_str(&format!("▶️ **{}**\n", label));
        } else {
            desc.push_str(&format!("{}. {}\n", i, label));
        }
    }
    if tracks.len() > 11 {
        desc.push_str(
            &lang
                .queue_more_tracks
                .replacen("{}", &(tracks.len() - 11).to_string(), 1),
        );
    }
    let embed = serenity::CreateEmbed::new()
        .title(
            lang.queue_title
                .replacen("{}", &tracks.len().to_string(), 1),
        )
        .description(desc)
        .color(0x5865F2);
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Skip the current track.
#[poise::command(slash_command, user_cooldown = 3)]
async fn skip(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    log::info!(
        "[GUILDID : {}] skip command invoked by user {}",
        ctx.guild_id().map(|g| g.get()).unwrap_or(0),
        ctx.author().id
    );
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().ok_or(lang.guild_not_found.as_str())?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let handler = handler_lock.lock().await;
    let Some(current) = handler.queue().current() else {
        drop(handler);
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.nothing_playing)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let label = track_label(&current);
    let result = handler.queue().skip();
    drop(handler);
    let msg = match result {
        Ok(()) => lang.skip_done.replacen("{}", &label, 1),
        Err(e) => lang.skip_failed.replacen("{}", &e.to_string(), 1),
    };
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Pause the current track.
#[poise::command(slash_command, user_cooldown = 3)]
async fn pause(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().ok_or(lang.guild_not_found.as_str())?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let handler = handler_lock.lock().await;
    if handler.queue().current().is_none() {
        drop(handler);
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.nothing_playing)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let result = handler.queue().pause();
    drop(handler);
    let msg = match result {
        Ok(()) => lang.paused_done.clone(),
        Err(e) => lang.pause_failed.replacen("{}", &e.to_string(), 1),
    };
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Resume the paused track.
#[poise::command(slash_command, user_cooldown = 3)]
async fn resume(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().ok_or(lang.guild_not_found.as_str())?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let handler = handler_lock.lock().await;
    if handler.queue().current().is_none() {
        drop(handler);
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.nothing_playing)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let result = handler.queue().resume();
    drop(handler);
    let msg = match result {
        Ok(()) => lang.resumed_done.clone(),
        Err(e) => lang.resume_failed.replacen("{}", &e.to_string(), 1),
    };
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Show the currently playing track with position and state.
#[poise::command(slash_command, rename = "nowplaying", user_cooldown = 3)]
async fn nowplaying(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let current = {
        let handler = handler_lock.lock().await;
        handler.queue().current()
    };
    let Some(track) = current else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.nothing_playing)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let meta = track_meta(&track).unwrap_or_default();
    let title = if meta.title.is_empty() {
        lang.audio_default_title.clone()
    } else {
        clip_label(&meta.title, 200)
    };
    let artist = if meta.artist.is_empty() {
        lang.unknown_artist.clone()
    } else {
        clip_label(&meta.artist, 100)
    };
    let info = track.get_info().await.ok();
    let position = info
        .as_ref()
        .map(|i| format_duration(i.position))
        .unwrap_or_else(|| "00:00".to_string());
    let state = match info.as_ref().map(|i| &i.playing) {
        Some(songbird::tracks::PlayMode::Play) => &lang.state_playing,
        Some(songbird::tracks::PlayMode::Pause) => &lang.state_paused,
        _ => &lang.state_stopped,
    };
    let volume = (guild_volume(&ctx.data().volume, guild_id) * 100.0).round() as i64;
    let embed = serenity::CreateEmbed::new()
        .title(&lang.nowplaying_title)
        .color(0x5865F2)
        .field(&lang.field_title, title, false)
        .field(&lang.field_artist, artist, true)
        .field(&lang.field_position, position, true)
        .field(&lang.field_state, state, true)
        .field(&lang.field_volume, format!("{}%", volume), true);
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Remove a track from the queue by 1-based position (1 = currently playing).
#[poise::command(slash_command, rename = "queue-remove", user_cooldown = 3)]
async fn queue_remove(
    ctx: Context<'_>,
    #[description = "Queue position (1 = currently playing)"] position: u64,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().ok_or(lang.guild_not_found.as_str())?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let handler = handler_lock.lock().await;
    let queue = handler.queue();
    let len = queue.len();
    if len == 0 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.queue_empty)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if position == 0 || position as usize > len {
        let msg = lang
            .queue_invalid_position
            .replacen("{}", &len.to_string(), 1);
        ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
            .await?;
        return Ok(());
    }
    let msg = if position == 1 {
        let label = queue
            .current()
            .map(|track| track_label(&track))
            .unwrap_or_else(|| lang.audio_default_title.clone());
        match queue.skip() {
            Ok(()) => lang.queue_removed_current.replacen("{}", &label, 1),
            Err(e) => lang
                .queue_remove_current_failed
                .replacen("{}", &e.to_string(), 1),
        }
    } else if let Some(removed) = queue.dequeue(position as usize - 1) {
        let label = track_label(&removed);
        let _ = removed.stop();
        lang.queue_removed.replacen("{}", &label, 1)
    } else {
        lang.queue_invalid_position_generic.clone()
    };
    drop(handler);
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Clear the queue and stop the current track.
#[poise::command(slash_command, rename = "queue-clear", user_cooldown = 3)]
async fn queue_clear(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().ok_or(lang.guild_not_found.as_str())?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let handler = handler_lock.lock().await;
    let count = handler.queue().len();
    if count == 0 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.queue_already_empty)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    handler.queue().stop();
    drop(handler);
    let msg = lang.queue_cleared.replacen("{}", &count.to_string(), 1);
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Shuffle the tracks after the currently playing one.
#[poise::command(slash_command, rename = "queue-shuffle", user_cooldown = 3)]
async fn queue_shuffle(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().ok_or(lang.guild_not_found.as_str())?;
    let manager = songbird::get(ctx.serenity_context())
        .await
        .ok_or("Songbird not registered")?;
    let Some(handler_lock) = manager.get(guild_id) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.not_connected)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let handler = handler_lock.lock().await;
    let len = handler.queue().len();
    if len <= 2 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.queue_shuffle_min)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let mut rest = Vec::new();
    handler.queue().modify_queue(|vq| {
        rest = vq.drain(1..).collect();
    });
    rest.shuffle(&mut rand::thread_rng());
    let shuffled = rest.len();
    handler.queue().modify_queue(|vq| {
        vq.extend(rest);
    });
    drop(handler);
    let msg = lang.queue_shuffled.replacen("{}", &shuffled.to_string(), 1);
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Set the loop mode for this server: off, track or queue.
#[poise::command(slash_command, rename = "loop", user_cooldown = 3)]
async fn loop_mode(
    ctx: Context<'_>,
    #[description = "Mode: off, track, queue"] mode: String,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    check_speak_permission(ctx).await?;
    let guild_id = ctx.guild_id().ok_or(lang.guild_not_found.as_str())?;
    let Some(mode) = LoopMode::parse(&mode) else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.loop_invalid_mode)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    set_guild_loop_mode(guild_id, mode);
    if let Some(manager) = songbird::get(ctx.serenity_context()).await {
        if let Some(handler_lock) = manager.get(guild_id) {
            let handler = handler_lock.lock().await;
            for track in handler.queue().current_queue() {
                match mode {
                    LoopMode::Track => {
                        let _ = track.enable_loop();
                    }
                    LoopMode::Off | LoopMode::Queue => {
                        let _ = track.disable_loop();
                    }
                }
            }
        }
    }
    let label = match mode {
        LoopMode::Off => "off",
        LoopMode::Track => "track",
        LoopMode::Queue => "queue",
    };
    let msg = match mode {
        LoopMode::Off => lang.loop_off.clone(),
        LoopMode::Track => lang.loop_track.clone(),
        LoopMode::Queue => lang.loop_queue.clone(),
    };
    log::info!(
        "[GUILDID : {}] loop set to {} by user {}",
        guild_id,
        label,
        ctx.author().id
    );
    ctx.send(poise::CreateReply::default().content(msg).ephemeral(true))
        .await?;
    Ok(())
}

/// Whether an IP address belongs to a public (routable) network.
fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] & 0xFE) == 18)
                || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                || (o[0] == 203 && o[1] == 0 && o[2] == 113)
                || o[0] >= 224)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(v4));
            }
            let seg = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xFE00) == 0xFC00
                || (seg[0] & 0xFFC0) == 0xFE80
                || (seg[0] & 0xFFC0) == 0xFEC0)
        }
    }
}

/// Validate the scheme, credentials and literal host of a playback URL.
fn validate_play_url(raw: &str) -> Result<reqwest::Url, &'static str> {
    let url = reqwest::Url::parse(raw).map_err(|_| "invalid_url")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("invalid_url");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("invalid_url");
    }
    let Some(host) = url.host_str() else {
        return Err("invalid_url");
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") || host.to_lowercase().ends_with(".localhost") {
        return Err("invalid_url");
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if !is_public_ip(ip) {
            return Err("invalid_url");
        }
    }
    Ok(url)
}

/// Resolve the URL host and refuse links that point to private/loopback networks.
async fn validate_play_url_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return is_public_ip(ip);
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    match tokio::net::lookup_host((host, port)).await {
        Ok(addrs) => {
            let mut found = false;
            for addr in addrs {
                found = true;
                if !is_public_ip(addr.ip()) {
                    return false;
                }
            }
            found
        }
        Err(_) => false,
    }
}

/// Filter resolved socket addresses to public IPs only. Used by the
/// `/play` DNS resolver so private/loopback addresses are rejected at connect
/// time (closing the DNS-rebinding window after `validate_play_url_host`).
fn filter_public_addrs(
    addrs: impl IntoIterator<Item = std::net::SocketAddr>,
) -> Vec<std::net::SocketAddr> {
    addrs
        .into_iter()
        .filter(|addr| is_public_ip(addr.ip()))
        .collect()
}

/// Resolver used by `/play` that only returns public addresses. Even if an
/// attacker rebinds the hostname between validation and connection, reqwest
/// resolves through this resolver and refuses non-public destinations.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addrs: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let public = filter_public_addrs(addrs);
            if public.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "resolved to a non-public address",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: Box<dyn Iterator<Item = std::net::SocketAddr> + Send> =
                Box::new(public.into_iter());
            Ok(iter)
        })
    }
}

/// Read a response body while enforcing a hard maximum size, even when the
/// server omits or lies about Content-Length.
async fn read_response_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, &'static str> {
    if resp
        .content_length()
        .is_some_and(|len| len as usize > max_bytes)
    {
        return Err("too_large");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| "download_failed")? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err("too_large");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Download a direct audio URL with redirect, SSRF, size and magic-byte checks.
/// Returns the bytes and the detected extension.
async fn download_audio_url(
    initial: &reqwest::Url,
    max_bytes: usize,
) -> Result<(Vec<u8>, String), &'static str> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(PublicOnlyResolver))
        .build()
        .map_err(|_| "download_failed")?;
    let mut url = initial.clone();
    for _ in 0..4 {
        if !validate_play_url_host(&url).await {
            return Err("invalid_url");
        }
        let resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| "download_failed")?;
        let status = resp.status();
        if status.is_redirection() {
            let Some(location) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Err("download_failed");
            };
            let next = url.join(location).map_err(|_| "download_failed")?;
            validate_play_url(next.as_str())?;
            url = next;
            continue;
        }
        if !status.is_success() {
            return Err("download_failed");
        }
        if let Some(ext) = std::path::Path::new(url.path())
            .extension()
            .and_then(|e| e.to_str())
        {
            let ext = ext.to_lowercase();
            if !["mp3", "ogg", "wav", "flac"].contains(&ext.as_str()) {
                return Err("invalid_extension");
            }
        }
        let bytes = read_response_capped(resp, max_bytes).await?;
        if bytes.is_empty() || !looks_like_audio(&bytes) {
            return Err("invalid_audio");
        }
        let ext = if bytes.starts_with(b"fLaC") {
            "flac"
        } else if bytes.starts_with(b"OggS") {
            "ogg"
        } else if bytes.starts_with(b"RIFF") {
            "wav"
        } else {
            "mp3"
        };
        return Ok((bytes, ext.to_string()));
    }
    Err("download_failed")
}

/// Whether external media resolution through yt-dlp is enabled.
fn ytdlp_enabled() -> bool {
    matches!(
        env::var("YTDLP_ENABLED")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "true" | "1" | "yes" | "on"
    )
}

fn ytdlp_binary() -> String {
    env::var("YTDLP_PATH")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "yt-dlp".to_string())
}

fn spotify_configured() -> bool {
    env::var("SPOTIFY_CLIENT_ID")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
        && env::var("SPOTIFY_CLIENT_SECRET")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
}

fn is_audio_extension(ext: &str) -> bool {
    matches!(ext, "mp3" | "ogg" | "wav" | "flac" | "m4a" | "aac" | "opus")
}

fn url_extension(parsed: &reqwest::Url) -> Option<String> {
    std::path::Path::new(parsed.path())
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

/// Lazy stream kinds supported by Songbird.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamKind {
    Hls,
    Http,
    YtDlp,
}

impl StreamKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Http => "http",
            Self::YtDlp => "ytdlp",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "hls" => Some(Self::Hls),
            "http" => Some(Self::Http),
            "ytdlp" => Some(Self::YtDlp),
            _ => None,
        }
    }
}

/// One playable music entry (used for search and playlist resolution).
#[derive(Clone, Debug, PartialEq, Eq)]
struct MusicTrack {
    title: String,
    artist: String,
    url: String,
    kind: StreamKind,
}

/// Result of resolving a single `/play` input.
#[derive(Debug)]
enum ResolvedPlay {
    Download {
        url: reqwest::Url,
    },
    Stream {
        kind: StreamKind,
        url: String,
        title: String,
        artist: String,
    },
}

#[derive(Debug)]
enum PlayResolveError {
    InvalidUrl,
    YtdlpDisabled,
    Unsupported,
    TooLarge,
    SpotifyNotConfigured,
    SpotifyFailed(String),
    YtdlpFailed(String),
}

impl PlayResolveError {
    fn to_message(&self, lang: &lang::Lang, max_size_mb: u64) -> String {
        match self {
            Self::InvalidUrl => lang.play_invalid_url.clone(),
            Self::YtdlpDisabled => lang.music_ytdlp_disabled.clone(),
            Self::Unsupported => lang.music_unsupported.clone(),
            Self::TooLarge => lang
                .file_too_large
                .replacen("{}", &max_size_mb.to_string(), 1),
            Self::SpotifyNotConfigured => lang.music_spotify_not_configured.clone(),
            Self::SpotifyFailed(e) => lang.music_spotify_failed.replacen("{}", e, 1),
            Self::YtdlpFailed(e) => lang.music_search_failed.replacen("{}", e, 1),
        }
    }
}

/// HTTP client for long-lived streams. No total timeout (radio streams never
/// end), but a bounded connect timeout plus the public-only DNS resolver.
fn music_stream_client() -> Result<reqwest::Client, &'static str> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::limited(5))
        .dns_resolver(std::sync::Arc::new(PublicOnlyResolver))
        .build()
        .map_err(|_| "client_failed")
}

fn build_stream_input(
    client: reqwest::Client,
    url: &str,
    kind: StreamKind,
) -> Result<songbird::input::Input, &'static str> {
    match kind {
        StreamKind::Hls => Ok(songbird::input::HlsRequest::new(client, url.to_string()).into()),
        StreamKind::Http => Ok(songbird::input::HttpRequest::new(client, url.to_string()).into()),
        StreamKind::YtDlp => Ok(songbird::input::YoutubeDl::new(client, url.to_string()).into()),
    }
}

struct ProbedStream {
    content_type: String,
    content_length: Option<u64>,
    partial: bool,
}

fn parse_content_range_total(value: &str) -> Option<u64> {
    value.rsplit('/').next()?.trim().parse::<u64>().ok()
}

/// Probe a URL with a tiny range request to learn content type and length.
async fn probe_stream(parsed: &reqwest::Url) -> Result<ProbedStream, &'static str> {
    if !validate_play_url_host(parsed).await {
        return Err("invalid_url");
    }
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(8))
        .timeout(std::time::Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::limited(4))
        .dns_resolver(std::sync::Arc::new(PublicOnlyResolver))
        .build()
        .map_err(|_| "download_failed")?;
    let resp = client
        .get(parsed.clone())
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|_| "download_failed")?;
    let status = resp.status();
    if !status.is_success() {
        return Err("download_failed");
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let content_range_total = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range_total);
    let content_length = content_range_total.or_else(|| {
        resp.headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    });
    let accepts_ranges = status == reqwest::StatusCode::PARTIAL_CONTENT
        || resp
            .headers()
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
    Ok(ProbedStream {
        content_type,
        content_length,
        partial: accepts_ranges,
    })
}

fn is_hls_content_type(content_type: &str) -> bool {
    matches!(
        content_type,
        "application/vnd.apple.mpegurl"
            | "application/x-mpegurl"
            | "audio/mpegurl"
            | "audio/x-mpegurl"
    )
}

fn is_audio_content_type(content_type: &str) -> bool {
    content_type.starts_with("audio/")
        || matches!(
            content_type,
            "application/ogg" | "application/octet-stream" | "video/mp2t" | "video/mp4"
        )
}

fn is_ytdlp_host(host: &str) -> bool {
    host == "youtu.be"
        || host.ends_with("youtube.com")
        || host.ends_with("soundcloud.com")
        || host.ends_with("bandcamp.com")
        || host.ends_with("vimeo.com")
        || host.ends_with("dailymotion.com")
        || host.ends_with("twitch.tv")
}

fn is_spotify_host(host: &str) -> bool {
    host == "open.spotify.com" || host.ends_with(".spotify.com")
}

fn display_title_from_url(parsed: &reqwest::Url) -> String {
    if let Some(segment) = parsed
        .path_segments()
        .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
    {
        let decoded = urlencoding::decode(segment)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| segment.to_string());
        let trimmed = decoded.trim();
        if !trimmed.is_empty() {
            return clip_label(trimmed, 80);
        }
    }
    parsed
        .host_str()
        .map(|h| clip_label(h, 80))
        .unwrap_or_else(|| "Stream".to_string())
}

fn ytdl_entry_to_music_track(value: &serde_json::Value) -> Option<MusicTrack> {
    let title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("Unknown track")
        .to_string();
    let artist = value
        .get("uploader")
        .or_else(|| value.get("channel"))
        .or_else(|| value.get("creator"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .unwrap_or("YouTube")
        .to_string();
    let webpage = value
        .get("webpage_url")
        .and_then(serde_json::Value::as_str)
        .filter(|u| u.starts_with("http"));
    let raw_url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .filter(|u| !u.is_empty());
    let id = value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty());
    let url = if let Some(u) = webpage {
        u.to_string()
    } else if let Some(u) = raw_url.filter(|u| u.starts_with("http")) {
        u.to_string()
    } else if let Some(id) = id {
        format!("https://www.youtube.com/watch?v={id}")
    } else {
        raw_url?.to_string()
    };
    Some(MusicTrack {
        title,
        artist,
        url,
        kind: StreamKind::YtDlp,
    })
}

async fn run_ytdlp_json(args: &[String]) -> Result<serde_json::Value, String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::process::Command::new(ytdlp_binary())
            .args(args)
            .output(),
    )
    .await
    .map_err(|_| "yt-dlp timed out".to_string())?
    .map_err(|e| format!("yt-dlp not available: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let last = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("yt-dlp failed");
        return Err(clip_label(last.trim(), 180));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("yt-dlp json: {e}"))
}

async fn ytdlp_search_tracks(query: &str, limit: usize) -> Result<Vec<MusicTrack>, String> {
    let limit = limit.clamp(1, 10);
    let search = format!("ytsearch{limit}:{query}");
    let value = run_ytdlp_json(&[
        "-J".to_string(),
        "--flat-playlist".to_string(),
        "--skip-download".to_string(),
        "--no-warnings".to_string(),
        search,
    ])
    .await?;
    let entries = value
        .get("entries")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_else(|| vec![value]);
    Ok(entries
        .iter()
        .filter_map(ytdl_entry_to_music_track)
        .take(limit)
        .collect())
}

async fn ytdlp_resolve_url(url: &str) -> Result<MusicTrack, String> {
    let value = run_ytdlp_json(&[
        "-j".to_string(),
        "--no-playlist".to_string(),
        "--skip-download".to_string(),
        "--no-warnings".to_string(),
        "--socket-timeout".to_string(),
        "20".to_string(),
        url.to_string(),
    ])
    .await?;
    ytdl_entry_to_music_track(&value).ok_or_else(|| "no playable result".to_string())
}

async fn ytdlp_playlist_tracks(url: &str, max: usize) -> Result<Vec<MusicTrack>, String> {
    let value = run_ytdlp_json(&[
        "-J".to_string(),
        "--flat-playlist".to_string(),
        "--skip-download".to_string(),
        "--no-warnings".to_string(),
        "--playlist-end".to_string(),
        max.to_string(),
        url.to_string(),
    ])
    .await?;
    if let Some(entries) = value.get("entries").and_then(serde_json::Value::as_array) {
        let tracks: Vec<MusicTrack> = entries
            .iter()
            .filter_map(ytdl_entry_to_music_track)
            .take(max)
            .collect();
        if !tracks.is_empty() {
            return Ok(tracks);
        }
    }
    ytdlp_resolve_url(url).await.map(|track| vec![track])
}

fn spotify_track_from_value(value: &serde_json::Value) -> Option<MusicTrack> {
    let title = value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())?
        .to_string();
    let artist = value
        .get("artists")
        .and_then(serde_json::Value::as_array)
        .map(|artists| {
            artists
                .iter()
                .filter_map(|a| a.get("name").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|a| !a.trim().is_empty())
        .unwrap_or_else(|| "Spotify".to_string());
    let external_url = value
        .get("external_urls")
        .and_then(|u| u.get("spotify"))
        .and_then(serde_json::Value::as_str)
        .filter(|u| u.starts_with("http"))
        .map(str::to_string);
    let url = external_url.or_else(|| {
        value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(|id| format!("https://open.spotify.com/track/{id}"))
    })?;
    Some(MusicTrack {
        title,
        artist,
        url,
        kind: StreamKind::YtDlp,
    })
}

async fn spotify_access_token() -> Result<String, String> {
    let client_id = env::var("SPOTIFY_CLIENT_ID").map_err(|_| "not configured".to_string())?;
    let client_secret =
        env::var("SPOTIFY_CLIENT_SECRET").map_err(|_| "not configured".to_string())?;
    let client = crate::http::client_with_timeout(15);
    let resp = client
        .post("https://accounts.spotify.com/api/token")
        .basic_auth(client_id.trim(), Some(client_secret.trim()))
        .form(&[("grant_type", "client_credentials")])
        .send()
        .await
        .map_err(|e| format!("token request: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("token status {}", resp.status()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|e| format!("token json: {e}"))?;
    body.get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "missing access token".to_string())
}

async fn spotify_get_json(
    path: &str,
    token: &str,
    query: &[(&str, String)],
) -> Result<serde_json::Value, String> {
    let client = crate::http::client_with_timeout(20);
    let resp = client
        .get(format!("https://api.spotify.com/v1{path}"))
        .bearer_auth(token)
        .query(query)
        .send()
        .await
        .map_err(|e| format!("api request: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("api status {}", resp.status()));
    }
    resp.json().await.map_err(|e| format!("api json: {e}"))
}

async fn spotify_search_tracks(query: &str, limit: usize) -> Result<Vec<MusicTrack>, String> {
    let token = spotify_access_token().await?;
    let value = spotify_get_json(
        "/search",
        &token,
        &[
            ("q", query.to_string()),
            ("type", "track".to_string()),
            ("limit", limit.clamp(1, 10).to_string()),
        ],
    )
    .await?;
    let items = value
        .get("tracks")
        .and_then(|t| t.get("items"))
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(items.iter().filter_map(spotify_track_from_value).collect())
}

async fn spotify_lookup_tracks(url: &str, max: usize) -> Result<Vec<MusicTrack>, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "invalid spotify url".to_string())?;
    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    let kind = segments
        .first()
        .copied()
        .ok_or_else(|| "unsupported spotify url".to_string())?;
    let id = segments
        .get(1)
        .copied()
        .ok_or_else(|| "unsupported spotify url".to_string())?;
    let token = spotify_access_token().await?;
    match kind {
        "track" => {
            let value = spotify_get_json(&format!("/tracks/{id}"), &token, &[]).await?;
            spotify_track_from_value(&value)
                .map(|t| vec![t])
                .ok_or_else(|| "track not found".to_string())
        }
        "playlist" => {
            let limit = max.clamp(1, 50).to_string();
            let value = spotify_get_json(
                &format!("/playlists/{id}/tracks"),
                &token,
                &[("limit", limit)],
            )
            .await?;
            let items = value
                .get("items")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(items
                .iter()
                .filter_map(|item| item.get("track").and_then(spotify_track_from_value))
                .take(max)
                .collect())
        }
        "album" => {
            let limit = max.clamp(1, 50).to_string();
            let value =
                spotify_get_json(&format!("/albums/{id}/tracks"), &token, &[("limit", limit)])
                    .await?;
            let items = value
                .get("items")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(items
                .iter()
                .filter_map(spotify_track_from_value)
                .take(max)
                .collect())
        }
        _ => Err("unsupported spotify url".to_string()),
    }
}

/// Convert Spotify metadata tracks to playable YouTube tracks via yt-dlp search.
async fn spotify_tracks_to_ytdlp(
    tracks: Vec<MusicTrack>,
    max: usize,
) -> Result<Vec<MusicTrack>, PlayResolveError> {
    if !ytdlp_enabled() {
        return Err(PlayResolveError::YtdlpDisabled);
    }
    let mut out = Vec::new();
    for track in tracks.into_iter().take(max) {
        let query = format!("{} {}", track.title, track.artist);
        match ytdlp_search_tracks(&query, 1).await {
            Ok(results) => {
                if let Some(mut found) = results.into_iter().next() {
                    found.artist = format!("{} (Spotify)", track.artist);
                    out.push(found);
                }
            }
            Err(e) => {
                log::warn!("spotify -> youtube lookup failed for '{}': {}", query, e);
            }
        }
    }
    if out.is_empty() {
        Err(PlayResolveError::Unsupported)
    } else {
        Ok(out)
    }
}

async fn resolve_spotify_url(
    parsed: &reqwest::Url,
    max: usize,
) -> Result<Vec<MusicTrack>, PlayResolveError> {
    if !spotify_configured() {
        return Err(PlayResolveError::SpotifyNotConfigured);
    }
    if !ytdlp_enabled() {
        return Err(PlayResolveError::YtdlpDisabled);
    }
    let tracks = spotify_lookup_tracks(parsed.as_str(), max)
        .await
        .map_err(PlayResolveError::SpotifyFailed)?;
    if tracks.is_empty() {
        return Err(PlayResolveError::Unsupported);
    }
    spotify_tracks_to_ytdlp(tracks, max).await
}

/// Resolve one `/play` input into a downloadable file or a lazy stream.
async fn resolve_play_input(raw: &str, max_bytes: usize) -> Result<ResolvedPlay, PlayResolveError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PlayResolveError::InvalidUrl);
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        if !ytdlp_enabled() {
            return Err(PlayResolveError::InvalidUrl);
        }
        let mut results = ytdlp_search_tracks(trimmed, 1)
            .await
            .map_err(PlayResolveError::YtdlpFailed)?;
        let first = results
            .drain(..)
            .next()
            .ok_or(PlayResolveError::Unsupported)?;
        return Ok(ResolvedPlay::Stream {
            kind: StreamKind::YtDlp,
            url: first.url,
            title: first.title,
            artist: first.artist,
        });
    }
    let parsed = validate_play_url(trimmed).map_err(|_| PlayResolveError::InvalidUrl)?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if is_spotify_host(&host) {
        let mut tracks = resolve_spotify_url(&parsed, 1).await?;
        let track = tracks
            .drain(..)
            .next()
            .ok_or(PlayResolveError::Unsupported)?;
        return Ok(ResolvedPlay::Stream {
            kind: StreamKind::YtDlp,
            url: track.url,
            title: track.title,
            artist: track.artist,
        });
    }
    let ext = url_extension(&parsed);
    if ext.as_deref() == Some("m3u8") {
        return Ok(ResolvedPlay::Stream {
            kind: StreamKind::Hls,
            url: parsed.to_string(),
            title: display_title_from_url(&parsed),
            artist: "HLS".to_string(),
        });
    }
    if is_ytdlp_host(&host) {
        if !ytdlp_enabled() {
            return Err(PlayResolveError::YtdlpDisabled);
        }
        let track = ytdlp_resolve_url(parsed.as_str())
            .await
            .map_err(PlayResolveError::YtdlpFailed)?;
        return Ok(ResolvedPlay::Stream {
            kind: StreamKind::YtDlp,
            url: track.url,
            title: track.title,
            artist: track.artist,
        });
    }
    let probe = match probe_stream(&parsed).await {
        Ok(p) => Some(p),
        Err(e) => {
            if e == "invalid_url" {
                return Err(PlayResolveError::InvalidUrl);
            }
            if ext.as_deref().is_some_and(is_audio_extension) {
                None
            } else if ytdlp_enabled() {
                let track = ytdlp_resolve_url(parsed.as_str())
                    .await
                    .map_err(PlayResolveError::YtdlpFailed)?;
                return Ok(ResolvedPlay::Stream {
                    kind: StreamKind::YtDlp,
                    url: track.url,
                    title: track.title,
                    artist: track.artist,
                });
            } else {
                return Err(PlayResolveError::Unsupported);
            }
        }
    };
    if let Some(probe) = probe {
        if is_hls_content_type(&probe.content_type) {
            return Ok(ResolvedPlay::Stream {
                kind: StreamKind::Hls,
                url: parsed.to_string(),
                title: display_title_from_url(&parsed),
                artist: "HLS".to_string(),
            });
        }
        if ext.as_deref().is_some_and(is_audio_extension) {
            if let Some(len) = probe.content_length {
                if len > max_bytes as u64 {
                    return Err(PlayResolveError::TooLarge);
                }
                return Ok(ResolvedPlay::Download { url: parsed });
            }
            if is_audio_content_type(&probe.content_type) || probe.partial {
                return Ok(ResolvedPlay::Stream {
                    kind: StreamKind::Http,
                    url: parsed.to_string(),
                    title: display_title_from_url(&parsed),
                    artist: "Stream".to_string(),
                });
            }
            return Ok(ResolvedPlay::Download { url: parsed });
        }
        if is_audio_content_type(&probe.content_type) {
            return Ok(ResolvedPlay::Stream {
                kind: StreamKind::Http,
                url: parsed.to_string(),
                title: display_title_from_url(&parsed),
                artist: "Stream".to_string(),
            });
        }
    } else if ext.as_deref().is_some_and(is_audio_extension) {
        return Ok(ResolvedPlay::Download { url: parsed });
    }
    if ytdlp_enabled() {
        let track = ytdlp_resolve_url(parsed.as_str())
            .await
            .map_err(PlayResolveError::YtdlpFailed)?;
        return Ok(ResolvedPlay::Stream {
            kind: StreamKind::YtDlp,
            url: track.url,
            title: track.title,
            artist: track.artist,
        });
    }
    Err(PlayResolveError::Unsupported)
}

/// Move a freshly enqueued track right after the current one (for /playnext).
async fn move_track_to_next(
    handler_lock: &std::sync::Arc<tokio::sync::Mutex<songbird::Call>>,
    uuid: uuid::Uuid,
) {
    let handler = handler_lock.lock().await;
    handler.queue().modify_queue(|vq| {
        if let Some(pos) = vq.iter().position(|item| item.uuid() == uuid) {
            if pos > 1 {
                if let Some(item) = vq.remove(pos) {
                    let insert_at = 1.min(vq.len());
                    vq.insert(insert_at, item);
                }
            }
        }
    });
}

/// Play a direct audio URL, radio stream, HLS playlist or yt-dlp source.
#[poise::command(slash_command, rename = "play", user_cooldown = 5)]
async fn play_url(
    ctx: Context<'_>,
    #[description = "Direct audio URL, radio stream, HLS playlist or supported link"] url: String,
) -> Result<(), Error> {
    play_url_impl(ctx, url, false).await
}

/// Insert an audio URL, stream or supported link right after the current track.
#[poise::command(slash_command, rename = "playnext", user_cooldown = 5)]
async fn play_next(
    ctx: Context<'_>,
    #[description = "Direct audio URL, radio stream, HLS playlist or supported link"] url: String,
) -> Result<(), Error> {
    play_url_impl(ctx, url, true).await
}

async fn play_url_impl(ctx: Context<'_>, url: String, play_next: bool) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    log::info!(
        "[GUILDID : {}] play command invoked by user {} with url: {}",
        guild_id,
        ctx.author().id,
        url
    );
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let Some(voice_channel) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.must_be_in_voice.clone()).await;
        return Ok(());
    };
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(&lang.play_downloading)
                .ephemeral(true),
        )
        .await?;
    let max_size_mb: u64 = env::var("MAX_AUDIO_FILE_SIZE_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(25);
    let max_bytes = (max_size_mb as usize).saturating_mul(1024 * 1024);
    let start = std::time::Instant::now();
    let resolved = match resolve_play_input(&url, max_bytes).await {
        Ok(r) => r,
        Err(e) => {
            reply_edit(ctx, &reply, e.to_message(&lang, max_size_mb)).await;
            return Ok(());
        }
    };

    enum PreparedPlay {
        File {
            path: String,
            name: String,
        },
        Stream {
            kind: StreamKind,
            url: String,
            title: String,
            artist: String,
        },
    }

    let prepared = match resolved {
        ResolvedPlay::Download { url: parsed } => {
            let (bytes, ext) = match download_audio_url(&parsed, max_bytes).await {
                Ok(result) => result,
                Err(reason) => {
                    let msg = match reason {
                        "invalid_url" => lang.play_invalid_url.clone(),
                        "invalid_extension" => lang.invalid_extension.clone(),
                        "too_large" => {
                            lang.file_too_large
                                .replacen("{}", &max_size_mb.to_string(), 1)
                        }
                        "invalid_audio" => lang.unsupported_file.clone(),
                        _ => lang.audio_download_failed.clone(),
                    };
                    reply_edit(ctx, &reply, msg).await;
                    return Ok(());
                }
            };
            log::info!(
                "[GUILDID : {}] play - downloaded {} bytes in {:?}",
                guild_id,
                bytes.len(),
                start.elapsed()
            );
            let temp_dir =
                env::var("TMP_DIR").unwrap_or_else(|_| "/tmp/discord-llm-bot".to_string());
            if let Err(e) = tokio::fs::create_dir_all(&temp_dir).await {
                log::error!(
                    "[GUILDID : {}] play - failed to create temp dir {}: {}",
                    guild_id,
                    temp_dir,
                    e
                );
                reply_edit(ctx, &reply, lang.audio_download_failed.clone()).await;
                return Ok(());
            }
            let raw_name = parsed.path().rsplit('/').next().unwrap_or("audio");
            let stem: String = std::path::Path::new(raw_name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("audio")
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .take(60)
                .collect();
            let stem = if stem.is_empty() {
                "audio".to_string()
            } else {
                stem
            };
            let safe_name = format!("{}.{}", stem, ext);
            let file_path = format!("{}/{}_{}", temp_dir, uuid::Uuid::new_v4(), safe_name);
            if let Err(e) = tokio::fs::write(&file_path, &bytes).await {
                log::error!(
                    "[GUILDID : {}] play - failed to write temp file {}: {}",
                    guild_id,
                    file_path,
                    e
                );
                reply_edit(ctx, &reply, lang.audio_download_failed.clone()).await;
                return Ok(());
            }
            PreparedPlay::File {
                path: file_path,
                name: safe_name,
            }
        }
        ResolvedPlay::Stream {
            kind,
            url,
            title,
            artist,
        } => {
            log::info!(
                "[GUILDID : {}] play - resolved {} source in {:?}",
                guild_id,
                kind.as_str(),
                start.elapsed()
            );
            PreparedPlay::Stream {
                kind,
                url,
                title,
                artist,
            }
        }
    };

    if let Err(e) = connect_bot_by_voice_client(ctx, voice_channel, ctx.author().id).await {
        log::error!(
            "[GUILDID : {}] play - voice connect failed: {:?}",
            guild_id,
            e
        );
        let msg = match e {
            VoiceConnectError::BotBusy(m) => m,
            VoiceConnectError::Failed(_) => lang.bot_not_ready.clone(),
        };
        reply_edit(ctx, &reply, msg).await;
        return Ok(());
    }
    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
        return Ok(());
    }

    let (track, display_label, components, is_stream) = match prepared {
        PreparedPlay::File { path, name } => {
            let source = songbird::input::File::new(path.clone());
            let track = {
                let mut handler = handler_lock.lock().await;
                enqueue_with_volume(
                    ctx.serenity_context(),
                    &mut handler,
                    source.into(),
                    &ctx.data().volume,
                    guild_id,
                )
                .await
            };
            attach_temp_cleanup(&track, &path);
            register_track_meta_with_path(&track, name.clone(), "URL", &path, guild_id);
            schedule_temp_fallback_cleanup(&path, 6 * 60 * 60);
            (track, name, playback_components(&path), false)
        }
        PreparedPlay::Stream {
            kind,
            url,
            title,
            artist,
        } => {
            let client = match music_stream_client() {
                Ok(c) => c,
                Err(_) => {
                    reply_edit(ctx, &reply, lang.bot_not_ready.clone()).await;
                    return Ok(());
                }
            };
            let source = match build_stream_input(client, &url, kind) {
                Ok(s) => s,
                Err(_) => {
                    reply_edit(ctx, &reply, lang.music_unsupported.clone()).await;
                    return Ok(());
                }
            };
            let track = {
                let mut handler = handler_lock.lock().await;
                enqueue_with_volume(
                    ctx.serenity_context(),
                    &mut handler,
                    source,
                    &ctx.data().volume,
                    guild_id,
                )
                .await
            };
            register_track_meta_with_path(&track, title.clone(), artist.clone(), &url, guild_id);
            let components = stream_playback_components(&url, kind.as_str(), &title);
            (track, title, components, true)
        }
    };
    if play_next {
        move_track_to_next(&handler_lock, track.uuid()).await;
    }
    let content = if play_next {
        lang.play_added_queue.replacen("{}", &display_label, 1)
    } else if is_stream {
        lang.music_stream_now_playing
            .replacen("{}", &display_label, 1)
    } else {
        lang.play_now_playing.replacen("{}", &display_label, 1)
    };
    match reply
        .edit(
            ctx,
            poise::CreateReply::default()
                .content(content)
                .components(components)
                .ephemeral(true),
        )
        .await
    {
        Ok(_) => {}
        Err(e) => {
            let e_str = e.to_string();
            if e_str.contains("Unknown interaction") || e_str.contains("already been acknowledged")
            {
                log::debug!(
                    "play: reply.edit failed (interaction expired, audio already queued): {}",
                    e_str
                );
            } else {
                log::warn!("play: reply.edit failed: {}", e_str);
            }
        }
    }
    Ok(())
}

fn playlist_max_tracks() -> usize {
    env::var("MUSIC_PLAYLIST_MAX")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(25)
        .clamp(1, 50)
}

/// Search YouTube (via yt-dlp) or Spotify metadata.
#[poise::command(slash_command, rename = "musicsearch", user_cooldown = 5)]
async fn music_search(
    ctx: Context<'_>,
    #[description = "Song title, artist or search query"] query: String,
    #[description = "Search Spotify metadata instead of YouTube"] spotify: Option<bool>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 150 {
        reply_error(ctx, lang.music_no_tracks.clone()).await;
        return Ok(());
    }
    if spotify.unwrap_or(false) {
        if !spotify_configured() {
            reply_error(ctx, lang.music_spotify_not_configured.clone()).await;
            return Ok(());
        }
    } else if !ytdlp_enabled() {
        reply_error(ctx, lang.music_ytdlp_disabled.clone()).await;
        return Ok(());
    }
    ctx.defer_ephemeral().await?;
    let results = if spotify.unwrap_or(false) {
        spotify_search_tracks(query, 5)
            .await
            .map_err(PlayResolveError::SpotifyFailed)
    } else {
        ytdlp_search_tracks(query, 5)
            .await
            .map_err(PlayResolveError::YtdlpFailed)
    };
    let results = match results {
        Ok(r) => r,
        Err(e) => {
            reply_error(ctx, e.to_message(&lang, 0)).await;
            return Ok(());
        }
    };
    if results.is_empty() {
        reply_error(ctx, lang.music_no_tracks.clone()).await;
        return Ok(());
    }
    let mut lines = Vec::new();
    for (idx, track) in results.iter().enumerate() {
        let line = lang
            .music_result_line
            .replacen("{}", &(idx + 1).to_string(), 1)
            .replacen("{}", &clip_label(&track.title, 80), 1)
            .replacen("{}", &clip_label(&track.artist, 60), 1);
        lines.push(format!("{}\n{}", line, track.url));
    }
    let embed = serenity::CreateEmbed::new()
        .title(&lang.music_search_title)
        .description(lang.music_search_desc.replacen("{}", query, 1))
        .colour(0x1DB954)
        .fields(vec![(
            "\u{200b}",
            clip_label(&lines.join("\n\n"), 4000),
            false,
        )]);
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Resolve playlist-like inputs (Spotify/YouTube playlists or several URLs).
async fn resolve_playlist_entries(
    raw: &str,
    max: usize,
    max_bytes: usize,
) -> Result<Vec<ResolvedPlay>, PlayResolveError> {
    let sources: Vec<&str> = raw
        .split(['\n', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if sources.is_empty() {
        return Err(PlayResolveError::InvalidUrl);
    }
    if sources.len() == 1 {
        let source = sources[0];
        if source.starts_with("http://") || source.starts_with("https://") {
            let parsed = validate_play_url(source).map_err(|_| PlayResolveError::InvalidUrl)?;
            let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
            if is_spotify_host(&host) {
                let tracks = resolve_spotify_url(&parsed, max).await?;
                return Ok(tracks
                    .into_iter()
                    .map(|t| ResolvedPlay::Stream {
                        kind: StreamKind::YtDlp,
                        url: t.url,
                        title: t.title,
                        artist: t.artist,
                    })
                    .collect());
            }
            let ext = url_extension(&parsed);
            if is_ytdlp_host(&host) && ext.as_deref() != Some("m3u8") {
                if !ytdlp_enabled() {
                    return Err(PlayResolveError::YtdlpDisabled);
                }
                let tracks = ytdlp_playlist_tracks(parsed.as_str(), max)
                    .await
                    .map_err(PlayResolveError::YtdlpFailed)?;
                if !tracks.is_empty() {
                    return Ok(tracks
                        .into_iter()
                        .map(|t| ResolvedPlay::Stream {
                            kind: StreamKind::YtDlp,
                            url: t.url,
                            title: t.title,
                            artist: t.artist,
                        })
                        .collect());
                }
            }
        }
        return resolve_play_input(source, max_bytes).await.map(|r| vec![r]);
    }
    let mut entries = Vec::new();
    let mut first_error: Option<PlayResolveError> = None;
    for source in sources.into_iter().take(max) {
        match resolve_play_input(source, max_bytes).await {
            Ok(entry) => entries.push(entry),
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
    }
    if entries.is_empty() {
        return Err(first_error.unwrap_or(PlayResolveError::Unsupported));
    }
    Ok(entries)
}

/// Queue a playlist (URL or comma/newline-separated list of links).
#[poise::command(slash_command, rename = "playlist", user_cooldown = 10)]
async fn playlist(
    ctx: Context<'_>,
    #[description = "Playlist URL or comma/newline-separated audio/stream URLs"] sources: String,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if let Err(e) = check_permissions(ctx).await {
        reply_error(ctx, e.to_string()).await;
        return Ok(());
    }
    let Some(voice_channel) = ctx.guild().and_then(|guild| {
        guild
            .voice_states
            .get(&ctx.author().id)
            .and_then(|vs| vs.channel_id)
    }) else {
        reply_error(ctx, lang.must_be_in_voice.clone()).await;
        return Ok(());
    };
    ctx.defer_ephemeral().await?;
    let max_size_mb: u64 = env::var("MAX_AUDIO_FILE_SIZE_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(25);
    let max_bytes = (max_size_mb as usize).saturating_mul(1024 * 1024);
    let max_tracks = playlist_max_tracks();
    let entries = match resolve_playlist_entries(&sources, max_tracks, max_bytes).await {
        Ok(e) if !e.is_empty() => e,
        Ok(_) => {
            reply_error(ctx, lang.music_no_tracks.clone()).await;
            return Ok(());
        }
        Err(e) => {
            reply_error(ctx, e.to_message(&lang, max_size_mb)).await;
            return Ok(());
        }
    };

    enum PreparedItem {
        File {
            path: String,
            name: String,
        },
        Stream {
            kind: StreamKind,
            url: String,
            title: String,
            artist: String,
        },
    }

    let temp_dir = env::var("TMP_DIR").unwrap_or_else(|_| "/tmp/discord-llm-bot".to_string());
    let _ = tokio::fs::create_dir_all(&temp_dir).await;
    let mut prepared: Vec<PreparedItem> = Vec::new();
    for entry in entries {
        match entry {
            ResolvedPlay::Stream {
                kind,
                url,
                title,
                artist,
            } => prepared.push(PreparedItem::Stream {
                kind,
                url,
                title,
                artist,
            }),
            ResolvedPlay::Download { url } => match download_audio_url(&url, max_bytes).await {
                Ok((bytes, ext)) => {
                    let raw_name = url.path().rsplit('/').next().unwrap_or("audio");
                    let stem: String = std::path::Path::new(raw_name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("audio")
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                        .take(60)
                        .collect();
                    let stem = if stem.is_empty() {
                        "audio".to_string()
                    } else {
                        stem
                    };
                    let safe_name = format!("{}.{}", stem, ext);
                    let file_path = format!("{}/{}_{}", temp_dir, uuid::Uuid::new_v4(), safe_name);
                    if tokio::fs::write(&file_path, &bytes).await.is_ok() {
                        prepared.push(PreparedItem::File {
                            path: file_path,
                            name: safe_name,
                        });
                    }
                }
                Err(e) => {
                    log::warn!("playlist: failed to download {}: {}", url, e);
                }
            },
        }
    }
    if prepared.is_empty() {
        reply_error(ctx, lang.music_no_tracks.clone()).await;
        return Ok(());
    }
    if let Err(e) = connect_bot_by_voice_client(ctx, voice_channel, ctx.author().id).await {
        let msg = match e {
            VoiceConnectError::BotBusy(m) => m,
            VoiceConnectError::Failed(_) => lang.bot_not_ready.clone(),
        };
        reply_error(ctx, msg).await;
        return Ok(());
    }
    let manager = match songbird::get(ctx.serenity_context()).await {
        Some(m) => m,
        None => {
            reply_error(ctx, lang.bot_not_ready.clone()).await;
            return Ok(());
        }
    };
    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => {
            reply_error(ctx, lang.bot_not_ready.clone()).await;
            return Ok(());
        }
    };
    if !wait_for_voice_connection(&handler_lock).await {
        reply_error(ctx, lang.bot_not_ready.clone()).await;
        return Ok(());
    }
    let mut queued = 0usize;
    for item in prepared {
        match item {
            PreparedItem::File { path, name } => {
                let source = songbird::input::File::new(path.clone());
                let track = {
                    let mut handler = handler_lock.lock().await;
                    enqueue_with_volume(
                        ctx.serenity_context(),
                        &mut handler,
                        source.into(),
                        &ctx.data().volume,
                        guild_id,
                    )
                    .await
                };
                attach_temp_cleanup(&track, &path);
                register_track_meta_with_path(&track, name.clone(), "Playlist", &path, guild_id);
                schedule_temp_fallback_cleanup(&path, 6 * 60 * 60);
                queued += 1;
            }
            PreparedItem::Stream {
                kind,
                url,
                title,
                artist,
            } => {
                let client = match music_stream_client() {
                    Ok(c) => c,
                    Err(_) => break,
                };
                let source = match build_stream_input(client, &url, kind) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let track = {
                    let mut handler = handler_lock.lock().await;
                    enqueue_with_volume(
                        ctx.serenity_context(),
                        &mut handler,
                        source,
                        &ctx.data().volume,
                        guild_id,
                    )
                    .await
                };
                register_track_meta_with_path(
                    &track,
                    title.clone(),
                    artist.clone(),
                    &url,
                    guild_id,
                );
                queued += 1;
            }
        }
    }
    if queued == 0 {
        reply_error(ctx, lang.music_no_tracks.clone()).await;
        return Ok(());
    }
    let stop = serenity::CreateButton::new("stop")
        .label("Stop")
        .style(serenity::ButtonStyle::Danger);
    let rows = vec![serenity::CreateActionRow::Buttons(vec![stop])];
    ctx.send(
        poise::CreateReply::default()
            .content(
                lang.music_playlist_done
                    .replacen("{}", &queued.to_string(), 1),
            )
            .components(rows)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Show information about a server member (or the invoking user).
#[poise::command(slash_command, user_cooldown = 3)]
async fn userinfo(
    ctx: Context<'_>,
    #[description = "User to show (default: yourself)"] user: Option<serenity::UserId>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let target_id = user.unwrap_or(ctx.author().id);
    let member = match guild_id.member(ctx.http(), target_id).await {
        Ok(m) => Some(m),
        Err(_) => ctx
            .cache()
            .guild(guild_id)
            .and_then(|g| g.members.get(&target_id).cloned()),
    };
    let Some(member) = member else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.member_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    let display_name = member.nick.clone().unwrap_or_else(|| {
        member
            .user
            .global_name
            .clone()
            .unwrap_or_else(|| member.user.name.clone())
    });
    let created = member.user.created_at();
    let mut embed = serenity::CreateEmbed::new()
        .title(format!("👤 {}", display_name))
        .color(0x5865F2)
        .field(
            &lang.userinfo_username,
            format!("@{}", member.user.name),
            true,
        )
        .field(
            "🤖 Bot",
            if member.user.bot {
                lang.yes_word.as_str()
            } else {
                lang.no_word.as_str()
            },
            true,
        )
        .field(
            &lang.userinfo_account_created,
            format!("<t:{}:f>", created.unix_timestamp()),
            false,
        );
    if let Some(joined) = member.joined_at {
        embed = embed.field(
            &lang.userinfo_joined_server,
            format!("<t:{}:f>", joined.unix_timestamp()),
            false,
        );
    }
    if let Some(guild) = ctx.cache().guild(guild_id) {
        let mut role_names: Vec<String> = member
            .roles
            .iter()
            .filter(|r| r.get() != guild_id.get())
            .filter_map(|r| guild.roles.get(r).map(|role| role.name.clone()))
            .collect();
        role_names.truncate(25);
        if !role_names.is_empty() {
            embed = embed.field(&lang.userinfo_roles, role_names.join(", "), false);
        }
        if let Some(channel_id) = guild
            .voice_states
            .get(&target_id)
            .and_then(|vs| vs.channel_id)
        {
            if let Some(channel) = guild.channels.get(&channel_id) {
                embed = embed.field(
                    &lang.userinfo_voice_channel,
                    format!("#{}", channel.name),
                    true,
                );
            }
        }
    }
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Show information about the current server.
#[poise::command(slash_command, user_cooldown = 3)]
async fn serverinfo(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if ctx.cache().guild(guild_id).is_none() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let created = guild_id.created_at();
    let embed = {
        let guild = ctx.cache().guild(guild_id).expect("guild checked above");
        let owner_name = ctx
            .cache()
            .user(guild.owner_id)
            .map(|u| u.global_name.clone().unwrap_or_else(|| u.name.clone()))
            .or_else(|| {
                guild
                    .members
                    .get(&guild.owner_id)
                    .map(|m| m.nick.clone().unwrap_or_else(|| m.user.name.clone()))
            })
            .unwrap_or_else(|| lang.serverinfo_owner_fallback.clone());
        let text_channels = guild
            .channels
            .values()
            .filter(|c| matches!(c.kind, serenity::ChannelType::Text))
            .count();
        let voice_channels = guild
            .channels
            .values()
            .filter(|c| matches!(c.kind, serenity::ChannelType::Voice))
            .count();
        serenity::CreateEmbed::new()
            .title(format!("🏠 {}", guild.name))
            .color(0x5865F2)
            .field(&lang.serverinfo_owner, owner_name, true)
            .field(
                &lang.serverinfo_members,
                guild.member_count.to_string(),
                true,
            )
            .field(
                &lang.serverinfo_roles,
                guild.roles.len().saturating_sub(1).to_string(),
                true,
            )
            .field(
                &lang.serverinfo_text_channels,
                text_channels.to_string(),
                true,
            )
            .field(
                &lang.serverinfo_voice_channels,
                voice_channels.to_string(),
                true,
            )
            .field(
                &lang.serverinfo_boost,
                lang.serverinfo_boost_level
                    .replacen("{}", &u8::from(guild.premium_tier).to_string(), 1)
                    .replacen(
                        "{}",
                        &guild.premium_subscription_count.unwrap_or(0).to_string(),
                        1,
                    ),
                true,
            )
            .field(
                &lang.serverinfo_created,
                format!("<t:{}:f>", created.unix_timestamp()),
                false,
            )
    };
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Clear the /ask conversation history for this server.
#[poise::command(slash_command, rename = "reset-chat", user_cooldown = 5)]
async fn reset_chat(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.access_admin_only)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let removed = database::clear_conversation_history(&ctx.data().db_pool, guild_id.get())
        .await
        .unwrap_or_else(|e| {
            log::error!("reset-chat: failed to clear history: {}", e);
            0
        });
    ctx.send(
        poise::CreateReply::default()
            .content(
                ctx.data()
                    .lang
                    .reset_chat_done
                    .replacen("{}", &removed.to_string(), 1),
            )
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

// ============================================================================
// Utility commands: /poll, /remind, /define, /uptime, translate message
// ============================================================================

fn parse_poll_custom_id(custom_id: &str) -> Option<(i64, usize)> {
    let rest = custom_id.strip_prefix("poll:")?;
    let mut parts = rest.split(':');
    let poll_id = parts.next()?.parse::<i64>().ok()?;
    let option_index = parts.next()?.parse::<usize>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((poll_id, option_index))
}

/// Build the public poll embed and its vote buttons. Buttons are omitted once
/// the poll has ended or passed its deadline.
fn build_poll_view(
    poll: &database::PollRecord,
    vote_counts: &[(i64, i64)],
    lang: &lang::Lang,
    now: i64,
) -> (serenity::CreateEmbed, Vec<serenity::CreateActionRow>) {
    let options: Vec<String> = serde_json::from_str(&poll.options_json).unwrap_or_default();
    let counts: std::collections::HashMap<i64, i64> = vote_counts.iter().copied().collect();
    let total: i64 = vote_counts.iter().map(|(_, count)| *count).sum();
    let ended = poll.ended || now >= poll.expires_at;

    let mut lines = String::new();
    for (index, option) in options.iter().enumerate() {
        let count = counts.get(&(index as i64)).copied().unwrap_or(0);
        let percentage = if total > 0 {
            (count as f64) * 100.0 / (total as f64)
        } else {
            0.0
        };
        lines.push_str(&format!(
            "{}. {} — {} ({:.0}%)\n",
            index + 1,
            option,
            count,
            percentage
        ));
    }

    let footer = if ended {
        lang.poll_footer_ended.clone()
    } else {
        lang.poll_footer_open.replacen(
            "{}",
            &format_human_duration((poll.expires_at - now).max(0) as u64),
            1,
        )
    };
    let embed = serenity::CreateEmbed::new()
        .title(format!("📊 {}", clip_label(&poll.question, 200)))
        .description(format!("{}\n\n{}", lang.poll_description, lines))
        .colour(0x5865F2)
        .footer(serenity::CreateEmbedFooter::new(footer));

    let mut components = Vec::new();
    if !ended {
        let mut row = Vec::new();
        for (index, option) in options.iter().enumerate() {
            if row.len() == 5 {
                components.push(serenity::CreateActionRow::Buttons(row));
                row = Vec::new();
            }
            row.push(
                serenity::CreateButton::new(format!("poll:{}:{}", poll.id, index))
                    .label(format!("{}. {}", index + 1, clip_label(option, 70)))
                    .style(serenity::ButtonStyle::Primary),
            );
        }
        if !row.is_empty() {
            components.push(serenity::CreateActionRow::Buttons(row));
        }
    }
    (embed, components)
}

/// Create a button-based poll persisted in SQLite.
#[poise::command(slash_command, user_cooldown = 10)]
async fn poll(
    ctx: Context<'_>,
    #[description = "Poll question"] question: String,
    #[description = "Options separated by |, ; or newline (2-10)"] options: String,
    #[description = "Duration in minutes (default 60, max 10080)"] duration_minutes: Option<u32>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let parsed_options = match utility::validate_poll(&question, &options) {
        Ok(parsed) => parsed,
        Err(err) => {
            let message = match err {
                utility::PollValidationError::QuestionEmpty => &lang.poll_question_empty,
                utility::PollValidationError::QuestionTooLong => &lang.poll_question_too_long,
                utility::PollValidationError::TooFewOptions => &lang.poll_too_few_options,
                utility::PollValidationError::TooManyOptions => &lang.poll_too_many_options,
                utility::PollValidationError::OptionTooLong => &lang.poll_option_too_long,
            };
            ctx.send(
                poise::CreateReply::default()
                    .content(message)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let duration = duration_minutes
        .unwrap_or(60)
        .clamp(1, POLL_MAX_DURATION_MINUTES);
    let now = now_unix();
    let expires_at = now.saturating_add(i64::from(duration) * 60);

    // Send the placeholder first so the message id is known when the poll row
    // is inserted; the same handle is then edited into the final embed.
    let placeholder = serenity::CreateEmbed::new()
        .title(format!("📊 {}", clip_label(question.trim(), 200)))
        .colour(0x5865F2);
    let reply = ctx
        .send(poise::CreateReply::default().embed(placeholder))
        .await?;
    let message = match reply.message().await {
        Ok(message) => message.clone(),
        Err(e) => {
            log::error!("poll: could not fetch message after send: {}", e);
            reply_edit(
                ctx,
                &reply,
                lang.poll_error.replacen("{}", &e.to_string(), 1),
            )
            .await;
            return Ok(());
        }
    };
    let poll_id = match database::create_poll(
        &ctx.data().db_pool,
        database::NewPoll {
            guild_id: guild_id.get(),
            channel_id: message.channel_id.get(),
            message_id: message.id.get(),
            author_id: ctx.author().id.get(),
            question: question.trim(),
            options: &parsed_options,
            created_at: now,
            expires_at,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            log::error!("poll: failed to persist poll: {}", e);
            reply_edit(
                ctx,
                &reply,
                lang.poll_error.replacen("{}", &e.to_string(), 1),
            )
            .await;
            return Ok(());
        }
    };
    let Some(poll_record) = database::get_poll(&ctx.data().db_pool, poll_id)
        .await
        .unwrap_or(None)
    else {
        reply_edit(ctx, &reply, lang.poll_error.replacen("{}", "not found", 1)).await;
        return Ok(());
    };
    let (embed, components) = build_poll_view(&poll_record, &[], &lang, now);
    let _ = reply
        .edit(
            ctx,
            poise::CreateReply::default()
                .embed(embed)
                .components(components),
        )
        .await;
    Ok(())
}

/// Set a persistent reminder delivered in this channel (or via DM).
#[poise::command(slash_command, user_cooldown = 3)]
async fn remind(
    ctx: Context<'_>,
    #[description = "When (e.g. 30s, 10m, 2h, 1d or 1h30m)"] when: String,
    #[description = "Reminder text"] text: String,
    #[description = "Send the reminder privately (DM)"] private: Option<bool>,
    #[description = "Optional voice to speak the reminder in your voice channel"]
    #[autocomplete = "voice_autocomplete"]
    voice: Option<String>,
    #[description = "Audio effect for the voice reminder"]
    #[autocomplete = "effect_autocomplete"]
    effect: Option<String>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let secs = match utility::parse_duration(&when) {
        Ok(secs) if (REMINDER_MIN_SECS..=REMINDER_MAX_SECS).contains(&secs) => secs,
        _ => {
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.remind_invalid_duration)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    let reminder_text = text.trim();
    if reminder_text.is_empty() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.remind_text_empty)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if reminder_text.chars().count() > 300 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.remind_too_long)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let pending = database::count_pending_reminders(
        &ctx.data().db_pool,
        guild_id.get(),
        ctx.author().id.get(),
    )
    .await
    .unwrap_or(0);
    if pending >= REMINDER_MAX_PENDING_PER_USER {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.remind_too_many)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let private = private.unwrap_or(false);
    if private && voice.is_some() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.remind_private_voice)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let (voice_name, voice_effect) = if voice.is_some() {
        match resolve_voice_and_effect(voice, effect, "Google").await {
            Ok((v, e)) => (Some(v), Some(e)),
            Err("invalid_voice") => {
                reply_error(ctx, lang.invalid_voice.clone()).await;
                return Ok(());
            }
            Err(_) => {
                reply_error(ctx, lang.invalid_effect.clone()).await;
                return Ok(());
            }
        }
    } else {
        (None, None)
    };
    let now = now_unix();
    let remind_at = now.saturating_add(secs as i64);
    if let Err(e) = database::create_reminder(
        &ctx.data().db_pool,
        database::NewReminder {
            guild_id: guild_id.get(),
            channel_id: ctx.channel_id().get(),
            user_id: ctx.author().id.get(),
            text: reminder_text,
            remind_at,
            private,
            voice: voice_name.as_deref(),
            effect: voice_effect.as_deref(),
            created_at: now,
        },
    )
    .await
    {
        log::error!("remind: failed to persist reminder: {}", e);
        reply_error(ctx, lang.remind_error.replacen("{}", &e.to_string(), 1)).await;
        return Ok(());
    }
    let content = lang
        .remind_created
        .replacen("{}", &format_human_duration(secs), 1)
        .replacen("{}", reminder_text, 1);
    ctx.send(
        poise::CreateReply::default()
            .content(content)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// List your pending reminders in this server.
#[poise::command(slash_command, rename = "reminders", user_cooldown = 3)]
async fn reminders(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    let rows = database::list_pending_reminders_for_user(
        &ctx.data().db_pool,
        guild_id.get(),
        ctx.author().id.get(),
    )
    .await
    .unwrap_or_else(|e| {
        log::error!("reminders: query failed: {}", e);
        Vec::new()
    });
    if rows.is_empty() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.remind_none)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let now = now_unix();
    let lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let remaining = (row.remind_at - now).max(0) as u64;
            let voice_suffix = row
                .voice
                .as_deref()
                .map(|v| lang.remind_voice_line.replacen("{}", v, 1))
                .unwrap_or_default();
            lang.remind_line
                .replacen("{}", &row.id.to_string(), 1)
                .replacen("{}", &format_human_duration(remaining), 1)
                .replacen(
                    "{}",
                    &format!("{}{}", clip_label(&row.text, 100), voice_suffix),
                    1,
                )
        })
        .collect();
    let embed = serenity::CreateEmbed::new()
        .title(&lang.remind_title)
        .description(clip_label(&lines.join("\n"), 4000))
        .colour(0x5865F2);
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Cancel one of your pending reminders by id.
#[poise::command(slash_command, rename = "remind-cancel", user_cooldown = 3)]
async fn remind_cancel(
    ctx: Context<'_>,
    #[description = "Reminder ID (see /reminders)"] id: i64,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    // Scope the delete to the caller's guild as well as their user id.
    let rows = database::list_pending_reminders_for_user(
        &ctx.data().db_pool,
        guild_id.get(),
        ctx.author().id.get(),
    )
    .await
    .unwrap_or_default();
    if !rows.iter().any(|row| row.id == id) {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.remind_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let cancelled =
        match database::cancel_reminder(&ctx.data().db_pool, id, ctx.author().id.get()).await {
            Ok(cancelled) => cancelled,
            Err(e) => {
                log::error!("remind-cancel: database error: {}", e);
                reply_error(ctx, lang.remind_error.replacen("{}", &e.to_string(), 1)).await;
                return Ok(());
            }
        };
    let message = if cancelled {
        lang.remind_cancelled.replacen("{}", &id.to_string(), 1)
    } else {
        lang.remind_not_found.clone()
    };
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Background loop that marks expired polls ended and updates their message.
async fn poll_expiry_loop(ctx: serenity::Context, db_pool: sqlx::SqlitePool) {
    let lang = lang::Lang::new();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        interval.tick().await;
        let now = now_unix();
        let expired = match database::list_expired_open_polls(&db_pool, now).await {
            Ok(rows) => rows,
            Err(e) => {
                log::warn!("poll_expiry_loop: query failed: {}", e);
                continue;
            }
        };
        for mut poll in expired {
            if let Err(e) = database::end_poll(&db_pool, poll.id).await {
                log::warn!("poll_expiry_loop: failed to end poll {}: {}", poll.id, e);
                continue;
            }
            poll.ended = true;
            let counts = database::poll_vote_counts(&db_pool, poll.id)
                .await
                .unwrap_or_default();
            let (embed, components) = build_poll_view(&poll, &counts, &lang, now);
            let (Ok(channel_id), Ok(message_id)) = (
                poll.channel_id.parse::<u64>(),
                poll.message_id.parse::<u64>(),
            ) else {
                continue;
            };
            let edit = serenity::EditMessage::new()
                .embed(embed)
                .components(components);
            if let Err(e) = serenity::ChannelId::new(channel_id)
                .edit_message(&ctx.http, serenity::MessageId::new(message_id), edit)
                .await
            {
                log::warn!(
                    "poll_expiry_loop: could not update message for poll {}: {}",
                    poll.id,
                    e
                );
            }
        }
    }
}

/// Background scheduler that delivers due reminders (voice, DM or channel).
async fn reminder_loop(ctx: serenity::Context, db_pool: sqlx::SqlitePool) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
    loop {
        interval.tick().await;
        let now = now_unix();
        let due = match database::list_due_reminders(&db_pool, now).await {
            Ok(rows) => rows,
            Err(e) => {
                log::warn!("reminder_loop: query failed: {}", e);
                continue;
            }
        };
        for reminder in due {
            let Ok(user_id) = reminder.user_id.parse::<u64>() else {
                let _ = database::mark_reminder_delivered(&db_pool, reminder.id).await;
                continue;
            };
            let guild_id_u64 = reminder.guild_id.parse::<u64>().unwrap_or(0);
            let lang_code = if guild_id_u64 != 0 {
                database::guild_language(&db_pool, guild_id_u64).await
            } else {
                std::env::var("LANG").unwrap_or_else(|_| "ita".to_string())
            };
            let lang = lang::Lang::shared_for_code(&lang_code);
            let mut delivered = false;

            // Optional voice delivery: speak the reminder in the user's current
            // voice channel through the shared TTS pipeline. Never deliver a
            // private reminder by voice, otherwise its text would leak into a
            // public voice channel.
            if let Some(voice) = reminder.voice.as_deref().filter(|_| !reminder.private) {
                if guild_id_u64 != 0 {
                    let guild_id = serenity::GuildId::new(guild_id_u64);
                    let voice_channel = ctx.cache.guild(guild_id).and_then(|g| {
                        g.voice_states
                            .get(&serenity::UserId::new(user_id))
                            .and_then(|vs| vs.channel_id)
                    });
                    if let Some(channel_id) = voice_channel {
                        if let Some(manager) = songbird::get(&ctx).await {
                            let join_ok = manager
                                .get(guild_id)
                                .map(|h| {
                                    h.try_lock().ok().is_some_and(|guard| {
                                        guard.current_channel() == Some(channel_id.into())
                                    })
                                })
                                .unwrap_or(false);
                            let handler_lock = if join_ok {
                                manager.get(guild_id)
                            } else {
                                manager.join(guild_id, channel_id).await.ok()
                            };
                            if let Some(handler_lock) = handler_lock {
                                if wait_for_voice_connection(&handler_lock).await {
                                    let effect = reminder.effect.as_deref().unwrap_or("none");
                                    match tts::get_or_generate_tts_with_effect(
                                        &reminder.text,
                                        voice,
                                        effect,
                                    )
                                    .await
                                    {
                                        Ok(tts_result) => {
                                            let volume = VOICE_RUNTIME_VOLUME
                                                .get()
                                                .cloned()
                                                .unwrap_or_else(|| {
                                                    std::sync::Arc::new(std::sync::Mutex::new(
                                                        std::collections::HashMap::new(),
                                                    ))
                                                });
                                            let mut handler = handler_lock.lock().await;
                                            if handler.current_channel().is_some() {
                                                let _track = play_file_with_metadata(
                                                    &ctx,
                                                    &mut handler,
                                                    &volume,
                                                    guild_id,
                                                    &tts_result.file_path,
                                                    "Reminder",
                                                    voice,
                                                )
                                                .await;
                                                schedule_temp_fallback_cleanup(
                                                    &tts_result.file_path,
                                                    6 * 60 * 60,
                                                );
                                                delivered = true;
                                            }
                                        }
                                        Err(e) => {
                                            log::warn!(
                                                "reminder_loop: voice TTS failed for reminder {}: {}",
                                                reminder.id,
                                                e
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if !delivered && reminder.private {
                let dm_text = format!("⏰ {}", reminder.text);
                delivered = serenity::UserId::new(user_id)
                    .direct_message(&ctx, serenity::CreateMessage::new().content(dm_text))
                    .await
                    .is_ok();
                if !delivered {
                    log::warn!(
                        "reminder_loop: DM delivery failed for reminder {}; falling back to channel",
                        reminder.id
                    );
                }
            }
            if !delivered {
                if let Ok(channel_id) = reminder.channel_id.parse::<u64>() {
                    let channel_text = lang
                        .remind_delivered
                        .replacen("{}", &user_id.to_string(), 1)
                        .replacen("{}", &reminder.text, 1);
                    delivered = serenity::ChannelId::new(channel_id)
                        .say(&ctx, channel_text)
                        .await
                        .is_ok();
                }
            }
            if !delivered {
                log::error!(
                    "reminder_loop: could not deliver reminder {} in guild {}",
                    reminder.id,
                    reminder.guild_id
                );
            }
            if let Err(e) = database::mark_reminder_delivered(&db_pool, reminder.id).await {
                log::warn!(
                    "reminder_loop: failed to mark reminder {} delivered: {}",
                    reminder.id,
                    e
                );
            }
        }
    }
}

/// Configured UTC offset (minutes) used to interpret local schedule times.
/// Defaults to UTC+60 (Europe/Rome winter time); override with
/// `SCHEDULER_UTC_OFFSET_MINUTES`.
fn scheduler_offset_minutes() -> i64 {
    env::var("SCHEDULER_UTC_OFFSET_MINUTES")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(|v| v.clamp(-14 * 60, 14 * 60))
        .unwrap_or(60)
}

/// Format a Unix timestamp as `YYYY-MM-DD HH:MM` in the configured offset.
fn format_unix_in_offset(timestamp: i64, offset_minutes: i64) -> String {
    let offset = chrono::FixedOffset::east_opt((offset_minutes as i32) * 60)
        .unwrap_or_else(|| chrono::FixedOffset::east_opt(0).unwrap());
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|dt| {
            dt.with_timezone(&offset)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| timestamp.to_string())
}

fn recurrence_label(lang: &lang::Lang, recurrence: &str) -> String {
    match recurrence {
        "daily" => lang.schedule_daily.clone(),
        "weekly" => lang.schedule_weekly.clone(),
        _ => lang.schedule_once.clone(),
    }
}

/// Schedule a recurring or one-shot message in a channel (admin only).
#[poise::command(slash_command, user_cooldown = 5)]
async fn schedule(
    ctx: Context<'_>,
    #[description = "When (30m, 2h, 1d, `YYYY-MM-DD HH:MM`, `HH:MM` or RFC3339)"] when: String,
    #[description = "Message to send (1-1500 chars)"] message: String,
    #[description = "Recurrence: none, daily, weekly (default: none)"] recurrence: Option<String>,
    #[description = "Target text channel (default: current channel)"] channel: Option<
        serenity::Channel,
    >,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        reply_error(ctx, lang.access_admin_only.clone()).await;
        return Ok(());
    }
    let recurrence = recurrence
        .unwrap_or_else(|| "none".to_string())
        .trim()
        .to_lowercase();
    let recurrence = match recurrence.as_str() {
        "none" | "once" => "none",
        "daily" => "daily",
        "weekly" => "weekly",
        _ => {
            reply_error(ctx, lang.schedule_recurrence_invalid.clone()).await;
            return Ok(());
        }
    };
    let content = message.trim();
    if content.is_empty() || content.chars().count() > 1500 {
        reply_error(ctx, lang.schedule_content_invalid.clone()).await;
        return Ok(());
    }
    let channel_id = match channel {
        Some(serenity::Channel::Guild(gc))
            if matches!(
                gc.kind,
                serenity::ChannelType::Text
                    | serenity::ChannelType::News
                    | serenity::ChannelType::PublicThread
                    | serenity::ChannelType::PrivateThread
            ) =>
        {
            if gc.guild_id != guild_id {
                reply_error(ctx, lang.schedule_invalid_channel.clone()).await;
                return Ok(());
            }
            gc.id
        }
        Some(_) => {
            reply_error(ctx, lang.schedule_invalid_channel.clone()).await;
            return Ok(());
        }
        None => ctx.channel_id(),
    };
    let offset = scheduler_offset_minutes();
    let now = now_unix();
    let next_run_at = match utility::parse_schedule_time(&when, now, offset) {
        Ok(ts) => ts,
        Err(utility::ScheduleParseError::Past) => {
            reply_error(ctx, lang.schedule_past.clone()).await;
            return Ok(());
        }
        Err(_) => {
            reply_error(ctx, lang.schedule_invalid_when.clone()).await;
            return Ok(());
        }
    };
    let existing = database::list_scheduled_messages_for_guild(&ctx.data().db_pool, guild_id.get())
        .await
        .unwrap_or_default();
    let max_per_guild: usize = env::var("SCHEDULE_MAX_PER_GUILD")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    if existing.len() >= max_per_guild {
        reply_error(
            ctx,
            lang.schedule_too_many
                .replacen("{}", &max_per_guild.to_string(), 1),
        )
        .await;
        return Ok(());
    }
    let id = match database::create_scheduled_message(
        &ctx.data().db_pool,
        database::NewScheduledMessage {
            guild_id: guild_id.get(),
            channel_id: channel_id.get(),
            author_id: ctx.author().id.get(),
            content,
            next_run_at,
            recurrence,
            timezone_offset_minutes: offset,
            created_at: now,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            log::error!("schedule: failed to persist: {}", e);
            reply_error(ctx, lang.schedule_error.replacen("{}", &e.to_string(), 1)).await;
            return Ok(());
        }
    };
    let when_label = format_unix_in_offset(next_run_at, offset);
    let content = lang
        .schedule_created
        .replacen("{}", &id.to_string(), 1)
        .replacen("{}", &when_label, 1)
        .replacen("{}", &recurrence_label(&lang, recurrence), 1)
        .replacen("{}", &channel_id.get().to_string(), 1)
        .replacen("{}", content, 1);
    ctx.send(
        poise::CreateReply::default()
            .content(content)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// List scheduled messages for this server (admin only).
#[poise::command(slash_command, user_cooldown = 5)]
async fn schedules(ctx: Context<'_>) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        reply_error(ctx, lang.access_admin_only.clone()).await;
        return Ok(());
    }
    let rows = database::list_scheduled_messages_for_guild(&ctx.data().db_pool, guild_id.get())
        .await
        .unwrap_or_default();
    if rows.is_empty() {
        reply_error(ctx, lang.schedule_list_empty.clone()).await;
        return Ok(());
    }
    let lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let when = format_unix_in_offset(row.next_run_at, row.timezone_offset_minutes);
            lang.schedule_line
                .replacen("{}", &row.id.to_string(), 1)
                .replacen("{}", &when, 1)
                .replacen("{}", &recurrence_label(&lang, &row.recurrence), 1)
                .replacen("{}", &row.channel_id, 1)
                .replacen("{}", &clip_label(&row.content, 120), 1)
        })
        .collect();
    let embed = serenity::CreateEmbed::new()
        .title(&lang.schedule_list_title)
        .description(clip_label(&lines.join("\n"), 4000))
        .colour(0x5865F2);
    ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
        .await?;
    Ok(())
}

/// Cancel a scheduled message by id (admin only).
#[poise::command(slash_command, rename = "schedule-cancel", user_cooldown = 5)]
async fn schedule_cancel(
    ctx: Context<'_>,
    #[description = "Scheduled message ID (see /schedules)"] id: i64,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        reply_error(ctx, lang.access_admin_only.clone()).await;
        return Ok(());
    }
    let cancelled =
        match database::cancel_scheduled_message(&ctx.data().db_pool, guild_id.get(), id).await {
            Ok(cancelled) => cancelled,
            Err(e) => {
                reply_error(ctx, lang.schedule_error.replacen("{}", &e.to_string(), 1)).await;
                return Ok(());
            }
        };
    let message = if cancelled {
        lang.schedule_cancelled.replacen("{}", &id.to_string(), 1)
    } else {
        lang.schedule_not_found.clone()
    };
    ctx.send(
        poise::CreateReply::default()
            .content(message)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Background loop delivering due scheduled channel messages.
async fn scheduled_message_loop(ctx: serenity::Context, db_pool: sqlx::SqlitePool) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
    loop {
        interval.tick().await;
        let now = now_unix();
        let due = match database::list_due_scheduled_messages(&db_pool, now).await {
            Ok(rows) => rows,
            Err(e) => {
                log::warn!("scheduled_message_loop: query failed: {}", e);
                continue;
            }
        };
        for job in due {
            let next = utility::next_recurrence_run(job.next_run_at, &job.recurrence, now);
            // Advance/deactivate before sending so a crash cannot duplicate a job.
            let db_result = if let Some(next_run_at) = next {
                database::reschedule_scheduled_message(&db_pool, job.id, next_run_at, now).await
            } else {
                database::deactivate_scheduled_message(&db_pool, job.id, now).await
            };
            if let Err(e) = db_result {
                log::warn!(
                    "scheduled_message_loop: failed to update job {}: {}",
                    job.id,
                    e
                );
                continue;
            }
            let Ok(channel_id) = job.channel_id.parse::<u64>() else {
                log::warn!(
                    "scheduled_message_loop: invalid channel id for job {}",
                    job.id
                );
                continue;
            };
            if let Err(e) = serenity::ChannelId::new(channel_id)
                .say(&ctx, &job.content)
                .await
            {
                log::warn!(
                    "scheduled_message_loop: failed to send job {} in guild {}: {}",
                    job.id,
                    job.guild_id,
                    e
                );
            }
        }
    }
}

/// Look up a word definition via dictionaryapi.dev, with LLM fallback.
#[poise::command(slash_command, user_cooldown = 5)]
async fn define(
    ctx: Context<'_>,
    #[description = "Word to define"] term: String,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    if !check_guild_cooldown(ctx, true).await {
        return Ok(());
    }
    let term = match utility::validate_define_term(&term) {
        Ok(term) => term,
        Err(()) => {
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.define_invalid_term)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
    };
    ctx.defer_ephemeral().await?;

    if let Some(cached) = definition_cache().get(&term) {
        let mut embed = serenity::CreateEmbed::new()
            .title(format!("📖 {}", cached.word))
            .colour(0x5865F2);
        if let Some(phonetic) = &cached.phonetic {
            embed = embed.description(format!("*{}*", phonetic));
        }
        for entry in &cached.entries {
            let field_name = if entry.part_of_speech.is_empty() {
                "Definition"
            } else {
                entry.part_of_speech.as_str()
            };
            embed = embed.field(field_name, clip_label(&entry.definition, 1024), false);
        }
        embed = embed.footer(serenity::CreateEmbedFooter::new(
            &lang.define_source_dictionary,
        ));
        ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
            .await?;
        return Ok(());
    }

    let url = format!(
        "https://api.dictionaryapi.dev/api/v2/entries/en/{}",
        urlencoding::encode(&term)
    );
    let fetched = async {
        let client = http::client_with_timeout(8);
        let response = client.get(&url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let payload: serde_json::Value = response.json().await.ok()?;
        utility::parse_definition_response(&payload)
    }
    .await;

    if let Some(definition) = fetched {
        definition_cache().insert(&term, definition.clone());
        let mut embed = serenity::CreateEmbed::new()
            .title(format!("📖 {}", definition.word))
            .colour(0x5865F2);
        if let Some(phonetic) = &definition.phonetic {
            embed = embed.description(format!("*{}*", phonetic));
        }
        for entry in &definition.entries {
            let field_name = if entry.part_of_speech.is_empty() {
                "Definition"
            } else {
                entry.part_of_speech.as_str()
            };
            embed = embed.field(field_name, clip_label(&entry.definition, 1024), false);
        }
        embed = embed.footer(serenity::CreateEmbedFooter::new(
            &lang.define_source_dictionary,
        ));
        ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
            .await?;
        return Ok(());
    }

    if llm::is_configured() {
        let lang_code = ctx_lang_code(ctx).await;
        match llm::define(&term, &lang_code).await {
            Ok(definition) => {
                let embed = serenity::CreateEmbed::new()
                    .title(format!("📖 {}", term))
                    .description(clip_label(&definition, 2000))
                    .colour(0x5865F2)
                    .footer(serenity::CreateEmbedFooter::new(&lang.define_source_llm));
                ctx.send(poise::CreateReply::default().embed(embed).ephemeral(true))
                    .await?;
                return Ok(());
            }
            Err(e) => {
                log::warn!("define: LLM fallback failed for '{}': {}", term, e);
                ctx.send(
                    poise::CreateReply::default()
                        .content(lang.define_error.replacen("{}", &e, 1))
                        .ephemeral(true),
                )
                .await?;
                return Ok(());
            }
        }
    }

    ctx.send(
        poise::CreateReply::default()
            .content(lang.define_not_found.replacen("{}", &term, 1))
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Show how long the bot has been running.
#[poise::command(slash_command, user_cooldown = 3)]
async fn uptime(ctx: Context<'_>) -> Result<(), Error> {
    let content = ctx
        .data()
        .lang
        .uptime_message
        .replacen("{}", &uptime_string(), 1);
    ctx.send(
        poise::CreateReply::default()
            .content(content)
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// Translate a selected message from Discord's message context menu (text
/// only, no voice required). Target language: TRANSLATE_REPLY_TARGET (default en).
#[poise::command(context_menu_command = "Translate message", user_cooldown = 5)]
async fn translate_message(ctx: Context<'_>, message: serenity::Message) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(_guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };
    if !check_guild_cooldown(ctx, true).await {
        return Ok(());
    }
    if !llm::is_configured() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.ask_not_configured)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let text = message.content.trim();
    if text.is_empty() {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.translate_empty_message)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    if text.chars().count() > 500 {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.ask_text_too_long)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }
    let target = env::var("TRANSLATE_REPLY_TARGET")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "en".to_string());
    ctx.defer_ephemeral().await?;
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(
                    lang.translating
                        .replacen("{}", text, 1)
                        .replacen("{}", &target, 1)
                        .replacen("{}", "", 1),
                )
                .ephemeral(true),
        )
        .await?;
    let lang_code = ctx_lang_code(ctx).await;
    match llm::translate(text, &target, &lang_code).await {
        Ok(translated) => {
            let _ = database::insert_sentence(&ctx.data().db_pool, &translated).await;
            let content =
                lang.translate_result
                    .replacen("{}", &target, 1)
                    .replacen("{}", &translated, 1);
            reply_edit(ctx, &reply, content).await;
        }
        Err(e) => {
            log::error!("translate-message: LLM failed: {}", e);
            ctx.data()
                .error_tracker
                .record_error(&BotError::api_error("llm", &e, None));
            reply_edit(ctx, &reply, lang.ask_error.to_string()).await;
        }
    }
    Ok(())
}

/// View or update per-guild bot settings.
#[poise::command(slash_command, user_cooldown = 3)]
#[allow(clippy::too_many_arguments)]
async fn settings(
    ctx: Context<'_>,
    #[description = "New volume 0-100 (optional)"] volume: Option<i64>,
    #[description = "Enable/disable auto-join on this server"] auto_join: Option<bool>,
    #[description = "Enable/disable welcome messages"] welcome: Option<bool>,
    #[description = "Enable/disable goodbye messages"] goodbye: Option<bool>,
    #[description = "Enable/disable here-I-am announcements"] here_i_am: Option<bool>,
    #[description = "Lobby channel for temporary voice channels"]
    #[channel_types("Voice")]
    temp_voice_lobby: Option<serenity::GuildChannel>,
    #[description = "Server language: ita or eng (default to fall back to env)"] language: Option<
        String,
    >,
    #[description = "TTS cooldown in seconds (0 = default)"] tts_cooldown_secs: Option<i64>,
    #[description = "LLM cooldown in seconds (0 = default)"] llm_cooldown_secs: Option<i64>,
    #[description = "Idle seconds before disconnect (0 = default)"] idle_secs: Option<i64>,
    #[description = "Cooldown after manual leave in seconds (0 = default)"]
    manual_leave_secs: Option<i64>,
    #[description = "Minimum eavesdrop interval in seconds (0 = default)"]
    eavesdrop_min_secs: Option<i64>,
    #[description = "Maximum eavesdrop interval in seconds (0 = default)"]
    eavesdrop_max_secs: Option<i64>,
    #[description = "Reset all settings to defaults"] reset: Option<bool>,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.guild_not_found)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    };
    if !is_server_admin(ctx, guild_id).await {
        ctx.send(
            poise::CreateReply::default()
                .content(&lang.access_admin_only)
                .ephemeral(true),
        )
        .await?;
        return Ok(());
    }

    let mut current = database::load_guild_settings(&ctx.data().db_pool, guild_id.get()).await?;
    let mut settings_changed = false;
    let mut reset_done = false;

    if reset.unwrap_or(false) {
        current = database::GuildSettings::default();
        settings_changed = true;
        reset_done = true;
    }
    if let Some(value) = auto_join {
        current.auto_join = Some(value);
        settings_changed = true;
    }
    if let Some(value) = welcome {
        current.auto_join_welcome = Some(value);
        settings_changed = true;
    }
    if let Some(value) = goodbye {
        current.auto_join_goodbye = Some(value);
        settings_changed = true;
    }
    if let Some(value) = here_i_am {
        current.auto_join_here_i_am = Some(value);
        settings_changed = true;
    }
    if let Some(channel) = temp_voice_lobby {
        current.temp_voice_lobby = Some(channel.id.get());
        settings_changed = true;
    }
    if let Some(code) = language {
        let normalized = code.trim().to_lowercase();
        if normalized.is_empty() || normalized == "default" || normalized == "env" {
            current.language = None;
        } else if normalized == "ita" || normalized == "eng" {
            current.language = Some(normalized);
        } else {
            ctx.send(
                poise::CreateReply::default()
                    .content(&lang.settings_invalid_language)
                    .ephemeral(true),
            )
            .await?;
            return Ok(());
        }
        settings_changed = true;
    }
    if let Some(secs) = tts_cooldown_secs {
        current.tts_cooldown_secs = (secs > 0).then_some(secs as u64);
        settings_changed = true;
    }
    if let Some(secs) = llm_cooldown_secs {
        current.llm_cooldown_secs = (secs > 0).then_some(secs as u64);
        settings_changed = true;
    }
    if let Some(secs) = idle_secs {
        current.auto_join_idle_secs = (secs > 0).then_some(secs as u64);
        settings_changed = true;
    }
    if let Some(secs) = manual_leave_secs {
        current.manual_leave_cooldown_secs = (secs > 0).then_some(secs as u64);
        settings_changed = true;
    }
    if let Some(secs) = eavesdrop_min_secs {
        current.eavesdrop_min_secs = (secs > 0).then_some(secs as u64);
        settings_changed = true;
    }
    if let Some(secs) = eavesdrop_max_secs {
        current.eavesdrop_max_secs = (secs > 0).then_some(secs as u64);
        settings_changed = true;
    }
    if settings_changed {
        database::save_guild_settings(&ctx.data().db_pool, guild_id.get(), &current).await?;
        log::info!(
            "[GUILDID : {}] settings updated by user {} (reset: {})",
            guild_id,
            ctx.author().id,
            reset_done
        );
    }

    let mut volume_note = None;
    if let Some(level) = volume {
        let level = level.clamp(0, 100);
        let vol = level as f32 / 100.0;
        set_guild_volume_in_memory(&ctx.data().volume, guild_id, vol);
        database::set_guild_volume(&ctx.data().db_pool, guild_id.get(), vol).await?;
        if let Some(manager) = songbird::get(ctx.serenity_context()).await {
            if let Some(handler_lock) = manager.get(guild_id) {
                let handler = handler_lock.lock().await;
                if let Some(track) = handler.queue().current() {
                    let _ = track.set_volume(vol);
                }
            }
        }
        volume_note = Some(lang.volume_set.replacen("{}", &level.to_string(), 1));
    }

    let status_for = |value: Option<bool>, default: bool| -> String {
        match value {
            Some(true) => lang.status_active.clone(),
            Some(false) => lang.status_inactive.clone(),
            None => format!(
                "{} ({})",
                lang.status_default,
                if default {
                    &lang.status_active
                } else {
                    &lang.status_inactive
                }
            ),
        }
    };
    let seconds_for = |value: Option<u64>, default: u64| -> String {
        match value {
            Some(v) => format!("{}s", v),
            None => format!("{} ({}s)", lang.status_default, default),
        }
    };

    let current_volume = (guild_volume(&ctx.data().volume, guild_id) * 100.0).round() as i64;
    let temp_voice =
        match auto_join::temp_voice_lobby_for_guild(&ctx.data().db_pool, guild_id.get()).await {
            Some(lobby) => ctx
                .cache()
                .guild(guild_id)
                .and_then(|g| g.channels.get(&lobby).map(|c| c.name.clone()))
                .map(|name| format!("{} (#{})", lang.status_active, name))
                .unwrap_or_else(|| lang.status_active.clone()),
            None => lang.status_inactive.clone(),
        };
    let eavesdrop =
        match voice_eavesdrop::is_enabled_for_guild(&ctx.data().db_pool, guild_id.get()).await {
            Ok(true) => lang.status_active.clone(),
            Ok(false) => lang.status_inactive.clone(),
            Err(_) => lang.status_not_initialized.clone(),
        };
    let language_value = match &current.language {
        Some(code) => code.clone(),
        None => format!(
            "{} ({})",
            lang.status_default,
            env::var("LANG").unwrap_or_else(|_| "ita".to_string())
        ),
    };

    let embed = serenity::CreateEmbed::new()
        .title(&lang.settings_title)
        .color(0x5865F2)
        .field(&lang.settings_volume, format!("{}%", current_volume), true)
        .field(
            &lang.settings_auto_join,
            status_for(current.auto_join, ctx.data().auto_join_enabled),
            true,
        )
        .field(
            &lang.settings_welcome,
            status_for(current.auto_join_welcome, ctx.data().auto_join_welcome),
            true,
        )
        .field(
            &lang.settings_goodbye,
            status_for(current.auto_join_goodbye, ctx.data().auto_join_goodbye),
            true,
        )
        .field(
            &lang.settings_here_i_am,
            status_for(
                current.auto_join_here_i_am,
                ctx.data().auto_join_shared.here_i_am_enabled,
            ),
            true,
        )
        .field(&lang.settings_temp_voice, temp_voice, true)
        .field(&lang.settings_eavesdrop, eavesdrop, true)
        .field(&lang.settings_language, language_value, true)
        .field(
            &lang.settings_tts_cooldown,
            seconds_for(current.tts_cooldown_secs, 0),
            true,
        )
        .field(
            &lang.settings_llm_cooldown,
            seconds_for(current.llm_cooldown_secs, 0),
            true,
        )
        .field(
            &lang.settings_idle_disconnect,
            seconds_for(
                current.auto_join_idle_secs,
                auto_join::config_idle_disconnect_secs(),
            ),
            true,
        )
        .field(
            &lang.settings_manual_leave_cooldown,
            seconds_for(
                current.manual_leave_cooldown_secs,
                auto_join::config_manual_leave_cooldown_secs(),
            ),
            true,
        )
        .field(
            &lang.settings_eavesdrop_min,
            seconds_for(current.eavesdrop_min_secs, lang::eavesdrop_secs_range().0),
            true,
        )
        .field(
            &lang.settings_eavesdrop_max,
            seconds_for(current.eavesdrop_max_secs, lang::eavesdrop_secs_range().1),
            true,
        );

    let mut reply = poise::CreateReply::default().embed(embed).ephemeral(true);
    if reset_done {
        reply = reply.content(&lang.settings_reset_done);
    } else if settings_changed {
        reply = reply.content(&lang.settings_saved);
    } else if let Some(note) = volume_note {
        reply = reply.content(note);
    }
    ctx.send(reply).await?;
    Ok(())
}

/// Change bot avatar.
#[poise::command(slash_command, user_cooldown = 5)]
async fn avatar(
    ctx: Context<'_>,
    #[description = "New bot avatar"] image: serenity::Attachment,
) -> Result<(), Error> {
    let lang = ctx_lang(ctx).await;
    let Some(guild_id) = ctx.guild_id() else {
        reply_error(ctx, lang.guild_not_found.clone()).await;
        return Ok(());
    };

    let admin_id = env::var("ADMIN_ID").unwrap_or_default();
    let env_guild_id = env::var("GUILD_ID").unwrap_or_default();

    ctx.defer_ephemeral().await?;
    // Create reply early so all subsequent messages edit the deferred response
    // instead of creating followup messages (cleaner UX, avoids "already
    // acknowledged" errors if the on_error handler also tries to send).
    let reply = ctx
        .send(
            poise::CreateReply::default()
                .content(&lang.processing)
                .ephemeral(true),
        )
        .await?;

    // Verify admin permissions and guild restrictions first (like Python's flow)
    if guild_id.to_string() != env_guild_id || ctx.author().id.to_string() != admin_id {
        log::info!("Avatar update restricted to parent server administrators only");
        reply_edit(ctx, &reply, lang.admin_parent_server.clone()).await;
        return Ok(());
    }

    log::info!(
        "[GUILDID : {}] avatar command invoked by user {} with image: {}",
        guild_id,
        ctx.author().id,
        image.filename
    );

    // Verify the user is a guild administrator (same check as /restart)
    if let Err(msg) = require_guild_admin(ctx).await {
        reply_edit(ctx, &reply, msg).await;
        return Ok(());
    }

    // Check content type (like Python's check_image_with_pil)
    if !image
        .content_type
        .as_deref()
        .is_some_and(|ct| ct.starts_with("image/"))
    {
        reply_edit(ctx, &reply, lang.unsupported_file.clone()).await;
        return Ok(());
    }

    // Download image bytes with proper error handling
    let bytes = match tts::http_client().get(&image.url).send().await {
        Ok(resp) => match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => {
                log::error!(
                    "[GUILDID : {}] avatar - failed to read image bytes: {}",
                    guild_id,
                    e
                );
                reply_edit(ctx, &reply, lang.discord_api_error.clone()).await;
                return Ok(());
            }
        },
        Err(e) => {
            log::error!(
                "[GUILDID : {}] avatar - failed to download image: {}",
                guild_id,
                e
            );
            reply_edit(ctx, &reply, lang.discord_api_error.clone()).await;
            return Ok(());
        }
    };

    if bytes.is_empty() {
        log::warn!(
            "[GUILDID : {}] avatar - downloaded image is empty",
            guild_id
        );
        reply_edit(ctx, &reply, lang.unsupported_file.clone()).await;
        return Ok(());
    }

    // Validate image using the image crate (like Python's check_image_with_pil)
    match validate_image_bytes(&bytes) {
        Ok((w, h)) => {
            log::info!(
                "[GUILDID : {}] avatar - image validated: {}x{} pixels",
                guild_id,
                w,
                h
            );
        }
        Err("too_small") => {
            log::warn!(
                "[GUILDID : {}] avatar - image too small (minimum 128x128)",
                guild_id
            );
            reply_edit(ctx, &reply, lang.image_too_small.clone()).await;
            return Ok(());
        }
        Err(_) => {
            log::warn!("[GUILDID : {}] avatar - invalid image file", guild_id);
            reply_edit(ctx, &reply, lang.unsupported_file.clone()).await;
            return Ok(());
        }
    }

    // Update bot avatar (like Python's client.user.edit(avatar=image))
    let avatar = serenity::builder::CreateAttachment::bytes(bytes, image.filename.clone());
    let mut current_user = ctx.cache().current_user().clone();

    match current_user
        .edit(
            ctx.http(),
            serenity::builder::EditProfile::new().avatar(&avatar),
        )
        .await
    {
        Ok(_) => {
            log::info!("Bot avatar updated successfully");
            reply_edit(ctx, &reply, lang.avatar_changed.clone()).await;
        }
        Err(e) => {
            log::error!("Failed to update bot avatar: {}", e);
            reply_edit(ctx, &reply, lang.discord_api_error.clone()).await;
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() {
    eprintln!("=== discord-llm-bot starting (binary loaded correctly) ===");
    // Record boot time so /stats can report real uptime.
    let _ = BOOT_TIME.get_or_init(std::time::Instant::now);
    dotenv::dotenv().ok();
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().filter_or("LOG_LEVEL", "info"));
    // Keep the bot's own logs at the configured level, but silence the very
    // verbose per-request/connection logging from third-party libraries so the
    // output stays readable (serenity logs every HTTP request at INFO).
    builder.filter_module("tracing", log::LevelFilter::Warn);
    builder.filter_module("serenity", log::LevelFilter::Warn);
    builder.filter_module("songbird", log::LevelFilter::Warn);
    // Discord's voice server periodically sends RTCP control feedback
    // (receiver reports / transport-wide congestion data) that songbird
    // cannot decrypt with the media key: whenever voice receive is enabled
    // (Decode or Decrypt mode, used by /clone and eavesdrop) it logs
    // "RTCP decryption failed: Crypto(Error)". It is control-plane noise —
    // audio travels over RTP and decrypts fine — and unfixed upstream as of
    // songbird 0.6.0. Silence just this noisy target; real errors from it
    // (illegal RTP, DAVE failures) still log at error level.
    builder.filter_module("songbird::driver::tasks::udp_rx", log::LevelFilter::Error);
    builder.filter_module("reqwest", log::LevelFilter::Warn);
    builder.filter_module("sqlx", log::LevelFilter::Warn);
    builder.init();

    let token = env::var("BOT_TOKEN").expect("BOT_TOKEN must be set");
    let admin_id: u64 = env::var("ADMIN_ID")
        .ok()
        .and_then(|id| id.parse().ok())
        .unwrap_or(0);
    let guild_id: u64 = env::var("GUILD_ID")
        .ok()
        .and_then(|id| id.parse().ok())
        .unwrap_or(0);

    eprintln!("Admin ID: {}, Guild ID: {}", admin_id, guild_id);

    // Initialize database pool
    let db_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:config/discord-bot.sqlite3".to_string());

    // Create config directory if it doesn't exist
    tokio::fs::create_dir_all("config")
        .await
        .expect("Failed to create config directory");

    // Also create the database file if it doesn't exist
    let db_path = db_url.strip_prefix("sqlite:").unwrap_or(&db_url);
    if !tokio::fs::try_exists(db_path).await.unwrap_or(false) {
        tokio::fs::File::create(db_path)
            .await
            .expect("Failed to create database file");
    }

    // Connect to SQLite database with proper error handling.
    // Enable WAL mode + a busy timeout so the two bots (Discord and Telegram)
    // can safely share the same SQLite file without "database is locked" errors
    // when they write concurrently. WAL allows concurrent readers with one writer.
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    let db_pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(
            db_url
                .parse::<SqliteConnectOptions>()
                .expect("Invalid DATABASE_URL for SQLite")
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(5))
                .create_if_missing(true),
        )
        .await
        .map_err(|e| format!("Failed to connect to DB: {}", e))
        .expect("Database connection failed");

    eprintln!("Connecting to database at: {}", db_url);
    database::init_db(&db_pool)
        .await
        .map_err(|e| format!("Failed to initialize database: {}", e))
        .expect("Database initialization failed");

    log::info!("✓ Database initialized successfully");
    database::populate_db_if_empty(&db_pool)
        .await
        .map_err(|e| format!("Failed to populate database: {}", e))
        .expect("Database population check completed");

    log::info!("✓ Database population check completed - ready for operations");

    let pool_clone = db_pool.clone();
    tokio::spawn(async move {
        generator::run_background_generator(pool_clone).await;
    });

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            // All commands (including /clone) are synced per-guild only by the
            // CacheReady/GuildCreate handlers below; none are registered
            // globally. /clone carries default_member_permissions=ADMINISTRATOR
            // and its own single owner gate (is_clone_owner).
            commands: vec![join(), leave(), stop(), speak(), random(), ask(), translate(), volume(), audio(), soundboard(), sound_upload(), sound_preview(), sound_cleanup(), restart(), rename(), avatar(), help(), stats(), ping(), health(), joke(), disable(), enable(), createvoice(), myvoices(), deletevoice(), clone(), nickname(), rename_user(), move_user(), move_user_menu(), move_all(), disconnect_user(), disconnect_user_menu(), voicemute(), voicedeaf(), movebot(), tempnick(), allow(), deny(), access_list(), eavesdrop(), eavesdrop_exclude(), tempvoice(), queue(), queue_remove(), queue_clear(), queue_shuffle(), skip(), pause(), resume(), nowplaying(), loop_mode(), play_url(), play_next(), music_search(), playlist(), userinfo(), serverinfo(), reset_chat(), settings(), poll(), remind(), reminders(), remind_cancel(), schedule(), schedules(), schedule_cancel(), define(), uptime(), translate_message()],
            command_check: Some(|ctx| Box::pin(command_check(ctx))),
            pre_command: |ctx| {
                Box::pin(async move {
                    let command_name = ctx.command().name.as_str();
                    // Only check guild restriction for admin commands (restart, avatar, rename).
                    // Each of these commands also has its own guild+admin check inside the
                    // command body, so this hook only provides an early log warning.
                    if command_name != "restart" && command_name != "avatar" && command_name != "rename" {
                        return;
                    }
                    let allowed_guild_id = env::var("GUILD_ID").unwrap_or_default();
                    if ctx.guild_id().map(|g| g.to_string()) != Some(allowed_guild_id) {
                        log::warn!("Command {} invoked in wrong guild by user {}", command_name, ctx.author().id);
                    }
                })
            },
            on_error: |error| {
                Box::pin(async move {
                    if let poise::FrameworkError::CooldownHit { remaining_cooldown, ctx, .. } = error {
                        let lang = ctx_lang(ctx).await;
                        let spam_msgs = &lang.spam_messages;
                        let random_msg = {
                            let mut rng = rand::thread_rng();
                            spam_msgs.choose(&mut rng).unwrap()
                        };
                        let user_id = ctx.author().id.to_string();
                        let random_msg_filled = random_msg.replace("{}", &user_id);
                        let msg = format!("{}\nCooldown: {:.2}s", random_msg_filled, remaining_cooldown.as_secs_f32());
                        let _ = ctx.send(poise::CreateReply::default().content(msg).ephemeral(true)).await;
                    } else if let poise::FrameworkError::CommandCheckFailed { ctx, error, .. } = error {
                        let lang = ctx_lang(ctx).await;
                        let msg = match error {
                            Some(err) => {
                                log::error!("Command check failed with error: {}", err);
                                ctx.data().error_tracker.record_incident();
                                lang.access_error.replacen("{}", &err.to_string(), 1)
                            }
                            None => lang.bot_access_denied.clone(),
                        };
                        let _ = ctx.send(poise::CreateReply::default().content(msg).ephemeral(true)).await;
                    } else if let poise::FrameworkError::MissingUserPermissions { ctx, .. } = error {
                        let lang = ctx_lang(ctx).await;
                        let msg = lang.access_admin_only.clone();
                        let _ = ctx.send(poise::CreateReply::default().content(msg).ephemeral(true)).await;
                    } else if let poise::FrameworkError::Command { ctx, error, .. } = error {
                        let error_str = error.to_string();
                        // "Unknown interaction" and "already been acknowledged" happen
                        // when a command takes long enough that Discord expires the
                        // interaction token. The command already sent its reply, so
                        // these are expected and not real errors — log at debug level.
                        if error_str.contains("Unknown interaction") || error_str.contains("already been acknowledged") {
                            log::debug!("Command completed but interaction expired (expected for long-running commands): {}", error_str);
                        } else {
                            log::error!("Error in command: {}", error_str);
                            metrics::global().record_command_failure();
                            // Track real command errors so /stats can report the bot's health.
                            ctx.data().error_tracker.record_error(&BotError::CommandError {
                                context: "command".to_string(),
                                message: error_str.clone(),
                            });
                        }
                        let lang = ctx_lang(ctx).await;
                        let msg = if error_str.is_empty() {
                            lang.discord_api_error.clone()
                        } else {
                            error_str
                        };
                        // If the command already sent a reply (e.g. via ctx.send after
                        // defer_ephemeral), attempting ctx.send again causes "Interaction
                        // has already been acknowledged". Wrap in match and silently
                        // ignore that specific error instead of crashing.
                        match ctx.send(poise::CreateReply::default().content(msg).ephemeral(true)).await {
                            Ok(_) => {}
                            Err(e) => {
                                let e_str = e.to_string();
                                if e_str.contains("already been acknowledged") || e_str.contains("Unknown interaction") {
                                    log::debug!("on_error: could not send error message (interaction already acknowledged): {}", e_str);
                                } else {
                                    log::error!("on_error: failed to send error message: {}", e_str);
                                }
                            }
                        }
                    }
                })
            },
            event_handler: |ctx, event, framework, data| {
                Box::pin(async move {
                    // On CacheReady: clear all global slash commands and sync per-guild.
                    // Clearing global commands is critical — if any were left from a
                    // previous build that used register_globally(), they would appear as
                    // duplicates alongside the per-guild commands we set below.
                    if let serenity::FullEvent::CacheReady { guilds, .. } = event {
                        log::info!("Cache ready, clearing global commands and syncing per-guild");
                        let http = ctx.http.clone();
                        // Remove all global commands (sets to empty list).
                        if let Err(e) = serenity::Command::set_global_commands(&http, Vec::new()).await {
                            log::warn!("Failed to clear global commands: {}", e);
                        } else {
                            log::info!("Global commands cleared successfully");
                        }
                        // Sync commands to each guild — makes slash commands available
                        // instantly instead of waiting up to 1 hour for global registration.
                        log::info!("Syncing commands to {} guild(s)", guilds.len());
                        let commands = poise::builtins::create_application_commands(&framework.options().commands);
                        for guild_id in guilds {
                            if let Err(e) = guild_id.set_commands(&http, commands.clone()).await {
                                log::error!("Failed to sync commands for guild {}: {}", guild_id, e);
                            }
                        }
                        // Restore persisted temporary voice rooms and clean up
                        // abandoned ones now that the guild cache is ready.
                        let cleanup_ctx = ctx.clone();
                        let cleanup_pool = data.db_pool.clone();
                        tokio::spawn(async move {
                            auto_join::cleanup_temp_voice_on_startup(cleanup_ctx, cleanup_pool).await;
                        });
                    }
                    // Sync commands when the bot joins a new guild
                    if let serenity::FullEvent::GuildCreate { guild, .. } = event {
                        log::info!("Guild joined (ID: {}, NAME: {}), syncing commands", guild.id, guild.name);
                        let commands = poise::builtins::create_application_commands(&framework.options().commands);
                        let http = ctx.http.clone();
                        if let Err(e) = guild.id.set_commands(&http, commands).await {
                            log::error!("Failed to sync commands for guild {}: {}", guild.id, e);
                        }
                    }
                    // Remember the last text channel each user is active in so
                    // context-menu pickers can be shown where the user is
                    // actually looking instead of a voice channel's text chat.
                    if let serenity::FullEvent::Message { new_message } = event {
                        if let Some(guild_id) = new_message.guild_id {
                            if !new_message.author.bot {
                                note_user_active_channel(
                                    data,
                                    &ctx.cache,
                                    guild_id,
                                    new_message.author.id,
                                    new_message.channel_id,
                                );
                            }
                        }
                    }
                    if let serenity::FullEvent::TypingStart { event: typing } = event {
                        if let Some(guild_id) = typing.guild_id {
                            let from_bot =
                                typing.member.as_ref().is_some_and(|member| member.user.bot);
                            if !from_bot {
                                note_user_active_channel(
                                    data,
                                    &ctx.cache,
                                    guild_id,
                                    typing.user_id,
                                    typing.channel_id,
                                );
                            }
                        }
                    }
                    // Voice state handling (auto-join, welcome/goodbye and
                    // join-to-create rooms) is spawned so the gateway event
                    // handler never blocks on HTTP/LLM/TTS.
                    if let serenity::FullEvent::VoiceStateUpdate { old, new } = event {
                        // Spawned unconditionally: both auto-join and temp voice
                        // resolve their per-guild settings (with env fallback)
                        // inside the background task.
                        let runtime = auto_join::AutoJoinRuntime::from_data(data);
                        auto_join::spawn_voice_state_update(
                            ctx.clone(),
                            runtime,
                            old.clone(),
                            new.clone(),
                        );
                        auto_join::spawn_temp_voice_update(
                            ctx.clone(),
                            old.clone(),
                            new.clone(),
                            data.db_pool.clone(),
                        );
                    }
                    if let serenity::FullEvent::InteractionCreate { interaction: serenity::Interaction::Component(component) } = event {
                            // "Move user" pickers can live in DMs, where
                            // component.guild_id is None but the guild id is
                            // encoded in the custom id.
                            let move_menu = parse_move_user_custom_id(
                                &component.data.custom_id,
                                component.guild_id,
                            );
                            let effective_guild_id = component.guild_id.or_else(|| {
                                move_menu.as_ref().and_then(|menu| menu.guild_id)
                            });
                            let lang = lang_for_guild(data, effective_guild_id).await;
                            let allowed = if component.guild_id.is_some() {
                                component_user_allowed(ctx, data, component).await
                            } else if let Some(menu) = &move_menu {
                                match menu.guild_id {
                                    Some(guild_id) => {
                                        component_user_allowed_in_guild(
                                            ctx,
                                            data,
                                            guild_id,
                                            component.user.id,
                                            None,
                                        )
                                        .await
                                    }
                                    None => false,
                                }
                            } else {
                                false
                            };
                            log_component_usage(data, &lang, ctx, component, allowed);
                            if !allowed {
                                let mut response = serenity::CreateInteractionResponseMessage::new()
                                    .content(&lang.bot_access_denied);
                                if component.guild_id.is_some() {
                                    response = response.ephemeral(true);
                                }
                                let _ = component.create_response(
                                    ctx,
                                    serenity::CreateInteractionResponse::Message(response),
                                ).await;
                                return Ok(());
                            }
                            // Paginated /access-list buttons.
                            if let Some(page_str) = component.data.custom_id.strip_prefix("access_page:") {
                                let Some(guild_id) = component.guild_id else { return Ok(()); };
                                if !is_guild_admin(ctx, guild_id, component.user.id, component.member.as_ref()) {
                                    let _ = component.create_response(
                                        ctx,
                                        serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new()
                                                .content(&lang.access_admin_only)
                                                .ephemeral(true),
                                        ),
                                    ).await;
                                    return Ok(());
                                }
                                if let Ok(page) = page_str.parse::<usize>() {
                                    let (embed, components, _) =
                                        build_access_list_page(ctx, data, guild_id, page).await;
                                    component
                                        .edit_response(
                                            ctx,
                                            serenity::EditInteractionResponse::new()
                                                .embed(embed)
                                                .components(components),
                                        )
                                        .await?;
                                }
                                return Ok(());
                            }
                            // Poll vote buttons.
                            if let Some((poll_id, option_index)) =
                                parse_poll_custom_id(&component.data.custom_id)
                            {
                                let Some(guild_id) = component.guild_id else {
                                    return Ok(());
                                };
                                let Some(mut poll) =
                                    database::get_poll(&data.db_pool, poll_id).await.unwrap_or(None)
                                else {
                                    let _ = component.create_response(
                                        ctx,
                                        serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new()
                                                .content(&lang.poll_not_found)
                                                .ephemeral(true),
                                        ),
                                    ).await;
                                    return Ok(());
                                };
                                let options: Vec<String> =
                                    serde_json::from_str(&poll.options_json).unwrap_or_default();
                                if poll.guild_id != guild_id.get().to_string()
                                    || option_index >= options.len()
                                {
                                    let _ = component.create_response(
                                        ctx,
                                        serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new()
                                                .content(&lang.poll_invalid_option)
                                                .ephemeral(true),
                                        ),
                                    ).await;
                                    return Ok(());
                                }
                                let now = now_unix();
                                let expired = poll.ended || now >= poll.expires_at;
                                if expired {
                                    if !poll.ended {
                                        let _ = database::end_poll(&data.db_pool, poll.id).await;
                                        poll.ended = true;
                                    }
                                    let counts = database::poll_vote_counts(&data.db_pool, poll.id)
                                        .await
                                        .unwrap_or_default();
                                    let (embed, components) =
                                        build_poll_view(&poll, &counts, &lang, now);
                                    let _ = component.create_response(
                                        ctx,
                                        serenity::CreateInteractionResponse::UpdateMessage(
                                            serenity::CreateInteractionResponseMessage::new()
                                                .embed(embed)
                                                .components(components),
                                        ),
                                    ).await;
                                    return Ok(());
                                }
                                if let Err(e) = database::cast_poll_vote(
                                    &data.db_pool,
                                    poll_id,
                                    component.user.id.get(),
                                    option_index as i64,
                                )
                                .await
                                {
                                    log::error!("poll component: failed to persist vote: {}", e);
                                    let _ = component.create_response(
                                        ctx,
                                        serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new()
                                                .content(
                                                    lang
                                                        .poll_error
                                                        .replacen("{}", &e.to_string(), 1),
                                                )
                                                .ephemeral(true),
                                        ),
                                    ).await;
                                    return Ok(());
                                }
                                let counts = database::poll_vote_counts(&data.db_pool, poll.id)
                                    .await
                                    .unwrap_or_default();
                                let (embed, components) =
                                    build_poll_view(&poll, &counts, &lang, now);
                                component
                                    .create_response(
                                        ctx,
                                        serenity::CreateInteractionResponse::UpdateMessage(
                                            serenity::CreateInteractionResponseMessage::new()
                                                .embed(embed)
                                                .components(components),
                                        ),
                                    )
                                    .await?;
                                return Ok(());
                            }
                            // Help button handler — shows command lists by category
                            if let Some(category) = component.data.custom_id.strip_prefix("help:") {
                                let embed = match category {
                                    "voice" => serenity::CreateEmbed::new()
                                        .title(&lang.help_title)
                                        .color(0x5865F2)
                                        .field("🎤 /join", &lang.help_join_desc, false)
                                        .field("👋 /leave", &lang.help_leave_desc, false)
                                        .field("⏹️ /stop", &lang.help_stop_desc, false)
                                        .field("🗣️ /speak", &lang.help_speak_desc, false)
                                        .field("🎲 /random", &lang.help_random_desc, false)
                                        .field("😂 /joke", &lang.help_joke_desc, false)
                                        .field("🔊 /volume", &lang.help_volume_desc, false)
                                        .field("🎵 /audio", &lang.help_audio_desc, false)
                                        .field("🎛️ /soundboard", &lang.help_soundboard_desc, false)
                                        .field("🎙️ /createvoice", &lang.help_createvoice_desc, false)
                                        .field("📋 /myvoices", &lang.help_myvoices_desc, false)
                                        .field("🗑️ /deletevoice", &lang.help_deletevoice_desc, false)
                                        .field("🎶 /queue", &lang.help_queue_desc, false)
                                        .field("🎧 /nowplaying", &lang.help_nowplaying_desc, false)
                                        .field("⏭️ /skip", &lang.help_skip_desc, false)
                                        .field("⏸️ /pause", &lang.help_pause_desc, false)
                                        .field("▶️ /resume", &lang.help_resume_desc, false)
                                        .field("🔗 /play", &lang.help_play_desc, false)
                                        .field("⏭️ /playnext", &lang.help_playnext_desc, false)
                                        .field("🔎 /musicsearch", &lang.help_musicsearch_desc, false)
                                        .field("📑 /playlist", &lang.help_playlist_desc, false)
                                        .field("🧹 /queue-remove", &lang.help_queue_remove_desc, false)
                                        .field("🔥 /queue-clear", &lang.help_queue_clear_desc, false)
                                        .field("🔀 /queue-shuffle", &lang.help_queue_shuffle_desc, false)
                                        .field("🔁 /loop", &lang.help_loop_desc, false)
                                        .field("↔️ /move", &lang.help_move_desc, false)
                                        .field("↔️ /move-all", &lang.help_move_all_desc, false)
                                        .field("🔌 /disconnect", &lang.help_disconnect_desc, false)
                                        .field("🔇 /voicemute", &lang.help_voicemute_desc, false)
                                        .field("🔇 /voicedeaf", &lang.help_voicedeaf_desc, false)
                                        .field("🤖 /movebot", &lang.help_movebot_desc, false)
                                        .field("🏷️ /tempnick", &lang.help_tempnick_desc, false)
                                        .field("🏠 /tempvoice", &lang.help_tempvoice_desc, false),
                                    "ai" => serenity::CreateEmbed::new()
                                        .title(&lang.help_title)
                                        .color(0x99AAB5)
                                        .field("🤔 /ask", &lang.help_ask_desc, false)
                                        .field("🌐 /translate", &lang.help_translate_desc, false)
                                        .field(&lang.help_translate_reply_label, &lang.help_translate_reply_desc, false)
                                        .field("📖 /define", &lang.help_define_desc, false)
                                        .field("🧹 /reset-chat", &lang.help_reset_chat_desc, false),
                                    "admin" => serenity::CreateEmbed::new()
                                        .title(&lang.help_title)
                                        .color(0xED4245)
                                        .field("📊 /stats", &lang.help_stats_desc, false)
                                        .field("🏓 /ping", &lang.help_ping_desc, false)
                                        .field("🩺 /health", &lang.help_health_desc, false)
                                        .field("🔄 /restart", &lang.help_restart_desc, false)
                                        .field("✏️ /rename", &lang.help_rename_desc, false)
                                        .field("🏷️ /nickname", &lang.help_nickname_desc, false)
                                        .field("↔️ /move", &lang.help_move_desc, false)
                                        .field("↔️ /move-all", &lang.help_move_all_desc, false)
                                        .field("🔌 /disconnect", &lang.help_disconnect_desc, false)
                                        .field("🔇 /voicemute", &lang.help_voicemute_desc, false)
                                        .field("🔇 /voicedeaf", &lang.help_voicedeaf_desc, false)
                                        .field("🤖 /movebot", &lang.help_movebot_desc, false)
                                        .field("🏷️ /tempnick", &lang.help_tempnick_desc, false)
                                        .field("✅ /allow", &lang.help_allow_desc, false)
                                        .field("⛔ /deny", &lang.help_deny_desc, false)
                                        .field("🔐 /access-list", &lang.help_access_list_desc, false)
                                        .field("⚙️ /settings", &lang.help_settings_desc, false)
                                        .field("👤 /userinfo", &lang.help_userinfo_desc, false)
                                        .field("🏠 /serverinfo", &lang.help_serverinfo_desc, false)
                                        .field("🧹 /reset-chat", &lang.help_reset_chat_desc, false)
                                        .field("🖼️ /avatar", &lang.help_avatar_desc, false)
                                        .field("🔇 /disable", &lang.eavesdrop_disabled_desc, false)
                                        .field("🔊 /enable", &lang.eavesdrop_enabled_desc, false)
                                        .field("🚫 /eavesdrop-exclude", &lang.help_eavesdrop_exclude_desc, false),
                                    "all" => serenity::CreateEmbed::new()
                                        .title(&lang.help_title)
                                        .color(0x57F287)
                                        .field("🎤 /join", &lang.help_join_desc, false)
                                        .field("👋 /leave", &lang.help_leave_desc, false)
                                        .field("⏹️ /stop", &lang.help_stop_desc, false)
                                        .field("🗣️ /speak", &lang.help_speak_desc, false)
                                        .field("🎲 /random", &lang.help_random_desc, false)
                                        .field("😂 /joke", &lang.help_joke_desc, false)
                                        .field("🔊 /volume", &lang.help_volume_desc, false)
                                        .field("🎵 /audio", &lang.help_audio_desc, false)
                                        .field("🎛️ /soundboard", &lang.help_soundboard_desc, false)
                                        .field("🎙️ /createvoice", &lang.help_createvoice_desc, false)
                                        .field("📋 /myvoices", &lang.help_myvoices_desc, false)
                                        .field("🗑️ /deletevoice", &lang.help_deletevoice_desc, false)
                                        .field("🎶 /queue", &lang.help_queue_desc, false)
                                        .field("🎧 /nowplaying", &lang.help_nowplaying_desc, false)
                                        .field("⏭️ /skip", &lang.help_skip_desc, false)
                                        .field("⏸️ /pause", &lang.help_pause_desc, false)
                                        .field("▶️ /resume", &lang.help_resume_desc, false)
                                        .field("🔗 /play", &lang.help_play_desc, false)
                                        .field("⏭️ /playnext", &lang.help_playnext_desc, false)
                                        .field("🔎 /musicsearch", &lang.help_musicsearch_desc, false)
                                        .field("📑 /playlist", &lang.help_playlist_desc, false)
                                        .field("🧹 /queue-remove", &lang.help_queue_remove_desc, false)
                                        .field("🔥 /queue-clear", &lang.help_queue_clear_desc, false)
                                        .field("🔀 /queue-shuffle", &lang.help_queue_shuffle_desc, false)
                                        .field("🔁 /loop", &lang.help_loop_desc, false)
                                        .field("🤔 /ask", &lang.help_ask_desc, false)
                                        .field("🌐 /translate", &lang.help_translate_desc, false)
                                        .field(&lang.help_translate_reply_label, &lang.help_translate_reply_desc, false)
                                        .field("📖 /define", &lang.help_define_desc, false)
                                        .field("📊 /poll", &lang.help_poll_desc, false)
                                        .field("⏰ /remind", &lang.help_remind_desc, false)
                                        .field("📋 /reminders", &lang.help_reminders_desc, false)
                                        .field("🗑️ /remind-cancel", &lang.help_remind_cancel_desc, false)
                                        .field("⏱️ /uptime", &lang.help_uptime_desc, false)
                                        .field("🧹 /reset-chat", &lang.help_reset_chat_desc, false)
                                        .field("📊 /stats", &lang.help_stats_desc, false)
                                        .field("🏓 /ping", &lang.help_ping_desc, false)
                                        .field("🩺 /health", &lang.help_health_desc, false)
                                        .field("❓ /help", &lang.help_help_desc, false)
                                        .field("🔄 /restart", &lang.help_restart_desc, false)
                                        .field("✏️ /rename", &lang.help_rename_desc, false)
                                        .field("🏷️ /nickname", &lang.help_nickname_desc, false)
                                        .field("↔️ /move", &lang.help_move_desc, false)
                                        .field("↔️ /move-all", &lang.help_move_all_desc, false)
                                        .field("🔌 /disconnect", &lang.help_disconnect_desc, false)
                                        .field("🔇 /voicemute", &lang.help_voicemute_desc, false)
                                        .field("🔇 /voicedeaf", &lang.help_voicedeaf_desc, false)
                                        .field("🤖 /movebot", &lang.help_movebot_desc, false)
                                        .field("🏷️ /tempnick", &lang.help_tempnick_desc, false)
                                        .field("✅ /allow", &lang.help_allow_desc, false)
                                        .field("⛔ /deny", &lang.help_deny_desc, false)
                                        .field("🔐 /access-list", &lang.help_access_list_desc, false)
                                        .field("⚙️ /settings", &lang.help_settings_desc, false)
                                        .field("👤 /userinfo", &lang.help_userinfo_desc, false)
                                        .field("🏠 /serverinfo", &lang.help_serverinfo_desc, false)
                                        .field("🖼️ /avatar", &lang.help_avatar_desc, false)
                                        .field("🔇 /disable", &lang.eavesdrop_disabled_desc, false)
                                        .field("🔊 /enable", &lang.eavesdrop_enabled_desc, false)
                                        .field("🚫 /eavesdrop-exclude", &lang.help_eavesdrop_exclude_desc, false),
                                    _ => return Ok(()),
                                };
                                component.edit_response(ctx, serenity::EditInteractionResponse::new().embed(embed)).await?;
                                return Ok(());
                            }

                            if component.data.custom_id == "stop" {
                                // Check if user is in a voice channel
                                if let Some(guild_id) = component.guild_id {
                                    log::info!("Component interaction: stop button pressed by user {} in guild {}", component.user.id, guild_id);
                                    let user_in_voice = ctx.cache.guild(guild_id)
                                        .and_then(|g| g.voice_states.get(&component.user.id).and_then(|vs| vs.channel_id))
                                        .is_some();
                                    if !user_in_voice {
                                        component.create_response(ctx, serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new().content(&lang.must_be_in_voice).ephemeral(true)
                                        )).await?;
                                        return Ok(());
                                    }
                                    // Check bot permissions in the user's channel
                                    let has_perms = {
                                        if let Some(guild) = ctx.cache.guild(guild_id) {
                                            if let Some(channel_id) = guild.voice_states.get(&component.user.id).and_then(|vs| vs.channel_id) {
                                                if let Some(guild_channel) = guild.channels.get(&channel_id) {
                                                    #[allow(deprecated)]
                                                    let perms = guild_channel.permissions_for_user(&ctx.cache, ctx.cache.current_user().id);
                                                    if let Ok(p) = perms {
                                                        p.speak() && p.connect()
                                                    } else {
                                                        false
                                                    }
                                                } else { false }
                                            } else { false }
                                        } else { false }
                                    };
                                    if !has_perms {
                                        component.create_response(ctx, serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new().content(&lang.user_no_permission).ephemeral(true)
                                        )).await?;
                                        return Ok(());
                                    }
                                    let manager = match songbird::get(ctx).await {
                                        Some(m) => m,
                                        None => {
                                            component.create_response(ctx, serenity::CreateInteractionResponse::Message(
                                                serenity::CreateInteractionResponseMessage::new().content(&lang.bot_not_ready).ephemeral(true)
                                            )).await?;
                                            return Ok(());
                                        }
                                    };
                                    if let Some(handler) = manager.get(guild_id) {
                                        let mut handler = handler.lock().await;
                                        handler.stop();
                                        component.create_response(ctx, serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new().content(&lang.stop_success).ephemeral(true)
                                        )).await?;
                                    } else {
                                        // Bot is not connected to any voice channel in this guild
                                        component.create_response(ctx, serenity::CreateInteractionResponse::Message(
                                            serenity::CreateInteractionResponseMessage::new().content(&lang.not_connected).ephemeral(true)
                                        )).await?;
                                    }
                                }
                            } else if let Some(token) = component.data.custom_id.strip_prefix("play:") {
                                if let Some(guild_id) = component.guild_id {
                                    let Some(raw_target) = resolve_play_target(token) else {
                                        let _ = component.create_response(
                                            ctx,
                                            serenity::CreateInteractionResponse::Message(
                                                serenity::CreateInteractionResponseMessage::new()
                                                    .content(&lang.file_expired)
                                                    .ephemeral(true),
                                            ),
                                        ).await;
                                        return Ok(());
                                    };
                                    log::info!("Component interaction: play button pressed by user {} (token {})", component.user.id, token);
                                    // Defer first to avoid timeout during rejoin
                                    let _ = component.create_response(ctx, serenity::CreateInteractionResponse::Defer(
                                        serenity::CreateInteractionResponseMessage::new().ephemeral(true)
                                    )).await;
                                    // Check if user is in a voice channel and remember it for a possible rejoin.
                                    let Some(user_channel) = ctx.cache.guild(guild_id)
                                        .and_then(|g| g.voice_states.get(&component.user.id).and_then(|vs| vs.channel_id))
                                    else {
                                        component.edit_response(ctx, serenity::EditInteractionResponse::new().content(&lang.must_be_in_voice)).await?;
                                        return Ok(());
                                    };
                                    // Resolve local files (with permanent cache fallback) or
                                    // keep stream targets for lazy reconstruction.
                                    let play_target = match raw_target {
                                        PlayTarget::Stream { url, kind, title } => {
                                            PlayTarget::Stream { url, kind, title }
                                        }
                                        PlayTarget::File(resolved_path) => {
                                            let file_path = resolved_path.as_str();
                                            let playback_path = if tokio::fs::try_exists(file_path).await.unwrap_or(false) {
                                                file_path.to_string()
                                            } else if file_path.contains("/tts_") {
                                                // Temp file pattern: /tmp/.../tts_<uuid>_voice[_effect]_hash.mp3
                                                // Permanent pattern: audios/voice_hash.mp3
                                                let permanent = permanent_cache_path_from_temp(file_path);
                                                match permanent {
                                                    Some(permanent)
                                                        if tokio::fs::try_exists(&permanent).await.unwrap_or(false) =>
                                                    {
                                                        log::info!("Play button: temp file gone, found permanent: {}", permanent);
                                                        permanent
                                                    }
                                                    _ => {
                                                        log::warn!("Play button: file no longer exists: {} (no permanent fallback)", file_path);
                                                        component.edit_response(ctx, serenity::EditInteractionResponse::new().content(&lang.file_expired)).await?;
                                                        return Ok(());
                                                    }
                                                }
                                            } else {
                                                log::warn!("Play button: file no longer exists: {}", file_path);
                                                component.edit_response(ctx, serenity::EditInteractionResponse::new().content(&lang.file_expired)).await?;
                                                return Ok(());
                                            };
                                            PlayTarget::File(playback_path)
                                        }
                                    };
                                    let manager = match songbird::get(ctx).await {
                                        Some(m) => m,
                                        None => {
                                            component.edit_response(ctx, serenity::EditInteractionResponse::new().content(&lang.bot_not_ready)).await?;
                                            return Ok(());
                                        }
                                    };
                                    // The bot may still be "in channel" as a zombie
                                    // (dead voice websocket): rebuild the session first.
                                    if let Some(bot_channel) = manager.get(guild_id).and_then(|h| {
                                        h.try_lock().ok().and_then(|g| g.current_channel())
                                    }).map(|c| serenity::ChannelId::new(c.0.get())) {
                                        refresh_voice_if_stale(&manager, guild_id, bot_channel).await;
                                    }
                                    // Ensure we have a live handler in the user's channel.
                                    let handler_lock = match manager.get(guild_id) {
                                        Some(existing) => {
                                            let handler = existing.lock().await;
                                            if handler.current_channel().is_some() {
                                                drop(handler);
                                                existing
                                            } else {
                                                // Bot disconnected: rebuild the connection.
                                                drop(handler);
                                                match manager.join(guild_id, user_channel).await {
                                                    Ok(joined) => {
                                                        voice_health::note_join(guild_id.get());
                                                        joined
                                                    }
                                                    Err(e) => {
                                                        log::error!(
                                                            "Play button: failed to join channel {} in guild {}: {:?}",
                                                            user_channel, guild_id, e
                                                        );
                                                        component.edit_response(
                                                            ctx,
                                                            serenity::EditInteractionResponse::new().content(&lang.bot_not_ready),
                                                        ).await?;
                                                        return Ok(());
                                                    }
                                                }
                                            }
                                        }
                                        None => match manager.join(guild_id, user_channel).await {
                                            Ok(joined) => {
                                                voice_health::note_join(guild_id.get());
                                                joined
                                            }
                                            Err(e) => {
                                                log::error!(
                                                    "Play button: failed to join channel {} in guild {}: {:?}",
                                                    user_channel, guild_id, e
                                                );
                                                component.edit_response(
                                                    ctx,
                                                    serenity::EditInteractionResponse::new().content(&lang.bot_not_ready),
                                                ).await?;
                                                return Ok(());
                                            }
                                        },
                                    };
                                    if !wait_for_voice_connection(&handler_lock).await {
                                        log::warn!("Play button: voice connection not established in guild {}", guild_id);
                                        component.edit_response(
                                            ctx,
                                            serenity::EditInteractionResponse::new().content(&lang.bot_not_ready),
                                        ).await?;
                                        return Ok(());
                                    }
                                    let mut handler = handler_lock.lock().await;
                                    match play_target {
                                        PlayTarget::File(playback_path) => {
                                            log::info!("Playing audio file: {}", playback_path);
                                            let _track = play_file_with_metadata(ctx, &mut handler, &data.volume, guild_id, &playback_path, playback_title(&playback_path), "Replay").await;
                                            log::info!("Audio playback started in guild {}", guild_id);
                                        }
                                        PlayTarget::Stream { url, kind, title } => {
                                            let Some(kind) = StreamKind::parse(&kind) else {
                                                component.edit_response(
                                                    ctx,
                                                    serenity::EditInteractionResponse::new().content(&lang.music_unsupported),
                                                ).await?;
                                                return Ok(());
                                            };
                                            let client = match music_stream_client() {
                                                Ok(c) => c,
                                                Err(_) => {
                                                    component.edit_response(
                                                        ctx,
                                                        serenity::EditInteractionResponse::new().content(&lang.bot_not_ready),
                                                    ).await?;
                                                    return Ok(());
                                                }
                                            };
                                            let source = match build_stream_input(client, &url, kind) {
                                                Ok(s) => s,
                                                Err(_) => {
                                                    component.edit_response(
                                                        ctx,
                                                        serenity::EditInteractionResponse::new().content(&lang.music_unsupported),
                                                    ).await?;
                                                    return Ok(());
                                                }
                                            };
                                            log::info!("Replaying {} stream: {}", kind.as_str(), url);
                                            let _track = play_with_volume(
                                                ctx,
                                                &mut handler,
                                                source,
                                                &data.volume,
                                                guild_id,
                                            )
                                            .await;
                                            register_track_meta_with_path(&_track, title, "Replay", &url, guild_id);
                                            log::info!("Audio playback started in guild {}", guild_id);
                                        }
                                    }
                                    drop(handler);
                                }
                            // Use let _ to ignore edit_response errors — the interaction
                            // token may have expired if the user clicked after a long delay,
                            // and playback already succeeded at this point.
                            let _ = component.edit_response(ctx, serenity::EditInteractionResponse::new().content(&lang.replaying_audio)).await;
                            } else if let Some(sb) = component.data.custom_id.strip_prefix("sb:") {
                                // Soundboard component buttons: play a sound, or
                                // navigate/close the paginated result list.
                                let parts: Vec<&str> = sb.split(':').collect();
                                if parts.is_empty() {
                                    return Ok(());
                                }
                                let action = parts[0];
                                let session_id = parts.get(1).copied().unwrap_or("").to_string();
                                let Some(guild_id) = component.guild_id else { return Ok(()) };
                                log::info!(
                                    "Component interaction: soundboard {} by user {} (session {})",
                                    action, component.user.id, session_id
                                );

                                let now = std::time::Instant::now();
                                match action {
                                    "close" => {
                                        let owns = {
                                            let sessions = data.soundboard_sessions.lock().unwrap();
                                            sessions.get(&session_id).is_some_and(|s| {
                                                s.guild_id == guild_id.get()
                                                    && s.user_id == component.user.id.get()
                                                    && !soundboard::session_expired(s, now)
                                            })
                                        };
                                        if !owns {
                                            let _ = component.create_response(
                                                ctx,
                                                serenity::CreateInteractionResponse::Message(
                                                    serenity::CreateInteractionResponseMessage::new()
                                                        .content(&lang.bot_access_denied)
                                                        .ephemeral(true),
                                                ),
                                            ).await;
                                            return Ok(());
                                        }
                                        data.soundboard_sessions.lock().unwrap().remove(&session_id);
                                        // UpdateMessage (type 7) rewrites the message the button
                                        // is attached to. edit_response cannot be used here: it
                                        // edits the *initial interaction response*, which does
                                        // not exist until this interaction is acknowledged.
                                        let _ = component
                                            .create_response(
                                                ctx,
                                                serenity::CreateInteractionResponse::UpdateMessage(
                                                    serenity::CreateInteractionResponseMessage::new()
                                                        .content(&lang.sb_closed)
                                                        .components(Vec::new()),
                                                ),
                                            )
                                            .await;
                                    }
                                    "prev" | "next" => {
                                        // Compute the new page and view while holding the lock,
                                        // then drop it before awaiting the network call.
                                        enum PageOutcome {
                                            View(Box<serenity::CreateEmbed>, Vec<serenity::CreateActionRow>),
                                            Expired,
                                            Missing,
                                        }
                                        let outcome = {
                                            let mut sessions = data.soundboard_sessions.lock().unwrap();
                                            match sessions.get(&session_id) {
                                                Some(session)
                                                    if session.guild_id == guild_id.get()
                                                        && session.user_id == component.user.id.get() =>
                                                {
                                                    if soundboard::session_expired(session, now) {
                                                        sessions.remove(&session_id);
                                                        PageOutcome::Expired
                                                    } else {
                                                        let session = sessions.get_mut(&session_id).unwrap();
                                                        let total_pages = session.items.len().div_ceil(soundboard::PAGE_SIZE).max(1);
                                                        if action == "prev" && session.page > 0 {
                                                            session.page -= 1;
                                                        } else if action == "next" && session.page + 1 < total_pages {
                                                            session.page += 1;
                                                        }
                                                        let (embed, rows) = soundboard_view(session, &session_id, &lang);
                                                        PageOutcome::View(Box::new(embed), rows)
                                                    }
                                                }
                                                _ => PageOutcome::Missing,
                                            }
                                        };
                                        match outcome {
                                            PageOutcome::View(embed, rows) => {
                                                // UpdateMessage (type 7) rewrites the message the
                                                // button is attached to; edit_response cannot be
                                                // used because this interaction was never
                                                // acknowledged before.
                                                let _ = component
                                                    .create_response(
                                                        ctx,
                                                        serenity::CreateInteractionResponse::UpdateMessage(
                                                            serenity::CreateInteractionResponseMessage::new()
                                                                .embed(*embed)
                                                                .components(rows),
                                                        ),
                                                    )
                                                    .await;
                                            }
                                            PageOutcome::Expired | PageOutcome::Missing => {
                                                // Session expired/evicted — tell the user instead
                                                // of failing silently.
                                                let _ = component
                                                    .create_response(
                                                        ctx,
                                                        serenity::CreateInteractionResponse::Message(
                                                            serenity::CreateInteractionResponseMessage::new()
                                                                .content(&lang.sb_session_expired)
                                                                .ephemeral(true),
                                                        ),
                                                    )
                                                    .await;
                                            }
                                        }
                                    }
                                    "fav" => {
                                        let index: usize = parts.get(2).and_then(|p| p.parse().ok()).unwrap_or(0);
                                        let item = {
                                            let sessions = data.soundboard_sessions.lock().unwrap();
                                            match sessions.get(&session_id) {
                                                Some(session)
                                                    if !soundboard::session_expired(session, now)
                                                        && session.guild_id == guild_id.get()
                                                        && session.user_id == component.user.id.get() =>
                                                {
                                                    session.items.get(index).cloned()
                                                }
                                                _ => None,
                                            }
                                        };
                                        let Some(item) = item else {
                                            let _ = component
                                                .create_response(
                                                    ctx,
                                                    serenity::CreateInteractionResponse::Message(
                                                        serenity::CreateInteractionResponseMessage::new()
                                                            .content(&lang.sb_session_expired)
                                                            .ephemeral(true),
                                                    ),
                                                )
                                                .await;
                                            return Ok(());
                                        };
                                        match database::toggle_soundboard_favorite(
                                            &data.db_pool,
                                            guild_id.get(),
                                            component.user.id.get(),
                                            &item.key,
                                        )
                                        .await
                                        {
                                            Ok(is_fav) => {
                                                let feedback = if is_fav {
                                                    lang.sb_fav_added.replacen("{}", &item.title, 1)
                                                } else {
                                                    lang.sb_fav_removed.replacen("{}", &item.title, 1)
                                                };
                                                let view = {
                                                    let mut sessions = data.soundboard_sessions.lock().unwrap();
                                                    if let Some(session) = sessions.get_mut(&session_id) {
                                                        if let Some(entry) = session.items.get_mut(index) {
                                                            entry.favorite = is_fav;
                                                        }
                                                        Some(soundboard_view(session, &session_id, &lang))
                                                    } else {
                                                        None
                                                    }
                                                };
                                                if let Some((embed, rows)) = view {
                                                    let _ = component
                                                        .create_response(
                                                            ctx,
                                                            serenity::CreateInteractionResponse::UpdateMessage(
                                                                serenity::CreateInteractionResponseMessage::new()
                                                                    .embed(embed)
                                                                    .components(rows),
                                                            ),
                                                        )
                                                        .await;
                                                    // A follow-up ephemeral note confirms the toggle without
                                                    // losing the paginated view.
                                                    use serenity::Builder as _;
                                                    let _ = serenity::CreateInteractionResponseFollowup::new()
                                                        .content(feedback)
                                                        .ephemeral(true)
                                                        .execute(&ctx.http, (None, component.token.as_str()))
                                                        .await;
                                                }
                                            }
                                            Err(e) => {
                                                let _ = component
                                                    .create_response(
                                                        ctx,
                                                        serenity::CreateInteractionResponse::Message(
                                                            serenity::CreateInteractionResponseMessage::new()
                                                                .content(lang.sb_upload_failed.replacen("{}", &e.to_string(), 1))
                                                                .ephemeral(true),
                                                        ),
                                                    )
                                                    .await;
                                            }
                                        }
                                    }
                                    "play" => {
                                        let index: usize = parts.get(2).and_then(|p| p.parse().ok()).unwrap_or(0);
                                        let session = {
                                            let mut sessions = data.soundboard_sessions.lock().unwrap();
                                            match sessions.get(&session_id) {
                                                Some(s) if soundboard::session_expired(s, now) => {
                                                    sessions.remove(&session_id);
                                                    None
                                                }
                                                Some(s) => Some(s.clone()),
                                                None => None,
                                            }
                                        };
                                        let Some(session) = session else {
                                            // Session expired/evicted — tell the user instead of
                                            // leaving a dead "thinking" interaction.
                                            let _ = component
                                                .create_response(
                                                    ctx,
                                                    serenity::CreateInteractionResponse::Message(
                                                        serenity::CreateInteractionResponseMessage::new()
                                                            .content(&lang.sb_session_expired)
                                                            .ephemeral(true),
                                                    ),
                                                )
                                                .await;
                                            return Ok(());
                                        };
                                        if session.guild_id != guild_id.get()
                                            || session.user_id != component.user.id.get()
                                        {
                                            let _ = component
                                                .create_response(
                                                    ctx,
                                                    serenity::CreateInteractionResponse::Message(
                                                        serenity::CreateInteractionResponseMessage::new()
                                                            .content(&lang.bot_access_denied)
                                                            .ephemeral(true),
                                                    ),
                                                )
                                                .await;
                                            return Ok(());
                                        }
                                        if index >= session.items.len() {
                                            return Ok(());
                                        }
                                        let item = &session.items[index];
                                        log::info!(
                                            "Component interaction: soundboard play '{}' ({}) by user {}",
                                            item.title,
                                            item.url,
                                            component.user.id
                                        );
                                        let _ = component
                                            .create_response(
                                                ctx,
                                                serenity::CreateInteractionResponse::Defer(serenity::CreateInteractionResponseMessage::new().ephemeral(true)),
                                            )
                                            .await;
                                        match play_soundboard_item(ctx, data, guild_id, component.user.id, &item.url, &session.effect, item.local_id).await {
                                            Ok(msg) => {
                                                // Show a Stop button (like /speak and /random) so
                                                // playback can be stopped without typing /stop.
                                                let stop = serenity::CreateButton::new("stop")
                                                    .label("Stop")
                                                    .style(serenity::ButtonStyle::Danger);
                                                let rows = vec![serenity::CreateActionRow::Buttons(vec![stop])];
                                                let _ = component
                                                    .edit_response(
                                                        &ctx,
                                                        serenity::EditInteractionResponse::new()
                                                            .content(format!("🔊 {}: {}", item.title, msg))
                                                            .components(rows),
                                                    )
                                                    .await;
                                            }
                                            Err(e) => {
                                                let _ = component
                                                    .edit_response(&ctx, serenity::EditInteractionResponse::new().content(format!("⚠️ {}", e)))
                                                    .await;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            } else if let Some(menu) = parse_move_user_custom_id(&component.data.custom_id, component.guild_id) {
                                let Some(guild_id) = menu.guild_id else { return Ok(()); };
                                let in_dm = component.guild_id.is_none();
                                if let Some(invoker_id) = menu.invoker_id {
                                    if component.user.id != invoker_id {
                                        let mut response = serenity::CreateInteractionResponseMessage::new()
                                            .content(&lang.member_menu_not_for_you);
                                        if !in_dm {
                                            response = response.ephemeral(true);
                                        }
                                        let _ = component.create_response(
                                            ctx,
                                            serenity::CreateInteractionResponse::Message(response),
                                        ).await;
                                        return Ok(());
                                    }
                                }
                                let target_id = menu.target_id;
                                if !bot_has_guild_permissions(ctx, guild_id, serenity::Permissions::MOVE_MEMBERS).await {
                                    let mut response = serenity::CreateInteractionResponseMessage::new()
                                        .content(&lang.member_missing_permissions);
                                    if !in_dm {
                                        response = response.ephemeral(true);
                                    }
                                    let _ = component.create_response(
                                        ctx,
                                        serenity::CreateInteractionResponse::Message(response),
                                    ).await;
                                    return Ok(());
                                }
                                let destination = match &component.data.kind {
                                    serenity::ComponentInteractionDataKind::ChannelSelect { values } => values.first().copied(),
                                    _ => None,
                                };
                                let message = match destination {
                                    Some(channel_id) => move_member_to_voice(
                                        &ctx.cache,
                                        &ctx.http,
                                        &lang,
                                        guild_id,
                                        target_id,
                                        channel_id,
                                    ).await,
                                    None => lang.member_invalid_voice_channel.clone(),
                                };
                                let _ = component.create_response(
                                    ctx,
                                    serenity::CreateInteractionResponse::UpdateMessage(
                                        serenity::CreateInteractionResponseMessage::new()
                                            .content(message)
                                            .components(Vec::new()),
                                    ),
                                ).await;
                            }
                    }
                    Ok(())
                })
            },
            ..Default::default()
        })
        .setup(move |ctx, _ready, _framework| {
            let db_pool = db_pool.clone();
            Box::pin(async move {
                log::info!("Logged in as {} (ID: {})", _ready.user.name, _ready.user.id);
                // Per-guild command registration is handled in the CacheReady and
                // GuildCreate event handlers, which call set_commands() for each guild.
                // We intentionally do NOT call register_globally() here — registering both
                // globally and per-guild causes duplicate slash commands to appear in Discord.
                let ctx_clone = ctx.clone();
                tokio::spawn(async move {
                    change_presence_loop(ctx_clone).await;
                });
                // Background CPU/RAM sampler so commands read cached stats
                // instead of blocking ~200ms sampling CPU on every reply.
                tokio::spawn(async move {
                    sample_system_stats_loop().await;
                });
                // Periodic cleanup of orphaned temp/cached audio files.
                tokio::spawn(async move {
                    cleanup_orphan_files_loop().await;
                });
                // Background schedulers for /poll expiry and /remind delivery.
                let scheduler_ctx = ctx.clone();
                let scheduler_pool = db_pool.clone();
                tokio::spawn(async move {
                    poll_expiry_loop(scheduler_ctx, scheduler_pool).await;
                });
                let reminder_ctx = ctx.clone();
                let reminder_pool = db_pool.clone();
                tokio::spawn(async move {
                    reminder_loop(reminder_ctx, reminder_pool).await;
                });
                let schedule_ctx = ctx.clone();
                let schedule_pool = db_pool.clone();
                tokio::spawn(async move {
                    scheduled_message_loop(schedule_ctx, schedule_pool).await;
                });

                // Initialize error tracker and language settings
                let lang = lang::Lang::new();
                let error_tracker = ErrorTracker::new();

                let auto_join_enabled = auto_join::config_enabled();
                let auto_join_welcome = auto_join::config_welcome();
                let auto_join_goodbye = auto_join::config_goodbye();
                let auto_join_here_i_am = auto_join::config_here_i_am();

                // Shared per-guild playback volumes, persisted in SQLite and
                // shared by poise's Data and all background loops.
                let persisted_volumes = database::load_guild_volumes(&db_pool)
                    .await
                    .unwrap_or_default();
                let volume_arc: GuildVolumes =
                    std::sync::Arc::new(std::sync::Mutex::new(persisted_volumes));
                let _ = VOICE_RUNTIME_CTX.set(ctx.clone());
                let _ = VOICE_RUNTIME_VOLUME.set(volume_arc.clone());

                // Shared auto-join state: cloned into both poise's Data
                // (commands) and the background scanner loop, so throttling
                // stays in sync across owners.
                let auto_join_shared = std::sync::Arc::new(auto_join::AutoJoinShared::new(auto_join_here_i_am));

                // Background loops run always; each guild's auto-join switch
                // (per-guild override or AUTO_JOIN_VOICE default) is checked
                // inside the loop before acting.
                {
                    let idle_ctx = ctx.clone();
                    let idle_pool = db_pool.clone();
                    tokio::spawn(async move {
                        auto_join::idle_disconnect_loop(idle_ctx, idle_pool).await;
                    });
                    let scanner_ctx = ctx.clone();
                    let scanner_shared = (*auto_join_shared).clone();
                    let scanner_pool = db_pool.clone();
                    let scanner_volume = volume_arc.clone();
                    tokio::spawn(async move {
                        auto_join::channel_scanner_loop(
                            scanner_ctx,
                            scanner_shared,
                            scanner_pool,
                            scanner_volume,
                        )
                        .await;
                    });
                }

                // Spawn the voice eavesdrop loop: periodically "eavesdrops" on a
                // random user in the bot's voice channel and comments via LLM+TTS.
                // The loop itself checks VOICE_EAVESDROP_ENABLED every tick, so it
                // can be toggled at runtime without restarting the bot.
                {
                    let eavesdrop_ctx = ctx.clone();
                    let eavesdrop_pool = db_pool.clone();
                    let eavesdrop_volume = volume_arc.clone();
                    tokio::spawn(async move {
                        voice_eavesdrop::start_eavesdrop_loop(
                            eavesdrop_ctx,
                            eavesdrop_pool,
                            eavesdrop_volume,
                        )
                        .await;
                    });
                }

                log::info!("Framework setup complete with enhanced error tracking");

                let command_log_channel_id = match env::var("COMMAND_LOG_CHANNEL_ID") {
                    Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<u64>() {
                        Ok(id) if id != 0 => Some(serenity::ChannelId::new(id)),
                        _ => {
                            log::warn!("Invalid COMMAND_LOG_CHANNEL_ID: {}", raw);
                            None
                        }
                    },
                    _ => None,
                };
                if let Some(channel_id) = command_log_channel_id {
                    log::info!("Command logging enabled in channel {}", channel_id);
                } else {
                    log::warn!("COMMAND_LOG_CHANNEL_ID not set: command logging disabled");
                }

                Ok(Data {
                    db_pool,
                    lang,
                    error_tracker,
                    volume: volume_arc,
                    auto_join_enabled,
                    auto_join_welcome,
                    auto_join_goodbye,
                    auto_join_shared,
                    last_welcome: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                    last_goodbye: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                    soundboard_sessions: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                    command_log_channel_id,
                    last_tts_at: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                    last_llm_at: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                    active_text_channels: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                })
            })
        })
        .build();

    let intents = serenity::GatewayIntents::non_privileged()
        | serenity::GatewayIntents::MESSAGE_CONTENT
        | serenity::GatewayIntents::GUILD_VOICE_STATES;

    let mut client = serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .register_songbird()
        .await
        .expect("Error creating client");

    log::info!("LLM chain: {}", llm::describe());

    log::info!("Starting Discord client...");
    match client.start().await {
        Ok(()) => {
            log::error!("Client exited normally (Ok) - gateway disconnected immediately!");
            std::process::exit(1);
        }
        Err(e) => {
            log::error!("Client error: {}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_magic_detection() {
        assert!(looks_like_audio(b"ID3\x04--"));
        assert!(looks_like_audio(&[0xFF, 0xFB, 0x90, 0x00]));
        assert!(looks_like_audio(b"RIFFxxxx"));
        assert!(looks_like_audio(b"OggSxxxx"));
        assert!(looks_like_audio(b"fLaCxxxx"));
        assert!(!looks_like_audio(b"<html"));
        assert!(!looks_like_audio(b"ID3"));
    }

    #[test]
    fn play_url_rejects_private_and_unsafe_urls() {
        assert!(validate_play_url("http://127.0.0.1/a.mp3").is_err());
        assert!(validate_play_url("http://localhost/a.mp3").is_err());
        assert!(validate_play_url("http://[::1]/a.mp3").is_err());
        assert!(validate_play_url("http://192.168.1.10/a.mp3").is_err());
        assert!(validate_play_url("file:///etc/passwd").is_err());
        assert!(validate_play_url("https://user:pass@example.com/a.mp3").is_err());
        assert!(validate_play_url("https://example.com/a.mp3").is_ok());
    }

    #[test]
    fn public_ip_classification() {
        use std::net::IpAddr;
        for private in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(
                !is_public_ip(private.parse::<IpAddr>().unwrap()),
                "{private} should be private"
            );
        }
        for public in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(
                is_public_ip(public.parse::<IpAddr>().unwrap()),
                "{public} should be public"
            );
        }
    }

    #[test]
    fn temp_audio_path_classification() {
        assert!(!is_temp_audio_path("audios/voice_hash.mp3"));
        assert!(!is_temp_audio_path(
            "/tmp/discord-llm-bot/soundboard/cached.mp3"
        ));
        assert!(is_temp_audio_path(
            "/tmp/discord-llm-bot/tts_google_hash.mp3"
        ));
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(format_duration(std::time::Duration::from_secs(65)), "01:05");
        assert_eq!(format_duration(std::time::Duration::from_secs(0)), "00:00");
    }

    #[test]
    fn clip_label_truncates_with_ellipsis() {
        assert_eq!(clip_label("hello", 10), "hello");
        assert_eq!(clip_label("hello world", 6), "hello…");
    }

    #[tokio::test]
    async fn play_token_keeps_temp_audio_after_track_end() {
        let dir = std::env::temp_dir();
        let path = dir
            .join(format!("test_play_{}.mp3", uuid::Uuid::new_v4().simple()))
            .to_string_lossy()
            .to_string();
        tokio::fs::write(&path, b"ID3test").await.unwrap();
        let token = register_play_token(&path);

        // Simulate the cleanup scheduled by TrackEvent::End.
        cleanup_temp_audio_if_unreferenced(&path).await;
        assert!(tokio::fs::try_exists(&path).await.unwrap_or(false));
        assert_eq!(resolve_play_token(&token), Some(path.clone()));

        // Files with no Play token are still removed.
        let orphan = dir
            .join(format!("test_orphan_{}.mp3", uuid::Uuid::new_v4().simple()))
            .to_string_lossy()
            .to_string();
        tokio::fs::write(&orphan, b"ID3test").await.unwrap();
        cleanup_temp_audio_if_unreferenced(&orphan).await;
        assert!(!tokio::fs::try_exists(&orphan).await.unwrap_or(false));

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[test]
    fn play_tokens_prune_expired_entries() {
        let mut tokens = std::collections::HashMap::new();
        let created = std::time::Instant::now();
        let now = created + PLAY_TOKEN_TTL + std::time::Duration::from_secs(1);
        tokens.insert(
            "old".to_string(),
            PlayTokenEntry {
                path: "old.mp3".to_string(),
                stream: None,
                created,
            },
        );
        tokens.insert(
            "new".to_string(),
            PlayTokenEntry {
                path: "new.mp3".to_string(),
                stream: None,
                created: now,
            },
        );
        prune_play_tokens(&mut tokens, now);
        assert!(!tokens.contains_key("old"));
        assert!(tokens.contains_key("new"));
    }

    #[test]
    fn permanent_cache_path_strips_request_uuid_and_effect() {
        let hash = "a".repeat(32);
        let uuid = uuid::Uuid::new_v4().simple().to_string();
        assert_eq!(
            permanent_cache_path_from_temp(&format!("/tmp/x/tts_{uuid}_Google_{hash}.mp3")),
            Some(format!("audios/Google_{hash}.mp3"))
        );
        assert_eq!(
            permanent_cache_path_from_temp(&format!("/tmp/x/tts_{uuid}_Google_demon_{hash}.mp3")),
            Some(format!("audios/Google_{hash}.mp3"))
        );
        assert_eq!(
            permanent_cache_path_from_temp(&format!(
                "/tmp/x/tts_{uuid}_clone_Sal_woman_{hash}.mp3"
            )),
            Some(format!("audios/clone_Sal_{hash}.mp3"))
        );
        // Legacy temp names without the request UUID still resolve.
        assert_eq!(
            permanent_cache_path_from_temp(&format!("/tmp/x/tts_Google_{hash}.mp3")),
            Some(format!("audios/Google_{hash}.mp3"))
        );
        assert_eq!(
            permanent_cache_path_from_temp(&format!("/tmp/x/tts_Google_chipmunk_{hash}.mp3")),
            Some(format!("audios/Google_{hash}.mp3"))
        );
        assert_eq!(permanent_cache_path_from_temp("/tmp/x/other.mp3"), None);
    }

    #[test]
    fn voice_connect_decision_matrix() {
        use VoiceConnectDecision::*;
        // Disconnected: connect to the target channel regardless of playback flag.
        assert_eq!(decide_voice_connect(None, 2, false, false), Connect);
        assert_eq!(decide_voice_connect(None, 2, true, false), Connect);
        // Already in the requested channel: nothing to do.
        assert_eq!(
            decide_voice_connect(Some(2), 2, false, false),
            AlreadyInTarget
        );
        assert_eq!(
            decide_voice_connect(Some(2), 2, true, false),
            AlreadyInTarget
        );
        // Member is in the bot's current channel: keep the bot there, even while playing.
        assert_eq!(decide_voice_connect(Some(1), 2, false, true), KeepCurrent);
        assert_eq!(decide_voice_connect(Some(1), 2, true, true), KeepCurrent);
        // Member in another channel and bot idle: switch.
        assert_eq!(decide_voice_connect(Some(1), 2, false, false), Connect);
        // Member in another channel and bot playing: busy, never interrupt.
        assert_eq!(decide_voice_connect(Some(1), 2, true, false), Busy);
    }

    #[test]
    fn clone_owner_gate_uses_single_server_owner_rule() {
        let owner = serenity::UserId::new(10);
        let admin = serenity::UserId::new(20);
        let regular = serenity::UserId::new(30);
        assert!(is_clone_owner(owner, owner, None));
        assert!(is_clone_owner(admin, owner, Some(admin.get())));
        assert!(!is_clone_owner(regular, owner, Some(admin.get())));
        assert!(!is_clone_owner(regular, owner, None));
    }

    #[test]
    fn track_meta_evicts_only_oldest_entries() {
        let mut store = TrackMetaStore::default();
        for i in 0..(MAX_TRACK_METAS + 1) {
            insert_track_meta(
                &mut store,
                format!("track-{i}"),
                TrackMeta {
                    title: format!("T{i}"),
                    artist: "A".to_string(),
                },
            );
        }
        assert_eq!(store.entries.len(), MAX_TRACK_METAS);
        assert!(!store.entries.contains_key("track-0"));
        assert!(store
            .entries
            .contains_key(&format!("track-{}", MAX_TRACK_METAS)));
    }

    #[test]
    fn plain_google_cache_file_filter_is_strict() {
        let hash = "a".repeat(32);
        assert!(is_plain_google_cache_file(&format!(
            "audios/Google_{hash}.mp3"
        )));
        assert!(!is_plain_google_cache_file(&format!(
            "audios/Google_demon_{hash}.mp3"
        )));
        assert!(!is_plain_google_cache_file(&format!(
            "audios/Google_chipmunk_{hash}.mp3"
        )));
        assert!(!is_plain_google_cache_file(&format!(
            "audios/clone_Sal_{hash}.mp3"
        )));
        assert!(!is_plain_google_cache_file(&format!(
            "audios/clone|Sal_{hash}.mp3"
        )));
        assert!(!is_plain_google_cache_file("audios/Google_short.mp3"));
    }

    #[test]
    fn orphan_cleanup_age_threshold() {
        let max_age = std::time::Duration::from_secs(24 * 3600);
        assert!(!should_remove_by_age(
            std::time::Duration::from_secs(60),
            max_age
        ));
        assert!(should_remove_by_age(max_age, max_age));
        assert!(should_remove_by_age(
            max_age + std::time::Duration::from_secs(1),
            max_age
        ));
    }

    #[test]
    fn playing_message_includes_fallback_note() {
        let lang = lang::Lang::for_code("eng");
        let plain = build_playing_message(&lang, "hello", "Google", None);
        assert_eq!(plain, "Playing: **hello** with voice: Google");
        let fallback = build_playing_message(
            &lang,
            "hello",
            "Google",
            Some(&("myvoice".to_string(), "timeout".to_string())),
        );
        assert_eq!(
            fallback,
            "Playing: **hello** with voice: Google\n\n⚠️ Cloned voice 'myvoice' is not available (timeout), using Google"
        );
    }

    #[test]
    fn public_only_filter_rejects_private_addresses() {
        use std::net::SocketAddr;
        let addrs = vec![
            "127.0.0.1:80".parse::<SocketAddr>().unwrap(),
            "10.0.0.2:443".parse::<SocketAddr>().unwrap(),
            "8.8.8.8:443".parse::<SocketAddr>().unwrap(),
        ];
        let filtered = filter_public_addrs(addrs);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].ip().to_string(), "8.8.8.8");
    }

    #[test]
    fn ytdl_entry_maps_to_music_track() {
        let value = serde_json::json!({
            "title": "Song",
            "uploader": "Artist",
            "webpage_url": "https://www.youtube.com/watch?v=abc"
        });
        let track = ytdl_entry_to_music_track(&value).unwrap();
        assert_eq!(track.title, "Song");
        assert_eq!(track.artist, "Artist");
        assert_eq!(track.url, "https://www.youtube.com/watch?v=abc");
        assert_eq!(track.kind, StreamKind::YtDlp);

        let flat = serde_json::json!({"id": "xyz", "title": "Flat"});
        let track = ytdl_entry_to_music_track(&flat).unwrap();
        assert_eq!(track.url, "https://www.youtube.com/watch?v=xyz");
        assert_eq!(track.artist, "YouTube");
    }

    #[test]
    fn spotify_track_maps_artists_and_url() {
        let value = serde_json::json!({
            "name": "Track",
            "id": "123",
            "artists": [{"name": "A"}, {"name": "B"}],
            "external_urls": {"spotify": "https://open.spotify.com/track/123"}
        });
        let track = spotify_track_from_value(&value).unwrap();
        assert_eq!(track.title, "Track");
        assert_eq!(track.artist, "A, B");
        assert_eq!(track.url, "https://open.spotify.com/track/123");
    }

    #[test]
    fn stream_helpers_parse_extensions_and_types() {
        use std::net::SocketAddr;
        let _ = "127.0.0.1:80".parse::<SocketAddr>().unwrap();
        assert_eq!(parse_content_range_total("bytes 0-0/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(StreamKind::parse("hls"), Some(StreamKind::Hls));
        assert_eq!(StreamKind::parse("unknown"), None);
        assert!(is_audio_extension("mp3"));
        assert!(is_audio_extension("flac"));
        assert!(!is_audio_extension("html"));
        assert!(is_hls_content_type("application/vnd.apple.mpegurl"));
        assert!(is_audio_content_type("audio/mpeg"));
        assert!(!is_audio_content_type("text/html"));
        let url = reqwest::Url::parse("https://radio.example/live.m3u8?x=1").unwrap();
        assert_eq!(url_extension(&url).as_deref(), Some("m3u8"));
    }
}
