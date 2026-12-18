//! Telegram bot, mirroring the Discord bot's text features.
//!
//! Same commands and behaviour as the Discord bot, sharing the same SQLite
//! database and TTS cache. Uses teloxide (long polling) for an efficient,
//! dependency-light setup. Gated by `TEL_ENABLED` — when false the process
//! stays alive but idle (no polling, no processing) so the container stays
//! healthy without actually running.

mod audio_effects;
mod database;
mod http;
mod lang;
mod llm;
mod llm_chain;
mod tts;

use std::env;
use std::sync::Arc;

use teloxide::net::Download as _;
use teloxide::prelude::*;
use teloxide::types::{
    ChatId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, KeyboardButton, KeyboardMarkup,
    Message,
};

/// Shared application state, mirroring the Discord bot's `Data`.
struct AppState {
    db_pool: sqlx::SqlitePool,
    lang: lang::Lang,
    /// Per-chat conversation history for /ask, keyed by chat id.
    conversations:
        std::sync::Mutex<std::collections::HashMap<String, Vec<llm::ConversationMessage>>>,
    /// Whether Telegram processing is enabled (TEL_ENABLED=true).
    enabled: bool,
    /// Allowlist of chat/group IDs the bot is allowed to operate in.
    /// `None` means all chats are allowed (no restriction).
    allowed_chats: Option<std::collections::HashSet<i64>>,
    /// Dynamic bot display name fetched from Telegram at startup, used in
    /// LLM prompts instead of a hardcoded nickname.
    bot_name: String,
}

const PLAY_TOKEN_TTL_SECS: i64 = 60 * 60;
const PLAY_TOKEN_MAX: i64 = 1000;

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Persist a short-lived token for the inline Play button, so the
/// callback_data stays within Telegram's 64-byte limit while the full sentence
/// is preserved in SQLite across bot restarts.
async fn register_play_token(state: &AppState, sentence: &str) -> String {
    let token = format!(
        "{:x}",
        md5::compute(format!(
            "{}:{}:{}",
            sentence,
            rand::random::<u64>(),
            rand::random::<u64>()
        ))
    );
    let now = unix_now();
    if let Err(e) = database::save_play_token(
        &state.db_pool,
        &token,
        sentence,
        now,
        now - PLAY_TOKEN_TTL_SECS,
        PLAY_TOKEN_MAX,
    )
    .await
    {
        log::error!("telegram-bot: failed to persist play token: {}", e);
    }
    token
}

async fn resolve_play_token(state: &AppState, token: &str) -> Option<String> {
    let min_created_at = unix_now() - PLAY_TOKEN_TTL_SECS;
    match database::resolve_play_token(&state.db_pool, token, min_created_at).await {
        Ok(sentence) => sentence,
        Err(e) => {
            log::error!("telegram-bot: failed to resolve play token: {}", e);
            None
        }
    }
}

/// Whether a chat is allowed by the optional TEL_ALLOWED_CHATS allowlist.
fn chat_id_allowed(allowed: &Option<std::collections::HashSet<i64>>, chat_id: i64) -> bool {
    match allowed {
        Some(allowed) => allowed.contains(&chat_id),
        None => true,
    }
}

fn chat_allowed(state: &AppState, chat_id: i64) -> bool {
    chat_id_allowed(&state.allowed_chats, chat_id)
}

/// Optional Telegram admin user ID allowed to delete other users' voices.
fn config_admin_id() -> Option<u64> {
    env::var("TEL_ADMIN_ID")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v != 0)
}

/// Whether the Telegram bot is enabled. When not "true", the process starts
/// and stays idle (no polling, no processing) so the container stays healthy.
fn config_enabled() -> bool {
    env::var("TEL_ENABLED")
        .unwrap_or_else(|_| "false".to_string())
        .to_lowercase()
        == "true"
}

/// Parse the `TEL_ALLOWED_CHATS` allowlist (comma-separated chat/group IDs).
/// Returns `None` when the variable is empty/unset, meaning all chats are
/// allowed. When set, only the listed chat/group IDs are processed.
fn config_allowed_chats() -> Option<std::collections::HashSet<i64>> {
    let raw = env::var("TEL_ALLOWED_CHATS").unwrap_or_default();
    let ids: std::collections::HashSet<i64> = raw
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<i64>().ok())
        .collect();
    if ids.is_empty() {
        None
    } else {
        Some(ids)
    }
}

