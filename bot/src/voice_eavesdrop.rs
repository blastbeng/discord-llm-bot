use std::sync::Arc;
use rand::Rng;
use sqlx::SqlitePool;
use serenity::all::{ChannelId, ChannelType, Context, GuildId, UserId};
use crate::{auto_join, llm, tts, lang};
use crate::error::BotError;

/// Shared state for the voice eavesdrop feature.
#[derive(Default)]
pub struct VoiceEavesdropState {
    /// Random timeout in seconds for the next eavesdrop session.
    pub next_eavesdrop_secs: Option<u64>,
    /// Runtime enable flag (toggled by /enable and /disable). The loop only
    /// schedules new eavesdrop sessions while this is true. Initialized from
    /// VOICE_EAVESDROP_ENABLED so the env var still controls the default.
    pub enabled: bool,
}

/// Global handle to the eavesdrop state so the /enable and /disable slash
/// commands can flip the runtime flag the background loop reads. Populated
/// once by start_eavesdrop_loop; commands are a no-op before that.
static SHARED_STATE: std::sync::OnceLock<Arc<tokio::sync::RwLock<VoiceEavesdropState>>> =
    std::sync::OnceLock::new();

fn set_shared_state(state: Arc<tokio::sync::RwLock<VoiceEavesdropState>>) {
    let _ = SHARED_STATE.set(state);
}

/// Enable/disable new eavesdrop sessions at runtime. Returns the new state,
/// or None if the eavesdrop loop has not started yet.
pub async fn set_enabled(enable: bool) -> Option<bool> {
    match SHARED_STATE.get() {
        Some(state) => {
            let mut s = state.write().await;
            s.enabled = enable;
            // Reset any pending timer so re-enabling schedules a fresh
            // randomized session instead of firing immediately.
            if !enable {
                s.next_eavesdrop_secs = None;
            }
            Some(s.enabled)
        }
        None => None,
    }
}

/// Current runtime eavesdrop state, if the loop has started.
#[allow(dead_code)]
pub async fn is_enabled() -> Option<bool> {
    match SHARED_STATE.get() {
        Some(state) => Some(state.read().await.enabled),
        None => None,
    }
}

/// Validate an LLM response — reject anything that looks like a safety block,
/// JSON, or noise. Refusal wording is delegated to the shared heuristics in
/// [`llm::looks_like_refusal`] so eavesdrop, welcome, goodbye, here-i-am and
/// ask all stay in sync. If the response fails validation, we stay silent.
fn validate_response(text: &str) -> bool {
    if text.len() < 5 {
        return false;
    }
    if llm::looks_like_refusal(text) {
        return false;
    }
    let lower = text.to_lowercase();
    if lower.contains("user safety") || lower.contains("safe:") || lower.contains("safety:") ||
       lower.contains("policy:") || lower.contains("blocked") || lower.contains("explicit") ||
       lower.contains("content filter") ||
       lower.contains("{") || lower.contains("```") || lower.contains("label:") ||
       lower.contains("classification:") || lower.contains("category:") ||
       lower.starts_with("safe") || lower.starts_with("blocked") ||
       lower.starts_with("error") {
        return false;
    }
    true
}

