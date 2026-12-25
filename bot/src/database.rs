use sqlx::SqlitePool;

pub async fn init_db(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    log::debug!("init_db: creating tables if not exists");

    // Create sentences table with additional metadata columns.
    // If the table already exists from the old Python bot (which only had
    // id + sentence), CREATE TABLE IF NOT EXISTS is a no-op and we rely on
    // the ALTER TABLE migration below to add the missing columns.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS sentences (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            sentence TEXT NOT NULL UNIQUE,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            usage_count INTEGER DEFAULT 0,
            last_used_at TIMESTAMP
        )",
    )
    .execute(pool)
    .await?;

    // Per-guild bot access allowlist managed by /allow and /deny.
    // Access is denied by default; users need either a direct user grant or
    // a grant on one of their roles (or to be a server admin/owner).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS discord_bot_access (
            guild_id TEXT NOT NULL,
            target_id TEXT NOT NULL,
            target_type TEXT NOT NULL,
            added_by TEXT NOT NULL,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (guild_id, target_id)
        )",
    )
    .execute(pool)
    .await?;

    // Add optional expiry metadata to the allowlist (legacy tables lack it).
    let access_columns: Vec<(String, String)> =
        sqlx::query_as("SELECT name, type FROM pragma_table_info('discord_bot_access')")
            .fetch_all(pool)
            .await?;
    let has_expires_at = access_columns
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("expires_at"));
    if !has_expires_at {
        log::info!("init_db: adding expires_at column to discord_bot_access");
        sqlx::query("ALTER TABLE discord_bot_access ADD COLUMN expires_at INTEGER")
            .execute(pool)
            .await?;
    }
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_discord_bot_access_expires
         ON discord_bot_access(expires_at)",
    )
    .execute(pool)
    .await?;

    // Per-guild settings (playback volume plus optional feature overrides).
    // Persisted so a restart keeps the volume chosen with /volume or /settings.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS guild_settings (
            guild_id TEXT PRIMARY KEY,
            volume REAL NOT NULL DEFAULT 1.0,
            updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .execute(pool)
    .await?;

    // Feature overrides added later; NULL means "follow the env/default".
    let guild_settings_columns: Vec<(String, String)> =
        sqlx::query_as("SELECT name, type FROM pragma_table_info('guild_settings')")
            .fetch_all(pool)
            .await?;
    let has_guild_column = |column: &str| {
        guild_settings_columns
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(column))
    };
    for (column, ddl) in [
        (
            "auto_join",
            "ALTER TABLE guild_settings ADD COLUMN auto_join INTEGER",
        ),
        (
            "auto_join_welcome",
            "ALTER TABLE guild_settings ADD COLUMN auto_join_welcome INTEGER",
        ),
        (
            "auto_join_goodbye",
            "ALTER TABLE guild_settings ADD COLUMN auto_join_goodbye INTEGER",
        ),
        (
            "auto_join_here_i_am",
            "ALTER TABLE guild_settings ADD COLUMN auto_join_here_i_am INTEGER",
        ),
        (
            "temp_voice_lobby",
            "ALTER TABLE guild_settings ADD COLUMN temp_voice_lobby TEXT",
        ),
        (
            "language",
            "ALTER TABLE guild_settings ADD COLUMN language TEXT",
        ),
        (
            "tts_cooldown_secs",
            "ALTER TABLE guild_settings ADD COLUMN tts_cooldown_secs INTEGER",
        ),
        (
            "llm_cooldown_secs",
            "ALTER TABLE guild_settings ADD COLUMN llm_cooldown_secs INTEGER",
        ),
        (
            "auto_join_idle_secs",
            "ALTER TABLE guild_settings ADD COLUMN auto_join_idle_secs INTEGER",
        ),
        (
            "manual_leave_cooldown_secs",
            "ALTER TABLE guild_settings ADD COLUMN manual_leave_cooldown_secs INTEGER",
        ),
        (
            "eavesdrop_min_secs",
            "ALTER TABLE guild_settings ADD COLUMN eavesdrop_min_secs INTEGER",
        ),
        (
            "eavesdrop_max_secs",
            "ALTER TABLE guild_settings ADD COLUMN eavesdrop_max_secs INTEGER",
        ),
    ] {
        if !has_guild_column(column) {
            log::info!("init_db: adding {} column to guild_settings", column);
            sqlx::query(ddl).execute(pool).await?;
        }
    }

    // Persistent /ask conversation history per guild (survives restarts).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS conversation_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            guild_id TEXT NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_conversation_history_guild
         ON conversation_history(guild_id, id)",
    )
    .execute(pool)
    .await?;

    // Per-guild eavesdrop toggle (default comes from VOICE_EAVESDROP_ENABLED
    // when no row exists) and per-guild excluded voice channels.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS guild_eavesdrop_settings (
            guild_id TEXT PRIMARY KEY,
            enabled INTEGER NOT NULL DEFAULT 0,
            updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS eavesdrop_excluded_channels (
            guild_id TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (guild_id, channel_id)
        )",
    )
    .execute(pool)
    .await?;

    // Temporary join-to-create voice rooms, persisted so a restart can
    // recognize occupied rooms and clean up abandoned ones.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS temp_voice_channels (
            channel_id TEXT PRIMARY KEY,
            guild_id TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .execute(pool)
    .await?;

    // Persistent polls and per-user votes (/poll).
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS polls (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            guild_id TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            message_id TEXT NOT NULL,
            author_id TEXT NOT NULL,
            question TEXT NOT NULL,
            options_json TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            ended INTEGER NOT NULL DEFAULT 0
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_polls_expiry ON polls(ended, expires_at)")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS poll_votes (
            poll_id INTEGER NOT NULL,
            user_id TEXT NOT NULL,
            option_index INTEGER NOT NULL,
            updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (poll_id, user_id)
        )",
    )
    .execute(pool)
    .await?;

    // Persistent reminders (/remind) delivered by a background scheduler.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS reminders (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            guild_id TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            text TEXT NOT NULL,
            remind_at INTEGER NOT NULL,
            private INTEGER NOT NULL DEFAULT 0,
            delivered INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_reminders_due ON reminders(delivered, remind_at)")
        .execute(pool)
        .await?;

    // Optional voice delivery for reminders (NULL = text only).
    let reminder_columns: Vec<(String, String)> =
        sqlx::query_as("SELECT name, type FROM pragma_table_info('reminders')")
            .fetch_all(pool)
            .await?;
    let has_reminder_column = |column: &str| {
        reminder_columns
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(column))
    };
    if !has_reminder_column("voice") {
        sqlx::query("ALTER TABLE reminders ADD COLUMN voice TEXT")
            .execute(pool)
            .await?;
    }
    if !has_reminder_column("effect") {
        sqlx::query("ALTER TABLE reminders ADD COLUMN effect TEXT")
            .execute(pool)
            .await?;
    }

    // Local soundboard uploads (per guild), favorites and per-user last effect.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS soundboard_uploads (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            guild_id TEXT NOT NULL,
            name TEXT NOT NULL,
            file_path TEXT NOT NULL,
            uploaded_by TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            play_count INTEGER NOT NULL DEFAULT 0,
            UNIQUE(guild_id, name)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_soundboard_uploads_guild
         ON soundboard_uploads(guild_id, name)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS soundboard_favorites (
            guild_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            sound_key TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (guild_id, user_id, sound_key)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS soundboard_last_effect (
            guild_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            effect TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (guild_id, user_id)
        )",
    )
    .execute(pool)
    .await?;

    // Scheduled channel messages (one-shot, daily or weekly) persisted across
    // restarts and delivered by the scheduler loop.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS scheduled_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            guild_id TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            author_id TEXT NOT NULL,
            content TEXT NOT NULL,
            next_run_at INTEGER NOT NULL,
            recurrence TEXT NOT NULL DEFAULT 'none',
            timezone_offset_minutes INTEGER NOT NULL DEFAULT 60,
            active INTEGER NOT NULL DEFAULT 1,
            created_at INTEGER NOT NULL,
            last_run_at INTEGER
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_scheduled_messages_due
         ON scheduled_messages(active, next_run_at)",
    )
    .execute(pool)
    .await?;

    // Last text channel each user was active in, so context-menu pickers can
    // be shown in a channel the user is actually looking at instead of a
    // voice channel's hidden text chat. Persisted to survive restarts.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS user_active_channels (
            guild_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (guild_id, user_id)
        )",
    )
    .execute(pool)
    .await?;

    // Migrate legacy Python bot tables that only had id + sentence columns.
    // SQLite doesn't support ADD COLUMN IF NOT EXISTS, so we check
    // PRAGMA table_info and add columns conditionally.
    let columns: Vec<(String, String)> =
        sqlx::query_as("SELECT name, type FROM pragma_table_info('sentences')")
            .fetch_all(pool)
            .await?;

    let existing: std::collections::HashSet<String> =
        columns.iter().map(|(n, _)| n.to_lowercase()).collect();

    if !existing.contains("created_at") {
        log::info!("init_db: migrating legacy table — adding created_at column");
        // SQLite does not allow non-constant defaults like CURRENT_TIMESTAMP
        // in ALTER TABLE ADD COLUMN. Add the column without a default, then
        // backfill existing rows so they have a valid timestamp.
        sqlx::query("ALTER TABLE sentences ADD COLUMN created_at TIMESTAMP")
            .execute(pool)
            .await?;
        sqlx::query("UPDATE sentences SET created_at = CURRENT_TIMESTAMP WHERE created_at IS NULL")
            .execute(pool)
            .await?;
    }
    if !existing.contains("usage_count") {
        log::info!("init_db: migrating legacy table — adding usage_count column");
        sqlx::query("ALTER TABLE sentences ADD COLUMN usage_count INTEGER DEFAULT 0")
            .execute(pool)
            .await?;
    }
    if !existing.contains("last_used_at") {
        log::info!("init_db: migrating legacy table — adding last_used_at column");
        sqlx::query("ALTER TABLE sentences ADD COLUMN last_used_at TIMESTAMP")
            .execute(pool)
            .await?;
    }

    // If a previous run of this migration was interrupted (e.g. the process
    // was killed between "RENAME TO sentences_old" and "DROP TABLE
    // sentences_old"), a leftover sentences_old table can remain with rows
    // stranded in it. Recover by merging any such rows back into sentences
    // (INSERT OR IGNORE dedupes against rows already present) and dropping
    // the leftover table. This also makes the migration below safe to run
    // again without tripping "table sentences_old already exists".
    let old_exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sentences_old'",
    )
    .fetch_one(pool)
    .await?;
    if old_exists > 0 {
        log::info!(
            "init_db: found leftover sentences_old from an interrupted migration — recovering"
        );
        sqlx::query(
            "INSERT OR IGNORE INTO sentences (id, sentence, created_at, usage_count, last_used_at)
             SELECT id, sentence, created_at, usage_count, last_used_at FROM sentences_old",
        )
        .execute(pool)
        .await?;
        sqlx::query("DROP TABLE sentences_old")
            .execute(pool)
            .await?;
        log::info!("init_db: recovered leftover sentences_old and dropped it");
    }

    // The legacy Python DB has an index on sentence but no UNIQUE constraint.
    // Our insert_sentence uses ON CONFLICT(sentence), which requires a UNIQUE
    // constraint or PRIMARY KEY on that column. SQLite doesn't support
    // ALTER TABLE ADD CONSTRAINT, so we must recreate the table.
    //
    // Steps:
    //   1. Check if a UNIQUE constraint exists on the sentence column.
    //   2. If not, dedupe existing rows (keep lowest id per sentence).
    //   3. Rename the old table, create a new one with the UNIQUE constraint,
    //      copy data over, and drop the old table.
    let has_unique_on_sentence: bool = {
        // Detect a UNIQUE constraint on the table via PRAGMA index_list.
        // A UNIQUE column/table constraint produces an auto-index with
        // origin='u' and "unique"=1 (e.g. sqlite_autoindex_sentences_1).
        // Parsing the CREATE TABLE sql text is fragile (e.g. the modern
        // schema "sentence TEXT NOT NULL UNIQUE" does not contain the exact
        // substring "sentence unique"), so we rely on the index metadata
        // instead. The legacy Python bot's schema has no such auto-index
        // (only a plain, non-unique index on sentence).
        let unique_auto_index: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_index_list('sentences')
             WHERE \"unique\" = 1 AND origin = 'u'",
        )
        .fetch_one(pool)
        .await?;
        unique_auto_index > 0
    };

    if !has_unique_on_sentence {
        log::info!("init_db: migrating legacy table — adding UNIQUE constraint on sentence column");

        // Step 1: Remove duplicate sentences, keeping the one with the lowest id
        let result = sqlx::query(
            "DELETE FROM sentences WHERE id NOT IN (
                SELECT MIN(id) FROM sentences GROUP BY sentence
            )",
        )
        .execute(pool)
        .await?;
        let dupes_deleted: i64 = result.rows_affected() as i64;
        log::info!("init_db: removed {} duplicate sentences", dupes_deleted);

        // Step 2: Recreate the table with the UNIQUE constraint.
        // Rename old table, create new one, copy data, drop old.
        sqlx::query("ALTER TABLE sentences RENAME TO sentences_old")
            .execute(pool)
            .await?;

        sqlx::query(
            "CREATE TABLE sentences (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                sentence TEXT NOT NULL UNIQUE,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                usage_count INTEGER DEFAULT 0,
                last_used_at TIMESTAMP
            )",
        )
        .execute(pool)
        .await?;

        sqlx::query(
            "INSERT INTO sentences (id, sentence, created_at, usage_count, last_used_at)
             SELECT id, sentence, created_at, usage_count, last_used_at
             FROM sentences_old",
        )
        .execute(pool)
        .await?;

        sqlx::query("DROP TABLE sentences_old")
            .execute(pool)
            .await?;

        log::info!("init_db: UNIQUE constraint on sentence column added successfully");
    }

    // Always deduplicate on startup, regardless of whether the UNIQUE
    // constraint migration above ran. This catches duplicates that may have
    // been introduced by external tools, manual edits, or edge cases in the
    // migration logic. Keeps the row with the lowest id (oldest entry) and
    // removes all others with the same sentence text.
    let dupe_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sentences WHERE id NOT IN (
            SELECT MIN(id) FROM sentences GROUP BY sentence
        )",
    )
    .fetch_one(pool)
    .await?;

    if dupe_count > 0 {
        log::info!(
            "init_db: found {} duplicate sentences, removing them",
            dupe_count
        );
        let result = sqlx::query(
            "DELETE FROM sentences WHERE id NOT IN (
                SELECT MIN(id) FROM sentences GROUP BY sentence
            )",
        )
        .execute(pool)
        .await?;
        log::info!(
            "init_db: removed {} duplicate sentences",
            result.rows_affected()
        );
    } else {
        log::debug!("init_db: no duplicate sentences found");
    }

    // Create index for better query performance
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_sentence ON sentences(sentence)")
        .execute(pool)
        .await?;

    log::debug!("init_db: database schema initialized successfully");
    Ok(())
}