#[tokio::main]
async fn main() {
    eprintln!("=== telegram-bot starting ===");
    dotenv::dotenv().ok();
    env_logger::Builder::from_env(env_logger::Env::default().filter_or("LOG_LEVEL", "info"))
        .filter_module("reqwest", log::LevelFilter::Warn)
        .filter_module("sqlx", log::LevelFilter::Warn)
        .init();

    let enabled = config_enabled();

    // Initialize the shared database (WAL mode + busy timeout so both bots can
    // safely share the SQLite file without "database is locked" errors).
    let db_url = env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:config/discord-bot.sqlite3".to_string());
    tokio::fs::create_dir_all("config")
        .await
        .expect("Failed to create config directory");
    let db_path = db_url.strip_prefix("sqlite:").unwrap_or(&db_url);
    if !tokio::fs::try_exists(db_path).await.unwrap_or(false) {
        tokio::fs::File::create(db_path)
            .await
            .expect("Failed to create database file");
    }
    let db_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(
            db_url
                .parse::<sqlx::sqlite::SqliteConnectOptions>()
                .expect("Invalid DATABASE_URL for SQLite")
                .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
                .busy_timeout(std::time::Duration::from_secs(5))
                .create_if_missing(true),
        )
        .await
        .expect("Database connection failed");
    database::init_db(&db_pool)
        .await
        .expect("Database initialization failed");

    if enabled {
        database::populate_db_if_empty(&db_pool)
            .await
            .expect("Database population failed");
    }

    let allowed_chats = config_allowed_chats();
    if let Some(ids) = &allowed_chats {
        log::info!("telegram-bot: restricting to allowed chats: {:?}", ids);
    } else {
        log::info!("telegram-bot: TEL_ALLOWED_CHATS not set — all chats allowed");
    }

    if !enabled {
        log::info!("telegram-bot: TEL_ENABLED is not 'true' — staying idle (no polling, no processing). Set TEL_ENABLED=true in .env.telegram to enable.");
        // Keep the process alive so the container stays healthy.
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    }

    let token = env::var("TELOXIDE_TOKEN").expect("TELOXIDE_TOKEN must be set");
    let bot = Bot::new(token);
    let bot_name = match bot.get_me().await {
        Ok(me) => me
            .username
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| me.first_name.clone()),
        Err(e) => {
            log::warn!(
                "telegram-bot: get_me failed, using fallback bot name: {}",
                e
            );
            "Bot".to_string()
        }
    };

    let state = Arc::new(AppState {
        db_pool,
        lang: lang::Lang::new(),
        conversations: std::sync::Mutex::new(std::collections::HashMap::new()),
        enabled,
        allowed_chats,
        bot_name,
    });

    log::info!("LLM chain: {}", llm::describe());
    log::info!("telegram-bot: starting long-polling (enabled)");

    // Full dispatcher: messages (commands + plain text) AND callback queries
    // from the inline "Play" buttons. teloxide::repl only handles messages,
    // so callback presses would be silently dropped with a spinner.
    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint({
            let state = state.clone();
            move |bot: Bot, msg: Message| {
                let state = state.clone();
                async move { handle_message(bot, msg, state).await }
            }
        }))
        .branch(Update::filter_callback_query().endpoint({
            let state = state.clone();
            move |bot: Bot, q: CallbackQuery| {
                let state = state.clone();
                async move { handle_callback(bot, q, state).await }
            }
        }));

    Dispatcher::builder(bot, handler)
        .enable_ctrlc_handler()
        .build()
        .dispatch()
        .await;
}

