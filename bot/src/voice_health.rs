//! Voice-session health tracking and diagnostics.
//!
//! Discord's voice websocket can die while songbird still reports the `Call`
//! as connected (`current_channel()` keeps returning `Some`). In that state
//! playback is queued and logged as "started", but the RTP is sent into a
//! session Discord no longer accepts: the bot looks present in the channel and
//! nobody hears it. Stock songbird 0.6 does not always recover from this (its
//! `DriverDisconnect` event can be swallowed during failed reconnects).
//!
//! This module records when a session was established and when audio last
//! played, so the command path can rebuild the connection before the next
//! playback, and installs songbird event handlers that make connect /
//! reconnect / disconnect / track failures visible in the normal log.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use songbird::events::{CoreEvent, Event, EventContext, EventHandler, TrackEvent};

/// A healthy session is never kept longer than this, even under continuous use.
const MAX_SESSION_AGE: Duration = Duration::from_secs(2 * 60 * 60);
/// A session whose last playback is older than this is recycled before the
/// next one starts (the voice WS is most likely to die while idle).
const MAX_IDLE: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
struct Health {
    joined_at: HashMap<u64, Instant>,
    last_activity: HashMap<u64, Instant>,
    /// Guilds whose driver reported a disconnect but whose `Call` may still be
    /// registered with the manager. They must be rebuilt before use.
    stale: HashSet<u64>,
    diagnostics: HashMap<u64, bool>,
}

static HEALTH: LazyLock<Mutex<Health>> = LazyLock::new(|| Mutex::new(Health::default()));

/// Record that the bot just (re)joined a voice channel in `guild_id`.
pub fn note_join(guild_id: u64) {
    let now = Instant::now();
    let mut h = HEALTH.lock().unwrap();
    h.joined_at.insert(guild_id, now);
    h.last_activity.insert(guild_id, now);
    h.stale.remove(&guild_id);
    // A new Call object needs its global event handlers installed again.
    h.diagnostics.remove(&guild_id);
}

/// Record that a track is about to be played in `guild_id`.
pub fn note_activity(guild_id: u64) {
    let mut h = HEALTH.lock().unwrap();
    h.last_activity.insert(guild_id, Instant::now());
}

/// Whether the current session should be torn down and rebuilt before use.
pub fn needs_refresh(guild_id: u64) -> bool {
    let h = HEALTH.lock().unwrap();
    if h.stale.contains(&guild_id) {
        return true;
    }
    let Some(joined) = h.joined_at.get(&guild_id).copied() else {
        // Unknown session (joined before this module was active): leave it be.
        return false;
    };
    let now = Instant::now();
    if now.duration_since(joined) > MAX_SESSION_AGE {
        return true;
    }
    h.last_activity
        .get(&guild_id)
        .is_some_and(|last| now.duration_since(*last) > MAX_IDLE)
}

/// Mark the diagnostics handlers as gone (e.g. after `remove_all_global_events`).
pub fn reset_diagnostics(guild_id: u64) {
    HEALTH.lock().unwrap().diagnostics.remove(&guild_id);
}

/// Same as [`reset_diagnostics`] for call sites that do not know the guild
/// (e.g. the capture helper, which only holds the `Call`).
pub fn reset_all_diagnostics() {
    HEALTH.lock().unwrap().diagnostics.clear();
}

/// Install (once per `Call`) the songbird handlers that surface voice
/// connection problems in the log.
pub fn install_diagnostics(handler: &mut songbird::Call, guild_id: u64) {
    {
        let mut h = HEALTH.lock().unwrap();
        if h.diagnostics.insert(guild_id, true).is_some() {
            return;
        }
    }
    for event in [
        Event::Core(CoreEvent::DriverConnect),
        Event::Core(CoreEvent::DriverReconnect),
        Event::Core(CoreEvent::DriverDisconnect),
    ] {
        handler.add_global_event(event, CoreDiagnostics);
    }
    handler.add_global_event(Event::Track(TrackEvent::Error), TrackDiagnostics("failed", true));
    handler.add_global_event(Event::Track(TrackEvent::End), TrackDiagnostics("ended", false));
}

/// Logs driver connect/reconnect/disconnect events.
struct CoreDiagnostics;

#[async_trait::async_trait]
impl EventHandler for CoreDiagnostics {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        match ctx {
            EventContext::DriverConnect(data) => log::info!(
                "voice: driver connected to channel {} in guild {}",
                data.channel_id.0.get(),
                data.guild_id.0.get()
            ),
            EventContext::DriverReconnect(data) => log::info!(
                "voice: driver reconnected to channel {} in guild {}",
                data.channel_id.0.get(),
                data.guild_id.0.get()
            ),
            EventContext::DriverDisconnect(data) => {
                log::warn!(
                    "voice: driver disconnected from guild {} (channel {}, reason: {:?})",
                    data.guild_id.0.get(),
                    data.channel_id.0.get(),
                    data.reason
                );
                // The Call may still report current_channel(), but there is no
                // live connection behind it any more: force a rebuild on the
                // next playback.
                HEALTH.lock().unwrap().stale.insert(data.guild_id.0.get());
            }
            _ => {}
        }
        None
    }
}

/// Logs global track errors (warn) and ends (debug).
struct TrackDiagnostics(&'static str, bool);

#[async_trait::async_trait]
impl EventHandler for TrackDiagnostics {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track(tracks) = ctx {
            if self.1 {
                log::warn!("voice: track {} ({} track(s) affected)", self.0, tracks.len());
            } else {
                log::debug!("voice: track {} ({} track(s) affected)", self.0, tracks.len());
            }
        }
        None
    }
}