pub async fn insert_sentence(pool: &SqlitePool, sentence: &str) -> Result<(), sqlx::Error> {
    log::debug!("insert_sentence: inserting '{}'", sentence);

    // Insert or update sentence with usage counter increment
    let result = sqlx::query(
        "INSERT INTO sentences (sentence, created_at, usage_count)
         VALUES (?, CURRENT_TIMESTAMP, 1)
         ON CONFLICT(sentence) DO UPDATE SET
            usage_count = usage_count + 1,
            last_used_at = CURRENT_TIMESTAMP",
    )
    .bind(sentence)
    .execute(pool)
    .await?;

    let rows_affected = result.rows_affected();
    log::debug!(
        "insert_sentence: {} rows affected for sentence",
        rows_affected
    );
    Ok(())
}

/// Pick one random sentence directly in SQL (bounded query — never loads the
/// whole table into memory).
pub async fn select_random_sentence(pool: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>("SELECT sentence FROM sentences ORDER BY RANDOM() LIMIT 1")
        .fetch_optional(pool)
        .await
}

/// Pick one random sentence containing `text` (case-insensitive, escaped LIKE).
pub async fn select_random_like_sentence(
    pool: &SqlitePool,
    text: &str,
) -> Result<Option<String>, sqlx::Error> {
    let escaped = escape_like(text);
    let pattern = format!("%{}%", escaped);
    sqlx::query_scalar::<_, String>(
        "SELECT sentence FROM sentences
         WHERE sentence LIKE ? ESCAPE '\\' COLLATE NOCASE
         ORDER BY RANDOM() LIMIT 1",
    )
    .bind(&pattern)
    .fetch_optional(pool)
    .await
}

fn escape_like(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' || c == '%' || c == '_' {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Fetch sentences ordered by least-used first, for the background generator.
/// This deterministic ordering ensures the generator processes the least-cached
/// sentences first and eventually covers all entries.
pub async fn select_sentences_for_generation(
    pool: &SqlitePool,
) -> Result<Vec<String>, sqlx::Error> {
    log::debug!("select_sentences_for_generation: fetching sentences ordered by usage_count ASC");
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT sentence FROM sentences
         ORDER BY usage_count ASC, created_at ASC",
    )
    .fetch_all(pool)
    .await?;

    log::debug!(
        "select_sentences_for_generation: retrieved {} sentences",
        rows.len()
    );
    Ok(rows)
}

