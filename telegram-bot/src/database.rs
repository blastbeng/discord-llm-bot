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

    // Persistent tokens for inline Play buttons. Stored in SQLite so buttons
    // in previously sent messages keep working across bot restarts.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS telegram_play_tokens (
            token TEXT PRIMARY KEY,
            sentence TEXT NOT NULL,
            created_at INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_telegram_play_tokens_created
         ON telegram_play_tokens(created_at)",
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

    // The legacy Python DB has an index on sentence but no UNIQUE constraint.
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

    // Our insert_sentence uses ON CONFLICT(sentence), which requires a UNIQUE
    // constraint or PRIMARY KEY on that column. SQLite doesn't support
    // ALTER TABLE ADD CONSTRAINT, so we must recreate the table.
    //
    // Steps:
    //   1. Check if a UNIQUE constraint exists on the sentence column.
    //   2. If not, deduplicate existing rows (keep lowest id per sentence).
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

/// Persist a Play button token, pruning expired rows and enforcing a maximum
/// number of stored tokens (oldest entries are evicted first).
pub async fn save_play_token(
    pool: &SqlitePool,
    token: &str,
    sentence: &str,
    created_at: i64,
    expires_before: i64,
    max_tokens: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM telegram_play_tokens WHERE created_at < ?")
        .bind(expires_before)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT OR REPLACE INTO telegram_play_tokens (token, sentence, created_at)
         VALUES (?, ?, ?)",
    )
    .bind(token)
    .bind(sentence)
    .bind(created_at)
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM telegram_play_tokens
         WHERE token NOT IN (
             SELECT token FROM telegram_play_tokens
             ORDER BY created_at DESC LIMIT ?
         )",
    )
    .bind(max_tokens)
    .execute(pool)
    .await?;
    Ok(())
}

/// Resolve a non-expired Play token to its original sentence.
pub async fn resolve_play_token(
    pool: &SqlitePool,
    token: &str,
    min_created_at: i64,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(
        "SELECT sentence FROM telegram_play_tokens
         WHERE token = ? AND created_at >= ?",
    )
    .bind(token)
    .bind(min_created_at)
    .fetch_optional(pool)
    .await
}

/// Fetch one random sentence without loading the whole table in memory.
pub async fn select_random_sentence(pool: &SqlitePool) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>("SELECT sentence FROM sentences ORDER BY RANDOM() LIMIT 1")
        .fetch_optional(pool)
        .await
}

/// Fetch up to `limit` random sentences (used as bounded /ask context).
pub async fn select_random_sentences(
    pool: &SqlitePool,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>("SELECT sentence FROM sentences ORDER BY RANDOM() LIMIT ?")
        .bind(limit.max(0))
        .fetch_all(pool)
        .await
}

/// Fetch sentences ordered by least-used first, for the background generator.
/// Unlike select_all_sentence which randomizes the full set for user-facing
/// commands, this deterministic ordering ensures the generator processes the
/// least-cached sentences first and eventually covers all entries.
#[allow(dead_code)] // Used by the Discord bot's background generator, not by this bot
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

/// Fetch one random sentence matching a literal search text (LIKE wildcards
/// escaped), without loading all matches into memory.
pub async fn select_random_like_sentence(
    pool: &SqlitePool,
    text: &str,
) -> Result<Option<String>, sqlx::Error> {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' || c == '%' || c == '_' {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    let pattern = format!("%{}%", escaped);
    let row = sqlx::query_scalar::<_, String>(
        "SELECT sentence FROM sentences
         WHERE sentence LIKE ? ESCAPE '\\' COLLATE NOCASE
         ORDER BY RANDOM()
         LIMIT 1",
    )
    .bind(&pattern)
    .fetch_optional(pool)
    .await?;
    if row.is_none() {
        log::warn!(
            "select_random_like_sentence: no sentences found matching pattern '{}'",
            text
        );
    }
    Ok(row)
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
    async fn play_tokens_persist_and_expire() {
        let pool = test_pool().await;
        save_play_token(&pool, "tok1", "frase uno", 1000, 0, 10)
            .await
            .unwrap();
        assert_eq!(
            resolve_play_token(&pool, "tok1", 1000)
                .await
                .unwrap()
                .as_deref(),
            Some("frase uno")
        );
        // Expired tokens are not returned.
        assert!(resolve_play_token(&pool, "tok1", 1001)
            .await
            .unwrap()
            .is_none());
        // Saving with a later cutoff prunes the expired row.
        save_play_token(&pool, "tok2", "frase due", 2000, 1500, 10)
            .await
            .unwrap();
        assert!(resolve_play_token(&pool, "tok1", 0)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            resolve_play_token(&pool, "tok2", 0)
                .await
                .unwrap()
                .as_deref(),
            Some("frase due")
        );
    }

    #[tokio::test]
    async fn play_tokens_cap_to_newest() {
        let pool = test_pool().await;
        for i in 0..5 {
            save_play_token(
                &pool,
                &format!("tok{}", i),
                &format!("frase {}", i),
                100 + i,
                0,
                3,
            )
            .await
            .unwrap();
        }
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM telegram_play_tokens")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 3);
        assert!(resolve_play_token(&pool, "tok0", 0)
            .await
            .unwrap()
            .is_none());
        assert!(resolve_play_token(&pool, "tok1", 0)
            .await
            .unwrap()
            .is_none());
        assert!(resolve_play_token(&pool, "tok2", 0)
            .await
            .unwrap()
            .is_some());
        assert!(resolve_play_token(&pool, "tok4", 0)
            .await
            .unwrap()
            .is_some());
    }
}