/// Start the voice eavesdrop loop. Runs in a background task, scanning for
/// active voice channels and periodically "eavesdropping" on random users.
///
/// Takes the pieces it needs directly (db pool + volume) instead of the whole
/// poise `Data`, because it is spawned from the framework setup closure before
/// poise's user data exists — same pattern as the auto-join scanner loop.
pub async fn start_eavesdrop_loop(ctx: Context, db_pool: SqlitePool, volume: crate::GuildVolumes) {
    // The runtime flag starts as the configured default (VOICE_EAVESDROP_ENABLED)
    // and can be flipped at runtime by the /enable and /disable commands.
    let initial = lang::config_enabled();
    let state = Arc::new(tokio::sync::RwLock::new(VoiceEavesdropState {
        enabled: initial,
        ..Default::default()
    }));
    // Share the state with the slash commands via OnceLock so /enable and
    // /disable can flip the flag the loop reads.
    set_shared_state(state.clone());
    let (min_secs, max_secs) = lang::eavesdrop_secs_range();
    log::info!("voice_eavesdrop: loop starting (min={}s, max={}s, initially {})",
        min_secs, max_secs,
        if initial { "enabled" } else { "disabled" });

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;

        if !state.read().await.enabled {
            continue;
        }

        // Check if we have an active timer, or schedule a new one
        let should_eavesdrop = {
            let mut state = state.write().await;
            if state.next_eavesdrop_secs.is_none() {
                let mut rng = rand::thread_rng();
                let (min_secs, max_secs) = lang::eavesdrop_secs_range();
                let secs = rng.gen_range(min_secs..=max_secs);
                state.next_eavesdrop_secs = Some(secs);
                log::debug!("voice_eavesdrop: scheduled in {} seconds", secs);
            }
            if let Some(remaining) = state.next_eavesdrop_secs {
                if remaining <= 10 {
                    state.next_eavesdrop_secs = None;
                    true
                } else {
                    state.next_eavesdrop_secs = Some(remaining - 10);
                    false
                }
            } else {
                false
            }
        };

        if !should_eavesdrop {
            continue;
        }

        log::info!("voice_eavesdrop: triggered, looking for a voice channel with humans");

        let bot_user_id = ctx.cache.current_user().id;
        // Materialize guild IDs up front so no cache borrow is held across
        // the awaits below (the future must be Send for tokio::spawn).
        let guild_ids: Vec<GuildId> = ctx.cache.guilds();
        let mut target: Option<(GuildId, ChannelId, String)> = None;

        for guild_id in guild_ids {
            // The CacheRef guard is !Send, so keep it alive only inside this
            // block and drop it before the await below.
            let found: Option<(ChannelId, usize, String)> = {
                let Some(guild) = ctx.cache.guild(guild_id) else {
                    continue;
                };

                // Find the most-populated voice channel (same logic as the
                // scanner), not just the bot's own channel — the bot may be
                // stuck in an empty one after a failed leave.
                let mut best: Option<(ChannelId, usize, String)> = None;
                for ch in guild.channels.values() {
                    if !matches!(ch.kind, ChannelType::Voice) {
                        continue;
                    }
                    let mut human_count = 0;
                    let mut username: Option<String> = None;
                    for vs in guild.voice_states.values() {
                        if vs.channel_id != Some(ch.id) || vs.user_id == bot_user_id {
                            continue;
                        }
                        if let Some(user) = ctx.cache.user(vs.user_id) {
                            if user.bot {
                                continue;
                            }
                        }
                        human_count += 1;
                        if username.is_none() {
                            username = Some(
                                ctx.cache.user(vs.user_id)
                                    .map(|u| u.name.clone())
                                    .unwrap_or_else(|| vs.user_id.to_string()),
                            );
                        }
                    }
                    if human_count > 0 {
                        let better = match &best {
                            None => true,
                            Some((_, count, _)) => human_count > *count,
                        };
                        if better {
                            best = Some((ch.id, human_count, username.unwrap_or_default()));
                        }
                    }
                }
                best
            };

            let Some((channel_id, human_count, username)) = found else {
                continue;
            };

            log::info!("voice_eavesdrop: found channel {} in guild {} with {} human(s)",
                channel_id, guild_id, human_count);

            {
                let mut state = state.write().await;
                let mut rng = rand::thread_rng();
                let (min_secs, max_secs) = lang::eavesdrop_secs_range();
                let secs = rng.gen_range(min_secs..=max_secs);
                state.next_eavesdrop_secs = Some(secs);
            }

            target = Some((guild_id, channel_id, username));
            break;
        }

        if let Some((guild_id, channel_id, username)) = target {
            log::info!("voice_eavesdrop: eavesdropping on user {} in guild {}", username, guild_id);

            // ── Voice receive: record what people are saying ──
            // The bot must be in the target channel BEFORE recording — being
            // in the channel is what makes Discord deliver that channel's
            // audio to us. Move first if needed (same logic as playback).
            if let Some(current) = auto_join::current_bot_channel(&ctx, guild_id).await {
                if current != channel_id {
                    log::info!("voice_eavesdrop: moving bot from channel {} to {} for recording", current, channel_id);
                    if let Err(e) = auto_join::switch_to(&ctx, guild_id, current, channel_id).await {
                        log::warn!("voice_eavesdrop: failed to move to channel {}: {}", channel_id, e);
                    }
                }
            }

            // Record a snippet of speech from everyone in the channel (the
            // most-talkative user is picked below). Songbird only delivers
            // remote voice, so the bot's own playback never leaks in.
            let recording = if let Some(manager) = songbird::get(&ctx).await {
                if let Some(handler_lock) = manager.get(guild_id) {
                    let sinks = crate::voice_capture::record_user_speech(
                        &handler_lock,
                        guild_id.get(),
                        crate::voice_capture::EAVESDROP_SPEECH_SECS,
                        crate::voice_capture::EAVESDROP_MAX_SECS,
                    )
                    .await;
                    if sinks.is_empty() {
                        log::info!("voice_eavesdrop: nobody spoke during the recording window");
                    }
                    Some(sinks)
                } else {
                    log::info!("voice_eavesdrop: bot not connected in guild {}, skipping audio capture", guild_id);
                    None
                }
            } else {
                None
            };

            // Pick the most-talkative captured user; fall back to the channel
            // scan username if SSRC mapping couldn't resolve anyone.
            let (recorded_user_id, samples) = recording
                .unwrap_or_default()
                .into_iter()
                .max_by_key(|(_, s)| s.len())
                .map(|(id, s)| (Some(id), s))
                .unwrap_or((None, Vec::new()));

            // Resolve the recorded user's display name when we have their id.
            let recorded_username = recorded_user_id
                .map(UserId::new)
                .and_then(|id| ctx.cache.user(id))
                .map(|u| u.name.clone())
                .unwrap_or_else(|| username.clone());

            // ── STT: transcribe the snippet via fish.audio ASR ──
            let mut transcript = String::new();
            if crate::voice_capture::has_speech(&samples) {
                match crate::voice_capture::encode_samples_to_mp3(&samples, 48000) {
                    Ok(mp3) => {
                        use base64::Engine as _;
                        let audio_b64 = base64::engine::general_purpose::STANDARD.encode(&mp3);
                        match tts::transcribe_audio(&audio_b64).await {
                            Ok(t) if !t.trim().is_empty() => {
                                let preview: String = t.chars().take(120).collect();
                                log::info!("voice_eavesdrop: transcript from {}: {:?}", recorded_username, preview);
                                transcript = t;
                            }
                            Ok(_) => {
                                log::info!("voice_eavesdrop: STT returned no intelligible speech for {}", recorded_username);
                            }
                            Err(e) => {
                                log::warn!("voice_eavesdrop: STT failed (continuing without transcript): {}", e);
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("voice_eavesdrop: mp3 encode failed (continuing without transcript): {}", e);
                    }
                }
            }

            let pool = db_pool.clone();
            let lang_code = std::env::var("LANG").unwrap_or_else(|_| "ita".to_string());

            // Fetch random sentences from DB for style context
            let db_sentences = match llm::fetch_random_sentences(&pool, 30).await {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("voice_eavesdrop: failed to fetch DB sentences: {}", e);
                    continue;
                }
            };

            // Generate eavesdrop response via LLM — the transcript (when we
            // got one) is quoted in the prompt so the roast reacts to what
            // the user actually said.
            let response = match llm::eavesdrop_response(&recorded_username, &transcript, &db_sentences, &lang_code).await {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("voice_eavesdrop: LLM error: {}", e);
                    continue;
                }
            };

            if !validate_response(&response) {
                log::info!("voice_eavesdrop: LLM response rejected by validation, staying silent");
                continue;
            }

            // Char-based truncation — a byte slice could land mid-multibyte
            // character (Italian accents) and panic.
            let preview: String = response.chars().take(100).collect();
            log::info!("voice_eavesdrop: LLM response ({} chars): {}", response.len(), preview);

            // Generate TTS and play using songbird::get() pattern
            // Random effect per eavesdrop comment: the bot never comments the
            // same way twice. Applied on-the-fly from the plain cache.
            let effect = crate::audio_effects::random_effect();
            let tts_result = match tts::get_or_generate_tts_with_effect(&response, "Google", effect).await {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("voice_eavesdrop: TTS generation error: {}", e);
                    continue;
                }
            };

            // The bot was already moved to the target channel before the
            // recording phase above — playback goes to the same channel.
            // Play audio using songbird's get() pattern like auto_join does
            if let Err(e) = play_eavesdrop_audio(&ctx, &volume, guild_id, tts_result.file_path).await {
                log::warn!("voice_eavesdrop: playback failed: {}", e);
            } else {
                log::info!("voice_eavesdrop: playback started in guild {}", guild_id);
            }
        }
    }
}