pub async fn populate_db_if_empty(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sentences")
        .fetch_one(pool)
        .await?;

    log::debug!("populate_db_if_empty: current sentence count = {}", count);

    if count == 0 {
        // Database is empty, populate from file
        populate_from_file(pool).await?;
    } else {
        // Check if there are new entries in the file that need to be added
        log::info!(
            "Database already has {} sentences. Checking for updates...",
            count
        );
        update_existing_database(pool).await?;
    }

    Ok(())
}

/// Populate database from config/sentences.txt file
async fn populate_from_file(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    if !tokio::fs::try_exists("config/sentences.txt")
        .await
        .unwrap_or(false)
    {
        log::warn!("populate_db_if_empty: no sentences.txt file found for population");
        return Ok(());
    }

    log::info!("Populating database from config/sentences.txt...");
    let contents = tokio::fs::read_to_string("config/sentences.txt")
        .await
        .unwrap_or_default();

    if contents.is_empty() {
        log::warn!("populate_db_if_empty: sentences.txt file is empty");
        return Ok(());
    }

    let mut inserted_count = 0;
    for line in contents.lines() {
        let sentence = line.trim();
        if !sentence.is_empty() {
            insert_sentence(pool, sentence).await?;
            inserted_count += 1;
        }
    }

    log::info!(
        "Database populated successfully: {} sentences added",
        inserted_count
    );
    Ok(())
}

/// Update existing database with new or modified sentences from file
async fn update_existing_database(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let contents = tokio::fs::read_to_string("config/sentences.txt")
        .await
        .unwrap_or_default();

    if contents.is_empty() {
        log::debug!("update_existing_database: no sentences file content available");
        return Ok(());
    }

    // Get current database sentences for comparison, deterministically sorted.
    // No randomization needed here — we just need a stable set to diff against.
    let existing_sentences: Vec<String> =
        sqlx::query_scalar("SELECT sentence FROM sentences ORDER BY sentence")
            .fetch_all(pool)
            .await?;
    let existing_set: std::collections::HashSet<String> =
        existing_sentences.iter().cloned().collect();

    log::info!(
        "update_existing_database: {} sentences in database",
        existing_sentences.len()
    );

    // Insert any new sentences from file
    let mut updated_count = 0;
    for line in contents.lines() {
        let sentence = line.trim().to_string();
        if !sentence.is_empty() && !existing_set.contains(&sentence) {
            insert_sentence(pool, &sentence).await?;
            updated_count += 1;
        }
    }

    log::info!(
        "update_existing_database: {} new sentences added",
        updated_count
    );

    // Log database statistics
    let stats = get_db_statistics(pool).await?;
    log::info!("Database statistics: {}", stats);

    Ok(())
}

/// Add a user or role to the per-guild bot access allowlist without expiry.
/// Returns true if a new grant was inserted, false if it already existed.
#[cfg(test)]
pub async fn allow_bot_target(
    pool: &SqlitePool,
    guild_id: u64,
    target_id: u64,
    target_type: &str,
    added_by: u64,
) -> Result<bool, sqlx::Error> {
    allow_bot_target_with_expiry(pool, guild_id, target_id, target_type, added_by, None).await
}

/// Add or update a per-guild access grant, optionally expiring at the given
/// unix timestamp (seconds). Returns true when a new/updated grant was stored.
pub async fn allow_bot_target_with_expiry(
    pool: &SqlitePool,
    guild_id: u64,
    target_id: u64,
    target_type: &str,
    added_by: u64,
    expires_at: Option<i64>,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO discord_bot_access (guild_id, target_id, target_type, added_by, expires_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(guild_id, target_id) DO UPDATE SET
            target_type = excluded.target_type,
            added_by = excluded.added_by,
            expires_at = excluded.expires_at
         WHERE discord_bot_access.target_type != excluded.target_type
            OR discord_bot_access.expires_at IS NOT excluded.expires_at",
    )
    .bind(guild_id.to_string())
    .bind(target_id.to_string())
    .bind(target_type)
    .bind(added_by.to_string())
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Remove a user or role from the per-guild bot access allowlist.
/// Returns true if a grant was removed, false if none existed.
pub async fn deny_bot_target(
    pool: &SqlitePool,
    guild_id: u64,
    target_id: u64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM discord_bot_access WHERE guild_id = ? AND target_id = ?")
        .bind(guild_id.to_string())
        .bind(target_id.to_string())
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// A detailed allowlist row for `/access-list` and auditing.
#[derive(sqlx::FromRow, Clone, Debug)]
pub struct AccessGrant {
    pub target_type: String,
    pub target_id: String,
    pub added_by: String,
    pub expires_at: Option<i64>,
}

/// Delete expired allowlist grants. Returns the number of removed rows.
pub async fn purge_expired_access(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "DELETE FROM discord_bot_access
         WHERE expires_at IS NOT NULL AND expires_at <= CAST(strftime('%s','now') AS INTEGER)",
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// List active access grants for a guild as `(target_type, target_id)`.
#[cfg(test)]
pub async fn list_bot_access(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT target_type, target_id FROM discord_bot_access
         WHERE guild_id = ? AND (expires_at IS NULL OR expires_at > CAST(strftime('%s','now') AS INTEGER))
         ORDER BY target_type, created_at"
    )
    .bind(guild_id.to_string())
    .fetch_all(pool)
    .await
}

/// List active access grants with metadata for paginated display.
pub async fn list_bot_access_detailed(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<Vec<AccessGrant>, sqlx::Error> {
    sqlx::query_as(
        "SELECT target_type, target_id, added_by, expires_at
         FROM discord_bot_access
         WHERE guild_id = ? AND (expires_at IS NULL OR expires_at > CAST(strftime('%s','now') AS INTEGER))
         ORDER BY target_type, created_at, target_id",
    )
    .bind(guild_id.to_string())
    .fetch_all(pool)
    .await
}

/// Load persisted per-guild playback volumes (guild id -> 0.0..=1.0).
pub async fn load_guild_volumes(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<u64, f32>, sqlx::Error> {
    let rows: Vec<(String, f64)> = sqlx::query_as("SELECT guild_id, volume FROM guild_settings")
        .fetch_all(pool)
        .await?;
    let mut map = std::collections::HashMap::new();
    for (guild_id, volume) in rows {
        if let Ok(id) = guild_id.parse::<u64>() {
            map.insert(id, volume.clamp(0.0, 1.0) as f32);
        }
    }
    Ok(map)
}

/// Persist the playback volume for one guild.
pub async fn set_guild_volume(
    pool: &SqlitePool,
    guild_id: u64,
    volume: f32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO guild_settings (guild_id, volume, updated_at)
         VALUES (?, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(guild_id) DO UPDATE SET
            volume = excluded.volume,
            updated_at = CURRENT_TIMESTAMP",
    )
    .bind(guild_id.to_string())
    .bind(volume.clamp(0.0, 1.0) as f64)
    .execute(pool)
    .await?;
    Ok(())
}

/// Per-guild feature overrides stored in `guild_settings`.
/// `None` means "use the process-wide env/default value".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GuildSettings {
    pub auto_join: Option<bool>,
    pub auto_join_welcome: Option<bool>,
    pub auto_join_goodbye: Option<bool>,
    pub auto_join_here_i_am: Option<bool>,
    pub temp_voice_lobby: Option<u64>,
    pub language: Option<String>,
    pub tts_cooldown_secs: Option<u64>,
    pub llm_cooldown_secs: Option<u64>,
    pub auto_join_idle_secs: Option<u64>,
    pub manual_leave_cooldown_secs: Option<u64>,
    pub eavesdrop_min_secs: Option<u64>,
    pub eavesdrop_max_secs: Option<u64>,
}

#[derive(sqlx::FromRow)]
struct GuildSettingsRow {
    auto_join: Option<i64>,
    auto_join_welcome: Option<i64>,
    auto_join_goodbye: Option<i64>,
    auto_join_here_i_am: Option<i64>,
    temp_voice_lobby: Option<String>,
    language: Option<String>,
    tts_cooldown_secs: Option<i64>,
    llm_cooldown_secs: Option<i64>,
    auto_join_idle_secs: Option<i64>,
    manual_leave_cooldown_secs: Option<i64>,
    eavesdrop_min_secs: Option<i64>,
    eavesdrop_max_secs: Option<i64>,
}

fn opt_bool_to_int(value: Option<bool>) -> Option<i64> {
    value.map(|v| if v { 1 } else { 0 })
}

fn opt_u64_to_text(value: Option<u64>) -> Option<String> {
    value.map(|v| v.to_string())
}

/// Load the per-guild settings row, returning defaults when none exists yet.
pub async fn load_guild_settings(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<GuildSettings, sqlx::Error> {
    let row: Option<GuildSettingsRow> = sqlx::query_as(
        "SELECT auto_join, auto_join_welcome, auto_join_goodbye,
                auto_join_here_i_am, temp_voice_lobby, language,
                tts_cooldown_secs, llm_cooldown_secs,
                auto_join_idle_secs, manual_leave_cooldown_secs,
                eavesdrop_min_secs, eavesdrop_max_secs
         FROM guild_settings WHERE guild_id = ?",
    )
    .bind(guild_id.to_string())
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(GuildSettings::default());
    };
    Ok(GuildSettings {
        auto_join: row.auto_join.map(|v| v != 0),
        auto_join_welcome: row.auto_join_welcome.map(|v| v != 0),
        auto_join_goodbye: row.auto_join_goodbye.map(|v| v != 0),
        auto_join_here_i_am: row.auto_join_here_i_am.map(|v| v != 0),
        temp_voice_lobby: row
            .temp_voice_lobby
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v != 0),
        language: row.language.filter(|v| !v.trim().is_empty()),
        tts_cooldown_secs: row
            .tts_cooldown_secs
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v > 0),
        llm_cooldown_secs: row
            .llm_cooldown_secs
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v > 0),
        auto_join_idle_secs: row
            .auto_join_idle_secs
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v > 0),
        manual_leave_cooldown_secs: row
            .manual_leave_cooldown_secs
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v > 0),
        eavesdrop_min_secs: row
            .eavesdrop_min_secs
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v > 0),
        eavesdrop_max_secs: row
            .eavesdrop_max_secs
            .and_then(|v| u64::try_from(v).ok())
            .filter(|v| *v > 0),
    })
}

