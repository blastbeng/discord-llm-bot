//! Enhanced error handling module with structured error types and comprehensive logging support.

use std::fmt;
use thiserror::Error;

/// Comprehensive error types for the Discord bot
#[derive(Error, Debug, Clone)]
pub enum BotError {
    #[error("Database error: {0}")]
    Database(String),

    #[error("TTS service error: {message}. Voice: {voice}, fallback: {fallback}")]
    TtsService {
        message: String,
        voice: String,
        fallback: bool,
    },

    #[error("Voice connection error: {0}")]
    VoiceConnection(String),

    #[error("Permission denied: {0}")]
    PermissionError(String),

    #[error("Configuration error: {0}")]
    Configuration(String),

    #[error("External API error ({api}): {message}")]
    ExternalApi { api: String, message: String },

    #[error("File operation error: {0}")]
    FileError(String),

    #[error("Command execution error: {context}: {message}")]
    CommandError { context: String, message: String },

    #[error("Rate limit exceeded for user {user_id}. Retry after {retry_after}s")]
    RateLimitExceeded { user_id: u64, retry_after: f32 },

    #[error("Unexpected error in {context}: {message}")]
    UnexpectedError { context: String, message: String },
}

impl BotError {
    /// Create a new database error
    pub fn database<E: fmt::Display>(error: E) -> Self {
        BotError::Database(error.to_string())
    }

    /// Create a TTS service error with fallback information
    pub fn tts_error(message: &str, voice: &str, fallback: bool) -> Self {
        BotError::TtsService {
            message: message.to_string(),
            voice: voice.to_string(),
            fallback,
        }
    }

    /// Create a permission error with detailed context
    pub fn permission_error(context: &str, required_permissions: &[&str]) -> Self {
        let perms = required_permissions.join(", ");
        BotError::PermissionError(format!(
            "Required permissions not met in {}: {}. Missing or insufficient access.",
            context, perms
        ))
    }

    /// Create a configuration error with environment details
    pub fn config_error(key: &str, value: Option<&str>, message: &str) -> Self {
        let env_info = if let Some(v) = value {
            format!("({}={})", key, v)
        } else {
            format!("{} (not set)", key)
        };
        BotError::Configuration(format!("{} {}", message, env_info))
    }

    /// Create an external API error with retry information
    pub fn api_error(api: &str, message: &str, retry_after: Option<f32>) -> Self {
        let error = if let Some(retry) = retry_after {
            BotError::ExternalApi {
                api: api.to_string(),
                message: format!("{} (retry after {:.1}s)", message, retry),
            }
        } else {
            BotError::ExternalApi {
                api: api.to_string(),
                message: message.to_string(),
            }
        };
        error
    }

    /// Check if the error requires user action
    pub fn requires_user_action(&self) -> bool {
        matches!(
            self,
            BotError::PermissionError(_)
                | BotError::RateLimitExceeded { .. }
                | BotError::CommandError { .. }
        )
    }

    /// Stable type key used to aggregate error statistics without conflating
    /// different messages of the same variant.
    pub fn kind(&self) -> &'static str {
        match self {
            BotError::Database(_) => "database",
            BotError::TtsService { .. } => "tts",
            BotError::VoiceConnection(_) => "voice_connection",
            BotError::PermissionError(_) => "permission",
            BotError::Configuration(_) => "configuration",
            BotError::ExternalApi { .. } => "external_api",
            BotError::FileError(_) => "file",
            BotError::CommandError { .. } => "command",
            BotError::RateLimitExceeded { .. } => "rate_limit",
            BotError::UnexpectedError { .. } => "unexpected",
        }
    }

    /// Get error context for logging and monitoring
    pub fn get_context(&self) -> String {
        match self {
            BotError::Database(msg) => format!("DB: {}", msg),
            BotError::TtsService {
                message,
                voice,
                fallback,
            } => {
                format!(
                    "TTS [{}{}]: {}",
                    voice,
                    if *fallback { " (fallback)" } else { "" },
                    message
                )
            }
            BotError::VoiceConnection(msg) => format!("VOICE: {}", msg),
            BotError::PermissionError(msg) => format!("PERMISSIONS: {}", msg),
            BotError::Configuration(msg) => format!("CONFIG: {}", msg),
            BotError::ExternalApi { api, message } => format!("{api}: {}", message),
            BotError::FileError(msg) => format!("FILE: {}", msg),
            BotError::CommandError { context, message } => format!("[{}] {}", context, message),
            BotError::RateLimitExceeded {
                user_id,
                retry_after,
            } => {
                format!(
                    "RATE_LIMIT(user_{}): {:.1}s remaining",
                    user_id, *retry_after
                )
            }
            BotError::UnexpectedError { context, message } => format!("[{}] {}", context, message),
        }
    }

    /// Determine error severity level
    pub fn severity(&self) -> ErrorSeverity {
        match self {
            BotError::Database(_) | BotError::TtsService { .. } | BotError::ExternalApi { .. } => {
                ErrorSeverity::High
            }
            BotError::VoiceConnection(_)
            | BotError::PermissionError(_)
            | BotError::Configuration(_)
            | BotError::FileError(_) => ErrorSeverity::Medium,
            BotError::CommandError { .. }
            | BotError::RateLimitExceeded { .. }
            | BotError::UnexpectedError { .. } => ErrorSeverity::Info,
        }
    }

    /// Generate user-friendly error message with context
    pub fn to_user_message(&self) -> String {
        let base_msg = self.to_string();
        match self.severity() {
            ErrorSeverity::Critical | ErrorSeverity::High => format!("⚠️ {}", base_msg),
            ErrorSeverity::Medium => format!("📋 {}", base_msg),
            ErrorSeverity::Low | ErrorSeverity::Info => format!("ℹ️ {}", base_msg),
        }
    }
}

