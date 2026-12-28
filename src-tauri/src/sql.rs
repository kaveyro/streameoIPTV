use std::vec;
use std::{collections::HashMap, sync::LazyLock};

use crate::credentials;
use crate::log::log;
use crate::sort_type;
use crate::types::{
    ChannelPreserve, CustomChannel, CustomChannelExtraData, EPGNotify, ExportedGroup, Group,
    IdName, ScheduledRecording, Season, WatchProgress,
};
use crate::{
    media_type, source_type,
    types::{Channel, ChannelHttpHeaders, Filters, Source},
    view_type,
};
use anyhow::{Context, Result, anyhow, bail};
use directories::ProjectDirs;
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{
    Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params, params_from_iter,
};
use rusqlite_migration::{M, Migrations};

const PAGE_SIZE: u8 = 36;

/// Channel filter hiding everything in a group locked by the parental PIN.
const NOT_IN_LOCKED_GROUP: &str =
    "\nAND (group_id IS NULL OR group_id NOT IN (SELECT id FROM groups WHERE locked = 1))";
/// Group filter hiding groups locked by the parental PIN.
const GROUP_NOT_LOCKED: &str = "\nAND (locked IS NULL OR locked = 0)";
/// The order of the playlist. Rows from before `position` existed (until the
/// next refresh) have none and were inserted in that order.
const PROVIDER_ORDER: &str = "\nORDER BY source_id, position, id";
/// The watch progress of movies and episodes, as extra result columns of a
/// query over `channels` (see [`row_to_channel`]).
const WATCH_PROGRESS_COLUMNS: &str = r#"
        CASE WHEN media_type = 1 THEN (SELECT w.position FROM watch_progress w WHERE w.source_id = channels.source_id AND w.url = channels.url) END AS watch_position,
        CASE WHEN media_type = 1 THEN (SELECT w.duration FROM watch_progress w WHERE w.source_id = channels.source_id AND w.url = channels.url) END AS watch_duration,
        CASE WHEN media_type = 1 THEN (SELECT w.finished FROM watch_progress w WHERE w.source_id = channels.source_id AND w.url = channels.url) END AS watch_finished"#;
/// Less than this into a movie is not worth resuming (seconds).
const RESUME_MIN_SECONDS: f64 = 10.0;
/// Watched this far (share of the length), or up to [`FINISHED_REST_SECONDS`]
/// before the end, a movie counts as finished: the credits are left.
const FINISHED_SHARE: f64 = 0.95;
const FINISHED_REST_SECONDS: f64 = 30.0;
/// Progress not touched for this long is dropped (seconds, a year).
const WATCH_PROGRESS_KEEP_SECONDS: i64 = 365 * 24 * 60 * 60;

/// start, end, title, description
pub type XmltvProgramme = (i64, i64, String, Option<String>);
/// channel id, start, end, title, description
pub type XmltvProgrammeRow = (String, i64, i64, String, Option<String>);

/// Row offset of a 1-based page. Page 0 is treated as the first page instead
/// of underflowing.
fn page_offset(page: u32) -> u64 {
    u64::from(page.saturating_sub(1)) * u64::from(PAGE_SIZE)
}
pub const DB_NAME: &str = "db.sqlite";
static CONN: LazyLock<Pool<SqliteConnectionManager>> = LazyLock::new(create_connection_pool);

pub fn get_conn() -> Result<PooledConnection<SqliteConnectionManager>> {
    CONN.try_get().context("No sqlite conns available")
}

fn create_connection_pool() -> Pool<SqliteConnectionManager> {
    // WAL lets reads and small writes (favorite, last watched, settings) go
    // through while a refresh holds its long insert transaction; the busy
    // timeout covers the remaining writer-writer overlap.
    let manager = SqliteConnectionManager::file(get_and_create_sqlite_db_path())
        .with_init(|c| c.execute_batch("PRAGMA journal_mode = WAL; PRAGMA busy_timeout = 30000;"));
    r2d2::Pool::builder().max_size(20).build(manager).unwrap()
}

fn get_and_create_sqlite_db_path() -> String {
    let mut path = ProjectDirs::from("dev", "kaveyro", "streameoIPTV")
        .unwrap()
        .data_dir()
        .to_owned();
    if !path.exists() {
        std::fs::create_dir_all(&path).unwrap();
    }
    path.push(DB_NAME);
    path.to_string_lossy().to_string()
}

fn create_structure(sql: &Connection) -> Result<()> {
    sql.execute_batch(
        r#"
CREATE TABLE "sources" (
  "id"          INTEGER PRIMARY KEY,
  "name"        varchar(100),
  "source_type" integer,
  "url"         varchar(500),
  "username"    varchar(100),
  "password"    varchar(100),
  "enabled"     integer DEFAULT 1
);

CREATE TABLE "channels" (
  "id" INTEGER PRIMARY KEY,
  "name" varchar(100),
  "image" varchar(500),
  "url" varchar(500),
  "media_type" integer,
  "source_id" integer,
  "favorite" integer,
  "series_id" integer,
  "group_id" integer,
  FOREIGN KEY (source_id) REFERENCES sources(id)
  FOREIGN KEY (group_id) REFERENCES groups(id)
);

CREATE TABLE "settings" (
  "key" VARCHAR(50) PRIMARY KEY,
  "value" VARCHAR(100)
);

CREATE TABLE "groups" (
  "id" INTEGER PRIMARY KEY,
  "name" varchar(100),
  "image" varchar(500),
  "source_id" integer,
  FOREIGN KEY (source_id) REFERENCES sources(id)
);

CREATE INDEX index_channel_name ON channels(name);
CREATE UNIQUE INDEX channels_unique ON channels(name, url);

CREATE UNIQUE INDEX index_source_name ON sources(name);
CREATE INDEX index_source_enabled ON sources(enabled);

CREATE UNIQUE INDEX index_group_unique ON groups(name, source_id);
CREATE INDEX index_group_name ON groups(name);

CREATE INDEX index_channel_source_id ON channels(source_id);
CREATE INDEX index_channel_favorite ON channels(favorite);
CREATE INDEX index_channel_series_id ON channels(series_id);
CREATE INDEX index_channel_group_id ON channels(group_id);
CREATE INDEX index_channel_media_type ON channels(media_type);

CREATE INDEX index_group_source_id ON groups(source_id);
"#,
    )?;
    Ok(())
}

fn structure_exists() -> Result<bool> {
    let sql = get_conn()?;
    let table_exists: bool = sql
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'channels' LIMIT 1",
            [],
            |row| row.get::<_, u8>(0),
        )
        .optional()?
        .is_some();
    Ok(table_exists)
}

pub fn create_or_initialize_db() -> Result<()> {
    if !structure_exists()? {
        create_structure(&*get_conn()?)?;
    }
    apply_migrations(&mut *get_conn()?)?;
    Ok(())
}

/// A database of the current schema, empty but for a source with the id 1.
#[cfg(test)]
pub fn test_db() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    create_structure(&conn).unwrap();
    apply_migrations(&mut conn).unwrap();
    conn.execute("INSERT INTO sources (id, name) VALUES (1, 'Test')", [])
        .unwrap();
    conn
}

fn apply_migrations(sql: &mut Connection) -> Result<()> {
    let migrations = Migrations::new(vec![
        M::up(
            r#"
                DROP INDEX IF EXISTS channels_unique;
                CREATE UNIQUE INDEX channels_unique ON channels(name, url, source_id);
                CREATE TABLE IF NOT EXISTS "channel_http_headers" (
                    "id" INTEGER PRIMARY KEY,
                    "channel_id" integer,
                    "referrer" varchar(500),
                    "user_agent" varchar(500),
                    "http_origin" varchar(500),
                    "ignore_ssl" integer DEFAULT 0,
                    FOREIGN KEY (channel_id) REFERENCES channels(id) ON DELETE CASCADE
                );
                CREATE UNIQUE INDEX IF NOT EXISTS index_channel_http_headers_channel_id ON channel_http_headers(channel_id);
                ALTER TABLE sources ADD COLUMN use_tvg_id integer;
                UPDATE sources SET use_tvg_id = 1 WHERE source_type in (0,1);
            "#,
        ),
        M::up(
            r#"
                ALTER TABLE channels ADD COLUMN stream_id integer;
                CREATE INDEX IF NOT EXISTS index_channels_stream_id on channels(stream_id);
                CREATE TABLE IF NOT EXISTS "epg" (
                  "id" INTEGER PRIMARY KEY,
                  "epg_id" varchar(25),
                  "channel_name" varchar(100),
                  "title" varchar(100),
                  "start_timestamp" INTEGER
                );
                CREATE UNIQUE INDEX IF NOT EXISTS index_epg_epg_id on epg(epg_id);
            "#,
        ),
        M::up(
            r#"
              ALTER TABLE channels ADD COLUMN last_watched integer;
              CREATE INDEX index_channels_last_watched on channels(last_watched);

              DROP INDEX IF EXISTS channels_unique;
              DELETE FROM channels
              WHERE ROWID NOT IN (
                  SELECT MIN(ROWID)
                  FROM channels
                  GROUP BY name, source_id
              );
              CREATE UNIQUE INDEX channels_unique ON channels(name, source_id);
            "#,
        ),
        M::up(
            r#"
              ALTER TABLE channels ADD COLUMN tv_archive integer;
              CREATE INDEX index_channels_tv_archive on channels(tv_archive);
            "#,
        ),
        M::up(
            r#"
              ALTER TABLE groups
              ADD COLUMN media_type INTEGER;
              CREATE INDEX index_groups_media_type ON groups(media_type);

              ALTER TABLE channels
              ADD COLUMN season_id INTEGER;
              CREATE INDEX index_channels_season_id ON channels(season_id);

              ALTER TABLE channels
              ADD COLUMN episode_num INTEGER;
              CREATE INDEX index_channels_episode_num on channels(episode_num);

              CREATE TABLE IF NOT EXISTS "seasons" (
                "id" INTEGER PRIMARY KEY,
                "name" VARCHAR(50),
                "season_number" INTEGER,
                "series_id" INTEGER,
                "source_id" INTEGER,
                "image" varchar(200),
                FOREIGN KEY (source_id) REFERENCES sources(id) ON DELETE CASCADE
              );
              CREATE INDEX index_seasons_name ON seasons(name);
              CREATE UNIQUE INDEX unique_seasons ON seasons(season_number, series_id, source_id);
            "#,
        ),
        M::up(
            r#"
              DROP INDEX IF EXISTS channels_unique;
              CREATE UNIQUE INDEX channels_unique ON channels(name, source_id, url, series_id, season_id);
        "#,
        ),
        M::up(
            r#"
              ALTER TABLE sources ADD COLUMN user_agent varchar(500);
              ALTER TABLE sources ADD COLUMN max_streams integer;
              ALTER TABLE sources ADD COLUMN stream_user_agent varchar(500);
              ALTER TABLE channels ADD COLUMN hidden integer DEFAULT 0;
              ALTER TABLE groups ADD COLUMN hidden integer DEFAULT 0;
              CREATE INDEX index_channels_hidden ON channels(hidden);
              CREATE INDEX index_groups_hidden ON groups(hidden);
              ANALYZE;
            "#,
        ),
        M::up(
            r#"
              ALTER TABLE sources ADD COLUMN last_updated integer;
              ANALYZE;
            "#,
        ),
        M::up(
            r#"
              CREATE TABLE IF NOT EXISTS "scheduled_recordings" (
                "id" INTEGER PRIMARY KEY,
                "channel_id" INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
                "title" TEXT,
                "start_timestamp" INTEGER NOT NULL,
                "end_timestamp" INTEGER NOT NULL,
                "status" INTEGER DEFAULT 0
              );
              CREATE INDEX IF NOT EXISTS index_scheduled_recordings_status ON scheduled_recordings(status, start_timestamp);
              CREATE UNIQUE INDEX IF NOT EXISTS index_scheduled_recordings_unique ON scheduled_recordings(channel_id, start_timestamp);
            "#,
        ),
        M::up(
            r#"
              ALTER TABLE channels ADD COLUMN epg_channel_id varchar(200);
              CREATE INDEX IF NOT EXISTS index_channels_epg_channel_id ON channels(epg_channel_id);
              CREATE TABLE IF NOT EXISTS "xmltv_programmes" (
                "channel_id" TEXT NOT NULL,
                "start_timestamp" INTEGER NOT NULL,
                "end_timestamp" INTEGER NOT NULL,
                "title" TEXT,
                "description" TEXT
              );
              CREATE INDEX IF NOT EXISTS index_xmltv_programmes ON xmltv_programmes(channel_id, start_timestamp);
            "#,
        ),
        M::up(
            r#"
              CREATE TABLE IF NOT EXISTS "xmltv_channels" (
                "norm_name" TEXT NOT NULL,
                "channel_id" TEXT NOT NULL
              );
              CREATE INDEX IF NOT EXISTS index_xmltv_channels_norm ON xmltv_channels(norm_name);
            "#,
        ),
        M::up(
            r#"
              DELETE FROM channel_http_headers WHERE channel_id NOT IN (SELECT id FROM channels);
              DELETE FROM scheduled_recordings WHERE channel_id NOT IN (SELECT id FROM channels);
            "#,
        ),
        M::up(
            r#"
              ALTER TABLE groups ADD COLUMN locked INTEGER DEFAULT 0;
              CREATE INDEX IF NOT EXISTS index_groups_locked ON groups(locked);
            "#,
        ),
        M::up(
            r#"
              CREATE TABLE IF NOT EXISTS "epg_mappings" (
                "source_id" INTEGER NOT NULL,
                "channel_name" TEXT NOT NULL,
                "xmltv_id" TEXT NOT NULL,
                PRIMARY KEY (source_id, channel_name)
              );
            "#,
        ),
        M::up(
            r#"
              ALTER TABLE channels ADD COLUMN number INTEGER;
              ALTER TABLE channels ADD COLUMN favorite_position INTEGER;
              -- Today's favorites start in the order they were shown in.
              WITH ordered AS (
                SELECT id, ROW_NUMBER() OVER (ORDER BY name, id) AS position
                FROM channels WHERE favorite = 1
              )
              UPDATE channels
              SET favorite_position = (SELECT position FROM ordered WHERE ordered.id = channels.id)
              WHERE favorite = 1;
              CREATE TABLE IF NOT EXISTS "favorite_lists" (
                "id" INTEGER PRIMARY KEY,
                "name" TEXT NOT NULL,
                "position" INTEGER NOT NULL DEFAULT 0
              );
              CREATE TABLE IF NOT EXISTS "favorite_list_items" (
                "list_id" INTEGER NOT NULL,
                "source_id" INTEGER NOT NULL,
                "channel_name" TEXT NOT NULL,
                "position" INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (list_id, source_id, channel_name)
              );
              CREATE TABLE IF NOT EXISTS "epg_alerts" (
                "id" INTEGER PRIMARY KEY,
                "query" TEXT NOT NULL,
                "action" TEXT NOT NULL,
                "created" INTEGER NOT NULL
              );
            "#,
        ),
        M::up(
            r#"
              CREATE TABLE IF NOT EXISTS "epg_alert_applied" (
                "alert_id" INTEGER NOT NULL,
                "programme" TEXT NOT NULL,
                PRIMARY KEY (alert_id, programme)
              );
            "#,
        ),
        M::up(
            r#"
              CREATE TABLE IF NOT EXISTS "watch_progress" (
                "source_id" INTEGER NOT NULL,
                "url" TEXT NOT NULL,
                "position" REAL,
                "duration" REAL,
                "finished" INTEGER NOT NULL DEFAULT 0,
                "updated" INTEGER NOT NULL,
                PRIMARY KEY (source_id, url)
              );
            "#,
        ),
        M::up(
            r#"
              -- The provider's order: ids stay with their channel now.
              ALTER TABLE channels ADD COLUMN position INTEGER;
              ALTER TABLE groups ADD COLUMN position INTEGER;
              -- State of channels and groups a refresh no longer found.
              CREATE TABLE IF NOT EXISTS "lost_state" (
                "id" INTEGER PRIMARY KEY,
                "source_id" INTEGER NOT NULL,
                "is_group" INTEGER NOT NULL,
                "name" TEXT NOT NULL,
                "media_type" INTEGER,
                "favorite" INTEGER NOT NULL DEFAULT 0,
                "favorite_position" INTEGER,
                "last_watched" INTEGER,
                "hidden" INTEGER NOT NULL DEFAULT 0,
                "locked" INTEGER NOT NULL DEFAULT 0,
                "since" INTEGER NOT NULL
              );
              CREATE INDEX IF NOT EXISTS index_lost_state ON lost_state(source_id, is_group, name);
              -- Series whose episodes were loaded since the last refresh.
              CREATE TABLE IF NOT EXISTS "series_loaded" (
                "source_id" INTEGER NOT NULL,
                "series_id" INTEGER NOT NULL,
                PRIMARY KEY (source_id, series_id)
              );
            "#,
        ),
        M::up(
            r#"
              -- Connections the provider allows, as it says itself.
              ALTER TABLE sources ADD COLUMN provider_streams INTEGER;
              -- Why a recording failed.
              ALTER TABLE scheduled_recordings ADD COLUMN error TEXT;
              -- JSON list of the files it wrote, more than one after a dropout.
              ALTER TABLE scheduled_recordings ADD COLUMN files TEXT;
              -- When the user (or a rule) asked for it.
              ALTER TABLE scheduled_recordings ADD COLUMN created INTEGER;
            "#,
        ),
    ]);
    migrations.to_latest(sql)?;
    Ok(())
}