/// Persist the per-guild feature overrides without touching the volume.
pub async fn save_guild_settings(
    pool: &SqlitePool,
    guild_id: u64,
    settings: &GuildSettings,
) -> Result<(), sqlx::Error> {
    let language = settings
        .language
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.to_lowercase());
    sqlx::query(
        "INSERT INTO guild_settings
            (guild_id, auto_join, auto_join_welcome, auto_join_goodbye,
             auto_join_here_i_am, temp_voice_lobby, language,
             tts_cooldown_secs, llm_cooldown_secs,
             auto_join_idle_secs, manual_leave_cooldown_secs,
             eavesdrop_min_secs, eavesdrop_max_secs, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(guild_id) DO UPDATE SET
            auto_join = excluded.auto_join,
            auto_join_welcome = excluded.auto_join_welcome,
            auto_join_goodbye = excluded.auto_join_goodbye,
            auto_join_here_i_am = excluded.auto_join_here_i_am,
            temp_voice_lobby = excluded.temp_voice_lobby,
            language = excluded.language,
            tts_cooldown_secs = excluded.tts_cooldown_secs,
            llm_cooldown_secs = excluded.llm_cooldown_secs,
            auto_join_idle_secs = excluded.auto_join_idle_secs,
            manual_leave_cooldown_secs = excluded.manual_leave_cooldown_secs,
            eavesdrop_min_secs = excluded.eavesdrop_min_secs,
            eavesdrop_max_secs = excluded.eavesdrop_max_secs,
            updated_at = CURRENT_TIMESTAMP",
    )
    .bind(guild_id.to_string())
    .bind(opt_bool_to_int(settings.auto_join))
    .bind(opt_bool_to_int(settings.auto_join_welcome))
    .bind(opt_bool_to_int(settings.auto_join_goodbye))
    .bind(opt_bool_to_int(settings.auto_join_here_i_am))
    .bind(opt_u64_to_text(settings.temp_voice_lobby))
    .bind(language)
    .bind(settings.tts_cooldown_secs.map(|v| v as i64))
    .bind(settings.llm_cooldown_secs.map(|v| v as i64))
    .bind(settings.auto_join_idle_secs.map(|v| v as i64))
    .bind(settings.manual_leave_cooldown_secs.map(|v| v as i64))
    .bind(settings.eavesdrop_min_secs.map(|v| v as i64))
    .bind(settings.eavesdrop_max_secs.map(|v| v as i64))
    .execute(pool)
    .await?;
    Ok(())
}

/// Effective language for a guild: the per-guild override when set, otherwise
/// the process-wide `LANG` env variable (default `ita`).
pub async fn guild_language(pool: &SqlitePool, guild_id: u64) -> String {
    match load_guild_settings(pool, guild_id).await {
        Ok(settings) => settings
            .language
            .unwrap_or_else(|| std::env::var("LANG").unwrap_or_else(|_| "ita".to_string())),
        Err(_) => std::env::var("LANG").unwrap_or_else(|_| "ita".to_string()),
    }
}

/// Check whether a user is allowed to use the bot in a guild, through either
/// a direct user grant or one of their role grants.
pub async fn is_bot_user_allowed(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
    role_ids: &[u64],
) -> Result<bool, sqlx::Error> {
    let grants: Vec<(String, String)> = sqlx::query_as(
        "SELECT target_type, target_id FROM discord_bot_access
         WHERE guild_id = ?
           AND (expires_at IS NULL OR expires_at > CAST(strftime('%s','now') AS INTEGER))",
    )
    .bind(guild_id.to_string())
    .fetch_all(pool)
    .await?;

    let user_str = user_id.to_string();
    let guild_str = guild_id.to_string();
    let role_strs: std::collections::HashSet<String> =
        role_ids.iter().map(|id| id.to_string()).collect();

    for (target_type, target_id) in grants {
        match target_type.as_str() {
            "user" if target_id == user_str => return Ok(true),
            // @everyone is represented by the guild's own role id.
            "role" | "everyone" if target_id == guild_str => return Ok(true),
            "role" if role_strs.contains(&target_id) => return Ok(true),
            _ => {}
        }
    }
    Ok(false)
}

/// Load the most recent conversation messages for a guild, oldest first.
pub async fn load_conversation_history(
    pool: &SqlitePool,
    guild_id: u64,
    limit: i64,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let limit = limit.max(1);
    let mut rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT role, content FROM conversation_history
         WHERE guild_id = ?
         ORDER BY id DESC
         LIMIT ?",
    )
    .bind(guild_id.to_string())
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.reverse();
    Ok(rows)
}