async fn play_eavesdrop_audio(
    ctx: &Context,
    volume: &crate::GuildVolumes,
    guild_id: GuildId,
    file_path: String,
) -> Result<(), BotError> {
    let manager = match songbird::get(ctx).await {
        Some(m) => m,
        None => return Err(BotError::VoiceConnection("Songbird not initialized".to_string())),
    };

    // Rebuild a stale-but-present session before speaking into it. Eavesdrop
    // can fire hours after the bot last played, which is exactly when
    // songbird's voice websocket tends to be dead while still "connected".
    if let Some(bot_channel) = manager.get(guild_id).and_then(|h| {
        h.try_lock().ok().and_then(|g| g.current_channel())
    }).map(|c| ChannelId::new(c.0.get())) {
        crate::refresh_voice_if_stale(&manager, guild_id, bot_channel).await;
    }

    let handler_lock = match manager.get(guild_id) {
        Some(h) => h,
        None => return Err(BotError::VoiceConnection("Bot not in voice channel".to_string())),
    };

    let mut handler = handler_lock.lock().await;
    let path_for_cleanup = file_path.clone();
    let source = songbird::input::File::new(file_path);
    // Centralized playback: self-demutes the bot if server-muted (and
    // self-untimeouts if server-timed-out), then applies
    // the guild's volume.
    let track = crate::play_with_volume(ctx, &mut handler, source.into(), volume, guild_id).await;
    crate::attach_temp_cleanup(&track, &path_for_cleanup);
    crate::register_track_meta(&track, "Ascolto casuale", "Google");

    Ok(())
}