/// Dispatch an incoming message to the appropriate command handler.
async fn handle_message(bot: Bot, msg: Message, state: Arc<AppState>) -> ResponseResult<()> {
    if !state.enabled {
        return Ok(());
    }
    let chat_id = msg.chat.id;

    // Enforce the chat/group allowlist. When TEL_ALLOWED_CHATS is set, only
    // messages from the listed chat/group IDs are processed; everything else
    // is ignored silently.
    if !chat_allowed(&state, chat_id.0) {
        log::debug!(
            "telegram-bot: ignoring message from non-allowed chat {}",
            chat_id
        );
        return Ok(());
    }

    let Some(text) = msg.text() else {
        return Ok(());
    };
    let text = text.trim();

    // The /buttons reply keyboard sends its button LABEL as a plain message
    // ("🎲 Random", "😄 Joke", ...). Map each label to the matching slash
    // command so keyboard presses act exactly like typing the command.
    let text = match text {
        "🎲 Random" => "/random",
        "😄 Joke" => "/joke",
        "🎤 My voices" => "/myvoices",
        "❓ Help" => "/help",
        other => other,
    };

    // Parse "/command" or "/command@BotName args".
    let (command, args) = match text.split_once(' ') {
        Some((cmd, rest)) => (cmd, rest.trim().to_string()),
        None => (text, String::new()),
    };
    // Strip any @botname suffix from the command.
    let command = command.split('@').next().unwrap_or(command).to_lowercase();

    match command.as_str() {
        "/speak" | "/s" => cmd_speak(&bot, chat_id, &state, &args).await,
        "/random" | "/r" => cmd_random(&bot, chat_id, &state, &args).await,
        "/createvoice" => cmd_createvoice(&bot, &msg, chat_id, &state, &args).await,
        "/myvoices" => cmd_myvoices(&bot, chat_id, &state).await,
        "/deletevoice" => cmd_deletevoice(&bot, &msg, chat_id, &state, &args).await,
        "/ask" | "/a" => {
            let r = cmd_ask(&state, &chat_id.to_string(), &args).await;
            let _ = bot.send_message(chat_id, r).await;
        }
        "/translate" | "/t" => {
            let r = cmd_translate(&state, &args).await;
            let _ = bot.send_message(chat_id, r).await;
        }
        "/joke" | "/j" => {
            let r = cmd_joke(&state).await;
            let _ = bot.send_message(chat_id, r).await;
        }
        "/stats" => {
            let r = cmd_stats(&state).await;
            let _ = bot.send_message(chat_id, r).await;
        }
        "/help" | "/h" | "/start" => {
            let r = cmd_help(&state).await;
            let _ = bot.send_message(chat_id, r).await;
        }
        "/buttons" => cmd_buttons(&bot, chat_id).await,
        _ => {
            // DEFAULT FEATURE: any non-command message is treated as an /ask
            // query — just texting with the bot IS the ask command. Messages
            // starting with '/' (unrecognized slash commands) are ignored to
            // avoid answering typo'd commands as questions.
            if !text.starts_with('/') {
                let r = cmd_ask(&state, &chat_id.to_string(), text).await;
                let _ = bot.send_message(chat_id, r).await;
            }
        }
    }
    Ok(())
}

/// /buttons — show the quick-action reply keyboard (random, jokes, my
/// voices, help). A reply keyboard persists at the bottom of the chat and
/// its buttons simply send the matching command text, so no callback
/// plumbing is needed for these.
async fn cmd_buttons(bot: &Bot, chat_id: ChatId) {
    let keyboard = KeyboardMarkup::new(vec![
        vec![
            KeyboardButton::new("🎲 Random"),
            KeyboardButton::new("😄 Joke"),
        ],
        vec![
            KeyboardButton::new("🎤 My voices"),
            KeyboardButton::new("❓ Help"),
        ],
    ])
    .resize_keyboard()
    .input_field_placeholder("…or just text me anything");
    let _ = bot
        .send_message(
            chat_id,
            "Quick buttons ready! Tap one below, or just write me anything.",
        )
        .reply_markup(keyboard)
        .await;
}

/// Handle a callback query from an inline keyboard button (the ▶️ Play
/// button under a /random sentence). Always answers the callback first so
/// the client-side spinner clears, then performs the action.
async fn handle_callback(bot: Bot, q: CallbackQuery, state: Arc<AppState>) -> ResponseResult<()> {
    if !state.enabled {
        return Ok(());
    }
    // Acknowledge immediately (dismisses the spinner).
    let _ = bot.answer_callback_query(q.id.clone()).await;

    let Some(data) = q.data.as_deref() else {
        return Ok(());
    };
    let Some(msg) = q.regular_message() else {
        return Ok(());
    };
    let chat_id = msg.chat.id;

    // Callback queries must obey the same chat allowlist as messages.
    if !chat_allowed(&state, chat_id.0) {
        log::debug!(
            "telegram-bot: ignoring callback from non-allowed chat {}",
            chat_id
        );
        return Ok(());
    }

    if let Some(token) = data.strip_prefix("play:") {
        match resolve_play_token(&state, token).await {
            Some(sentence) => {
                log::info!("telegram-bot: play button pressed for a random sentence");
                play_sentence(&bot, chat_id, &state, &sentence).await;
            }
            None => {
                log::debug!("telegram-bot: play token expired or unknown");
                let _ = bot.send_message(chat_id, &state.lang.file_expired).await;
            }
        }
    }
    Ok(())
}

// ─── Helpers ──────────────────────────────────────────────────────