/// Append user/assistant messages and trim the guild history to the newest
/// `max_messages` rows.
pub async fn append_conversation_messages(
    pool: &SqlitePool,
    guild_id: u64,
    messages: &[(&str, &str)],
    max_messages: i64,
) -> Result<(), sqlx::Error> {
    let guild = guild_id.to_string();
    for (role, content) in messages {
        sqlx::query("INSERT INTO conversation_history (guild_id, role, content) VALUES (?, ?, ?)")
            .bind(&guild)
            .bind(*role)
            .bind(*content)
            .execute(pool)
            .await?;
    }
    sqlx::query(
        "DELETE FROM conversation_history
         WHERE guild_id = ? AND id NOT IN (
             SELECT id FROM conversation_history
             WHERE guild_id = ? ORDER BY id DESC LIMIT ?
         )",
    )
    .bind(&guild)
    .bind(&guild)
    .bind(max_messages.max(1))
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete all conversation history for a guild. Returns the removed row count.
pub async fn clear_conversation_history(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM conversation_history WHERE guild_id = ?")
        .bind(guild_id.to_string())
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Load a guild's explicit eavesdrop toggle, or None when it follows the
/// env-configured default.
pub async fn get_guild_eavesdrop_setting(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<Option<bool>, sqlx::Error> {
    let value: Option<i64> =
        sqlx::query_scalar("SELECT enabled FROM guild_eavesdrop_settings WHERE guild_id = ?")
            .bind(guild_id.to_string())
            .fetch_optional(pool)
            .await?;
    Ok(value.map(|v| v != 0))
}

/// Persist a guild's eavesdrop toggle.
pub async fn set_guild_eavesdrop_setting(
    pool: &SqlitePool,
    guild_id: u64,
    enabled: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO guild_eavesdrop_settings (guild_id, enabled, updated_at)
         VALUES (?, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(guild_id) DO UPDATE SET
            enabled = excluded.enabled,
            updated_at = CURRENT_TIMESTAMP",
    )
    .bind(guild_id.to_string())
    .bind(enabled as i64)
    .execute(pool)
    .await?;
    Ok(())
}

/// Exclude a voice channel from eavesdrop in a guild. Returns true if newly inserted.
pub async fn add_eavesdrop_excluded_channel(
    pool: &SqlitePool,
    guild_id: u64,
    channel_id: u64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT OR IGNORE INTO eavesdrop_excluded_channels (guild_id, channel_id)
         VALUES (?, ?)",
    )
    .bind(guild_id.to_string())
    .bind(channel_id.to_string())
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Remove a channel from a guild's eavesdrop exclusion list. Returns true if removed.
pub async fn remove_eavesdrop_excluded_channel(
    pool: &SqlitePool,
    guild_id: u64,
    channel_id: u64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "DELETE FROM eavesdrop_excluded_channels WHERE guild_id = ? AND channel_id = ?",
    )
    .bind(guild_id.to_string())
    .bind(channel_id.to_string())
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// List voice channel ids excluded from eavesdrop for a guild.
pub async fn list_eavesdrop_excluded_channels(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<Vec<u64>, sqlx::Error> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT channel_id FROM eavesdrop_excluded_channels
         WHERE guild_id = ? ORDER BY created_at, channel_id",
    )
    .bind(guild_id.to_string())
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().filter_map(|s| s.parse().ok()).collect())
}

/// Persist a temporary voice room created for a user.
pub async fn save_temp_voice_channel(
    pool: &SqlitePool,
    channel_id: u64,
    guild_id: u64,
    owner_id: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO temp_voice_channels (channel_id, guild_id, owner_id)
         VALUES (?, ?, ?)
         ON CONFLICT(channel_id) DO UPDATE SET
            guild_id = excluded.guild_id,
            owner_id = excluded.owner_id",
    )
    .bind(channel_id.to_string())
    .bind(guild_id.to_string())
    .bind(owner_id.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove a temporary voice room row.
pub async fn delete_temp_voice_channel(
    pool: &SqlitePool,
    channel_id: u64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM temp_voice_channels WHERE channel_id = ?")
        .bind(channel_id.to_string())
        .execute(pool)
        .await?;
    Ok(())
}

/// Load all persisted temporary voice rooms as `(channel_id, guild_id, owner_id)`.
pub async fn load_temp_voice_channels(
    pool: &SqlitePool,
) -> Result<Vec<(u64, u64, u64)>, sqlx::Error> {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT channel_id, guild_id, owner_id FROM temp_voice_channels")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(c, g, o)| Some((c.parse().ok()?, g.parse().ok()?, o.parse().ok()?)))
        .collect())
}

/// A persisted poll row.
#[derive(sqlx::FromRow, Clone, Debug)]
pub struct PollRecord {
    pub id: i64,
    pub guild_id: String,
    pub channel_id: String,
    pub message_id: String,
    pub question: String,
    pub options_json: String,
    pub expires_at: i64,
    pub ended: bool,
}

/// Inputs needed to persist a new poll.
pub struct NewPoll<'a> {
    pub guild_id: u64,
    pub channel_id: u64,
    pub message_id: u64,
    pub author_id: u64,
    pub question: &'a str,
    pub options: &'a [String],
    pub created_at: i64,
    pub expires_at: i64,
}

/// Insert a new poll and return its generated id.
pub async fn create_poll(pool: &SqlitePool, poll: NewPoll<'_>) -> Result<i64, sqlx::Error> {
    let options_json = serde_json::to_string(poll.options)
        .map_err(|e| sqlx::Error::Protocol(format!("poll options serialization failed: {e}")))?;
    let result = sqlx::query(
        "INSERT INTO polls
         (guild_id, channel_id, message_id, author_id, question, options_json, created_at, expires_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(poll.guild_id.to_string())
    .bind(poll.channel_id.to_string())
    .bind(poll.message_id.to_string())
    .bind(poll.author_id.to_string())
    .bind(poll.question)
    .bind(options_json)
    .bind(poll.created_at)
    .bind(poll.expires_at)
    .execute(pool)
    .await?;
    Ok(result.last_insert_rowid())
}

pub async fn get_poll(pool: &SqlitePool, poll_id: i64) -> Result<Option<PollRecord>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, guild_id, channel_id, message_id, question, options_json,
                expires_at, ended
         FROM polls WHERE id = ?",
    )
    .bind(poll_id)
    .fetch_optional(pool)
    .await
}

/// Record or change a user's vote on a poll. Returns true when a vote was
/// stored (either new or changed).
pub async fn cast_poll_vote(
    pool: &SqlitePool,
    poll_id: i64,
    user_id: u64,
    option_index: i64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO poll_votes (poll_id, user_id, option_index)
         VALUES (?, ?, ?)
         ON CONFLICT(poll_id, user_id) DO UPDATE SET
            option_index = excluded.option_index,
            updated_at = CURRENT_TIMESTAMP
         WHERE poll_votes.option_index != excluded.option_index",
    )
    .bind(poll_id)
    .bind(user_id.to_string())
    .bind(option_index)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Vote counts per option index for a poll, sorted by option index.
pub async fn poll_vote_counts(
    pool: &SqlitePool,
    poll_id: i64,
) -> Result<Vec<(i64, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT option_index, COUNT(*) FROM poll_votes
         WHERE poll_id = ? GROUP BY option_index ORDER BY option_index",
    )
    .bind(poll_id)
    .fetch_all(pool)
    .await
}

pub async fn end_poll(pool: &SqlitePool, poll_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE polls SET ended = 1 WHERE id = ?")
        .bind(poll_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Open polls whose deadline has passed.
pub async fn list_expired_open_polls(
    pool: &SqlitePool,
    now: i64,
) -> Result<Vec<PollRecord>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, guild_id, channel_id, message_id, question, options_json,
                expires_at, ended
         FROM polls
         WHERE ended = 0 AND expires_at <= ?
         ORDER BY expires_at
         LIMIT 50",
    )
    .bind(now)
    .fetch_all(pool)
    .await
}

/// A persisted reminder row.
#[derive(sqlx::FromRow, Clone, Debug)]
pub struct ReminderRecord {
    pub id: i64,
    pub guild_id: String,
    pub channel_id: String,
    pub user_id: String,
    pub text: String,
    pub remind_at: i64,
    pub private: bool,
    pub voice: Option<String>,
    pub effect: Option<String>,
}

/// Inputs needed to persist a new reminder.
pub struct NewReminder<'a> {
    pub guild_id: u64,
    pub channel_id: u64,
    pub user_id: u64,
    pub text: &'a str,
    pub remind_at: i64,
    pub private: bool,
    pub voice: Option<&'a str>,
    pub effect: Option<&'a str>,
    pub created_at: i64,
}

/// Insert a reminder and return its generated id.
pub async fn create_reminder(
    pool: &SqlitePool,
    reminder: NewReminder<'_>,
) -> Result<i64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO reminders
         (guild_id, channel_id, user_id, text, remind_at, private, voice, effect, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(reminder.guild_id.to_string())
    .bind(reminder.channel_id.to_string())
    .bind(reminder.user_id.to_string())
    .bind(reminder.text)
    .bind(reminder.remind_at)
    .bind(reminder.private as i64)
    .bind(reminder.voice)
    .bind(reminder.effect)
    .bind(reminder.created_at)
    .execute(pool)
    .await?;
    Ok(result.last_insert_rowid())
}

/// Count pending (not yet delivered) reminders for a user in a guild.
pub async fn count_pending_reminders(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM reminders
         WHERE guild_id = ? AND user_id = ? AND delivered = 0",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .fetch_one(pool)
    .await
}

pub async fn list_pending_reminders_for_user(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
) -> Result<Vec<ReminderRecord>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, guild_id, channel_id, user_id, text, remind_at, private, voice, effect
         FROM reminders
         WHERE guild_id = ? AND user_id = ? AND delivered = 0
         ORDER BY remind_at, id",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .fetch_all(pool)
    .await
}

/// Delete a pending reminder owned by `user_id`. Returns true when a row was
/// removed.
pub async fn cancel_reminder(
    pool: &SqlitePool,
    reminder_id: i64,
    user_id: u64,
) -> Result<bool, sqlx::Error> {
    let result =
        sqlx::query("DELETE FROM reminders WHERE id = ? AND user_id = ? AND delivered = 0")
            .bind(reminder_id)
            .bind(user_id.to_string())
            .execute(pool)
            .await?;
    Ok(result.rows_affected() > 0)
}