pub fn backup_database(path: String) -> Result<()> {
    // VACUUM INTO refuses to overwrite an existing file,
    // the save dialog already asked the user about overwriting.
    if std::path::Path::new(&path).exists() {
        std::fs::remove_file(&path).context("Failed to overwrite existing backup file")?;
    }
    let sql = get_conn()?;
    sql.execute("VACUUM INTO ?1", params![path])?;
    export_keychain_passwords_to_backup(&path)?;
    Ok(())
}

/// Backups must stay fully portable, so the keychain placeholder is replaced
/// with the real password (plaintext, as in pre-keychain backups) inside the
/// user-chosen backup file. A missing keychain entry becomes an empty
/// password and is logged.
fn export_keychain_passwords_to_backup(path: &str) -> Result<()> {
    let backup = rusqlite::Connection::open(path)
        .context("Failed to open backup file for password export")?;
    let ids: Vec<i64> = backup
        .prepare("SELECT id FROM sources WHERE password = ?")?
        .query_map(params![credentials::KEYCHAIN_PLACEHOLDER], |row| row.get(0))?
        .filter_map(Result::ok)
        .collect();
    for id in ids {
        let password = credentials::get_source_password(id).unwrap_or_else(|| {
            log(format!(
                "No keychain entry for source {id} during backup, exporting empty password"
            ));
            String::new()
        });
        backup.execute(
            "UPDATE sources SET password = ? WHERE id = ?",
            params![password, id],
        )?;
    }
    Ok(())
}

const BACKUP_TABLES: [&str; 16] = [
    "sources",
    "groups",
    "channels",
    "channel_http_headers",
    "seasons",
    "settings",
    "epg",
    "scheduled_recordings",
    "epg_mappings",
    "favorite_lists",
    "favorite_list_items",
    "epg_alerts",
    "epg_alert_applied",
    "watch_progress",
    "lost_state",
    "series_loaded",
];
/// Tables every version had: without them the file is something else.
const FIRST_TABLES: [&str; 4] = ["sources", "groups", "channels", "settings"];

/// Checks a backup and brings it to the current schema, so one from an older
/// version can be restored. Works on a copy: the user's file stays as it is.
fn upgrade_backup(backup: &mut Connection) -> Result<()> {
    for table in FIRST_TABLES {
        let exists: bool = backup
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get::<_, u8>(0),
            )
            .optional()
            .context("File is not a valid SQLite database")?
            .is_some();
        if !exists {
            return Err(anyhow!(
                "File is not a valid streameoIPTV backup, table '{table}' is missing"
            ));
        }
    }
    let version =
        |sql: &Connection| sql.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0));
    let mut current = Connection::open_in_memory()?;
    create_structure(&current)?;
    apply_migrations(&mut current)?;
    let (backup_version, version) = (version(backup)?, version(&current)?);
    if backup_version > version {
        return Err(anyhow!(
            "The backup comes from a newer version of the app (schema v{backup_version}, this one has v{version}). Please update the app first."
        ));
    }
    apply_migrations(backup).context("The backup could not be converted to this version")
}

pub fn restore_database(path: String) -> Result<()> {
    // Next to the database: the copy holds the passwords in plain text, which
    // a shared temp folder is no place for. Deleted again in any case.
    let copy = format!("{}.restore", get_and_create_sqlite_db_path());
    let result = std::fs::copy(&path, &copy)
        .context("Failed to read the backup file")
        .and_then(|_| {
            upgrade_backup(&mut Connection::open(&copy)?)?;
            restore_upgraded(&copy)
        });
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{copy}{suffix}"));
    }
    if result.is_ok() {
        // Backups carry plaintext passwords; move them into this machine's
        // keychain (best-effort, failures leave the rows untouched).
        credentials::migrate_passwords_to_keychain();
    }
    result
}

fn restore_upgraded(path: &str) -> Result<()> {
    let mut sql = get_conn()?;
    // ATTACH cannot run inside a transaction, so attach first,
    // then wipe + copy atomically in a single transaction.
    sql.execute("ATTACH DATABASE ?1 AS backup", params![path])?;
    let result = restore_from_attached(&mut sql);
    _ = sql
        .execute("DETACH DATABASE backup", params![])
        .map_err(|e| log(format!("{:?}", e)));
    result
}