/// Error severity levels for prioritization and monitoring
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSeverity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl fmt::Display for ErrorSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = match self {
            ErrorSeverity::Critical => "CRITICAL",
            ErrorSeverity::High => "HIGH",
            ErrorSeverity::Medium => "MEDIUM",
            ErrorSeverity::Low => "LOW",
            ErrorSeverity::Info => "INFO",
        };
        write!(f, "{}", level)
    }
}

/// Error tracking and statistics collection
pub struct ErrorTracker {
    total_errors: std::sync::atomic::AtomicU64,
    errors_by_type: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    recent_errors: std::sync::Mutex<Vec<(std::time::SystemTime, BotError)>>,
}

impl ErrorTracker {
    pub fn new() -> Self {
        Self {
            total_errors: std::sync::atomic::AtomicU64::new(0),
            errors_by_type: std::sync::Mutex::new(std::collections::HashMap::new()),
            recent_errors: std::sync::Mutex::new(Vec::with_capacity(100)),
        }
    }

    /// Record an error occurrence
    pub fn record_error(&self, error: &BotError) {
        let timestamp = std::time::SystemTime::now();

        // Update total error count
        self.total_errors
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // Track errors by stable variant type (not by formatted message)
        let mut errors_by_type = self.errors_by_type.lock().unwrap();
        *errors_by_type.entry(error.kind().to_string()).or_insert(0) += 1;

        // Store recent error for monitoring
        let mut recent_errors = self.recent_errors.lock().unwrap();
        if recent_errors.len() >= 100 {
            recent_errors.remove(0);
        }
        recent_errors.push((timestamp, error.clone()));
    }

    /// Record a generic incident (a framework/command error that isn't a
    /// typed BotError). Only the running total is tracked — there is no
    /// type breakdown or recent-error entry for these.
    pub fn record_incident(&self) {
        self.total_errors
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Total number of recorded errors/incidents.
    pub fn total_count(&self) -> u64 {
        self.total_errors.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Get current error statistics
    pub fn get_statistics(&self) -> serde_json::Value {
        let total = self.total_errors.load(std::sync::atomic::Ordering::SeqCst);

        let errors_by_type = self.errors_by_type.lock().unwrap();
        let recent_count = self.recent_errors.lock().unwrap().len() as u64;

        serde_json::json!({
            "total_errors": total,
            "errors_by_type": *errors_by_type,
            "recent_error_count": recent_count,
            "last_updated": chrono::Utc::now().to_rfc3339()
        })
    }

    /// Get recent errors with optional time filter
    pub fn get_recent_errors(&self, hours: u64) -> Vec<(std::time::SystemTime, BotError)> {
        let now = std::time::SystemTime::now();
        let cutoff = now - std::time::Duration::from_secs(hours * 3600);

        self.recent_errors
            .lock()
            .unwrap()
            .iter()
            .filter(|(timestamp, _)| *timestamp >= cutoff)
            .cloned()
            .collect()
    }

    /// Short human-readable summary of errors grouped by type.
    pub fn breakdown_summary(&self) -> String {
        let errors_by_type = self.errors_by_type.lock().unwrap();
        if errors_by_type.is_empty() {
            return String::new();
        }
        let mut entries: Vec<(&String, &u64)> = errors_by_type.iter().collect();
        entries.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        entries
            .into_iter()
            .map(|(kind, count)| format!("{}: {}", kind, count))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Default for ErrorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ErrorTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let total = self.total_errors.load(std::sync::atomic::Ordering::SeqCst);
        f.debug_struct("ErrorTracker")
            .field("total_errors", &total)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_errors_by_variant_and_window() {
        let tracker = ErrorTracker::new();
        tracker.record_error(&BotError::Database("a".to_string()));
        tracker.record_error(&BotError::Database("b".to_string()));
        tracker.record_error(&BotError::TtsService {
            message: "x".to_string(),
            voice: "Google".to_string(),
            fallback: false,
        });
        assert_eq!(tracker.total_count(), 3);
        let stats = tracker.get_statistics();
        assert_eq!(stats["errors_by_type"]["database"], 2);
        assert_eq!(stats["errors_by_type"]["tts"], 1);
        assert_eq!(tracker.get_recent_errors(1).len(), 3);
        let summary = tracker.breakdown_summary();
        assert!(summary.contains("database: 2"));
    }
}