/// Reminders that are due for delivery.
pub async fn list_due_reminders(
    pool: &SqlitePool,
    now: i64,
) -> Result<Vec<ReminderRecord>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, guild_id, channel_id, user_id, text, remind_at, private, voice, effect
         FROM reminders
         WHERE delivered = 0 AND remind_at <= ?
         ORDER BY remind_at, id
         LIMIT 50",
    )
    .bind(now)
    .fetch_all(pool)
    .await
}

/// Mark a reminder as delivered (keeps the row for auditing, hidden from
/// pending lists).
pub async fn mark_reminder_delivered(
    pool: &SqlitePool,
    reminder_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE reminders SET delivered = 1 WHERE id = ?")
        .bind(reminder_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// A local soundboard upload stored for a guild.
#[derive(sqlx::FromRow, Clone, Debug)]
#[allow(dead_code)]
pub struct SoundboardUpload {
    pub id: i64,
    pub guild_id: String,
    pub name: String,
    pub file_path: String,
    pub uploaded_by: String,
    pub created_at: i64,
    pub play_count: i64,
}

/// Insert or replace a guild-local soundboard upload, returning its id.
pub async fn upsert_soundboard_upload(
    pool: &SqlitePool,
    guild_id: u64,
    name: &str,
    file_path: &str,
    uploaded_by: u64,
    created_at: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query(
        "INSERT INTO soundboard_uploads
            (guild_id, name, file_path, uploaded_by, created_at, play_count)
         VALUES (?, ?, ?, ?, ?, 0)
         ON CONFLICT(guild_id, name) DO UPDATE SET
            file_path = excluded.file_path,
            uploaded_by = excluded.uploaded_by,
            created_at = excluded.created_at,
            play_count = 0",
    )
    .bind(guild_id.to_string())
    .bind(name)
    .bind(file_path)
    .bind(uploaded_by.to_string())
    .bind(created_at)
    .execute(pool)
    .await?;
    let id: i64 =
        sqlx::query_scalar("SELECT id FROM soundboard_uploads WHERE guild_id = ? AND name = ?")
            .bind(guild_id.to_string())
            .bind(name)
            .fetch_one(pool)
            .await?;
    Ok(id)
}

pub async fn list_soundboard_uploads(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<Vec<SoundboardUpload>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, guild_id, name, file_path, uploaded_by, created_at, play_count
         FROM soundboard_uploads
         WHERE guild_id = ?
         ORDER BY play_count DESC, name COLLATE NOCASE",
    )
    .bind(guild_id.to_string())
    .fetch_all(pool)
    .await
}

pub async fn increment_soundboard_upload_plays(
    pool: &SqlitePool,
    upload_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE soundboard_uploads SET play_count = play_count + 1 WHERE id = ?")
        .bind(upload_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete a local upload by name; returns its stored file path when removed.
pub async fn delete_soundboard_upload(
    pool: &SqlitePool,
    guild_id: u64,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT file_path FROM soundboard_uploads WHERE guild_id = ? AND name = ?")
            .bind(guild_id.to_string())
            .bind(name)
            .fetch_optional(pool)
            .await?;
    if let Some((path,)) = row {
        sqlx::query("DELETE FROM soundboard_uploads WHERE guild_id = ? AND name = ?")
            .bind(guild_id.to_string())
            .bind(name)
            .execute(pool)
            .await?;
        return Ok(Some(path));
    }
    Ok(None)
}

/// Toggle a favorite for a user; returns true when the sound is now a favorite.
pub async fn toggle_soundboard_favorite(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
    sound_key: &str,
) -> Result<bool, sqlx::Error> {
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM soundboard_favorites
         WHERE guild_id = ? AND user_id = ? AND sound_key = ?",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .bind(sound_key)
    .fetch_optional(pool)
    .await?;
    if existing.is_some() {
        sqlx::query(
            "DELETE FROM soundboard_favorites
             WHERE guild_id = ? AND user_id = ? AND sound_key = ?",
        )
        .bind(guild_id.to_string())
        .bind(user_id.to_string())
        .bind(sound_key)
        .execute(pool)
        .await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO soundboard_favorites (guild_id, user_id, sound_key, created_at)
         VALUES (?, ?, ?, CAST(strftime('%s','now') AS INTEGER))",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .bind(sound_key)
    .execute(pool)
    .await?;
    Ok(true)
}

pub async fn list_soundboard_favorites(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT sound_key FROM soundboard_favorites
         WHERE guild_id = ? AND user_id = ?
         ORDER BY created_at DESC",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .fetch_all(pool)
    .await
}

pub async fn get_soundboard_last_effect(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT effect FROM soundboard_last_effect WHERE guild_id = ? AND user_id = ?",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .fetch_optional(pool)
    .await
}

pub async fn set_soundboard_last_effect(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
    effect: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO soundboard_last_effect (guild_id, user_id, effect, updated_at)
         VALUES (?, ?, ?, CAST(strftime('%s','now') AS INTEGER))
         ON CONFLICT(guild_id, user_id) DO UPDATE SET
            effect = excluded.effect,
            updated_at = excluded.updated_at",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .bind(effect)
    .execute(pool)
    .await?;
    Ok(())
}

/// A scheduled channel message.
#[derive(sqlx::FromRow, Clone, Debug)]
#[allow(dead_code)]
pub struct ScheduledMessage {
    pub id: i64,
    pub guild_id: String,
    pub channel_id: String,
    pub author_id: String,
    pub content: String,
    pub next_run_at: i64,
    pub recurrence: String,
    pub timezone_offset_minutes: i64,
    pub active: bool,
}

pub struct NewScheduledMessage<'a> {
    pub guild_id: u64,
    pub channel_id: u64,
    pub author_id: u64,
    pub content: &'a str,
    pub next_run_at: i64,
    pub recurrence: &'a str,
    pub timezone_offset_minutes: i64,
    pub created_at: i64,
}

pub async fn create_scheduled_message(
    pool: &SqlitePool,
    message: NewScheduledMessage<'_>,
) -> Result<i64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO scheduled_messages
            (guild_id, channel_id, author_id, content, next_run_at,
             recurrence, timezone_offset_minutes, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(message.guild_id.to_string())
    .bind(message.channel_id.to_string())
    .bind(message.author_id.to_string())
    .bind(message.content)
    .bind(message.next_run_at)
    .bind(message.recurrence)
    .bind(message.timezone_offset_minutes)
    .bind(message.created_at)
    .execute(pool)
    .await?;
    Ok(result.last_insert_rowid())
}

pub async fn list_scheduled_messages_for_guild(
    pool: &SqlitePool,
    guild_id: u64,
) -> Result<Vec<ScheduledMessage>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, guild_id, channel_id, author_id, content, next_run_at,
                recurrence, timezone_offset_minutes, active
         FROM scheduled_messages
         WHERE guild_id = ? AND active = 1
         ORDER BY next_run_at, id
         LIMIT 50",
    )
    .bind(guild_id.to_string())
    .fetch_all(pool)
    .await
}

pub async fn list_due_scheduled_messages(
    pool: &SqlitePool,
    now: i64,
) -> Result<Vec<ScheduledMessage>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, guild_id, channel_id, author_id, content, next_run_at,
                recurrence, timezone_offset_minutes, active
         FROM scheduled_messages
         WHERE active = 1 AND next_run_at <= ?
         ORDER BY next_run_at, id
         LIMIT 50",
    )
    .bind(now)
    .fetch_all(pool)
    .await
}

pub async fn deactivate_scheduled_message(
    pool: &SqlitePool,
    id: i64,
    last_run_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE scheduled_messages SET active = 0, last_run_at = ? WHERE id = ?")
        .bind(last_run_at)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn reschedule_scheduled_message(
    pool: &SqlitePool,
    id: i64,
    next_run_at: i64,
    last_run_at: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE scheduled_messages SET next_run_at = ?, last_run_at = ? WHERE id = ?")
        .bind(next_run_at)
        .bind(last_run_at)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn cancel_scheduled_message(
    pool: &SqlitePool,
    guild_id: u64,
    id: i64,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE scheduled_messages SET active = 0 WHERE id = ? AND guild_id = ? AND active = 1",
    )
    .bind(id)
    .bind(guild_id.to_string())
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Persist the last text channel a user was active in for a guild.
pub async fn save_user_active_channel(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
    channel_id: u64,
) -> Result<(), sqlx::Error> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    sqlx::query(
        "INSERT INTO user_active_channels (guild_id, user_id, channel_id, updated_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(guild_id, user_id) DO UPDATE SET
            channel_id = excluded.channel_id,
            updated_at = excluded.updated_at",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .bind(channel_id.to_string())
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Fetch the last persisted active text channel for a user in a guild.
pub async fn get_user_active_channel(
    pool: &SqlitePool,
    guild_id: u64,
    user_id: u64,
) -> Result<Option<u64>, sqlx::Error> {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT channel_id FROM user_active_channels WHERE guild_id = ? AND user_id = ?",
    )
    .bind(guild_id.to_string())
    .bind(user_id.to_string())
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|value| value.parse::<u64>().ok()))
}