fn restore_from_attached(sql: &mut Connection) -> Result<()> {
    let tx = sql.transaction()?;
    // Delete children first, insert parents first (FK order).
    for table in BACKUP_TABLES.iter().rev() {
        tx.execute(&format!("DELETE FROM {table}"), params![])?;
    }
    for table in BACKUP_TABLES {
        // By name: the order depends on the versions a database went through.
        let columns: Vec<String> = tx
            .prepare("SELECT '\"' || name || '\"' FROM pragma_table_info(?)")?
            .query_map(params![table], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let columns = columns.join(", ");
        tx.execute(
            &format!("INSERT INTO {table} ({columns}) SELECT {columns} FROM backup.{table}"),
            params![],
        )?;
    }
    tx.execute("ANALYZE;", params![])?;
    tx.commit()?;
    Ok(())
}

pub fn drop_db() -> Result<()> {
    let sql = get_conn()?;
    sql.execute_batch(
        "DROP TABLE channels; DROP TABLE groups; DROP TABLE sources; DROP TABLE settings;",
    )?;
    Ok(())
}

pub fn create_or_find_source_by_name(tx: &Transaction, source: &Source) -> Result<i64> {
    let id: Option<i64> = tx
        .query_row(
            "SELECT id FROM sources WHERE name = ?1",
            params![source.name],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = id {
        return Ok(id);
    }
    tx.execute(
    "INSERT INTO sources (name, source_type, url, username, password, use_tvg_id, user_agent, max_streams, last_updated) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    params![source.name, { source.source_type }, source.url, source.username, source.password, source.use_tvg_id, source.user_agent, source.max_streams, chrono::Utc::now().timestamp()],
    )?;
    let id = tx.last_insert_rowid();
    // Best-effort: move the password into the OS keychain now that the row id
    // is known. On keychain failure the plaintext insert above stays as-is.
    let db_password = credentials::password_for_db(Some(id), source.password.clone());
    if db_password != source.password {
        tx.execute(
            "UPDATE sources SET password = ? WHERE id = ?",
            params![db_password, id],
        )?;
    }
    Ok(id)
}

pub fn insert_season(tx: &Transaction, season: Season) -> Result<i64> {
    tx.execute(
        r#"
        INSERT INTO seasons (name, image, series_id, season_number, source_id)
        VALUES (?, ?, ?, ?, ?)
        ON CONFLICT (series_id, season_number, source_id)
        DO UPDATE SET
          image = excluded.image,
          name = excluded.name
        "#,
        params![
            season.name,
            season.image,
            season.series_id,
            season.season_number,
            season.source_id,
        ],
    )?;
    Ok(tx.query_row(
        r#"
        SELECT id
        FROM seasons
        WHERE series_id = ?
        AND season_number = ?
        AND source_id = ?
      "#,
        params![season.series_id, season.season_number, season.source_id],
        |r| r.get(0),
    )?)
}

pub fn insert_channel(tx: &Transaction, channel: Channel) -> Result<()> {
    tx.execute(
        r#"
INSERT INTO channels (name, group_id, image, url, source_id, media_type, series_id, favorite, stream_id, tv_archive, season_id, episode_num, epg_channel_id, number)
VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
ON CONFLICT (name, source_id, url, series_id, season_id)
DO UPDATE SET
    url = excluded.url,
    media_type = excluded.media_type,
    stream_id = excluded.stream_id,
    image = excluded.image,
    series_id = excluded.series_id,
    tv_archive = excluded.tv_archive,
    season_id = excluded.season_id,
    epg_channel_id = excluded.epg_channel_id,
    number = excluded.number;
"#,
        params![
            channel.name,
            channel.group_id,
            channel.image,
            channel.url,
            channel.source_id,
            { channel.media_type },
            channel.series_id,
            channel.favorite,
            channel.stream_id,
            channel.tv_archive,
            channel.season_id,
            channel.episode_num,
            channel.epg_channel_id,
            channel.number
        ],
    )?;
    Ok(())
}

pub fn insert_channel_headers(tx: &Transaction, headers: ChannelHttpHeaders) -> Result<()> {
    tx.execute(
        r#"
INSERT OR IGNORE INTO channel_http_headers (channel_id, referrer, user_agent, http_origin, ignore_ssl)
VALUES (?, ?, ?, ?, ?);
"#,
        params![
            headers.channel_id,
            headers.referrer,
            headers.user_agent,
            headers.http_origin,
            headers.ignore_ssl
        ],
    )?;
    Ok(())
}

fn get_or_insert_group(
    tx: &Transaction,
    group: &str,
    image: &Option<String>,
    source_id: &i64,
    media_type: u8,
) -> Result<i64> {
    let rows_changed = tx.execute(
        r#"
        INSERT OR IGNORE INTO groups (name, image, source_id, media_type)
        VALUES (?, ?, ?, ?);
        "#,
        params![group, &image, source_id, media_type],
    )?;
    if rows_changed == 0 {
        return Ok(tx.query_row(
            "SELECT id FROM groups WHERE name = ? and source_id = ?",
            params![group, source_id],
            |row| row.get::<_, i64>("id"),
        )?);
    }
    Ok(tx.last_insert_rowid())
}

pub fn set_channel_group_id(
    groups: &mut HashMap<String, i64>,
    channel: &mut Channel,
    tx: &Transaction,
    source_id: &i64,
) -> Result<()> {
    if channel.group.is_none() {
        return Ok(());
    }
    if !groups.contains_key(channel.group.as_ref().unwrap()) {
        let id = get_or_insert_group(
            tx,
            channel.group.as_ref().unwrap(),
            &channel.image,
            source_id,
            channel.media_type,
        )?;
        groups.insert(channel.group.clone().unwrap(), id);
        channel.group_id = Some(id);
    } else {
        channel.group_id = groups
            .get(channel.group.as_ref().unwrap())
            .map(|x| x.to_owned());
    }
    Ok(())
}

pub fn get_channel_headers_by_id(id: i64) -> Result<Option<ChannelHttpHeaders>> {
    let sql = get_conn()?;
    let headers = sql
        .query_row(
            "SELECT * FROM channel_http_headers WHERE channel_id = ?",
            params![id],
            row_to_channel_headers,
        )
        .optional()?;
    Ok(headers)
}

fn row_to_channel_headers(row: &Row) -> Result<ChannelHttpHeaders, rusqlite::Error> {
    Ok(ChannelHttpHeaders {
        id: row.get("id")?,
        channel_id: row.get("channel_id")?,
        http_origin: row.get("http_origin")?,
        referrer: row.get("referrer")?,
        user_agent: row.get("user_agent")?,
        ignore_ssl: row.get("ignore_ssl")?,
    })
}

pub fn get_settings() -> Result<HashMap<String, String>> {
    let sql = get_conn()?;
    let map = sql
        .prepare("SELECT key, value FROM Settings")?
        .query_map([], |row| {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;
            Ok((key, value))
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(map)
}

pub fn update_settings(map: HashMap<String, Option<String>>) -> Result<()> {
    let mut sql: PooledConnection<SqliteConnectionManager> = get_conn()?;
    let tx = sql.transaction()?;
    for (key, value) in map {
        tx.execute(
            r#"
            INSERT INTO Settings (key, value)
            VALUES (?1, ?2)
            ON CONFLICT(key) DO UPDATE SET value = ?2
            "#,
            params![key, value],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Episodes stay known once their series was opened. They are listed inside
/// it, and where they were put (favorites, history), not among everything.
fn lists_no_episodes(filters: &Filters) -> bool {
    filters.series_id.is_none()
        && matches!(filters.view_type, view_type::ALL | view_type::CATEGORIES)
}

pub fn search(filters: Filters) -> Result<Vec<Channel>> {
    if filters.continue_watching {
        return continue_watching_on(&*get_conn()?, &filters);
    }
    if filters.view_type == view_type::CATEGORIES
        && filters.group_id.is_none()
        && filters.series_id.is_none()
    {
        return search_group(filters);
    }
    if filters.view_type == view_type::HIDDEN {
        return search_hidden(filters);
    }
    if filters.series_id.is_some() && filters.season.is_none() {
        return search_series(filters);
    }
    let sql = get_conn()?;
    let offset = page_offset(filters.page);
    let no_episodes = lists_no_episodes(&filters);
    let media_types = match filters.series_id.is_some() {
        true => vec![1],
        false => filters.media_types.clone().unwrap(),
    };
    let query = filters.query.unwrap_or("".to_string());
    let keywords: Vec<String> = match filters.use_keywords {
        true => query
            .split(" ")
            .map(|f| format!("%{f}%").to_string())
            .collect(),
        false => vec![format!("%{query}%")],
    };
    let mut sql_query = format!(
        r#"
        SELECT *, {WATCH_PROGRESS_COLUMNS} FROM CHANNELS
        WHERE ({})
        AND media_type IN ({})
        AND source_id IN ({})
        AND url IS NOT NULL
        AND hidden = 0"#,
        get_keywords_sql(keywords.len()),
        generate_placeholders(media_types.len()),
        generate_placeholders(filters.source_ids.len()),
    );
    if !filters.show_locked {
        sql_query += NOT_IN_LOCKED_GROUP;
    }
    let country_patterns = country_like_patterns(filters.country.as_deref());
    sql_query += &country_sql(country_patterns.len());
    let mut baked_params = 2;
    // A favorites list holds (source, name) pairs, so it survives refreshes;
    // its id is an integer and goes into the SQL directly.
    let favorite_list = filters
        .favorite_list
        .filter(|_| filters.view_type == view_type::FAVORITES && filters.series_id.is_none());
    if let Some(list) = favorite_list {
        sql_query += &format!(
            "\nAND EXISTS (SELECT 1 FROM favorite_list_items f WHERE f.list_id = {list} AND f.source_id = channels.source_id AND f.channel_name = channels.name)"
        );
    } else if filters.view_type == view_type::FAVORITES && filters.series_id.is_none() {
        sql_query += "\nAND favorite = 1";
    }

    if filters.series_id.is_some() {
        sql_query += "\nAND series_id = ?";
        baked_params += 1;
    } else if filters.group_id.is_some() {
        sql_query += "\nAND group_id = ?";
        baked_params += 1;
    }
    if no_episodes {
        sql_query += "\nAND series_id IS NULL";
    }
    if filters.season.is_some() {
        sql_query += "\nAND season_id = ?";
        baked_params += 1;
    }
    let order = match filters.sort {
        sort_type::ALPHABETICAL_DESC => "DESC",
        _ => "ASC",
    };
    if filters.view_type == view_type::HISTORY {
        sql_query += "\nAND last_watched IS NOT NULL";
        sql_query += "\nORDER BY last_watched DESC";
    } else if filters.season.is_some() {
        sql_query += &format!("\nORDER BY episode_num {0}, name {0}", order)
    } else if filters.sort == sort_type::CUSTOM && filters.view_type == view_type::FAVORITES {
        sql_query += &match favorite_list {
            Some(list) => format!(
                "\nORDER BY (SELECT f.position FROM favorite_list_items f WHERE f.list_id = {list} AND f.source_id = channels.source_id AND f.channel_name = channels.name), name"
            ),
            None => "\nORDER BY favorite_position IS NULL, favorite_position, name".to_string(),
        };
    } else if filters.sort == sort_type::NUMBER {
        sql_query += "\nORDER BY number IS NULL, number, name";
    } else if matches!(filters.sort, sort_type::CUSTOM | sort_type::PROVIDER) {
        // Only favorites have an own order: elsewhere, the provider's.
        sql_query += PROVIDER_ORDER;
    } else {
        sql_query += &format!("\nORDER BY name {}", order);
    }
    sql_query += "\nLIMIT ?, ?";
    let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(
        baked_params
            + media_types.len()
            + filters.source_ids.len()
            + keywords.len()
            + country_patterns.len(),
    );
    params.extend(to_to_sql(&keywords));
    params.extend(to_to_sql(&media_types));
    params.extend(to_to_sql(&filters.source_ids));
    params.extend(to_to_sql(&country_patterns));
    if let Some(ref series_id) = filters.series_id {
        params.push(series_id);
    } else if let Some(ref group) = filters.group_id {
        params.push(group);
    }
    if let Some(ref season) = filters.season {
        params.push(season);
    }
    params.push(&offset);
    params.push(&PAGE_SIZE);
    let channels: Vec<Channel> = sql
        .prepare(&sql_query)?
        .query_map(params_from_iter(params), row_to_channel)?
        .filter_map(Result::ok)
        .collect();
    Ok(channels)
}

fn search_series(filters: Filters) -> Result<Vec<Channel>> {
    let sql = get_conn()?;
    let offset = page_offset(filters.page);
    let query = filters.query.unwrap_or("".to_string());
    let keywords: Vec<String> = match filters.use_keywords {
        true => query
            .split(" ")
            .map(|f| format!("%{f}%").to_string())
            .collect(),
        false => vec![format!("%{query}%")],
    };
    let mut sql_query = format!(
        r#"
      SELECT *
      FROM seasons
      WHERE ({})
      AND source_id = ?
      AND series_id = ?
      "#,
        get_keywords_sql(keywords.len()),
    );
    let order = match filters.sort {
        sort_type::ALPHABETICAL_DESC => "DESC",
        _ => "ASC",
    };
    sql_query += &format!("\nORDER BY season_number {}", order);
    sql_query += "\nLIMIT ?, ?";
    let mut params: Vec<&dyn rusqlite::ToSql> =
        Vec::with_capacity(2 + filters.source_ids.len() + keywords.len());
    params.extend(to_to_sql(&keywords));
    params.push(filters.source_ids.first().context("no source ids")?);
    params.push(filters.series_id.as_ref().context("no series id")?);
    params.push(&offset);
    params.push(&PAGE_SIZE);
    let channels: Vec<Channel> = sql
        .prepare(&sql_query)?
        .query_map(params_from_iter(params), season_row_to_channel)?
        .filter_map(Result::ok)
        .collect();
    Ok(channels)
}

fn season_row_to_channel(row: &Row) -> std::result::Result<Channel, rusqlite::Error> {
    Ok(Channel {
        number: None,
        watch_position: None,
        watch_duration: None,
        watch_finished: None,
        id: row.get("id")?,
        image: row.get("image")?,
        favorite: false,
        group: None,
        group_id: None,
        media_type: media_type::SEASON,
        name: row.get("name")?,
        series_id: row.get("series_id")?,
        season_id: None,
        source_id: None,
        stream_id: None,
        tv_archive: None,
        url: None,
        episode_num: None,
        hidden: Some(false),
        epg_channel_id: None,
    })
}

use crate::bulk_action_type;

fn get_action_params(action: u8) -> Result<(&'static str, u8)> {
    match action {
        bulk_action_type::HIDE => Ok((bulk_action_type::FIELD_HIDDEN, 1)),
        bulk_action_type::UNHIDE => Ok((bulk_action_type::FIELD_HIDDEN, 0)),
        bulk_action_type::FAVORITE => Ok((bulk_action_type::FIELD_FAVORITE, 1)),
        bulk_action_type::UNFAVORITE => Ok((bulk_action_type::FIELD_FAVORITE, 0)),
        _ => Err(anyhow!("Invalid action")),
    }
}

pub fn bulk_update(filters: Filters, action: u8) -> Result<()> {
    if filters.series_id.is_some() && filters.season.is_none() {
        return Ok(());
    }

    let (field, value) = get_action_params(action)?;

    let query = filters.query.as_deref().unwrap_or("");
    let keywords: Vec<String> = match filters.use_keywords {
        true => query
            .split(" ")
            .map(|f| format!("%{f}%").to_string())
            .collect(),
        false => vec![format!("%{query}%")],
    };

    if filters.view_type == view_type::CATEGORIES
        && filters.group_id.is_none()
        && filters.series_id.is_none()
    {
        return apply_bulk_categories(&filters, field, value, &keywords);
    }

    if filters.view_type == view_type::HIDDEN {
        return apply_bulk_hidden(&filters, field, value, &keywords);
    }

    apply_bulk_channels(&filters, field, value, &keywords)
}

fn apply_bulk_categories(
    filters: &Filters,
    field: &str,
    value: u8,
    keywords: &[String],
) -> Result<()> {
    if field == bulk_action_type::FIELD_FAVORITE {
        return Ok(());
    }

    let sql = get_conn()?;
    let media_types = filters
        .media_types
        .as_ref()
        .context("media types not found")?;

    let mut sql_query = format!(
        r#"
        UPDATE groups
        SET {} = {}
        WHERE ({})
        AND source_id in ({})
        AND (media_type IS NULL OR media_type in ({}))
        "#,
        field,
        value,
        get_keywords_sql(keywords.len()),
        generate_placeholders(filters.source_ids.len()),
        generate_placeholders(media_types.len())
    );

    sql_query += "\nAND hidden = 0";

    let mut params: Vec<&dyn rusqlite::ToSql> =
        Vec::with_capacity(keywords.len() + filters.source_ids.len() + media_types.len());
    params.extend(to_to_sql(keywords));
    params.extend(to_to_sql(&filters.source_ids));
    params.extend(to_to_sql(media_types));

    sql.execute(&sql_query, params_from_iter(params))?;
    Ok(())
}

/// Movies and episodes that were not watched to the end, latest first. Of a
/// series only the episode watched last.
fn continue_watching_on(sql: &Connection, filters: &Filters) -> Result<Vec<Channel>> {
    let query = format!("%{}%", filters.query.as_deref().unwrap_or_default());
    let mut sql_query = format!(
        r#"
        SELECT channels.*, {WATCH_PROGRESS_COLUMNS}
        FROM channels
        JOIN (
          SELECT c.id AS latest_id, w.updated AS updated, ROW_NUMBER() OVER (
            PARTITION BY c.source_id, COALESCE(c.series_id, -c.id) ORDER BY w.updated DESC
          ) AS n
          FROM watch_progress w
          JOIN channels c ON c.source_id = w.source_id AND c.url = w.url
          WHERE w.finished = 0 AND w.position IS NOT NULL
          AND c.media_type = {movie} AND COALESCE(c.hidden, 0) = 0
        ) ON latest_id = channels.id AND n = 1
        WHERE name LIKE ? AND source_id IN ({sources})"#,
        movie = media_type::MOVIE,
        sources = generate_placeholders(filters.source_ids.len()),
    );
    if !filters.show_locked {
        sql_query += NOT_IN_LOCKED_GROUP;
        // Episodes have no group of their own, their series has.
        sql_query += &format!(
            r#"
            AND NOT EXISTS (
              SELECT 1 FROM channels s JOIN groups g ON g.id = s.group_id
              WHERE g.locked = 1 AND s.media_type = {}
              AND s.source_id = channels.source_id
              AND s.url = CAST(channels.series_id AS TEXT)
            )"#,
            media_type::SERIE
        );
    }
    sql_query += "\nORDER BY updated DESC, id LIMIT ?, ?";
    let offset = page_offset(filters.page);
    let mut params: Vec<&dyn rusqlite::ToSql> = vec![&query];
    params.extend(to_to_sql(&filters.source_ids));
    params.push(&offset);
    params.push(&PAGE_SIZE);
    let channels = sql
        .prepare(&sql_query)?
        .query_map(params_from_iter(params), row_to_channel)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(channels)
}

/// A movie or episode by its stored address.
pub fn get_vod_by_url(source_id: i64, url: &str) -> Result<Option<Channel>> {
    Ok(get_conn()?
        .query_row(
            "SELECT * FROM channels WHERE source_id = ? AND url = ? AND media_type = ? LIMIT 1",
            params![source_id, url, media_type::MOVIE],
            row_to_channel,
        )
        .optional()?)
}

/// The series an episode belongs to.
pub fn get_series_of(episode: &Channel) -> Result<Option<Channel>> {
    let (Some(series_id), Some(source_id)) = (episode.series_id, episode.source_id) else {
        return Ok(None);
    };
    Ok(get_conn()?
        .query_row(
            "SELECT * FROM channels WHERE source_id = ? AND url = ? AND media_type = ? LIMIT 1",
            params![source_id, series_id.to_string(), media_type::SERIE],
            row_to_channel,
        )
        .optional()?)
}

/// What keeps the content of locked groups out of the hidden view.
fn hidden_locks(show_locked: bool) -> (&'static str, &'static str) {
    if show_locked {
        ("", "")
    } else {
        (NOT_IN_LOCKED_GROUP, GROUP_NOT_LOCKED)
    }
}

fn apply_bulk_hidden(filters: &Filters, field: &str, value: u8, keywords: &[String]) -> Result<()> {
    let sql = get_conn()?;
    let (channel_lock, group_lock) = hidden_locks(filters.show_locked);
    let media_types = match filters.series_id.is_some() {
        true => vec![1],
        false => filters
            .media_types
            .clone()
            .context("media types not found")?,
    };

    let mut params: Vec<&dyn rusqlite::ToSql> = Vec::new();

    let sql_query_channels = format!(
        r#"
        UPDATE channels
        SET {} = {}
        WHERE ({})
        AND media_type IN ({})
        AND source_id IN ({})
        AND url IS NOT NULL
        AND hidden = 1{}
        "#,
        field,
        value,
        get_keywords_sql(keywords.len()),
        generate_placeholders(media_types.len()),
        generate_placeholders(filters.source_ids.len()),
        channel_lock
    );
    params.extend(to_to_sql(keywords));
    params.extend(to_to_sql(&media_types));
    params.extend(to_to_sql(&filters.source_ids));

    sql.execute(&sql_query_channels, params_from_iter(params))?;

    if field != bulk_action_type::FIELD_FAVORITE {
        let mut params_groups: Vec<&dyn rusqlite::ToSql> = Vec::new();
        let sql_query_groups = format!(
            r#"
            UPDATE groups
            SET {} = {}
            WHERE ({})
            AND source_id IN ({})
            AND (media_type IS NULL OR media_type IN ({}))
            AND hidden = 1{}
            "#,
            field,
            value,
            get_keywords_sql(keywords.len()),
            generate_placeholders(filters.source_ids.len()),
            generate_placeholders(media_types.len()),
            group_lock
        );
        params_groups.extend(to_to_sql(keywords));
        params_groups.extend(to_to_sql(&filters.source_ids));
        params_groups.extend(to_to_sql(&media_types));
        sql.execute(&sql_query_groups, params_from_iter(params_groups))?;
    }
    Ok(())
}

fn apply_bulk_channels(
    filters: &Filters,
    field: &str,
    value: u8,
    keywords: &[String],
) -> Result<()> {
    let sql = get_conn()?;
    let media_types = match filters.series_id.is_some() {
        true => vec![1],
        false => filters
            .media_types
            .clone()
            .context("media types not found")?,
    };

    let mut sql_query = format!(
        r#"
        UPDATE channels
        SET {} = {}
        WHERE ({})
        AND media_type IN ({})
        AND source_id IN ({})
        AND url IS NOT NULL
        AND hidden = 0"#,
        field,
        value,
        get_keywords_sql(keywords.len()),
        generate_placeholders(media_types.len()),
        generate_placeholders(filters.source_ids.len()),
    );
    if !filters.show_locked {
        // Bulk actions only touch what the user can see.
        sql_query += NOT_IN_LOCKED_GROUP;
    }

    if filters.view_type == view_type::FAVORITES && filters.series_id.is_none() {
        sql_query += "\nAND favorite = 1";
    }

    if filters.series_id.is_some() {
        sql_query += "\nAND series_id = ?";
    } else if filters.group_id.is_some() {
        sql_query += "\nAND group_id = ?";
    }
    if lists_no_episodes(filters) {
        sql_query += "\nAND series_id IS NULL";
    }
    if filters.season.is_some() {
        sql_query += "\nAND season_id = ?";
    }

    if filters.view_type == view_type::HISTORY {
        sql_query += "\nAND last_watched IS NOT NULL";
    }

    let mut params: Vec<&dyn rusqlite::ToSql> =
        Vec::with_capacity(media_types.len() + filters.source_ids.len() + keywords.len() + 3);
    params.extend(to_to_sql(keywords));
    params.extend(to_to_sql(&media_types));
    params.extend(to_to_sql(&filters.source_ids));
    if let Some(ref series_id) = filters.series_id {
        params.push(series_id);
    } else if let Some(ref group) = filters.group_id {
        params.push(group);
    }
    if let Some(ref season) = filters.season {
        params.push(season);
    }

    sql.execute(&sql_query, params_from_iter(params))?;
    Ok(())
}

fn search_hidden(filters: Filters) -> Result<Vec<Channel>> {
    search_hidden_on(&*get_conn()?, filters)
}

fn search_hidden_on(sql: &Connection, filters: Filters) -> Result<Vec<Channel>> {
    let (channel_lock, group_lock) = hidden_locks(filters.show_locked);
    let offset = page_offset(filters.page);

    let media_types = match filters.series_id.is_some() {
        true => vec![1],
        false => filters.media_types.clone().unwrap(),
    };

    let query = filters.query.unwrap_or("".to_string());
    let keywords: Vec<String> = match filters.use_keywords {
        true => query
            .split(" ")
            .map(|f| format!("%{f}%").to_string())
            .collect(),
        false => vec![format!("%{query}%")],
    };

    let keywords_sql = get_keywords_sql(keywords.len());
    let media_placeholders = generate_placeholders(media_types.len());
    let source_placeholders = generate_placeholders(filters.source_ids.len());

    let sql_query = format!(
        r#"
        SELECT id, image, name, source_id, stream_id, tv_archive, url, episode_num, hidden, media_type, group_id, season_id, favorite, epg_channel_id, number
        FROM channels
        WHERE ({})
        AND media_type IN ({})
        AND source_id IN ({})
        AND hidden = 1{}
        UNION ALL
        SELECT id, image, name, source_id, NULL, NULL, NULL, NULL, hidden, {}, NULL, NULL, 0, NULL, NULL
        FROM groups
        WHERE ({})
        AND source_id IN ({})
        AND (media_type IS NULL OR media_type IN ({}))
        AND hidden = 1{}
        ORDER BY name ASC
        LIMIT ?, ?
        "#,
        keywords_sql,
        media_placeholders,
        source_placeholders,
        channel_lock,
        media_type::GROUP,
        keywords_sql,
        source_placeholders,
        media_placeholders,
        group_lock
    );

    let mut params: Vec<&dyn rusqlite::ToSql> = Vec::new();

    // Channels params
    params.extend(to_to_sql(&keywords));
    params.extend(to_to_sql(&media_types));
    params.extend(to_to_sql(&filters.source_ids));

    // Groups params
    params.extend(to_to_sql(&keywords));
    params.extend(to_to_sql(&filters.source_ids));
    params.extend(to_to_sql(&media_types));

    params.push(&offset);
    params.push(&PAGE_SIZE);

    // A row that cannot be read is a mistake in the query, not in the data:
    // skipping it silently once left this view empty.
    let channels: Vec<Channel> = sql
        .prepare(&sql_query)?
        .query_map(params_from_iter(params), row_to_channel)?
        .collect::<rusqlite::Result<_>>()?;

    Ok(channels)
}

fn to_to_sql<T: rusqlite::ToSql>(values: &[T]) -> Vec<&dyn rusqlite::ToSql> {
    values.iter().map(|x| x as &dyn rusqlite::ToSql).collect()
}

fn get_keywords_sql(size: usize) -> String {
    std::iter::repeat_n("name LIKE ?", size)
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn generate_placeholders(size: usize) -> String {
    std::iter::repeat_n("?", size).collect::<Vec<_>>().join(",")
}

/// Notes that the episodes of a series are complete until the next refresh.
/// Seasons the provider no longer has are removed.
pub fn set_series_loaded(tx: &Transaction, series_id: u64, source_id: i64) -> Result<()> {
    tx.execute(
        r#"
        DELETE FROM seasons WHERE source_id = ?1 AND series_id = ?2
        AND id NOT IN (SELECT season_id FROM channels WHERE source_id = ?1 AND series_id = ?2 AND season_id IS NOT NULL)
        "#,
        params![source_id, series_id],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO series_loaded (source_id, series_id) VALUES (?, ?)",
        params![source_id, series_id],
    )?;
    Ok(())
}

/// Whether the episodes of a series were loaded since the last refresh. Rows
/// alone do not tell: half-watched episodes stay across refreshes.
pub fn series_has_episodes(series_id: u64, source_id: i64) -> Result<bool> {
    let sql = get_conn()?;
    let series_exists = sql
        .query_row(
            r#"
      SELECT 1
      FROM series_loaded
      WHERE series_id = ? AND source_id = ?
    "#,
            params![series_id, source_id],
            |row| row.get::<_, u8>(0),
        )
        .optional()?
        .is_some();
    Ok(series_exists)
}

fn to_sql_like(query: Option<String>) -> String {
    query.map(|x| format!("%{x}%")).unwrap_or("%".to_string())
}

pub fn search_group(filters: Filters) -> Result<Vec<Channel>> {
    let sql = get_conn()?;
    let offset = page_offset(filters.page);
    let query = filters.query.unwrap_or("".to_string());
    let media_types = filters.media_types.context("no media types")?;
    let keywords: Vec<String> = match filters.use_keywords {
        true => query
            .split(" ")
            .map(|f| format!("%{f}%").to_string())
            .collect(),
        false => vec![format!("%{query}%")],
    };
    let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(2 + filters.source_ids.len());
    let mut sql_query = format!(
        r#"
        SELECT *
        FROM groups
        WHERE ({})
        AND source_id in ({})
        AND (media_type IS NULL OR media_type in ({}))
    "#,
        get_keywords_sql(keywords.len()),
        generate_placeholders(filters.source_ids.len()),
        generate_placeholders(media_types.len())
    );
    sql_query += "\nAND hidden = 0";
    if !filters.show_locked {
        sql_query += GROUP_NOT_LOCKED;
    }
    let country_patterns = country_like_patterns(filters.country.as_deref());
    sql_query += &country_sql(country_patterns.len());
    if filters.sort != sort_type::PROVIDER {
        let order = match filters.sort {
            sort_type::ALPHABETICAL_ASC => "ASC",
            sort_type::ALPHABETICAL_DESC => "DESC",
            _ => "ASC",
        };
        sql_query += &format!("\nORDER BY name {}", order);
    } else {
        sql_query += PROVIDER_ORDER;
    }
    sql_query += "\nLIMIT ?, ?";
    params.extend(to_to_sql(&keywords));
    params.extend(to_to_sql(&filters.source_ids));
    params.extend(to_to_sql(&media_types));
    params.extend(to_to_sql(&country_patterns));
    params.push(&offset);
    params.push(&PAGE_SIZE);
    let channels: Vec<Channel> = sql
        .prepare(&sql_query)?
        .query_map(params_from_iter(params), row_to_group)?
        .filter_map(Result::ok)
        .collect();
    Ok(channels)
}

fn row_to_group(row: &Row) -> std::result::Result<Channel, rusqlite::Error> {
    let channel = Channel {
        number: None,
        watch_position: None,
        watch_duration: None,
        watch_finished: None,
        id: row.get("id")?,
        name: row.get("name")?,
        group: None,
        image: row.get("image")?,
        media_type: media_type::GROUP,
        url: None,
        series_id: None,
        group_id: None,
        favorite: false,
        source_id: row.get("source_id")?,
        stream_id: None,
        tv_archive: None,
        season_id: None,
        episode_num: None,
        hidden: row.get("hidden")?,
        epg_channel_id: None,
    };
    Ok(channel)
}

fn row_to_channel(row: &Row) -> std::result::Result<Channel, rusqlite::Error> {
    let channel = Channel {
        number: row.get("number").unwrap_or(None),
        // Only queries with WATCH_PROGRESS_COLUMNS have these.
        watch_position: row.get("watch_position").unwrap_or(None),
        watch_duration: row.get("watch_duration").unwrap_or(None),
        watch_finished: row.get("watch_finished").unwrap_or(None),
        id: row.get("id")?,
        name: row.get("name")?,
        group_id: row.get("group_id")?,
        image: row.get("image")?,
        media_type: row.get("media_type")?,
        source_id: row.get("source_id")?,
        url: row.get("url")?,
        favorite: row.get::<_, Option<bool>>("favorite")?.unwrap_or(false),
        episode_num: row.get("episode_num")?,
        series_id: None,
        group: None,
        stream_id: row.get("stream_id")?,
        tv_archive: row.get("tv_archive")?,
        season_id: row.get("season_id")?,
        hidden: row.get("hidden")?,
        epg_channel_id: row.get("epg_channel_id")?,
    };
    Ok(channel)
}

pub fn delete_channels_by_source(tx: &Transaction, source_id: i64) -> Result<()> {
    // Foreign keys are not enforced in this database, so ON DELETE CASCADE
    // never fires. Without this, the headers of deleted channels would stay
    // behind and attach themselves to the next channel that reuses the id.
    tx.execute(
        "DELETE FROM channel_http_headers WHERE channel_id IN (SELECT id FROM channels WHERE source_id = ?)",
        params![source_id],
    )?;
    tx.execute(
        r#"
        DELETE FROM channels
        WHERE source_id = ?
    "#,
        params![source_id.to_string()],
    )?;
    Ok(())
}

pub fn delete_seasons_by_source(tx: &Transaction, source_id: i64) -> Result<()> {
    tx.execute(
        r#"
        DELETE FROM seasons
        WHERE source_id = ?
    "#,
        params![source_id],
    )?;
    Ok(())
}

pub fn delete_groups_by_source(tx: &Transaction, source_id: i64) -> Result<()> {
    tx.execute(
        r#"
        DELETE FROM groups
        WHERE source_id = ?
    "#,
        params!(source_id),
    )?;
    Ok(())
}

pub fn delete_source(id: i64) -> Result<()> {
    // One transaction, so a crash midway cannot leave a half-deleted source.
    do_tx(|tx| {
        tx.execute(
            "DELETE FROM scheduled_recordings WHERE channel_id IN (SELECT id FROM channels WHERE source_id = ?)",
            params![id],
        )?;
        delete_channels_by_source(tx, id)?;
        delete_groups_by_source(tx, id)?;
        delete_seasons_by_source(tx, id)?;
        tx.execute("DELETE FROM epg_mappings WHERE source_id = ?", params![id])?;
        tx.execute(
            "DELETE FROM favorite_list_items WHERE source_id = ?",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM watch_progress WHERE source_id = ?",
            params![id],
        )?;
        tx.execute("DELETE FROM lost_state WHERE source_id = ?", params![id])?;
        tx.execute("DELETE FROM series_loaded WHERE source_id = ?", params![id])?;
        let count = tx.execute("DELETE FROM sources WHERE id = ?", params![id])?;
        if count != 1 {
            return Err(anyhow!("No sources were deleted"));
        }
        Ok(())
    })?;
    credentials::delete_source_password(id);
    get_conn()?.execute("ANALYZE;", params![])?;
    checkpoint_wal();
    Ok(())
}

pub fn get_channel_count_by_source(id: i64) -> Result<u64> {
    let sql = get_conn()?;
    let count = sql.query_row(
        "SELECT COUNT(*) FROM channels WHERE source_id = ?",
        params![id],
        |row| row.get::<_, u64>(0),
    )?;
    Ok(count)
}

pub fn source_name_exists(name: &str) -> Result<bool> {
    let sql = get_conn()?;
    Ok(sql
        .query_row(
            r#"
    SELECT 1
    FROM sources
    WHERE name = ?1
    "#,
            [name],
            |row| row.get::<_, u8>(0),
        )
        .optional()?
        .is_some())
}

pub fn favorite_channel(channel_id: i64, favorite: bool) -> Result<()> {
    let sql = get_conn()?;
    // A new favorite goes to the end of the own order.
    sql.execute(
        r#"
        UPDATE channels
        SET favorite = ?1,
            favorite_position = CASE WHEN ?1 THEN
              (SELECT COALESCE(MAX(favorite_position), 0) + 1 FROM channels WHERE favorite = 1)
            ELSE NULL END
        WHERE id = ?2
    "#,
        params![favorite, channel_id],
    )?;
    Ok(())
}

/// All favorited channels with their group name resolved, for the M3U export.
/// Mirrors the Favorites view filters (favorite = 1, not hidden, has a url).
pub fn get_favorites_for_export() -> Result<Vec<Channel>> {
    let sql = get_conn()?;
    let channels: Vec<Channel> = sql
        .prepare(
            r#"
        SELECT channels.*, groups.name AS group_name
        FROM channels
        LEFT JOIN groups ON groups.id = channels.group_id
        WHERE channels.favorite = 1
        AND channels.url IS NOT NULL
        AND channels.hidden = 0
        ORDER BY channels.name
    "#,
        )?
        .query_map([], |row| {
            let mut channel = row_to_channel(row)?;
            channel.group = row.get("group_name")?;
            Ok(channel)
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(channels)
}

pub fn hide_channel(channel_id: i64, hidden: bool) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
        UPDATE channels
        SET hidden = ?1
        WHERE id = ?2
    "#,
        params![hidden, channel_id],
    )?;
    Ok(())
}

pub fn hide_group(group_id: i64, hidden: bool) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
        UPDATE groups
        SET hidden = ?1
        WHERE id = ?2
    "#,
        params![hidden, group_id],
    )?;
    Ok(())
}

pub fn remove_last_watched(channel_id: i64) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
        UPDATE channels
        SET last_watched = NULL
        WHERE id = ?1
    "#,
        params![channel_id],
    )?;
    Ok(())
}

pub fn get_sources() -> Result<Vec<Source>> {
    let sql = get_conn()?;
    let sources: Vec<Source> = sql
        .prepare("SELECT * FROM sources")?
        .query_map([], row_to_source)?
        .filter_map(Result::ok)
        .collect();
    Ok(sources)
}

pub fn get_sources_by_type(source_type: u8) -> Result<Vec<Source>> {
    let sql = get_conn()?;
    let sources: Vec<Source> = sql
        .prepare("SELECT * FROM sources WHERE source_type = ?")?
        .query_map([source_type], row_to_source)?
        .filter_map(Result::ok)
        .collect();
    Ok(sources)
}

pub fn get_enabled_sources() -> Result<Vec<Source>> {
    let sql = get_conn()?;
    let sources: Vec<Source> = sql
        .prepare("SELECT * FROM sources WHERE enabled = 1")?
        .query_map([], row_to_source)?
        .filter_map(Result::ok)
        .collect();
    Ok(sources)
}

fn row_to_source(row: &Row) -> std::result::Result<Source, rusqlite::Error> {
    let mut source = Source {
        id: row.get("id")?,
        name: row.get("name")?,
        username: row.get("username")?,
        password: row.get("password")?,
        url: row.get("url")?,
        source_type: row.get("source_type")?,
        url_origin: None,
        enabled: row.get("enabled")?,
        use_tvg_id: row.get("use_tvg_id")?,
        user_agent: row.get("user_agent")?,
        max_streams: row.get("max_streams")?,
        provider_streams: row.get("provider_streams")?,
        stream_user_agent: row.get("stream_user_agent")?,
        last_updated: row.get("last_updated")?,
    };
    // Single point where keychain-backed passwords are resolved back to
    // plaintext, so every consumer (frontend, xtream URL building, ...)
    // keeps seeing the same shape as before.
    credentials::resolve_source_password(&mut source);
    Ok(source)
}

/// Raw (id, password) pairs for sources whose password is still stored as
/// plaintext in the database. Used by the keychain migration; intentionally
/// bypasses row_to_source so no keychain resolution happens.
pub fn get_plaintext_source_passwords() -> Result<Vec<(i64, String)>> {
    let sql = get_conn()?;
    let rows = sql
        .prepare(
            r#"
        SELECT id, password
        FROM sources
        WHERE password IS NOT NULL AND password != '' AND password != ?
    "#,
        )?
        .query_map(params![credentials::KEYCHAIN_PLACEHOLDER], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// Overwrite the raw password column of a source (used by the keychain
/// migration to swap plaintext for the placeholder).
pub fn set_source_db_password(source_id: i64, value: &str) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        "UPDATE sources SET password = ? WHERE id = ?",
        params![value, source_id],
    )?;
    Ok(())
}

pub fn get_source_from_id(source_id: i64) -> Result<Source> {
    let sql = get_conn()?;
    Ok(sql.query_row(
        r#"
    SELECT * FROM sources where id = ?"#,
        [source_id],
        row_to_source,
    )?)
}

pub fn set_source_enabled(value: bool, source_id: i64) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
        UPDATE sources
        SET enabled = ?
        WHERE id = ?
    "#,
        params![value, source_id],
    )?;
    Ok(())
}

pub fn add_custom_channel(tx: &Transaction, channel: CustomChannel) -> Result<()> {
    insert_channel(tx, channel.data)?;
    if let Some(mut headers) = channel.headers {
        if channel_headers_empty(&headers) {
            return Ok(());
        }
        headers.channel_id = Some(tx.last_insert_rowid());
        insert_channel_headers(tx, headers)?;
    }
    Ok(())
}

fn channel_headers_empty(headers: &ChannelHttpHeaders) -> bool {
    headers.ignore_ssl.is_none()
        && headers.http_origin.is_none()
        && headers.referrer.is_none()
        && headers.user_agent.is_none()
}

pub fn get_custom_source(name: String) -> Source {
    Source {
        id: None,
        name: name.to_string(),
        enabled: true,
        username: None,
        password: None,
        source_type: source_type::CUSTOM,
        url: None,
        url_origin: None,
        use_tvg_id: None,
        user_agent: None,
        max_streams: None,
        provider_streams: None,
        stream_user_agent: None,
        last_updated: None,
    }
}

pub fn edit_custom_channel(channel: CustomChannel) -> Result<()> {
    let mut sql = get_conn()?;
    let tx = sql.transaction()?;
    match edit_custom_channel_tx(channel, &tx) {
        Ok(_) => {
            tx.commit()?;
            Ok(())
        }
        Err(e) => {
            tx.rollback().unwrap_or_else(|e| log(format!("{:?}", e)));
            Err(e)
        }
    }
}

fn edit_custom_channel_tx(channel: CustomChannel, tx: &Transaction) -> Result<()> {
    tx.execute(
        r#"
        UPDATE channels
        SET name = ?, image = ?, url = ?, media_type = ?, group_id = ?
        WHERE id = ?
    "#,
        params![
            channel.data.name,
            channel.data.image,
            channel.data.url,
            channel.data.media_type,
            channel.data.group_id,
            channel.data.id
        ],
    )?;
    if let Some(mut headers) = channel.headers {
        headers.channel_id = channel.data.id;
        tx.execute(
            r#"
            INSERT INTO channel_http_headers (referrer, user_agent, http_origin, ignore_ssl, channel_id)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(channel_id) DO UPDATE SET
                referrer = ?1,
                user_agent = ?2,
                http_origin = ?3,
                ignore_ssl = ?4
        "#,
            params![
                headers.referrer,
                headers.user_agent,
                headers.http_origin,
                headers.ignore_ssl,
                headers.channel_id
            ],
        )?;
    } else {
        tx.execute(
            "DELETE FROM channel_http_headers WHERE channel_id = ?",
            params![channel.data.id],
        )?;
    }
    Ok(())
}

pub fn delete_custom_channel(id: i64) -> Result<()> {
    // Dependent rows by hand: foreign keys (and their cascades) are off.
    do_tx(|tx| {
        tx.execute(
            "DELETE FROM channel_http_headers WHERE channel_id = ?",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM scheduled_recordings WHERE channel_id = ?",
            params![id],
        )?;
        tx.execute("DELETE FROM channels WHERE id = ?", params![id])?;
        Ok(())
    })
}

pub fn group_exists(name: &str, source_id: i64) -> Result<bool> {
    let sql = get_conn()?;
    Ok(sql
        .query_row(
            r#"
            SELECT 1
            FROM groups
            WHERE name = ? AND source_id = ?
        "#,
            params![name, source_id],
            |row| row.get::<_, u8>(0),
        )
        .optional()?
        .is_some())
}

pub fn channel_exists(name: &str, url: &str, source_id: i64) -> Result<bool> {
    let sql = get_conn()?;
    Ok(sql
        .query_row(
            r#"
            SELECT 1
            FROM channels
            WHERE name = ? AND source_id = ? AND url = ?
        "#,
            params![name, source_id, url],
            |row| row.get::<_, u8>(0),
        )
        .optional()?
        .is_some())
}

pub fn add_custom_group(tx: &Transaction, group: Group) -> Result<i64> {
    tx.execute(
        r#"
        INSERT INTO groups (name, image, source_id)
        VALUES (?, ?, ?)
    "#,
        params!(group.name, group.image, group.source_id),
    )?;
    Ok(tx.last_insert_rowid())
}

pub fn group_auto_complete(query: Option<String>, source_id: i64) -> Result<Vec<IdName>> {
    let sql = get_conn()?;
    let groups = sql
        .prepare(
            r#"
        SELECT id, name
        FROM groups
        WHERE name LIKE ?
        AND source_id = ?
    "#,
        )?
        .query_map(params![to_sql_like(query), source_id], row_to_id_name)?
        .filter_map(Result::ok)
        .collect();
    Ok(groups)
}

fn row_to_id_name(row: &Row) -> Result<IdName, rusqlite::Error> {
    Ok(IdName {
        id: row.get("id")?,
        name: row.get("name")?,
    })
}

pub fn edit_custom_group(group: Group) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
        UPDATE groups
        SET name = ?, image = ?
        WHERE id = ?
    "#,
        params![group.name, group.image, group.id],
    )?;
    Ok(())
}