/// Parse "text" / "text --voice X --effect Y" into (text, voice, effect).
fn parse_voice_effect(args: &str) -> (String, String, String) {
    let mut voice = "Google".to_string();
    let mut effect = "none".to_string();
    let parts: Vec<&str> = args.split_whitespace().collect();
    let mut text_parts: Vec<String> = Vec::new();

    let mut i = 0;
    while i < parts.len() {
        match parts[i] {
            "--voice" => {
                if i + 1 < parts.len() && !parts[i + 1].starts_with("--") {
                    voice = parts[i + 1].to_string();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--effect" => {
                if i + 1 < parts.len() && !parts[i + 1].starts_with("--") {
                    effect = parts[i + 1].to_string();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            token => {
                text_parts.push(token.to_string());
                i += 1;
            }
        }
    }

    (text_parts.join(" "), voice, effect)
}

/// Send an audio file to the chat.
async fn send_audio(bot: &Bot, chat_id: ChatId, file_path: &str) {
    if let Err(e) = bot
        .send_audio(chat_id, InputFile::file(file_path.to_string()))
        .await
    {
        log::error!("telegram-bot: failed to send audio {}: {}", file_path, e);
    }
}

// ─── Commands ─────────────────────────────────────────────────────

/// Owner identity for voice cloning, namespaced per Telegram user.
fn vc_owner(user_id: teloxide::types::UserId) -> String {
    format!("telegram:{}", user_id.0)
}

const MIN_VOICE_SAMPLE_BYTES: usize = 4_000;
const MAX_VOICE_SAMPLE_BYTES: usize = 12_000_000;

/// AsyncWrite sink that refuses to buffer more than `max` bytes, so an
/// oversized Telegram download cannot exhaust memory.
struct CappedVecWriter {
    buf: Vec<u8>,
    max: usize,
}

impl tokio::io::AsyncWrite for CappedVecWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.buf.len().saturating_add(buf.len()) > self.max {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "audio sample too large",
            )));
        }
        self.buf.extend_from_slice(buf);
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Fetch the base64 content of an audio attachment usable as a voice sample.
/// Accepts: audio, voice (voice note), or document (mp3/wav). Returns None if
/// the message carries none of these.
async fn sample_from_message(bot: &Bot, msg: &Message) -> Option<Result<Vec<u8>, String>> {
    let file_meta = if let Some(a) = &msg.audio() {
        Some((a.file.clone(), a.file_name.clone()))
    } else if let Some(v) = &msg.voice() {
        Some((v.file.clone(), None))
    } else if let Some(d) = &msg.document() {
        let ext_ok = d
            .file_name
            .as_deref()
            .map(|n| {
                let n = n.to_lowercase();
                n.ends_with(".mp3") || n.ends_with(".wav")
            })
            .unwrap_or(false);
        if ext_ok {
            Some((d.file.clone(), d.file_name.clone()))
        } else {
            None
        }
    } else {
        None
    }?;

    let (file, _name) = file_meta;
    if file.size != u32::MAX {
        let sz = file.size as usize;
        if !(MIN_VOICE_SAMPLE_BYTES..=MAX_VOICE_SAMPLE_BYTES).contains(&sz) {
            return Some(Err("sample_size".to_string()));
        }
    }
    match bot.get_file(file.id).await {
        Ok(f) => {
            if f.size != u32::MAX {
                let sz = f.size as usize;
                if !(MIN_VOICE_SAMPLE_BYTES..=MAX_VOICE_SAMPLE_BYTES).contains(&sz) {
                    return Some(Err("sample_size".to_string()));
                }
            }
            let mut writer = CappedVecWriter {
                buf: Vec::new(),
                max: MAX_VOICE_SAMPLE_BYTES,
            };
            match bot.download_file(&f.path, &mut writer).await {
                Ok(()) => {
                    if writer.buf.len() < MIN_VOICE_SAMPLE_BYTES {
                        Some(Err("sample_size".to_string()))
                    } else {
                        Some(Ok(writer.buf))
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("too large") {
                        Some(Err("sample_size".to_string()))
                    } else {
                        Some(Err(format!("download failed: {e}")))
                    }
                }
            }
        }
        Err(e) => Some(Err(format!("get_file failed: {e}"))),
    }
}

/// /createvoice <name> with an attached MP3/WAV sample in the same message.
/// (For voice-note flows: send the voice note, then /createvoice name as a
/// REPLY to it — the sample is then taken from the replied-to message.)
async fn cmd_createvoice(bot: &Bot, msg: &Message, chat_id: ChatId, state: &AppState, args: &str) {
    let name = args.trim().to_string();
    let lang = &state.lang;
    if !tts::voiceclone_configured() {
        let _ = bot.send_message(chat_id, &lang.vc_not_configured).await;
        return;
    }
    if name.is_empty() {
        let _ = bot.send_message(chat_id, &lang.vc_usage).await;
        return;
    }
    if !tts::is_valid_clone_name(&name) {
        let _ = bot.send_message(chat_id, &lang.vc_invalid_name).await;
        return;
    }

    // Sample can be attached to this message or, when replying, to the
    // replied-to message.
    let sample = match sample_from_message(bot, msg).await {
        Some(r) => Some(r),
        None => match msg.reply_to_message() {
            Some(replied) => sample_from_message(bot, replied).await,
            None => None,
        },
    };

    match sample {
        None => {
            let _ = bot.send_message(chat_id, &lang.vc_sample_invalid).await;
        }
        Some(Err(e)) => {
            log::error!("telegram-bot createvoice: {}", e);
            let msg = if e == "sample_size" {
                lang.vc_sample_size.clone()
            } else {
                lang.vc_sample_invalid.clone()
            };
            let _ = bot.send_message(chat_id, msg).await;
        }
        Some(Ok(bytes)) => {
            use base64::Engine as _;
            let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let owner = msg
                .from
                .as_ref()
                .map(|u| vc_owner(u.id))
                .unwrap_or_default();
            match tts::create_cloned_voice(&name, &owner, &audio_b64).await {
                Ok(()) => {
                    let m = lang
                        .vc_created
                        .replacen("{}", &name, 1)
                        .replacen("{}", &name, 1);
                    let _ = bot.send_message(chat_id, m).await;
                }
                Err(e) => {
                    let m = if e.contains("already exists") {
                        lang.vc_exists.replacen("{}", &name, 1)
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
                    let _ = bot.send_message(chat_id, m).await;
                }
            }
        }
    }
}

/// /myvoices — list all cloned voices.
async fn cmd_myvoices(bot: &Bot, chat_id: ChatId, state: &AppState) {
    let lang = &state.lang;
    if !tts::voiceclone_configured() {
        let _ = bot.send_message(chat_id, &lang.vc_not_configured).await;
        return;
    }
    let voices = tts::list_cloned_voices().await.unwrap_or_default();
    if voices.is_empty() {
        let _ = bot.send_message(chat_id, &lang.vc_list_empty).await;
        return;
    }
    let lines: Vec<String> = voices
        .iter()
        .map(|v| format!("• **{}** — `/speak testo --voice {}`", v.name, v.name))
        .collect();
    let _ = bot.send_message(chat_id, lines.join("\n")).await;
}

/// /deletevoice <name> — delete a cloned voice owned by the requester (or by
/// anyone for a configured TEL_ADMIN_ID).
async fn cmd_deletevoice(bot: &Bot, msg: &Message, chat_id: ChatId, state: &AppState, args: &str) {
    let name = args.trim().to_string();
    let lang = &state.lang;
    if !tts::voiceclone_configured() {
        let _ = bot.send_message(chat_id, &lang.vc_not_configured).await;
        return;
    }
    if name.is_empty() {
        let _ = bot.send_message(chat_id, &lang.vc_delete_usage).await;
        return;
    }
    let Some(requester_id) = msg.from.as_ref().map(|u| u.id) else {
        let _ = bot.send_message(chat_id, &lang.vc_owner_mismatch).await;
        return;
    };
    let requester_owner = vc_owner(requester_id);
    let is_admin = config_admin_id() == Some(requester_id.0);
    let voices = tts::list_cloned_voices().await.unwrap_or_default();
    // Prefer the requester's own voice when names collide across owners.
    let voice = voices
        .iter()
        .find(|v| v.name == name && v.owner == requester_owner)
        .or_else(|| voices.iter().find(|v| v.name == name));
    match voice {
        None => {
            let _ = bot
                .send_message(chat_id, lang.vc_not_found.replacen("{}", &name, 1))
                .await;
        }
        Some(v) => {
            if !is_admin && v.owner != requester_owner {
                let _ = bot.send_message(chat_id, &lang.vc_owner_mismatch).await;
                return;
            }
            match tts::delete_cloned_voice(&name, &v.owner).await {
                Ok(()) => {
                    let _ = bot
                        .send_message(chat_id, lang.vc_deleted.replacen("{}", &name, 1))
                        .await;
                }
                Err(e) => {
                    let _ = bot
                        .send_message(chat_id, lang.vc_error.replacen("{}", &e, 1))
                        .await;
                }
            }
        }
    }
}

async fn cmd_speak(bot: &Bot, chat_id: ChatId, state: &AppState, args: &str) {
    let (text, voice, effect) = parse_voice_effect(args);

    if text.is_empty() {
        let _ = bot.send_message(chat_id, &state.lang.speak_usage).await;
        return;
    }
    if text.chars().count() > 200 {
        let _ = bot.send_message(chat_id, &state.lang.text_too_long).await;
        return;
    }

    // "random" resolves against Google + registered cloned voices (clones
    // still fall back to Google if fish.audio fails). Non-random values are
    // used as-is.
    let voice_is_random = voice == "random";
    let effect_is_random = effect == "random";
    let actual_voice = if voice_is_random {
        tts::pick_random_voice().await
    } else {
        voice
    };
    // Effects apply ONLY to the built-in Google voice unless the user
    // explicitly names both voice and effect: a randomized voice pick
    // or a randomized effect pins the rendering voice to Google.
    let actual_voice = if (voice_is_random && effect != "none") || effect_is_random {
        "Google".to_string()
    } else {
        actual_voice
    };
    if !tts::is_valid_voice(&actual_voice) {
        let _ = bot.send_message(chat_id, &state.lang.invalid_voice).await;
        return;
    }

    let actual_effect = if effect_is_random {
        crate::audio_effects::random_effect().to_string()
    } else {
        effect
    };
    if !crate::audio_effects::is_valid_effect(&actual_effect) {
        let _ = bot.send_message(chat_id, &state.lang.invalid_effect).await;
        return;
    }

    match tts::get_or_generate_tts_with_effect(&text, &actual_voice, &actual_effect).await {
        Ok(tts_result) => {
            // Surface a Google-fallback (cloned voice unavailable) to the user.
            if let Some(warn) = &tts_result.fallback_used {
                let _ = bot.send_message(chat_id, warn).await;
            }
            if let Err(e) = database::insert_sentence(&state.db_pool, &text).await {
                log::error!("Failed to insert sentence: {}", e);
            }
            send_audio(bot, chat_id, &tts_result.file_path).await;
        }
        Err(e) => {
            log::error!("TTS generation failed: {}", e);
            let _ = bot
                .send_message(chat_id, &state.lang.error_generating_audio)
                .await;
        }
    }
}

async fn cmd_random(bot: &Bot, chat_id: ChatId, state: &AppState, args: &str) {
    let (search_text, _voice, _effect) = parse_voice_effect(args);

    // /random now returns ONLY the sentence text with an optional ▶️ Play
    // button; the audio is generated on demand when the button is pressed.
    // Explicit --voice/--effect flags are accepted but ignored for the text
    // reply (the Play button always renders with the default voice/effect).

    // Fetch a single random sentence directly in SQL (no full-table load).
    let fetched = if !search_text.is_empty() {
        database::select_random_like_sentence(&state.db_pool, &search_text).await
    } else {
        database::select_random_sentence(&state.db_pool).await
    };
    let random_sentence = match fetched {
        Ok(Some(s)) => s,
        Ok(None) => {
            if search_text.is_empty() {
                let _ = bot
                    .send_message(chat_id, &state.lang.no_sentences_found)
                    .await;
            } else {
                let _ = bot
                    .send_message(
                        chat_id,
                        state
                            .lang
                            .no_sentence_with_text
                            .replacen("{}", &search_text, 1),
                    )
                    .await;
            }
            return;
        }
        Err(e) => {
            log::error!("Database error: {}", e);
            let _ = bot.send_message(chat_id, &state.lang.database_error).await;
            return;
        }
    };

    // Record that this sentence was spoken (increments usage_count).
    if let Err(e) = database::insert_sentence(&state.db_pool, &random_sentence).await {
        log::error!(
            "telegram-bot random: failed to record sentence usage: {}",
            e
        );
    }

    // Send the text with an inline ▶️ Play button. The callback data carries
    // a short server-side token so it always stays under Telegram's 64-byte
    // limit and the full sentence is preserved for TTS.
    let token = register_play_token(state, &random_sentence).await;
    let callback_data = format!("play:{}", token);
    let keyboard = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "▶️ Play",
        callback_data,
    )]]);
    let _ = bot
        .send_message(chat_id, &random_sentence)
        .reply_markup(keyboard)
        .await;
}