/// Get comprehensive database statistics
pub async fn get_db_statistics(pool: &SqlitePool) -> Result<String, sqlx::Error> {
    // Fetch various metrics from the database
    let total_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sentences")
        .fetch_one(pool)
        .await?;

    // COALESCE handles the empty-database case: MIN/MAX/AVG return NULL when
    // there are no rows, which would otherwise fail to deserialize into i64/f64.
    let min_usage: i64 = sqlx::query_scalar("SELECT COALESCE(MIN(usage_count), 0) FROM sentences")
        .fetch_one(pool)
        .await?;

    let max_usage: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(usage_count), 0) FROM sentences")
        .fetch_one(pool)
        .await?;

    let avg_usage: f64 =
        sqlx::query_scalar::<_, f64>("SELECT COALESCE(AVG(usage_count), 0) FROM sentences")
            .fetch_one(pool)
            .await?;

    Ok(format!(
        "Total: {} | Min Usage: {} | Max Usage: {} | Avg Usage: {:.2}",
        total_count, min_usage, max_usage, avg_usage
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        init_db(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn allowlist_user_and_role_grants() {
        let pool = test_pool().await;
        assert!(!is_bot_user_allowed(&pool, 1, 42, &[]).await.unwrap());
        assert!(allow_bot_target(&pool, 1, 42, "user", 7).await.unwrap());
        assert!(!allow_bot_target(&pool, 1, 42, "user", 7).await.unwrap());
        assert!(is_bot_user_allowed(&pool, 1, 42, &[]).await.unwrap());

        assert!(allow_bot_target(&pool, 1, 100, "role", 7).await.unwrap());
        assert!(is_bot_user_allowed(&pool, 1, 99, &[100]).await.unwrap());
        assert!(!is_bot_user_allowed(&pool, 1, 99, &[101]).await.unwrap());
        // Grants are per-guild.
        assert!(!is_bot_user_allowed(&pool, 2, 42, &[]).await.unwrap());

        let grants = list_bot_access(&pool, 1).await.unwrap();
        assert_eq!(grants.len(), 2);
        assert!(grants.iter().any(|(kind, id)| kind == "user" && id == "42"));
        assert!(grants
            .iter()
            .any(|(kind, id)| kind == "role" && id == "100"));

        assert!(deny_bot_target(&pool, 1, 42).await.unwrap());
        assert!(!deny_bot_target(&pool, 1, 42).await.unwrap());
        assert!(!is_bot_user_allowed(&pool, 1, 42, &[]).await.unwrap());
    }

    #[tokio::test]
    async fn allowlist_expiry_everyone_and_detailed_metadata() {
        let pool = test_pool().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        // Expired grant does not authorize.
        assert!(
            allow_bot_target_with_expiry(&pool, 5, 42, "user", 7, Some(now - 60))
                .await
                .unwrap()
        );
        assert!(!is_bot_user_allowed(&pool, 5, 42, &[]).await.unwrap());
        assert!(list_bot_access(&pool, 5).await.unwrap().is_empty());

        // Future grant authorizes and is listed with metadata.
        assert!(
            allow_bot_target_with_expiry(&pool, 5, 43, "user", 7, Some(now + 3600))
                .await
                .unwrap()
        );
        assert!(is_bot_user_allowed(&pool, 5, 43, &[]).await.unwrap());
        let detailed = list_bot_access_detailed(&pool, 5).await.unwrap();
        assert_eq!(detailed.len(), 1);
        assert_eq!(detailed[0].target_id, "43");
        assert_eq!(detailed[0].added_by, "7");
        assert!(detailed[0].expires_at.is_some());

        // @everyone grant (role id == guild id) authorizes everyone.
        assert!(allow_bot_target(&pool, 5, 5, "role", 7).await.unwrap());
        assert!(is_bot_user_allowed(&pool, 5, 999, &[]).await.unwrap());
        // Other guilds remain denied.
        assert!(!is_bot_user_allowed(&pool, 6, 999, &[]).await.unwrap());

        // Purging removes only expired rows.
        let purged = purge_expired_access(&pool).await.unwrap();
        assert_eq!(purged, 1);
        let remaining = list_bot_access(&pool, 5).await.unwrap();
        assert_eq!(remaining.len(), 2);
    }

    #[tokio::test]
    async fn random_like_escapes_sql_wildcards() {
        let pool = test_pool().await;
        insert_sentence(&pool, "ciao mondo").await.unwrap();
        insert_sentence(&pool, "100% reale").await.unwrap();
        insert_sentence(&pool, "a_b").await.unwrap();
        insert_sentence(&pool, "axb").await.unwrap();

        assert_eq!(
            select_random_like_sentence(&pool, "100%")
                .await
                .unwrap()
                .as_deref(),
            Some("100% reale")
        );
        assert_eq!(
            select_random_like_sentence(&pool, "a_b")
                .await
                .unwrap()
                .as_deref(),
            Some("a_b")
        );
        assert!(select_random_like_sentence(&pool, "1000%")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn guild_volume_is_persisted_and_clamped() {
        let pool = test_pool().await;
        set_guild_volume(&pool, 10, 0.42).await.unwrap();
        set_guild_volume(&pool, 11, 1.5).await.unwrap();
        let loaded = load_guild_volumes(&pool).await.unwrap();
        assert!((loaded.get(&10).copied().unwrap() - 0.42).abs() < 0.001);
        assert!((loaded.get(&11).copied().unwrap() - 1.0).abs() < 0.001);
    }

    #[tokio::test]
    async fn guild_settings_overrides_are_per_guild_and_preserve_volume() {
        let pool = test_pool().await;
        // Defaults when no row exists.
        assert_eq!(
            load_guild_settings(&pool, 10).await.unwrap(),
            GuildSettings::default()
        );
        assert_eq!(
            load_guild_settings(&pool, 11).await.unwrap(),
            GuildSettings::default()
        );

        set_guild_volume(&pool, 10, 0.33).await.unwrap();
        let settings_10 = GuildSettings {
            auto_join: Some(true),
            auto_join_welcome: Some(false),
            auto_join_goodbye: Some(true),
            auto_join_here_i_am: Some(true),
            temp_voice_lobby: Some(1234),
            language: Some("ENG".to_string()),
            tts_cooldown_secs: Some(5),
            llm_cooldown_secs: Some(15),
            auto_join_idle_secs: Some(90),
            manual_leave_cooldown_secs: Some(300),
            eavesdrop_min_secs: Some(60),
            eavesdrop_max_secs: Some(120),
        };
        save_guild_settings(&pool, 10, &settings_10).await.unwrap();
        let settings_11 = GuildSettings {
            auto_join: Some(false),
            language: Some("ita".to_string()),
            ..GuildSettings::default()
        };
        save_guild_settings(&pool, 11, &settings_11).await.unwrap();

        let loaded_10 = load_guild_settings(&pool, 10).await.unwrap();
        assert_eq!(loaded_10.auto_join, Some(true));
        assert_eq!(loaded_10.auto_join_welcome, Some(false));
        assert_eq!(loaded_10.temp_voice_lobby, Some(1234));
        assert_eq!(loaded_10.language.as_deref(), Some("eng"));
        assert_eq!(loaded_10.tts_cooldown_secs, Some(5));
        assert_eq!(loaded_10.llm_cooldown_secs, Some(15));
        assert_eq!(loaded_10.auto_join_idle_secs, Some(90));
        assert_eq!(loaded_10.manual_leave_cooldown_secs, Some(300));
        assert_eq!(loaded_10.eavesdrop_min_secs, Some(60));
        assert_eq!(loaded_10.eavesdrop_max_secs, Some(120));

        let loaded_11 = load_guild_settings(&pool, 11).await.unwrap();
        assert_eq!(loaded_11.auto_join, Some(false));
        assert_eq!(loaded_11.auto_join_welcome, None);
        assert_eq!(loaded_11.language.as_deref(), Some("ita"));

        // Saving feature settings must not reset the persisted volume.
        let volumes = load_guild_volumes(&pool).await.unwrap();
        assert!((volumes.get(&10).copied().unwrap() - 0.33).abs() < 0.001);
        assert!((volumes.get(&11).copied().unwrap() - 1.0).abs() < 0.001);

        // Clearing the overrides restores defaults for that guild only.
        save_guild_settings(&pool, 10, &GuildSettings::default())
            .await
            .unwrap();
        assert_eq!(
            load_guild_settings(&pool, 10).await.unwrap(),
            GuildSettings::default()
        );
        assert_eq!(
            load_guild_settings(&pool, 11).await.unwrap().auto_join,
            Some(false)
        );
    }

    #[tokio::test]
    async fn conversation_history_persists_trims_and_resets() {
        let pool = test_pool().await;
        append_conversation_messages(&pool, 1, &[("user", "q1"), ("assistant", "a1")], 20)
            .await
            .unwrap();
        append_conversation_messages(&pool, 1, &[("user", "q2"), ("assistant", "a2")], 20)
            .await
            .unwrap();
        let loaded = load_conversation_history(&pool, 1, 20).await.unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded[0], ("user".to_string(), "q1".to_string()));
        assert_eq!(loaded[3], ("assistant".to_string(), "a2".to_string()));

        // Trim keeps only the newest messages.
        append_conversation_messages(&pool, 1, &[("user", "q3"), ("assistant", "a3")], 4)
            .await
            .unwrap();
        let trimmed = load_conversation_history(&pool, 1, 20).await.unwrap();
        assert_eq!(trimmed.len(), 4);
        assert_eq!(trimmed[0].1, "q2");
        assert_eq!(trimmed[3].1, "a3");

        // Other guilds are isolated and reset removes only the target guild.
        append_conversation_messages(&pool, 2, &[("user", "other")], 20)
            .await
            .unwrap();
        assert_eq!(clear_conversation_history(&pool, 1).await.unwrap(), 4);
        assert!(load_conversation_history(&pool, 1, 20)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            load_conversation_history(&pool, 2, 20).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn eavesdrop_settings_and_exclusions_are_per_guild() {
        let pool = test_pool().await;
        assert_eq!(get_guild_eavesdrop_setting(&pool, 1).await.unwrap(), None);
        set_guild_eavesdrop_setting(&pool, 1, true).await.unwrap();
        assert_eq!(
            get_guild_eavesdrop_setting(&pool, 1).await.unwrap(),
            Some(true)
        );
        assert_eq!(get_guild_eavesdrop_setting(&pool, 2).await.unwrap(), None);

        assert!(add_eavesdrop_excluded_channel(&pool, 1, 111).await.unwrap());
        assert!(!add_eavesdrop_excluded_channel(&pool, 1, 111).await.unwrap());
        assert!(add_eavesdrop_excluded_channel(&pool, 1, 222).await.unwrap());
        assert_eq!(
            list_eavesdrop_excluded_channels(&pool, 1).await.unwrap(),
            vec![111, 222]
        );
        assert!(list_eavesdrop_excluded_channels(&pool, 2)
            .await
            .unwrap()
            .is_empty());
        assert!(remove_eavesdrop_excluded_channel(&pool, 1, 111)
            .await
            .unwrap());
        assert!(!remove_eavesdrop_excluded_channel(&pool, 1, 111)
            .await
            .unwrap());
        assert_eq!(
            list_eavesdrop_excluded_channels(&pool, 1).await.unwrap(),
            vec![222]
        );
    }

    #[tokio::test]
    async fn temp_voice_channels_persist_and_delete() {
        let pool = test_pool().await;
        save_temp_voice_channel(&pool, 500, 1, 42).await.unwrap();
        save_temp_voice_channel(&pool, 501, 1, 43).await.unwrap();
        let mut loaded = load_temp_voice_channels(&pool).await.unwrap();
        loaded.sort();
        assert_eq!(loaded, vec![(500, 1, 42), (501, 1, 43)]);
        delete_temp_voice_channel(&pool, 500).await.unwrap();
        assert_eq!(
            load_temp_voice_channels(&pool).await.unwrap(),
            vec![(501, 1, 43)]
        );
    }

    #[tokio::test]
    async fn polls_persist_votes_and_expiry() {
        let pool = test_pool().await;
        let options = vec!["Rust".to_string(), "Python".to_string()];
        let id = create_poll(
            &pool,
            NewPoll {
                guild_id: 1,
                channel_id: 222,
                message_id: 333,
                author_id: 42,
                question: "Best language?",
                options: &options,
                created_at: 100,
                expires_at: 200,
            },
        )
        .await
        .unwrap();
        let poll = get_poll(&pool, id).await.unwrap().unwrap();
        assert_eq!(poll.question, "Best language?");
        assert_eq!(poll.options_json, "[\"Rust\",\"Python\"]");
        assert!(!poll.ended);

        // Voting twice changes the existing vote instead of adding a second.
        assert!(cast_poll_vote(&pool, id, 7, 0).await.unwrap());
        assert!(!cast_poll_vote(&pool, id, 7, 0).await.unwrap());
        assert!(cast_poll_vote(&pool, id, 8, 1).await.unwrap());
        assert_eq!(
            poll_vote_counts(&pool, id).await.unwrap(),
            vec![(0, 1), (1, 1)]
        );
        assert!(cast_poll_vote(&pool, id, 7, 1).await.unwrap());
        assert_eq!(poll_vote_counts(&pool, id).await.unwrap(), vec![(1, 2)]);

        // Expired open polls are returned, ended ones are not.
        assert!(list_expired_open_polls(&pool, 150)
            .await
            .unwrap()
            .is_empty());
        let expired = list_expired_open_polls(&pool, 250).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, id);
        end_poll(&pool, id).await.unwrap();
        assert!(get_poll(&pool, id).await.unwrap().unwrap().ended);
        assert!(list_expired_open_polls(&pool, 250)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn reminders_persist_cancel_and_deliver() {
        let pool = test_pool().await;
        let first = create_reminder(
            &pool,
            NewReminder {
                guild_id: 1,
                channel_id: 222,
                user_id: 42,
                text: "drink water",
                remind_at: 150,
                private: false,
                created_at: 100,
                voice: None,
                effect: None,
            },
        )
        .await
        .unwrap();
        let second = create_reminder(
            &pool,
            NewReminder {
                guild_id: 1,
                channel_id: 222,
                user_id: 42,
                text: "private note",
                remind_at: 250,
                private: true,
                created_at: 100,
                voice: None,
                effect: None,
            },
        )
        .await
        .unwrap();
        let other_user = create_reminder(
            &pool,
            NewReminder {
                guild_id: 1,
                channel_id: 222,
                user_id: 43,
                text: "other",
                remind_at: 150,
                private: false,
                created_at: 100,
                voice: None,
                effect: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(count_pending_reminders(&pool, 1, 42).await.unwrap(), 2);
        assert_eq!(count_pending_reminders(&pool, 2, 42).await.unwrap(), 0);

        let pending = list_pending_reminders_for_user(&pool, 1, 42).await.unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, first);
        assert!(!pending[0].private);
        assert!(pending[1].private);

        // Due lookup only returns reminders at/before `now` and respects order.
        let due = list_due_reminders(&pool, 200).await.unwrap();
        assert_eq!(due.len(), 2);
        assert!(due.iter().any(|r| r.id == first && r.user_id == "42"));
        assert!(due.iter().any(|r| r.id == other_user && r.user_id == "43"));

        // A user cannot cancel someone else's reminder.
        assert!(!cancel_reminder(&pool, other_user, 42).await.unwrap());
        assert!(cancel_reminder(&pool, second, 42).await.unwrap());
        assert!(!cancel_reminder(&pool, second, 42).await.unwrap());

        mark_reminder_delivered(&pool, first).await.unwrap();
        assert!(list_due_reminders(&pool, 200)
            .await
            .unwrap()
            .iter()
            .all(|r| r.id != first));
        assert_eq!(count_pending_reminders(&pool, 1, 42).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn active_channel_roundtrip_and_update() {
        let pool = test_pool().await;
        assert_eq!(get_user_active_channel(&pool, 1, 42).await.unwrap(), None);
        save_user_active_channel(&pool, 1, 42, 100).await.unwrap();
        assert_eq!(
            get_user_active_channel(&pool, 1, 42).await.unwrap(),
            Some(100)
        );
        // Updating replaces the stored channel; other guild/user keys are independent.
        save_user_active_channel(&pool, 1, 42, 101).await.unwrap();
        save_user_active_channel(&pool, 1, 43, 200).await.unwrap();
        assert_eq!(
            get_user_active_channel(&pool, 1, 42).await.unwrap(),
            Some(101)
        );
        assert_eq!(
            get_user_active_channel(&pool, 1, 43).await.unwrap(),
            Some(200)
        );
        assert_eq!(get_user_active_channel(&pool, 2, 42).await.unwrap(), None);
    }
}