fn get_group_by_id(id: i64) -> Result<Option<Group>> {
    let sql = get_conn()?;
    let group: Option<Group> = sql
        .query_row(
            "SELECT * FROM groups WHERE id = ?",
            params![id],
            row_to_custom_group,
        )
        .optional()?;
    Ok(group)
}

fn row_to_custom_group(row: &Row) -> Result<Group, rusqlite::Error> {
    Ok(Group {
        id: row.get("id")?,
        name: row.get("name")?,
        image: row.get("image")?,
        source_id: row.get("source_id")?,
        hidden: row.get("hidden")?,
    })
}

pub fn get_custom_channel_extra_data(
    id: i64,
    group_id: Option<i64>,
) -> Result<CustomChannelExtraData> {
    Ok(CustomChannelExtraData {
        headers: get_channel_headers_by_id(id)?,
        group: match group_id {
            None => None,
            Some(group) => get_group_by_id(group)?,
        },
    })
}

pub fn delete_custom_group(id: i64, new_id: Option<i64>, do_channels_update: bool) -> Result<()> {
    let sql = get_conn()?;
    if do_channels_update {
        sql.execute(
            r#"
        UPDATE channels
        SET group_id = ?
        WHERE group_id = ?
    "#,
            params![new_id, id],
        )?;
    }
    sql.execute(
        r#"
        DELETE FROM groups
        WHERE id = ?
    "#,
        params![id],
    )?;
    Ok(())
}

pub fn group_not_empty(id: i64) -> Result<bool> {
    let sql = get_conn()?;
    Ok(sql
        .query_row(
            r#"
                SELECT 1
                FROM channels
                WHERE group_id = ?
            "#,
            params![id],
            |row| row.get::<_, u8>(0),
        )
        .optional()?
        .is_some())
}