/// Generate and send the audio for a sentence (the ▶️ Play action). Uses the
/// default voice/effect policy: a random voice when no effect is in play,
/// Google otherwise — mirroring the /random command's rules.
async fn play_sentence(bot: &Bot, chat_id: ChatId, state: &AppState, sentence: &str) {
    // Google TTS truncates on text longer than ~200 chars.
    let tts_text: String = if sentence.chars().count() > 200 {
        let truncated: String = sentence.chars().take(200).collect();
        format!("{truncated}...")
    } else {
        sentence.to_string()
    };

    // Voice policy: the Play button renders with the built-in Google voice
    // and no effect (effects apply only when explicitly requested).
    let actual_voice = "Google".to_string();

    match tts::get_or_generate_tts_with_effect(&tts_text, &actual_voice, "none").await {
        Ok(tts_result) => {
            // Surface a Google-fallback (cloned voice unavailable) to the user.
            if let Some(warn) = &tts_result.fallback_used {
                let _ = bot.send_message(chat_id, warn).await;
            }
            send_audio(bot, chat_id, &tts_result.file_path).await;
        }
        Err(e) => {
            log::error!("TTS generation failed (play button): {}", e);
            let _ = bot
                .send_message(chat_id, &state.lang.error_generating_audio)
                .await;
        }
    }
}

async fn cmd_ask(state: &AppState, chat_id: &str, args: &str) -> String {
    if !llm::is_configured() {
        return state.lang.ask_not_configured.clone();
    }

    let (text, _voice, _effect) = parse_voice_effect(args);

    if text.is_empty() {
        return state.lang.ask_usage.clone();
    }
    if text.chars().count() > 500 {
        return state.lang.ask_text_too_long.clone();
    }

    let db_sentences = database::select_random_sentences(&state.db_pool, 30)
        .await
        .unwrap_or_default();

    let history = {
        let conversations = state.conversations.lock().unwrap();
        conversations.get(chat_id).cloned().unwrap_or_default()
    };

    match llm::ask(&text, &db_sentences, &state.bot_name, &history).await {
        Ok(response) if llm::is_refusal_error(&response) => {
            // The LLM refused — never answer with the refusal boilerplate and
            // never persist it (it would poison the shared sentence database
            // and resurface via other bots' TTS).
            log::warn!("telegram-bot: LLM refused the request, not answering with it");
            state.lang.ai_refused.clone()
        }
        Ok(response) => {
            log::info!("telegram-bot: LLM response: {:?}", response);

            if let Err(e) = database::insert_sentence(&state.db_pool, &response).await {
                log::error!("Failed to insert LLM response: {}", e);
            }

            {
                let mut conversations = state.conversations.lock().unwrap();
                let history = conversations.entry(chat_id.to_string()).or_default();
                history.push(llm::ConversationMessage {
                    role: "user".to_string(),
                    content: text.clone(),
                });
                history.push(llm::ConversationMessage {
                    role: "assistant".to_string(),
                    content: response.clone(),
                });
                if history.len() > 20 {
                    let start = history.len() - 20;
                    history.drain(0..start);
                }
            }

            response
        }
        Err(e) => {
            log::error!("LLM failed: {}", e);
            state.lang.ai_unavailable.clone()
        }
    }
}