pub fn get_custom_channels(group_id: Option<i64>, source_id: i64) -> Result<Vec<CustomChannel>> {
    let sql = get_conn()?;
    let mut sql_query = r#"
        SELECT c.name, c.image, c.url, c.media_type, ch.referrer, ch.user_agent, ch.http_origin, ch.ignore_ssl
        FROM channels c
        LEFT JOIN channel_http_headers ch on ch.channel_id = c.id
        WHERE source_id = ?
    "#.to_string();
    let mut params: Vec<i64> = Vec::with_capacity(2);
    params.push(source_id);
    if let Some(id) = group_id {
        sql_query.push_str("\nAND group_id = ?");
        params.push(id);
    } else {
        sql_query.push_str("\nAND group_id IS NULL");
    }
    let result = sql
        .prepare(&sql_query)?
        .query_map(params_from_iter(params), row_to_custom_channel)?
        .filter_map(Result::ok)
        .collect();
    Ok(result)
}

fn row_to_custom_channel(row: &Row) -> Result<CustomChannel, rusqlite::Error> {
    Ok(CustomChannel {
        data: Channel {
            number: None,
            watch_position: None,
            watch_duration: None,
            watch_finished: None,
            name: row.get("name")?,
            image: row.get("image")?,
            url: row.get("url")?,
            media_type: row.get("media_type")?,
            favorite: false,
            group_id: None,
            group: None,
            id: None,
            series_id: None,
            source_id: None,
            stream_id: None,
            tv_archive: None,
            season_id: None,
            episode_num: None,
            hidden: Some(false),
            epg_channel_id: None,
        },
        headers: Some(ChannelHttpHeaders {
            http_origin: row.get("http_origin")?,
            ignore_ssl: row.get("ignore_ssl")?,
            referrer: row.get("referrer")?,
            user_agent: row.get("user_agent")?,
            channel_id: None,
            id: None,
        }),
    })
}

fn get_groups_by_source_id(id: i64) -> Result<Vec<Group>> {
    let sql = get_conn()?;
    let result = sql
        .prepare(
            r#"
        SELECT *
        FROM groups
        WHERE source_id = ?
    "#,
        )?
        .query_map(params![id], row_to_custom_group)?
        .filter_map(Result::ok)
        .collect();
    Ok(result)
}

pub fn get_custom_groups(source_id: i64) -> Result<Vec<ExportedGroup>> {
    let groups = get_groups_by_source_id(source_id)?;
    let mut export: Vec<ExportedGroup> = Vec::new();
    for group in groups {
        export.push(ExportedGroup {
            group: Group {
                name: group.name,
                image: group.image,
                source_id: None,
                id: None,
                hidden: Some(false),
            },
            channels: get_custom_channels(group.id, source_id)?,
        });
    }
    Ok(export)
}

pub fn do_tx<F, T>(f: F) -> Result<T>
where
    F: FnOnce(&Transaction) -> Result<T>,
{
    let mut sql = get_conn()?;
    // Immediate: a transaction that reads first and then finds another
    // writer busy fails at once, without waiting for the busy timeout.
    let tx = sql.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = f(&tx)?;
    tx.commit()?;
    Ok(result)
}

pub fn update_source(source: Source) -> Result<()> {
    let sql = get_conn()?;
    // Try the keychain first; on failure the plaintext is stored as before.
    let db_password = credentials::password_for_db(source.id, source.password.clone());
    sql.execute(
        r#"
        UPDATE sources
        SET username = ?, password = ?, url = ?, use_tvg_id = ?, user_agent = ?, max_streams = ?, stream_user_agent = ?
        WHERE id = ?"#,
        params![
            source.username,
            db_password,
            source.url,
            source.use_tvg_id,
            source.user_agent,
            source.max_streams,
            source.stream_user_agent,
            source.id
        ],
    )?;
    Ok(())
}

pub fn clean_epgs() -> Result<()> {
    let sql = get_conn()?;
    sql.execute_batch(
        r#"
          DELETE FROM epg
          WHERE start_timestamp < strftime('%s', 'now')
        "#,
    )?;
    Ok(())
}

pub fn add_epg(epg: EPGNotify) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        "INSERT INTO epg (epg_id, channel_name, title, start_timestamp) VALUES (?,?,?,?)",
        params![epg.epg_id, epg.channel_name, epg.title, epg.start_timestamp],
    )?;
    Ok(())
}

pub fn remove_epg(epg_id: String) -> Result<()> {
    let sql = get_conn()?;
    sql.execute("DELETE FROM epg WHERE epg_id = ?", params![epg_id])?;
    Ok(())
}

pub fn get_epgs() -> Result<Vec<EPGNotify>> {
    let sql = get_conn()?;
    let epgs = sql
        .prepare("SELECT * FROM epg")?
        .query_map(params![], row_to_epg)?
        .filter_map(Result::ok)
        .collect();
    Ok(epgs)
}

pub fn get_epg_ids() -> Result<Vec<String>> {
    let sql = get_conn()?;
    let epgs = sql
        .prepare("SELECT epg_id FROM epg")?
        .query_map(params![], |row| row.get::<_, String>(0))?
        .filter_map(Result::ok)
        .collect();
    Ok(epgs)
}

fn row_to_epg(row: &Row) -> Result<EPGNotify, rusqlite::Error> {
    Ok(EPGNotify {
        epg_id: row.get("epg_id")?,
        channel_name: row.get("channel_name")?,
        start_timestamp: row.get("start_timestamp")?,
        title: row.get("title")?,
    })
}

pub fn get_preserve(tx: &Transaction, source_id: i64) -> Result<Vec<ChannelPreserve>> {
    let mut channels: Vec<ChannelPreserve> = tx
        .prepare(
            r#"
              SELECT name, favorite, last_watched, hidden, favorite_position, media_type, stream_id
              FROM channels
              WHERE (favorite = 1 OR last_watched IS NOT NULL OR hidden = 1)
              AND series_id IS NULL
              AND source_id = ?
            "#,
        )?
        .query_map(params![source_id], row_to_channel_preserve)?
        .filter_map(Result::ok)
        .collect();

    let groups: Vec<ChannelPreserve> = tx
        .prepare(
            r#"
              SELECT name, hidden, locked
              FROM groups
              WHERE (hidden = 1 OR locked = 1)
              AND source_id = ?
            "#,
        )?
        .query_map(params![source_id], row_to_group_preserve)?
        .filter_map(Result::ok)
        .collect();

    channels.extend(groups);
    Ok(channels)
}

fn row_to_channel_preserve(row: &Row) -> Result<ChannelPreserve, rusqlite::Error> {
    Ok(ChannelPreserve {
        name: row.get("name")?,
        favorite: row.get::<_, Option<bool>>("favorite")?.unwrap_or(false),
        last_watched: row.get("last_watched")?,
        hidden: row.get("hidden")?,
        is_group: false,
        locked: false,
        favorite_position: row.get("favorite_position")?,
        media_type: row.get("media_type")?,
        stream_id: row.get("stream_id")?,
    })
}

fn row_to_group_preserve(row: &Row) -> Result<ChannelPreserve, rusqlite::Error> {
    Ok(ChannelPreserve {
        name: row.get("name")?,
        hidden: row.get("hidden")?,
        favorite: false,
        last_watched: None,
        is_group: true,
        locked: row.get::<_, Option<bool>>("locked")?.unwrap_or(false),
        favorite_position: None,
        media_type: None,
        stream_id: None,
    })
}

/// Puts favorites, history and hidden/locked state back on the channels and
/// groups of the same name. `restore_locks` is false while no parental PIN
/// exists: a lock nobody can open would make the group vanish for good.
pub fn restore_preserve(
    tx: &Transaction,
    source_id: i64,
    preserve: Vec<ChannelPreserve>,
    restore_locks: bool,
) -> Result<()> {
    for item in preserve {
        if item.is_group {
            // Groups are only ever hidden or locked here, never shown or
            // unlocked: a locked group is preserved even when visible, and a
            // favorites backup file must not be a way around the PIN.
            tx.execute(
                r#"
                  UPDATE groups
                  SET hidden = CASE WHEN ? THEN 1 ELSE hidden END,
                      locked = CASE WHEN ? THEN 1 ELSE locked END
                  WHERE name = ?
                  AND source_id = ?
                "#,
                params![
                    item.hidden.unwrap_or(false),
                    item.locked && restore_locks,
                    item.name,
                    source_id
                ],
            )?;
        } else {
            tx.execute(
                r#"
                  UPDATE channels
                  SET favorite = ?, last_watched = ?, hidden = ?,
                      favorite_position = COALESCE(?, favorite_position)
                  WHERE id = (
                    -- One of several channels sharing the name: the same
                    -- stream, else one of the same type without state yet.
                    SELECT id FROM channels
                    WHERE name = ?5 AND source_id = ?6 AND series_id IS NULL
                    AND (?7 IS NULL OR media_type = ?7)
                    ORDER BY COALESCE(stream_id = ?8, 0) DESC,
                      COALESCE(favorite, 0) + COALESCE(hidden, 0), id
                    LIMIT 1
                  )
                "#,
                params![
                    item.favorite,
                    item.last_watched,
                    item.hidden,
                    item.favorite_position,
                    item.name,
                    source_id,
                    item.media_type,
                    item.stream_id
                ],
            )?;
        }
    }
    Ok(())
}

pub fn analyze(tx: &Transaction) -> Result<()> {
    tx.execute("ANALYZE;", params![])?;
    Ok(())
}

/// History entries kept per type, so zapping through live TV does not push
/// movies out.
const HISTORY_PER_TYPE: u32 = 100;

pub fn add_last_watched(id: i64) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
          UPDATE channels
          SET last_watched = strftime('%s', 'now')
          WHERE id = ?
        "#,
        params![id],
    )?;
    sql.execute(
        r#"
          UPDATE channels
          SET last_watched = NULL
          WHERE id IN (
            SELECT id FROM (
              SELECT id, ROW_NUMBER() OVER (PARTITION BY media_type ORDER BY last_watched DESC) AS n
              FROM channels
              WHERE last_watched IS NOT NULL
            )
            WHERE n > ?
          )
        "#,
        params![HISTORY_PER_TYPE],
    )?;
    Ok(())
}

pub fn clear_history() -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
          UPDATE channels
          SET last_watched = NULL
          WHERE last_watched IS NOT NULL
        "#,
        params![],
    )?;
    sql.execute("UPDATE lost_state SET last_watched = NULL", params![])?;
    Ok(())
}

pub fn find_all_episodes_after(channel: &Channel) -> Result<Vec<String>> {
    let sql = get_conn()?;
    Ok(sql
        .prepare(
            r#"
        SELECT url FROM channels
        WHERE season_id = ?
        AND episode_num > ?
        ORDER BY episode_num
      "#,
        )?
        .query_map(params![channel.season_id, channel.episode_num], |row| {
            row.get::<_, String>(0)
        })?
        .filter_map(Result::ok)
        .collect())
}

pub fn get_channel_by_id(id: i64) -> Result<Channel> {
    let sql = get_conn()?;
    Ok(sql.query_row(
        "SELECT * FROM channels WHERE id = ?",
        params![id],
        row_to_channel,
    )?)
}

pub fn add_scheduled_recording(rec: &ScheduledRecording) -> Result<i64> {
    let conn = get_conn()?;
    add_scheduled_recording_on(&conn, rec)
}

/// A finished or failed recording of the same programme is scheduled again
/// in place (the unique index would refuse a second row); a pending or
/// running one stays as it is.
fn add_scheduled_recording_on(sql: &Connection, rec: &ScheduledRecording) -> Result<i64> {
    let changed = sql.execute(
        r#"
        INSERT INTO scheduled_recordings
          (channel_id, title, start_timestamp, end_timestamp, status, created)
        VALUES (?1, ?2, ?3, ?4, 0, unixepoch())
        ON CONFLICT(channel_id, start_timestamp) DO UPDATE SET
          title = excluded.title, end_timestamp = excluded.end_timestamp, status = 0,
          error = NULL, files = NULL, created = excluded.created
        WHERE status IN (2, 3)
        "#,
        params![
            rec.channel_id,
            rec.title,
            rec.start_timestamp,
            rec.end_timestamp
        ],
    )?;
    if changed == 0 {
        bail!("This programme is already scheduled for recording");
    }
    Ok(sql.query_row(
        "SELECT id FROM scheduled_recordings WHERE channel_id = ? AND start_timestamp = ?",
        params![rec.channel_id, rec.start_timestamp],
        |r| r.get(0),
    )?)
}

/// Pending or running recordings on the source of `channel_id` that overlap
/// `start..end`, the programme itself left out.
pub fn count_overlapping_recordings(channel_id: i64, start: i64, end: i64) -> Result<usize> {
    count_overlapping_recordings_on(&*get_conn()?, channel_id, start, end)
}