async fn cmd_translate(state: &AppState, args: &str) -> String {
    if !llm::is_configured() {
        return state.lang.ask_not_configured.clone();
    }

    let parts: Vec<&str> = args.rsplitn(2, ' ').collect();
    if parts.len() < 2 {
        return state.lang.translate_usage.clone();
    }
    let target_lang = parts[0].trim().to_string();
    let text = parts[1].trim().to_string();

    if text.is_empty() || target_lang.is_empty() {
        return state.lang.translate_usage.clone();
    }

    match llm::translate(&text, &target_lang).await {
        Ok(response) => {
            if let Err(e) = database::insert_sentence(&state.db_pool, &response).await {
                log::error!("Failed to insert translation: {}", e);
            }
            response
        }
        Err(e) => {
            log::error!("Translation failed: {}", e);
            state.lang.translation_failed.clone()
        }
    }
}

async fn cmd_joke(state: &AppState) -> String {
    // JokeAPI has no Italian jokes, so fetch English ones and translate to the
    // configured language via the LLM when needed. This keeps the joke in the
    // language defined by LANG (see also the Discord bot).
    let joke_url = "https://v2.jokeapi.dev/joke/Any?lang=en&safe-mode&type=twopart&format=json";
    let client = crate::http::client_with_timeout(15);

    let joke_text = match client.get(joke_url).send().await {
        Ok(resp) => {
            if !resp.status().is_success() {
                return state.lang.joke_error.clone();
            }
            match resp.json::<serde_json::Value>().await {
                Ok(json) => {
                    if json
                        .get("error")
                        .is_some_and(|e| e.as_bool().unwrap_or(false))
                    {
                        return state.lang.joke_error.clone();
                    }
                    let setup = json.get("setup").and_then(|s| s.as_str()).unwrap_or("");
                    let delivery = json.get("delivery").and_then(|d| d.as_str()).unwrap_or("");
                    let single = json.get("joke").and_then(|j| j.as_str()).unwrap_or("");
                    if !setup.is_empty() && !delivery.is_empty() {
                        format!("{}. {}", setup, delivery)
                    } else if !single.is_empty() {
                        single.to_string()
                    } else {
                        return state.lang.joke_error.clone();
                    }
                }
                Err(_) => return state.lang.joke_error.clone(),
            }
        }
        Err(e) => {
            log::error!("JokeAPI request failed: {}", e);
            return state.lang.joke_error.clone();
        }
    };

    // Translate the joke to the configured language when it isn't English and
    // an LLM is available (JokeAPI only serves English + a few non-Italian
    // languages). Without an LLM we fall back to the English joke as-is.
    let joke_text = translate_joke_to_lang(&joke_text).await;

    if let Err(e) = database::insert_sentence(&state.db_pool, &joke_text).await {
        log::error!("Failed to insert joke: {}", e);
    }
    joke_text
}

/// Translate a joke to the bot's configured language via the LLM, if needed.
/// JokeAPI only serves a fixed set of languages (no Italian), so for any
/// configured language other than English we ask the LLM to translate. When no
/// LLM is configured, the original (English) joke is returned unchanged.
async fn translate_joke_to_lang(joke: &str) -> String {
    let lang = std::env::var("LANG").unwrap_or_else(|_| "ita".to_string());
    let target = match lang.as_str() {
        "eng" => return joke.to_string(), // English — JokeAPI already returned it
        _ => "it",                        // e.g. ita → translate to Italian
    };
    if !llm::is_configured() {
        return joke.to_string();
    }
    match llm::translate(joke, target).await {
        Ok(translated) => translated,
        Err(e) => {
            log::error!("telegram-bot joke: failed to translate joke: {}", e);
            joke.to_string()
        }
    }
}

async fn cmd_stats(state: &AppState) -> String {
    let db_stats = database::get_db_statistics(&state.db_pool)
        .await
        .unwrap_or_else(|e| format!("Error: {}", e));

    let cache_info = match tokio::fs::read_dir("audios").await {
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

    let llm_status = if llm::is_configured() {
        // The chain: how many models (or provider surfaces) the bot may ask,
        // plus the ones currently resting after repeated failures.
        let count = llm::chain_len();
        let mut status = format!("{} {}", count, state.lang.model_label);
        let resting = llm::resting_report();
        if !resting.is_empty() {
            status.push_str(&format!("\n{resting}"));
        }
        status
    } else {
        state.lang.not_configured.clone()
    };

    format!(
        "{}\n\n🗄️ {}: {}\n🎵 {}: {}\n🤖 {}: {}",
        state.lang.stats_title,
        state.lang.stats_database,
        db_stats,
        state.lang.stats_cache,
        cache_info,
        state.lang.stats_llm,
        llm_status,
    )
}

async fn cmd_help(state: &AppState) -> String {
    let voices = tts::AVAILABLE_VOICES
        .iter()
        .map(|v| format!("`{}`", v))
        .collect::<Vec<_>>()
        .join(", ");
    let cloned_hint = if tts::voiceclone_configured() {
        " (cloned voices by name, see /myvoices; /random picks a random voice when none is given)"
    } else {
        ""
    };
    let effects = crate::audio_effects::AVAILABLE_EFFECTS
        .iter()
        .map(|e| format!("`{}`", e))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{}{}",
        state.lang.help_title,
        state
            .lang
            .help_text
            .replacen("{}", &format!("{voices}{cloned_hint}"), 1)
            .replacen("{}", &effects, 1),
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_allowlist_filters_chats() {
        let mut ids = std::collections::HashSet::new();
        ids.insert(42i64);
        let allowed = Some(ids);
        assert!(chat_id_allowed(&allowed, 42));
        assert!(!chat_id_allowed(&allowed, 7));
        assert!(chat_id_allowed(&None, 7));
    }
}