fn count_overlapping_recordings_on(
    conn: &Connection,
    channel_id: i64,
    start: i64,
    end: i64,
) -> Result<usize> {
    let count: i64 = conn.query_row(
        r#"
        SELECT COUNT(*) FROM scheduled_recordings r
        JOIN channels c ON c.id = r.channel_id
        WHERE r.status IN (0, 1)
          AND c.source_id = (SELECT source_id FROM channels WHERE id = ?1)
          AND r.start_timestamp < ?3 AND r.end_timestamp > ?2
          AND NOT (r.channel_id = ?1 AND r.start_timestamp = ?2)
        "#,
        params![channel_id, start, end],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

/// Pending recordings that start before `until` and have not ended yet.
pub fn count_upcoming_recordings(now: i64, until: i64) -> Result<usize> {
    let sql = get_conn()?;
    let count: i64 = sql.query_row(
        r#"
        SELECT COUNT(*) FROM scheduled_recordings
        WHERE status = 0 AND start_timestamp <= ?2 AND end_timestamp > ?1
        "#,
        params![now, until],
        |r| r.get(0),
    )?;
    Ok(count as usize)
}

pub fn get_scheduled_recording_status(id: i64) -> Result<Option<u8>> {
    let sql = get_conn()?;
    Ok(sql
        .query_row(
            "SELECT status FROM scheduled_recordings WHERE id = ?",
            params![id],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn get_scheduled_recording_title(id: i64) -> Result<Option<String>> {
    let sql = get_conn()?;
    Ok(sql
        .query_row(
            "SELECT title FROM scheduled_recordings WHERE id = ?",
            params![id],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

pub fn delete_scheduled_recording(id: i64) -> Result<()> {
    let sql = get_conn()?;
    sql.execute("DELETE FROM scheduled_recordings WHERE id = ?", params![id])?;
    Ok(())
}

/// Upcoming (pending) and currently active (recording) scheduled recordings.
pub fn get_scheduled_recordings() -> Result<Vec<ScheduledRecording>> {
    let sql = get_conn()?;
    let recordings = sql
        .prepare(
            r#"
            SELECT * FROM scheduled_recordings
            WHERE status IN (0, 1)
            ORDER BY start_timestamp ASC
            "#,
        )?
        .query_map(params![], row_to_scheduled_recording)?
        .filter_map(Result::ok)
        .collect();
    Ok(recordings)
}

/// Pending recordings that have not ended yet and start by `until`, with the
/// source of their channel.
pub fn get_pending_recordings(
    now: i64,
    until: i64,
) -> Result<Vec<(ScheduledRecording, Option<i64>)>> {
    let sql = get_conn()?;
    let recordings = sql
        .prepare(
            r#"
            SELECT r.*, c.source_id AS channel_source FROM scheduled_recordings r
            LEFT JOIN channels c ON c.id = r.channel_id
            WHERE r.status = 0
            AND r.start_timestamp <= ?2
            AND r.end_timestamp > ?1
            ORDER BY r.start_timestamp
            "#,
        )?
        .query_map(params![now, until], |row| {
            Ok((row_to_scheduled_recording(row)?, row.get("channel_source")?))
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(recordings)
}

/// Seconds of recordings that are still to be made and start before `until`.
pub fn scheduled_recording_seconds(now: i64, until: i64) -> Result<i64> {
    Ok(get_conn()?.query_row(
        r#"
        SELECT COALESCE(SUM(end_timestamp - MAX(start_timestamp, ?1)), 0)
        FROM scheduled_recordings
        WHERE status IN (0, 1) AND end_timestamp > ?1 AND start_timestamp < ?2
        "#,
        params![now, until],
        |row| row.get(0),
    )?)
}

/// Moves a pending recording to the time its programme has now. It stays
/// where it is when something is scheduled there already.
pub fn move_scheduled_recording(id: i64, start: i64, end: i64) -> Result<bool> {
    let moved = get_conn()?.execute(
        "UPDATE OR IGNORE scheduled_recordings SET start_timestamp = ?2, end_timestamp = ?3 WHERE id = ?1 AND status = 0",
        params![id, start, end],
    )?;
    Ok(moved > 0)
}

/// When a recording was asked for; None for one from an older version.
pub fn get_recording_created(id: i64) -> Result<Option<i64>> {
    Ok(get_conn()?
        .query_row(
            "SELECT created FROM scheduled_recordings WHERE id = ?",
            params![id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// The files a scheduled recording wrote, in order.
pub fn get_recording_files(id: i64) -> Result<Vec<String>> {
    get_recording_files_on(&*get_conn()?, id)
}

fn get_recording_files_on(conn: &Connection, id: i64) -> Result<Vec<String>> {
    let files: Option<String> = conn
        .query_row(
            "SELECT files FROM scheduled_recordings WHERE id = ?",
            params![id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(match files {
        Some(json) => serde_json::from_str(&json)?,
        None => Vec::new(),
    })
}

pub fn add_recording_file(id: i64, path: &str) -> Result<()> {
    add_recording_file_on(&*get_conn()?, id, path)
}

fn add_recording_file_on(conn: &Connection, id: i64, path: &str) -> Result<()> {
    let mut files = get_recording_files_on(conn, id)?;
    // An empty file was removed, and its name is free again.
    files.retain(|f| f != path);
    files.push(path.to_string());
    conn.execute(
        "UPDATE scheduled_recordings SET files = ? WHERE id = ?",
        params![serde_json::to_string(&files)?, id],
    )?;
    Ok(())
}

pub fn set_scheduled_recording_error(id: i64, error: Option<&str>) -> Result<()> {
    get_conn()?.execute(
        "UPDATE scheduled_recordings SET error = ? WHERE id = ?",
        params![error, id],
    )?;
    Ok(())
}

pub fn set_provider_streams(conn: &Connection, source_id: i64, streams: Option<u8>) -> Result<()> {
    conn.execute(
        "UPDATE sources SET provider_streams = ? WHERE id = ?",
        params![streams, source_id],
    )?;
    Ok(())
}

pub fn set_scheduled_recording_status(id: i64, status: u8) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        "UPDATE scheduled_recordings SET status = ? WHERE id = ?",
        params![status, id],
    )?;
    Ok(())
}

/// Startup recovery for scheduled recordings: rows stuck in 'recording' (1)
/// belong to a previous app run whose ffmpeg is long gone. While the programme
/// still runs they go back to pending, so the first tick records the rest;
/// otherwise they failed.
pub fn recover_scheduled_recordings(now: i64) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        r#"
        UPDATE scheduled_recordings
        SET status = CASE WHEN end_timestamp > ?1 THEN 0 ELSE 3 END,
            error = CASE WHEN end_timestamp > ?1 THEN NULL ELSE ?2 END
        WHERE status = 1
        "#,
        params![now, crate::recording_files::reason::INCOMPLETE],
    )?;
    Ok(())
}

/// Marks pending recordings whose programme is over as failed (the app was
/// closed or the computer slept) and returns their titles.
pub fn expire_missed_recordings(now: i64) -> Result<Vec<Option<String>>> {
    let sql = get_conn()?;
    let titles = sql
        .prepare(
            "UPDATE scheduled_recordings SET status = 3, error = ?2 WHERE status = 0 AND end_timestamp <= ?1 RETURNING title",
        )?
        .query_map(params![now, crate::recording_files::reason::MISSED], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(titles)
}

fn row_to_scheduled_recording(row: &Row) -> Result<ScheduledRecording, rusqlite::Error> {
    Ok(ScheduledRecording {
        id: row.get("id")?,
        channel_id: row.get("channel_id")?,
        title: row.get("title")?,
        start_timestamp: row.get("start_timestamp")?,
        end_timestamp: row.get("end_timestamp")?,
        status: row.get("status")?,
        error: row.get("error")?,
        channel_name: row.get("channel_name").ok().flatten(),
    })
}

/// Every scheduled recording for the recordings view: upcoming and running
/// ones first, then the 100 most recent finished or failed ones.
pub fn get_recording_schedule() -> Result<Vec<ScheduledRecording>> {
    let sql = get_conn()?;
    let recordings = sql
        .prepare(
            r#"
            SELECT * FROM (
              SELECT r.*, c.name AS channel_name
              FROM scheduled_recordings r
              LEFT JOIN channels c ON c.id = r.channel_id
              WHERE r.status IN (0, 1)
              ORDER BY r.start_timestamp ASC
            )
            UNION ALL
            SELECT * FROM (
              SELECT r.*, c.name AS channel_name
              FROM scheduled_recordings r
              LEFT JOIN channels c ON c.id = r.channel_id
              WHERE r.status NOT IN (0, 1)
              ORDER BY r.start_timestamp DESC
              LIMIT 100
            )
            "#,
        )?
        .query_map(params![], row_to_scheduled_recording)?
        .collect::<rusqlite::Result<Vec<ScheduledRecording>>>()?;
    Ok(recordings)
}

/// Removes finished and failed entries from the schedule (files stay).
pub fn clear_finished_recordings() -> Result<()> {
    get_conn()?.execute(
        "DELETE FROM scheduled_recordings WHERE status NOT IN (0, 1)",
        params![],
    )?;
    Ok(())
}

pub fn update_source_last_updated(source_id: i64) -> Result<()> {
    let sql = get_conn()?;
    sql.execute(
        "UPDATE sources SET last_updated = ? WHERE id = ?",
        params![chrono::Utc::now().timestamp(), source_id],
    )?;
    Ok(())
}

/// Replaces the entire XMLTV programme cache with `programmes`
/// (channel_id, start_timestamp, end_timestamp, title, description).
pub fn replace_xmltv_programmes(
    programmes: &[(String, i64, i64, String, Option<String>)],
) -> Result<()> {
    let mut sql = get_conn()?;
    let tx = sql.transaction()?;
    tx.execute("DELETE FROM xmltv_programmes", [])?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO xmltv_programmes (channel_id, start_timestamp, end_timestamp, title, description) VALUES (?, ?, ?, ?, ?)",
        )?;
        for (channel_id, start, end, title, desc) in programmes {
            stmt.execute(params![channel_id, start, end, title, desc])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Replaces the programmes of the channels present in `programmes` and drops
/// ended ones, keeping everything else — used when some XMLTV sources failed,
/// so their previous data survives.
pub fn merge_xmltv_programmes(
    programmes: &[(String, i64, i64, String, Option<String>)],
    cutoff: i64,
) -> Result<()> {
    let mut sql = get_conn()?;
    let tx = sql.transaction()?;
    tx.execute(
        "DELETE FROM xmltv_programmes WHERE end_timestamp < ?",
        params![cutoff],
    )?;
    {
        let mut seen = std::collections::HashSet::new();
        let mut delete = tx.prepare("DELETE FROM xmltv_programmes WHERE channel_id = ?")?;
        for (channel_id, ..) in programmes {
            if seen.insert(channel_id.as_str()) {
                delete.execute(params![channel_id])?;
            }
        }
        let mut stmt = tx.prepare(
            "INSERT INTO xmltv_programmes (channel_id, start_timestamp, end_timestamp, title, description) VALUES (?, ?, ?, ?, ?)",
        )?;
        for (channel_id, start, end, title, desc) in programmes {
            stmt.execute(params![channel_id, start, end, title, desc])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Adds or updates channel-name mappings without dropping the others.
pub fn merge_xmltv_channels(channels: &[(String, String)]) -> Result<()> {
    let mut sql = get_conn()?;
    let tx = sql.transaction()?;
    {
        let mut delete = tx.prepare("DELETE FROM xmltv_channels WHERE norm_name = ?")?;
        let mut stmt =
            tx.prepare("INSERT INTO xmltv_channels (norm_name, channel_id) VALUES (?, ?)")?;
        for (norm, id) in channels {
            delete.execute(params![norm])?;
            stmt.execute(params![norm, id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Replaces the XMLTV channel-name index (normalized name -> channel id).
pub fn replace_xmltv_channels(channels: &[(String, String)]) -> Result<()> {
    let mut sql = get_conn()?;
    let tx = sql.transaction()?;
    tx.execute("DELETE FROM xmltv_channels", [])?;
    {
        let mut stmt =
            tx.prepare("INSERT INTO xmltv_channels (norm_name, channel_id) VALUES (?, ?)")?;
        for (norm, id) in channels {
            stmt.execute(params![norm, id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// XMLTV channel ids known under a normalized channel name, each with the
/// number of its programmes that end after `from`. Several guides (and a
/// channel's SD/HD feeds) often share a name, so the caller picks one.
pub fn get_xmltv_channel_candidates(norm_name: &str, from: i64) -> Result<Vec<(String, i64)>> {
    let sql = get_conn()?;
    let rows = sql
        .prepare(
            r#"
            SELECT c.channel_id,
                   (SELECT COUNT(*) FROM xmltv_programmes p
                     WHERE p.channel_id = c.channel_id AND p.end_timestamp > ?2)
            FROM (SELECT DISTINCT channel_id FROM xmltv_channels WHERE norm_name = ?1) c
            "#,
        )?
        .query_map(params![norm_name, from], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// Whether the XMLTV cache holds any programme, so the frontend knows every
/// live channel may have a guide (matched by name when it has no tvg-id).
pub fn has_xmltv_programmes() -> Result<bool> {
    let sql = get_conn()?;
    Ok(
        sql.query_row("SELECT EXISTS(SELECT 1 FROM xmltv_programmes)", [], |row| {
            row.get(0)
        })?,
    )
}

/// Programmes for an XMLTV channel id whose end is still in the future
/// relative to `from`, ordered by start time.
pub fn get_xmltv_programmes(channel_id: &str, from: i64) -> Result<Vec<XmltvProgramme>> {
    let sql = get_conn()?;
    let rows = sql
        .prepare(
            r#"
            SELECT start_timestamp, end_timestamp, title, description
            FROM xmltv_programmes
            WHERE channel_id = ?1 AND end_timestamp > ?2
            GROUP BY start_timestamp
            ORDER BY start_timestamp ASC
            LIMIT 200
            "#,
        )?
        .query_map(params![channel_id, from], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn set_group_locked(group_id: i64, locked: bool) -> Result<()> {
    let count = get_conn()?.execute(
        "UPDATE groups SET locked = ? WHERE id = ?",
        params![locked, group_id],
    )?;
    if count != 1 {
        return Err(anyhow!("group not found"));
    }
    Ok(())
}

pub fn get_locked_group_ids() -> Result<Vec<i64>> {
    let ids = get_conn()?
        .prepare("SELECT id FROM groups WHERE locked = 1")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

pub fn unlock_all_groups() -> Result<()> {
    get_conn()?.execute("UPDATE groups SET locked = 0 WHERE locked = 1", [])?;
    Ok(())
}

/// LIKE patterns matching the ways playlists prefix a name with a country
/// code: "TR: x", "TR | x", "TR|x", "TR - x", "[TR] x". Empty without a
/// (valid, two-letter) code, which disables the filter.
fn country_like_patterns(country: Option<&str>) -> Vec<String> {
    let Some(code) = country
        .map(str::trim)
        .filter(|c| c.len() == 2 && c.chars().all(|ch| ch.is_ascii_alphabetic()))
    else {
        return Vec::new();
    };
    let code = code.to_ascii_uppercase();
    // No bare "XX-%": "Al-Jazeera" is not Albania.
    ["{}:%", "{} :%", "{}|%", "{} |%", "{} -%", "{}- %", "[{}]%"]
        .iter()
        .map(|p| p.replace("{}", &code))
        .collect()
}

fn country_sql(patterns: usize) -> String {
    if patterns == 0 {
        return String::new();
    }
    format!("\nAND ({})", vec!["name LIKE ?"; patterns].join(" OR "))
}

/// Moves the write-ahead log back into the database and truncates it. After
/// a large import the -wal file otherwise stays as big as the import was.
/// Best-effort: a busy database simply keeps its WAL until next time.
pub fn checkpoint_wal() {
    let result = get_conn().and_then(|conn| {
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .map_err(anyhow::Error::from)
    });
    if let Err(e) = result {
        crate::log::warn(format!("{:?}", e.context("WAL checkpoint failed")));
    }
}

/// Switches a source to Xtream after its channels were imported that way.
pub fn convert_source_to_xtream(source: &Source) -> Result<()> {
    let id = source.id.context("no source id")?;
    let db_password = credentials::password_for_db(source.id, source.password.clone());
    let count = get_conn()?.execute(
        r#"
        UPDATE sources
        SET source_type = ?, url = ?, username = ?, password = ?, use_tvg_id = NULL
        WHERE id = ?"#,
        params![
            source_type::XTREAM,
            source.url,
            source.username,
            db_password,
            id
        ],
    )?;
    if count != 1 {
        return Err(anyhow!("source {id} not found"));
    }
    Ok(())
}

/// The XMLTV channel assigned by hand to a channel (by source and name, so it
/// survives refreshes that give the channel a new id).
pub fn get_epg_mapping(source_id: i64, channel_name: &str) -> Result<Option<String>> {
    Ok(get_conn()?
        .query_row(
            "SELECT xmltv_id FROM epg_mappings WHERE source_id = ? AND channel_name = ?",
            params![source_id, channel_name],
            |row| row.get(0),
        )
        .optional()?)
}

/// Assigns an XMLTV channel to a channel, or removes the assignment.
pub fn set_epg_mapping(source_id: i64, channel_name: &str, xmltv_id: Option<&str>) -> Result<()> {
    let conn = get_conn()?;
    match xmltv_id {
        Some(id) => conn.execute(
            r#"
            INSERT INTO epg_mappings (source_id, channel_name, xmltv_id) VALUES (?1, ?2, ?3)
            ON CONFLICT(source_id, channel_name) DO UPDATE SET xmltv_id = ?3
            "#,
            params![source_id, channel_name, id],
        )?,
        None => conn.execute(
            "DELETE FROM epg_mappings WHERE source_id = ? AND channel_name = ?",
            params![source_id, channel_name],
        )?,
    };
    Ok(())
}

/// Every hand-made assignment, keyed by (source id, channel name).
pub fn get_all_epg_mappings() -> Result<HashMap<(i64, String), String>> {
    let conn = get_conn()?;
    let rows = conn
        .prepare("SELECT source_id, channel_name, xmltv_id FROM epg_mappings")?
        .query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// Number of programmes per XMLTV channel that end after `from`.
pub fn get_xmltv_programme_counts(from: i64) -> Result<HashMap<String, i64>> {
    let conn = get_conn()?;
    let rows = conn
        .prepare(
            "SELECT channel_id, COUNT(*) FROM xmltv_programmes WHERE end_timestamp > ? GROUP BY channel_id",
        )?
        .query_map(params![from], |row| Ok((row.get(0)?, row.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// The whole normalized-name index: (norm name, XMLTV channel id) pairs.
pub fn get_xmltv_name_index() -> Result<Vec<(String, String)>> {
    let conn = get_conn()?;
    let rows = conn
        .prepare("SELECT DISTINCT norm_name, channel_id FROM xmltv_channels")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// XMLTV channel ids whose id or normalized name contains the query.
pub fn find_xmltv_channel_ids(raw: &str, norm: &str, limit: u32) -> Result<Vec<String>> {
    let conn = get_conn()?;
    let raw = format!("%{}%", raw.trim());
    let norm = format!("%{norm}%");
    let rows = conn
        .prepare(
            r#"
            SELECT channel_id FROM (
              SELECT channel_id FROM xmltv_channels WHERE norm_name LIKE ?1 OR channel_id LIKE ?2
              UNION
              SELECT DISTINCT channel_id FROM xmltv_programmes WHERE channel_id LIKE ?2
            )
            ORDER BY length(channel_id), channel_id
            LIMIT ?3
            "#,
        )?
        .query_map(params![norm, raw, limit], |row| row.get(0))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// Programmes of one XMLTV channel that end after `from`.
pub fn count_xmltv_programmes(channel_id: &str, from: i64) -> Result<i64> {
    Ok(get_conn()?.query_row(
        "SELECT COUNT(*) FROM xmltv_programmes WHERE channel_id = ? AND end_timestamp > ?",
        params![channel_id, from],
        |row| row.get(0),
    )?)
}

/// Title of the programme on air at `now` on an XMLTV channel.
pub fn get_xmltv_now_title(channel_id: &str, now: i64) -> Result<Option<String>> {
    Ok(get_conn()?
        .query_row(
            r#"
            SELECT title FROM xmltv_programmes
            WHERE channel_id = ?1 AND start_timestamp <= ?2 AND end_timestamp > ?2
            LIMIT 1
            "#,
            params![channel_id, now],
            |row| row.get(0),
        )
        .optional()?)
}

/// Upcoming XMLTV programmes (not ended, starting before `until`) of the
/// given XMLTV channels whose title contains the query: (channel id, start,
/// end, title, description). SQLite's LIKE ignores case for ASCII only, so
/// the lower-case, upper-case and capitalized spellings are tried too
/// ("çocuk" finds "Çocuk").
pub fn search_xmltv_programmes(
    query: &str,
    channel_ids: &[&str],
    now: i64,
    until: i64,
    limit: u32,
) -> Result<Vec<XmltvProgrammeRow>> {
    let conn = get_conn()?;
    let query = query.trim();
    let lower = query.to_lowercase();
    let mut capitalized: String = lower.chars().take(1).flat_map(char::to_uppercase).collect();
    capitalized.extend(lower.chars().skip(1));
    let patterns: Vec<String> = [
        query.to_string(),
        lower.clone(),
        query.to_uppercase(),
        capitalized,
    ]
    .iter()
    .map(|p| format!("%{p}%"))
    .collect();
    let ids = serde_json::to_string(channel_ids)?;
    let rows = conn
        .prepare(
            r#"
            SELECT channel_id, start_timestamp, end_timestamp, title, description
            FROM xmltv_programmes
            WHERE (title LIKE ?1 OR title LIKE ?2 OR title LIKE ?3 OR title LIKE ?4)
            AND end_timestamp > ?5 AND start_timestamp < ?6
            AND channel_id IN (SELECT value FROM json_each(?7))
            GROUP BY channel_id, start_timestamp
            ORDER BY start_timestamp
            LIMIT ?8
            "#,
        )?
        .query_map(
            params![
                patterns[0],
                patterns[1],
                patterns[2],
                patterns[3],
                now,
                until,
                ids,
                limit
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// Live channels of enabled sources that are not hidden, for EPG matching in
/// bulk. Favorites first, so they represent a guide channel shown by several
/// playlist channels.
pub fn get_live_channels_for_epg(show_locked: bool) -> Result<Vec<Channel>> {
    let conn = get_conn()?;
    let mut query = format!(
        r#"
        SELECT * FROM channels
        WHERE media_type = {}
        AND hidden = 0
        AND url IS NOT NULL
        AND source_id IN (SELECT id FROM sources WHERE enabled = 1)"#,
        media_type::LIVESTREAM
    );
    if !show_locked {
        query += NOT_IN_LOCKED_GROUP;
    }
    query += "\nORDER BY favorite DESC, name";
    let rows = conn
        .prepare(&query)?
        .query_map([], row_to_channel)?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// Names of the visible channels and groups of the given sources, to find
/// the country prefixes in use. Without `show_locked` nothing inside a
/// locked group counts, so the list gives nothing away without the PIN.
pub fn get_names_for_countries(source_ids: &[i64], show_locked: bool) -> Result<Vec<String>> {
    if source_ids.is_empty() {
        return Ok(Vec::new());
    }
    let conn = get_conn()?;
    let placeholders = generate_placeholders(source_ids.len());
    let (channel_lock, group_lock) = if show_locked {
        ("", "")
    } else {
        (NOT_IN_LOCKED_GROUP, GROUP_NOT_LOCKED)
    };
    let query = format!(
        r#"
        SELECT name FROM channels
        WHERE source_id IN ({placeholders}) AND hidden = 0 AND series_id IS NULL{channel_lock}
        UNION ALL
        SELECT name FROM groups
        WHERE source_id IN ({placeholders}) AND hidden = 0{group_lock}
        "#
    );
    let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(source_ids.len() * 2);
    params.extend(to_to_sql(source_ids));
    params.extend(to_to_sql(source_ids));
    let rows = conn
        .prepare(&query)?
        .query_map(params_from_iter(params), |row| row.get(0))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// Replaces `from` with `to` in the stream URLs of one source; returns how
/// many rows changed. Used to take the Xtream login out of stored URLs.
pub fn replace_in_channel_urls(source_id: i64, from: &str, to: &str) -> Result<usize> {
    Ok(get_conn()?.execute(
        "UPDATE channels SET url = replace(url, ?2, ?3) WHERE source_id = ?1 AND instr(url, ?2) > 0",
        params![source_id, from, to],
    )?)
}

/// The favorites lists with the number of channels each shows: channels that
/// exist in an enabled source and, without `show_locked`, are not in a
/// locked group (the count must not give locked channels away).
pub fn get_favorite_lists(show_locked: bool) -> Result<Vec<crate::types::FavoriteList>> {
    let conn = get_conn()?;
    let lock = if show_locked {
        ""
    } else {
        "AND (c.group_id IS NULL OR c.group_id NOT IN (SELECT id FROM groups WHERE locked = 1))"
    };
    let rows = conn
        .prepare(&format!(
            r#"
            SELECT l.id, l.name, l.position,
                   (SELECT COUNT(*) FROM favorite_list_items i
                    JOIN channels c ON c.source_id = i.source_id AND c.name = i.channel_name
                    WHERE i.list_id = l.id AND c.hidden = 0 AND c.url IS NOT NULL
                    AND c.source_id IN (SELECT id FROM sources WHERE enabled = 1)
                    {lock})
            FROM favorite_lists l ORDER BY l.position, l.id
            "#
        ))?
        .query_map([], |row| {
            Ok(crate::types::FavoriteList {
                id: row.get(0)?,
                name: row.get(1)?,
                position: row.get(2)?,
                count: row.get(3)?,
            })
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn create_favorite_list(name: &str) -> Result<i64> {
    let conn = get_conn()?;
    conn.execute(
        "INSERT INTO favorite_lists (name, position) VALUES (?1, (SELECT COALESCE(MAX(position), 0) + 1 FROM favorite_lists))",
        params![name],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The id of the list with this name, created when missing (backup restore).
fn favorite_list_by_name(tx: &Transaction, name: &str) -> Result<i64> {
    if let Some(id) = tx
        .query_row(
            "SELECT id FROM favorite_lists WHERE name = ? LIMIT 1",
            params![name],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    tx.execute(
        "INSERT INTO favorite_lists (name, position) VALUES (?1, (SELECT COALESCE(MAX(position), 0) + 1 FROM favorite_lists))",
        params![name],
    )?;
    Ok(tx.last_insert_rowid())
}

pub fn rename_favorite_list(id: i64, name: &str) -> Result<()> {
    get_conn()?.execute(
        "UPDATE favorite_lists SET name = ? WHERE id = ?",
        params![name, id],
    )?;
    Ok(())
}

pub fn delete_favorite_list(id: i64) -> Result<()> {
    do_tx(|tx| {
        tx.execute(
            "DELETE FROM favorite_list_items WHERE list_id = ?",
            params![id],
        )?;
        tx.execute("DELETE FROM favorite_lists WHERE id = ?", params![id])?;
        Ok(())
    })
}

/// Adds a channel to the end of a list (no-op when it is already in it).
pub fn add_to_favorite_list(list_id: i64, source_id: i64, channel_name: &str) -> Result<()> {
    get_conn()?.execute(
        r#"
        INSERT OR IGNORE INTO favorite_list_items (list_id, source_id, channel_name, position)
        VALUES (?1, ?2, ?3,
          (SELECT COALESCE(MAX(position), 0) + 1 FROM favorite_list_items WHERE list_id = ?1))
        "#,
        params![list_id, source_id, channel_name],
    )?;
    Ok(())
}

pub fn remove_from_favorite_list(list_id: i64, source_id: i64, channel_name: &str) -> Result<()> {
    get_conn()?.execute(
        "DELETE FROM favorite_list_items WHERE list_id = ? AND source_id = ? AND channel_name = ?",
        params![list_id, source_id, channel_name],
    )?;
    Ok(())
}

/// Ids of the lists a channel is in.
pub fn get_channel_favorite_lists(source_id: i64, channel_name: &str) -> Result<Vec<i64>> {
    let conn = get_conn()?;
    let rows = conn
        .prepare(
            "SELECT list_id FROM favorite_list_items WHERE source_id = ? AND channel_name = ?",
        )?
        .query_map(params![source_id, channel_name], |row| row.get(0))?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// `ids` with `moved` taken out and put in front of `before` (at the end
/// when `before` is None or not in the list).
fn reorder(ids: &[i64], moved: i64, before: Option<i64>) -> Vec<i64> {
    let mut out: Vec<i64> = ids.iter().copied().filter(|id| *id != moved).collect();
    let at = before
        .and_then(|b| out.iter().position(|id| *id == b))
        .unwrap_or(out.len());
    out.insert(at, moved);
    out
}

/// Moves a favorite (or a channel of a list) in the own order, in front of
/// `before_id` or to the end. The whole order is renumbered: favorites lists
/// are short, and gaps or duplicates never build up this way.
pub fn move_favorite(list_id: Option<i64>, channel_id: i64, before_id: Option<i64>) -> Result<()> {
    do_tx(|tx| {
        match list_id {
            None => {
                let ids: Vec<i64> = tx
                    .prepare(
                        "SELECT id FROM channels WHERE favorite = 1 ORDER BY favorite_position IS NULL, favorite_position, name",
                    )?
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                let mut stmt =
                    tx.prepare("UPDATE channels SET favorite_position = ? WHERE id = ?")?;
                for (i, id) in reorder(&ids, channel_id, before_id).iter().enumerate() {
                    stmt.execute(params![i as i64 + 1, id])?;
                }
            }
            Some(list) => {
                let key = |id: i64| -> Result<Option<(i64, String)>> {
                    Ok(tx
                        .query_row(
                            "SELECT source_id, name FROM channels WHERE id = ?",
                            params![id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?)
                };
                let moved = key(channel_id)?.context("channel not found")?;
                let before = match before_id {
                    Some(id) => key(id)?,
                    None => None,
                };
                let items: Vec<(i64, String)> = tx
                    .prepare(
                        "SELECT source_id, channel_name FROM favorite_list_items WHERE list_id = ? ORDER BY position",
                    )?
                    .query_map(params![list], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                // Reorder by index, then write the positions back.
                let index = |k: &(i64, String)| items.iter().position(|i| i == k);
                let Some(from) = index(&moved) else {
                    return Ok(());
                };
                let ids: Vec<i64> = (0..items.len() as i64).collect();
                let order = reorder(
                    &ids,
                    from as i64,
                    before.as_ref().and_then(index).map(|i| i as i64),
                );
                let mut stmt = tx.prepare(
                    "UPDATE favorite_list_items SET position = ? WHERE list_id = ? AND source_id = ? AND channel_name = ?",
                )?;
                for (pos, idx) in order.iter().enumerate() {
                    let (source_id, name) = &items[*idx as usize];
                    stmt.execute(params![pos as i64 + 1, list, source_id, name])?;
                }
            }
        }
        Ok(())
    })
}

pub fn get_epg_alerts() -> Result<Vec<crate::types::EpgAlert>> {
    let conn = get_conn()?;
    let rows = conn
        .prepare("SELECT id, query, action, created FROM epg_alerts ORDER BY created")?
        .query_map([], |row| {
            Ok(crate::types::EpgAlert {
                id: row.get(0)?,
                query: row.get(1)?,
                action: row.get(2)?,
                created: row.get(3)?,
            })
        })?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

pub fn add_epg_alert(query: &str, action: &str, created: i64) -> Result<i64> {
    let conn = get_conn()?;
    // The same search and action again is the same alert.
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM epg_alerts WHERE lower(query) = lower(?) AND action = ? LIMIT 1",
            params![query, action],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO epg_alerts (query, action, created) VALUES (?, ?, ?)",
        params![query, action, created],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn delete_epg_alert(id: i64) -> Result<()> {
    do_tx(|tx| {
        tx.execute(
            "DELETE FROM epg_alert_applied WHERE alert_id = ?",
            params![id],
        )?;
        tx.execute("DELETE FROM epg_alerts WHERE id = ?", params![id])?;
        Ok(())
    })
}

/// Marks a programme as handled by an alert. False when it already was: an
/// alert acts once per programme, so a reminder or recording the user
/// removed afterwards is not brought back.
pub fn mark_alert_applied(alert_id: i64, programme: &str) -> Result<bool> {
    Ok(get_conn()?.execute(
        "INSERT OR IGNORE INTO epg_alert_applied (alert_id, programme) VALUES (?, ?)",
        params![alert_id, programme],
    )? == 1)
}

/// Forgets handled programmes that have ended (their key starts with the
/// start time, so this keeps the table from growing forever).
pub fn prune_alert_applied(before: i64) -> Result<()> {
    get_conn()?.execute(
        "DELETE FROM epg_alert_applied WHERE CAST(substr(programme, 1, instr(programme, ':') - 1) AS INTEGER) < ?",
        params![before],
    )?;
    Ok(())
}

/// Adds a reminder unless one for the same programme exists already.
pub fn add_epg_if_missing(epg: &EPGNotify) -> Result<bool> {
    Ok(get_conn()?.execute(
        "INSERT OR IGNORE INTO epg (epg_id, channel_name, title, start_timestamp) VALUES (?,?,?,?)",
        params![epg.epg_id, epg.channel_name, epg.title, epg.start_timestamp],
    )? == 1)
}

/// Live channels of one source, for the fallback to another feed.
pub fn get_live_channels_of_source(source_id: i64, show_locked: bool) -> Result<Vec<Channel>> {
    let conn = get_conn()?;
    let mut query = format!(
        "SELECT * FROM channels WHERE source_id = ? AND media_type = {} AND hidden = 0 AND url IS NOT NULL",
        media_type::LIVESTREAM
    );
    if !show_locked {
        query += NOT_IN_LOCKED_GROUP;
    }
    let rows = conn
        .prepare(&query)?
        .query_map(params![source_id], row_to_channel)?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

/// The hand-made EPG assignments and list places of one source, for the
/// favorites backup.
pub fn get_backup_extras(
    tx: &Transaction,
    source_id: i64,
) -> Result<(
    Vec<crate::types::EpgMappingEntry>,
    Vec<crate::types::FavoriteListEntry>,
)> {
    let mappings = tx
        .prepare("SELECT channel_name, xmltv_id FROM epg_mappings WHERE source_id = ?")?
        .query_map(params![source_id], |row| {
            Ok(crate::types::EpgMappingEntry {
                channel_name: row.get(0)?,
                xmltv_id: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let lists = tx
        .prepare(
            r#"
            SELECT l.name, i.channel_name, i.position
            FROM favorite_list_items i JOIN favorite_lists l ON l.id = i.list_id
            WHERE i.source_id = ?
            "#,
        )?
        .query_map(params![source_id], |row| {
            Ok(crate::types::FavoriteListEntry {
                list: row.get(0)?,
                channel_name: row.get(1)?,
                position: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((mappings, lists))
}

/// Restores what [`get_backup_extras`] saved; lists are matched by name and
/// created when missing.
pub fn restore_backup_extras(
    tx: &Transaction,
    source_id: i64,
    mappings: &[crate::types::EpgMappingEntry],
    lists: &[crate::types::FavoriteListEntry],
) -> Result<()> {
    for m in mappings {
        tx.execute(
            r#"
            INSERT INTO epg_mappings (source_id, channel_name, xmltv_id) VALUES (?1, ?2, ?3)
            ON CONFLICT(source_id, channel_name) DO UPDATE SET xmltv_id = ?3
            "#,
            params![source_id, m.channel_name, m.xmltv_id],
        )?;
    }
    for entry in lists {
        let list_id = favorite_list_by_name(tx, &entry.list)?;
        tx.execute(
            r#"
            INSERT INTO favorite_list_items (list_id, source_id, channel_name, position)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(list_id, source_id, channel_name) DO UPDATE SET position = ?4
            "#,
            params![list_id, source_id, entry.channel_name, entry.position],
        )?;
    }
    Ok(())
}

/// The live channel with this number among the given sources, for zapping
/// to a channel the page has not loaded yet.
pub fn get_channel_by_number(
    source_ids: &[i64],
    number: i64,
    show_locked: bool,
) -> Result<Option<Channel>> {
    if source_ids.is_empty() {
        return Ok(None);
    }
    let conn = get_conn()?;
    let mut query = format!(
        "SELECT * FROM channels WHERE number = ? AND media_type = {} AND hidden = 0 AND url IS NOT NULL AND source_id IN ({})",
        media_type::LIVESTREAM,
        generate_placeholders(source_ids.len())
    );
    if !show_locked {
        query += NOT_IN_LOCKED_GROUP;
    }
    query += "\nORDER BY source_id, name LIMIT 1";
    let mut params: Vec<&dyn rusqlite::ToSql> = vec![&number];
    params.extend(to_to_sql(source_ids));
    Ok(conn
        .prepare(&query)?
        .query_row(params_from_iter(params), row_to_channel)
        .optional()?)
}

/// Saves how far a movie or episode was watched. A position close to the end
/// marks it finished; one right at the start changes nothing (a quick look
/// must not wipe a real resume point). Returns what is stored now, None when
/// nothing changed.
pub fn save_watch_progress(
    source_id: i64,
    url: &str,
    position: f64,
    duration: Option<f64>,
) -> Result<Option<WatchProgress>> {
    save_watch_progress_on(&*get_conn()?, source_id, url, position, duration)
}

fn save_watch_progress_on(
    conn: &rusqlite::Connection,
    source_id: i64,
    url: &str,
    position: f64,
    duration: Option<f64>,
) -> Result<Option<WatchProgress>> {
    if !position.is_finite() || position < 0.0 {
        return Ok(None);
    }
    let duration = duration.filter(|d| d.is_finite() && *d > 0.0);
    let finished = duration
        .is_some_and(|d| position >= d * FINISHED_SHARE || d - position <= FINISHED_REST_SECONDS);
    if !finished && position < RESUME_MIN_SECONDS {
        return Ok(None);
    }
    let stored_position = if finished { None } else { Some(position) };
    conn.execute(
        r#"
          INSERT INTO watch_progress (source_id, url, position, duration, finished, updated)
          VALUES (?1, ?2, ?3, ?4, ?5, strftime('%s', 'now'))
          ON CONFLICT (source_id, url) DO UPDATE SET
            position = ?3, duration = COALESCE(?4, duration), finished = ?5, updated = strftime('%s', 'now')
        "#,
        params![source_id, url, stored_position, duration, finished],
    )?;
    conn.execute(
        "DELETE FROM watch_progress WHERE updated < strftime('%s', 'now') - ?",
        params![WATCH_PROGRESS_KEEP_SECONDS],
    )?;
    Ok(Some(WatchProgress {
        source_id,
        url: url.to_string(),
        position: stored_position,
        duration,
        finished,
    }))
}

/// Where to resume a movie or episode, if it was left midway.
pub fn get_resume_position(source_id: i64, url: &str) -> Result<Option<f64>> {
    get_resume_position_on(&*get_conn()?, source_id, url)
}

fn get_resume_position_on(
    conn: &rusqlite::Connection,
    source_id: i64,
    url: &str,
) -> Result<Option<f64>> {
    Ok(conn
        .query_row(
            "SELECT position FROM watch_progress WHERE source_id = ? AND url = ? AND finished = 0",
            params![source_id, url],
            |row| row.get::<_, Option<f64>>(0),
        )
        .optional()?
        .flatten())
}

/// Forgets how far a movie or episode was watched ("play from the start",
/// "mark as unwatched").
/// "Mark as watched": finished, so the next play starts at the beginning.
pub fn mark_watch_finished(source_id: i64, url: &str) -> Result<()> {
    mark_watch_finished_on(&*get_conn()?, source_id, url)
}

fn mark_watch_finished_on(conn: &Connection, source_id: i64, url: &str) -> Result<()> {
    conn.execute(
        r#"
          INSERT INTO watch_progress (source_id, url, position, duration, finished, updated)
          VALUES (?1, ?2, NULL, NULL, 1, strftime('%s', 'now'))
          ON CONFLICT (source_id, url) DO UPDATE SET
            position = NULL, finished = 1, updated = strftime('%s', 'now')
        "#,
        params![source_id, url],
    )?;
    Ok(())
}

/// The stored progress of these URLs of one source (local files use 0).
pub fn get_watch_progress_for(source_id: i64, urls: &[String]) -> Result<Vec<WatchProgress>> {
    get_watch_progress_for_on(&*get_conn()?, source_id, urls)
}

fn get_watch_progress_for_on(
    conn: &Connection,
    source_id: i64,
    urls: &[String],
) -> Result<Vec<WatchProgress>> {
    let mut statement = conn.prepare(
        "SELECT position, duration, finished FROM watch_progress WHERE source_id = ? AND url = ?",
    )?;
    let mut progress = Vec::new();
    for url in urls {
        if let Some((position, duration, finished)) = statement
            .query_row(params![source_id, url], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
        {
            progress.push(WatchProgress {
                source_id,
                url: url.clone(),
                position,
                duration,
                finished,
            });
        }
    }
    Ok(progress)
}

pub fn clear_watch_progress(source_id: i64, url: &str) -> Result<()> {
    get_conn()?.execute(
        "DELETE FROM watch_progress WHERE source_id = ? AND url = ?",
        params![source_id, url],
    )?;
    Ok(())
}

#[cfg(test)]
mod test_sql {
    use super::{country_like_patterns, get_preserve, restore_preserve};
    use rusqlite::Connection;

    fn filters() -> crate::types::Filters {
        serde_json::from_str(
            r#"{"query":null,"source_ids":[1],"media_types":[0,1,2],"view_type":0,"page":1,
              "series_id":null,"group_id":null,"use_keywords":false,"sort":0,"season":null}"#,
        )
        .unwrap()
    }

    #[test]
    fn test_episodes_are_listed_in_their_series_only() {
        let mut f = filters();
        assert!(super::lists_no_episodes(&f));
        f.view_type = crate::view_type::FAVORITES;
        assert!(!super::lists_no_episodes(&f));
        f.view_type = crate::view_type::ALL;
        f.series_id = Some(7);
        assert!(!super::lists_no_episodes(&f));
    }

    #[test]
    fn test_hidden_view_lists_hidden_entries() {
        let conn = super::test_db();
        conn.execute_batch(
            r#"
            INSERT INTO groups (id, name, source_id, hidden, locked) VALUES
              (1, 'G', 1, 1, 0), (2, 'Adult', 1, 1, 1), (3, 'Open', 1, 0, 0);
            INSERT INTO channels (name, url, source_id, media_type, hidden, favorite, group_id) VALUES
              ('A', 'a', 1, 0, 1, 0, 3), ('B', 'b', 1, 0, 0, 0, 3), ('X', 'x', 1, 0, 1, 0, 2);
            "#,
        )
        .unwrap();
        let names = |f| -> Vec<String> {
            super::search_hidden_on(&conn, f)
                .unwrap()
                .into_iter()
                .map(|c| c.name)
                .collect()
        };
        assert_eq!(names(filters()), ["A", "G"]);
        let mut all = filters();
        all.show_locked = true;
        assert_eq!(names(all), ["A", "Adult", "G", "X"]);
    }

    #[test]
    fn test_continue_watching() {
        let conn = super::test_db();
        conn.execute_batch(
            r#"
            INSERT INTO groups (id, name, source_id, locked) VALUES (1, 'Adult', 1, 1);
            INSERT INTO channels (name, url, source_id, media_type, series_id, season_id, group_id) VALUES
              ('Movie', 'm', 1, 1, NULL, NULL, NULL), ('Done', 'd', 1, 1, NULL, NULL, NULL),
              ('Locked', 'l', 1, 1, NULL, NULL, 1),
              ('E1', 'e1', 1, 1, 7, 1, NULL), ('E2', 'e2', 1, 1, 7, 1, NULL),
              ('LE', 'le', 1, 1, 8, 1, NULL), ('LS', '8', 1, 2, NULL, NULL, 1);
            INSERT INTO watch_progress (source_id, url, position, duration, finished, updated) VALUES
              (1, 'm', 60, 100, 0, 10), (1, 'd', NULL, 100, 1, 20), (1, 'l', 60, 100, 0, 30),
              (1, 'e1', 60, 100, 0, 11), (1, 'e2', 60, 100, 0, 12), (1, 'le', 60, 100, 0, 13);
            "#,
        )
        .unwrap();
        let list = super::continue_watching_on(&conn, &filters()).unwrap();
        let names: Vec<&str> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["E2", "Movie"]);
        assert_eq!(list[0].watch_position, Some(60.0));
        let mut open = filters();
        open.show_locked = true;
        assert_eq!(super::continue_watching_on(&conn, &open).unwrap().len(), 4);
    }

    #[test]
    fn test_restore_an_older_backup() {
        let dir =
            std::env::temp_dir().join(format!("streameo-test-restore-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.sqlite");
        {
            // A database as the very first version created it.
            let mut old = Connection::open(&path).unwrap();
            super::create_structure(&old).unwrap();
            old.execute(
                "INSERT INTO sources (name, source_type) VALUES ('Old', 1)",
                [],
            )
            .unwrap();
            super::upgrade_backup(&mut old).unwrap();
        }
        let mut live = super::test_db();
        live.execute_batch(
            "INSERT INTO favorite_lists (name) VALUES ('Mine'); INSERT INTO groups (name, source_id) VALUES ('G', 1);",
        )
        .unwrap();
        live.execute(
            "ATTACH DATABASE ?1 AS backup",
            [path.to_string_lossy().to_string()],
        )
        .unwrap();
        super::restore_from_attached(&mut live).unwrap();
        live.execute("DETACH DATABASE backup", []).unwrap();
        let (name, lists): (String, i64) = live
            .query_row(
                "SELECT name, (SELECT COUNT(*) FROM favorite_lists) FROM sources",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((name.as_str(), lists), ("Old", 0));
        // A newer one, and something that is no backup.
        let mut newer = super::test_db();
        newer.execute_batch("PRAGMA user_version = 999").unwrap();
        assert!(super::upgrade_backup(&mut newer).is_err());
        assert!(super::upgrade_backup(&mut Connection::open_in_memory().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn groups_db() -> Connection {
        let conn = super::test_db();
        conn.execute_batch(
            r#"
            INSERT INTO groups (name, source_id, hidden, locked) VALUES
              ('Kids', 1, 0, 1), ('Adult', 1, 1, 1), ('News', 1, 0, 0);
            "#,
        )
        .unwrap();
        conn
    }

    fn locked(conn: &Connection, name: &str) -> bool {
        conn.query_row("SELECT locked FROM groups WHERE name = ?", [name], |r| {
            r.get(0)
        })
        .unwrap()
    }

    #[test]
    fn test_refresh_keeps_group_locks() {
        let mut conn = groups_db();
        let tx = conn.transaction().unwrap();
        let preserve = get_preserve(&tx, 1).unwrap();
        // A refresh recreates the groups unlocked.
        tx.execute("UPDATE groups SET locked = 0, hidden = 0", [])
            .unwrap();
        restore_preserve(&tx, 1, preserve, true).unwrap();
        tx.commit().unwrap();
        assert!(locked(&conn, "Kids"));
        assert!(locked(&conn, "Adult"));
        assert!(!locked(&conn, "News"));
    }

    #[test]
    fn test_no_locks_without_a_pin_and_no_unhiding() {
        let mut conn = groups_db();
        let tx = conn.transaction().unwrap();
        let preserve = get_preserve(&tx, 1).unwrap();
        // The PIN was removed (all unlocked) and "Kids" hidden since the backup.
        tx.execute("UPDATE groups SET locked = 0", []).unwrap();
        tx.execute("UPDATE groups SET hidden = 1 WHERE name = 'Kids'", [])
            .unwrap();
        restore_preserve(&tx, 1, preserve, false).unwrap();
        tx.commit().unwrap();
        assert!(!locked(&conn, "Kids"));
        assert!(!locked(&conn, "Adult"));
        let hidden: bool = conn
            .query_row("SELECT hidden FROM groups WHERE name = 'Kids'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(hidden);
    }

    #[test]
    fn test_restore_never_removes_a_lock() {
        let mut conn = groups_db();
        let tx = conn.transaction().unwrap();
        let mut preserve = get_preserve(&tx, 1).unwrap();
        // A crafted favorites backup that says "not locked".
        preserve.iter_mut().for_each(|p| p.locked = false);
        restore_preserve(&tx, 1, preserve, true).unwrap();
        tx.commit().unwrap();
        assert!(locked(&conn, "Kids"));
        assert!(locked(&conn, "Adult"));
    }

    #[test]
    fn test_overlapping_recordings_count_per_source() {
        use super::count_overlapping_recordings_on;
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE channels (id INTEGER PRIMARY KEY, source_id INTEGER);
            CREATE TABLE scheduled_recordings (id INTEGER PRIMARY KEY, channel_id INTEGER,
              title TEXT, start_timestamp INTEGER, end_timestamp INTEGER, status INTEGER);
            INSERT INTO channels (id, source_id) VALUES (1, 1), (2, 1), (3, 2);
            INSERT INTO scheduled_recordings (channel_id, start_timestamp, end_timestamp, status)
            VALUES (2, 100, 200, 0), (2, 150, 250, 1), (3, 100, 200, 0),
                   (2, 300, 400, 0), (2, 100, 200, 3), (1, 100, 200, 0);
            "#,
        )
        .unwrap();
        // Same source, overlapping, pending or running; not the other source,
        // not later, not failed, not the programme itself.
        assert_eq!(
            count_overlapping_recordings_on(&conn, 1, 100, 200).unwrap(),
            2
        );
        assert_eq!(
            count_overlapping_recordings_on(&conn, 3, 100, 200).unwrap(),
            0
        );
    }

    #[test]
    fn test_failed_recording_can_be_scheduled_again() {
        use super::add_scheduled_recording_on;
        use crate::types::ScheduledRecording;
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE scheduled_recordings (id INTEGER PRIMARY KEY, channel_id INTEGER NOT NULL,
              title TEXT, start_timestamp INTEGER NOT NULL, end_timestamp INTEGER NOT NULL,
              status INTEGER DEFAULT 0, error TEXT, files TEXT, created INTEGER);
            CREATE UNIQUE INDEX index_scheduled_recordings_unique
              ON scheduled_recordings(channel_id, start_timestamp);
            "#,
        )
        .unwrap();
        let rec = ScheduledRecording {
            id: None,
            channel_id: 1,
            title: Some("News".into()),
            start_timestamp: 100,
            end_timestamp: 200,
            status: 0,
            error: None,
            channel_name: None,
        };
        let id = add_scheduled_recording_on(&conn, &rec).unwrap();
        // Still pending: a second schedule is refused with a clear message.
        assert!(add_scheduled_recording_on(&conn, &rec).is_err());
        conn.execute("UPDATE scheduled_recordings SET status = 3", [])
            .unwrap();
        use super::{add_recording_file_on, get_recording_files_on};
        add_recording_file_on(&conn, id, "a.ts").unwrap();
        add_recording_file_on(&conn, id, "a.ts").unwrap();
        add_recording_file_on(&conn, id, "it's b.ts").unwrap();
        assert_eq!(
            get_recording_files_on(&conn, id).unwrap(),
            ["a.ts", "it's b.ts"]
        );
        let again = ScheduledRecording {
            end_timestamp: 300,
            ..rec
        };
        assert_eq!(add_scheduled_recording_on(&conn, &again).unwrap(), id);
        // A new recording starts without the files of the old one.
        assert!(get_recording_files_on(&conn, id).unwrap().is_empty());
        let (status, end): (u8, i64) = conn
            .query_row(
                "SELECT status, end_timestamp FROM scheduled_recordings",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((status, end), (0, 300));
    }

    fn progress_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE watch_progress (source_id INTEGER NOT NULL, url TEXT NOT NULL,
              position REAL, duration REAL, finished INTEGER NOT NULL DEFAULT 0,
              updated INTEGER NOT NULL, PRIMARY KEY (source_id, url));
            "#,
        )
        .unwrap();
        conn
    }

    #[test]
    fn test_watch_progress_resume_and_finish() {
        use super::{get_resume_position_on, save_watch_progress_on};
        let conn = progress_db();
        // A quick look stores nothing.
        assert!(
            save_watch_progress_on(&conn, 1, "u", 4.0, Some(5400.0))
                .unwrap()
                .is_none()
        );
        assert_eq!(get_resume_position_on(&conn, 1, "u").unwrap(), None);
        // Midway: resume there.
        save_watch_progress_on(&conn, 1, "u", 2520.0, Some(5400.0)).unwrap();
        assert_eq!(get_resume_position_on(&conn, 1, "u").unwrap(), Some(2520.0));
        // Leaving again right after the start keeps the resume point.
        assert!(
            save_watch_progress_on(&conn, 1, "u", 3.0, Some(5400.0))
                .unwrap()
                .is_none()
        );
        assert_eq!(get_resume_position_on(&conn, 1, "u").unwrap(), Some(2520.0));
        // In the credits: finished, the next play starts at the beginning.
        let stored = save_watch_progress_on(&conn, 1, "u", 5200.0, Some(5400.0))
            .unwrap()
            .unwrap();
        assert!(stored.finished);
        assert_eq!(stored.position, None);
        assert_eq!(get_resume_position_on(&conn, 1, "u").unwrap(), None);
        // Other sources and URLs are apart.
        assert_eq!(get_resume_position_on(&conn, 2, "u").unwrap(), None);
    }

    #[test]
    fn test_mark_watched_and_read_back() {
        use super::{
            get_resume_position_on, get_watch_progress_for_on, mark_watch_finished_on,
            save_watch_progress_on,
        };
        let conn = progress_db();
        save_watch_progress_on(&conn, 0, "C:/rec/a.ts", 600.0, Some(3600.0)).unwrap();
        let read = get_watch_progress_for_on(
            &conn,
            0,
            &["C:/rec/a.ts".to_string(), "C:/rec/b.ts".to_string()],
        )
        .unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].position, Some(600.0));
        assert!(!read[0].finished);
        mark_watch_finished_on(&conn, 0, "C:/rec/a.ts").unwrap();
        mark_watch_finished_on(&conn, 0, "C:/rec/b.ts").unwrap();
        assert_eq!(
            get_resume_position_on(&conn, 0, "C:/rec/a.ts").unwrap(),
            None
        );
        let read = get_watch_progress_for_on(&conn, 0, &["C:/rec/a.ts".to_string()]).unwrap();
        assert!(read[0].finished);
        assert_eq!(read[0].duration, Some(3600.0));
    }

    #[test]
    fn test_watch_progress_without_duration() {
        use super::{get_resume_position_on, save_watch_progress_on};
        let conn = progress_db();
        save_watch_progress_on(&conn, 1, "u", 600.0, None).unwrap();
        assert_eq!(get_resume_position_on(&conn, 1, "u").unwrap(), Some(600.0));
        assert!(
            save_watch_progress_on(&conn, 1, "u", f64::NAN, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_reorder() {
        use super::reorder;
        assert_eq!(reorder(&[1, 2, 3, 4], 4, Some(2)), vec![1, 4, 2, 3]);
        assert_eq!(reorder(&[1, 2, 3, 4], 1, None), vec![2, 3, 4, 1]);
        assert_eq!(reorder(&[1, 2, 3], 2, Some(9)), vec![1, 3, 2]);
        assert_eq!(reorder(&[1, 2, 3], 3, Some(1)), vec![3, 1, 2]);
    }

    #[test]
    fn test_country_patterns() {
        assert!(country_like_patterns(None).is_empty());
        assert!(country_like_patterns(Some("TUR")).is_empty());
        assert!(country_like_patterns(Some("1%")).is_empty());
        let p = country_like_patterns(Some("tr"));
        assert!(p.contains(&"TR:%".to_string()));
        assert!(p.contains(&"[TR]%".to_string()));
        assert!(p.contains(&"TR |%".to_string()));
    }
}
