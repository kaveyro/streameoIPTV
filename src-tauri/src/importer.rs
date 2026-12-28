//! Merges a downloaded playlist into the channels a source already has.
//!
//! A refresh used to delete every row of the source and insert the new list,
//! carrying favorites, history, hidden and locked state over by name. That
//! gave channels new ids, mixed up entries sharing a name and lost the state
//! of anything the provider left out once. Here, rows are matched instead:
//! what is still offered keeps its row (and so its id and state), new entries
//! are added, and only what disappeared is removed. The state of removed
//! entries waits in `lost_state` for them to come back.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Result, bail};
use rusqlite::{Transaction, params};

use crate::types::{Channel, ChannelHttpHeaders};
use crate::{log, media_type, sql};

/// State of entries that did not come back for this long is dropped.
const LOST_STATE_KEEP_SECONDS: i64 = 365 * 24 * 60 * 60;

/// Imports write for up to minutes; two at once would only run into the
/// busy timeout and throw a finished download away.
static IMPORT_LOCK: Mutex<()> = Mutex::new(());

/// Held while a source is imported.
pub fn lock() -> MutexGuard<'static, ()> {
    IMPORT_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a channel is recognized by between two refreshes.
type Key = (u8, String, Option<String>);

/// Ids and addresses of the channels added under one name, in order.
type Added = VecDeque<(i64, Option<String>)>;

/// A row the provider no longer offers under the same name and address.
struct Leftover {
    id: i64,
    name: String,
    url: Option<String>,
    media_type: u8,
}

#[derive(Default)]
struct State {
    favorite: bool,
    favorite_position: Option<i64>,
    last_watched: Option<i64>,
    hidden: bool,
}

impl State {
    fn is_empty(&self) -> bool {
        !self.favorite && self.last_watched.is_none() && !self.hidden
    }
}

pub struct Import<'a> {
    tx: &'a Transaction<'a>,
    source_id: i64,
    /// Rows from before, not seen in the new list yet. Duplicates (same name
    /// and address) are matched in order.
    known: HashMap<Key, VecDeque<i64>>,
    types_before: HashSet<u8>,
    types_now: HashSet<u8>,
    /// Channels added by this import, by type and name.
    added: HashMap<(u8, String), Added>,
    groups: HashMap<String, i64>,
    added_groups: HashMap<String, i64>,
    position: i64,
}

impl<'a> Import<'a> {
    pub fn begin(tx: &'a Transaction<'a>, source_id: i64) -> Result<Self> {
        let mut known: HashMap<Key, VecDeque<i64>> = HashMap::new();
        let mut types_before = HashSet::new();
        let mut stmt = tx.prepare(
            r#"
              SELECT id, name, url, media_type FROM channels
              WHERE source_id = ? AND series_id IS NULL
              ORDER BY id
            "#,
        )?;
        let mut rows = stmt.query(params![source_id])?;
        while let Some(row) = rows.next()? {
            let media_type: u8 = row.get(3)?;
            types_before.insert(media_type);
            known
                .entry((media_type, row.get(1)?, row.get(2)?))
                .or_default()
                .push_back(row.get(0)?);
        }
        drop(rows);
        drop(stmt);
        Ok(Self {
            tx,
            source_id,
            known,
            types_before,
            types_now: HashSet::new(),
            added: HashMap::new(),
            groups: HashMap::new(),
            added_groups: HashMap::new(),
            position: 0,
        })
    }

    /// Whether the source had entries of this type before the import.
    pub fn had(&self, media_type: u8) -> bool {
        self.types_before.contains(&media_type)
    }

    /// Whether the source has groups of this type.
    pub fn had_groups(&self, media_type: u8) -> Result<bool> {
        Ok(self.tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM groups WHERE source_id = ? AND media_type = ?)",
            params![self.source_id, media_type],
            |row| row.get(0),
        )?)
    }

    /// Adds or updates one entry of the new list, in the provider's order.
    pub fn add(
        &mut self,
        mut channel: Channel,
        headers: Option<ChannelHttpHeaders>,
    ) -> Result<i64> {
        channel.source_id = Some(self.source_id);
        channel.group_id = match channel.group.clone() {
            Some(group) => Some(self.group(&group, &channel.image, channel.media_type)?),
            None => None,
        };
        self.position += 1;
        let key = (
            channel.media_type,
            channel.name.clone(),
            channel.url.clone(),
        );
        let existing = self.known.get_mut(&key).and_then(VecDeque::pop_front);
        self.types_now.insert(channel.media_type);
        let id = match existing {
            Some(id) => {
                self.tx
                    .prepare_cached(
                        r#"
                          UPDATE channels
                          SET group_id = ?, image = ?, stream_id = ?, tv_archive = ?,
                              epg_channel_id = ?, number = ?, position = ?
                          WHERE id = ?
                        "#,
                    )?
                    .execute(params![
                        channel.group_id,
                        channel.image,
                        channel.stream_id,
                        channel.tv_archive,
                        channel.epg_channel_id,
                        channel.number,
                        self.position,
                        id
                    ])?;
                self.tx
                    .prepare_cached("DELETE FROM channel_http_headers WHERE channel_id = ?")?
                    .execute(params![id])?;
                id
            }
            None => {
                self.tx
                    .prepare_cached(
                        r#"
                          INSERT INTO channels (name, group_id, image, url, source_id, media_type,
                            favorite, stream_id, tv_archive, epg_channel_id, number, position)
                          VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?)
                        "#,
                    )?
                    .execute(params![
                        channel.name,
                        channel.group_id,
                        channel.image,
                        channel.url,
                        self.source_id,
                        channel.media_type,
                        channel.stream_id,
                        channel.tv_archive,
                        channel.epg_channel_id,
                        channel.number,
                        self.position
                    ])?;
                let id = self.tx.last_insert_rowid();
                self.added
                    .entry((channel.media_type, channel.name))
                    .or_default()
                    .push_back((id, channel.url));
                id
            }
        };
        if let Some(mut headers) = headers {
            headers.channel_id = Some(id);
            sql::insert_channel_headers(self.tx, headers)?;
        }
        Ok(id)
    }

    fn group(&mut self, name: &str, image: &Option<String>, media_type: u8) -> Result<i64> {
        if let Some(id) = self.groups.get(name) {
            return Ok(*id);
        }
        let position = self.groups.len() as i64;
        let existing: Option<i64> = self
            .tx
            .prepare_cached("SELECT id FROM groups WHERE name = ? AND source_id = ?")?
            .query_map(params![name, self.source_id], |row| row.get(0))?
            .next()
            .transpose()?;
        let id = match existing {
            Some(id) => {
                self.tx
                    .prepare_cached(
                        "UPDATE groups SET image = ?, media_type = ?, position = ? WHERE id = ?",
                    )?
                    .execute(params![image, media_type, position, id])?;
                id
            }
            None => {
                self.tx
                    .prepare_cached(
                        "INSERT INTO groups (name, image, source_id, media_type, position) VALUES (?, ?, ?, ?, ?)",
                    )?
                    .execute(params![name, image, self.source_id, media_type, position])?;
                let id = self.tx.last_insert_rowid();
                self.added_groups.insert(name.to_string(), id);
                id
            }
        };
        self.groups.insert(name.to_string(), id);
        Ok(id)
    }

    /// Ends a refresh: removes what the new list no longer has and gives
    /// entries that came back (or got a new address) their state.
    ///
    /// Fails, for the caller to roll back, when the list came back empty: an
    /// expired account or a provider in trouble answers with an empty or
    /// foreign page, which must not cost the user the whole source.
    /// `keep_missing_types` does the same per type (live, movies, series),
    /// where the provider sends them as separate lists.
    ///
    /// `restore_locks` is false while no parental PIN exists: a lock nobody
    /// can open would make the group vanish for good.
    pub fn finish_refresh(mut self, keep_missing_types: bool, restore_locks: bool) -> Result<()> {
        if !self.types_before.is_empty() && self.types_now.is_empty() {
            bail!("The provider sent an empty channel list, keeping the previous one");
        }
        let mut kept_types = HashSet::new();
        if keep_missing_types {
            for media_type in self.types_before.difference(&self.types_now) {
                log::log(format!(
                    "source {}: the list of type {media_type} came back empty, keeping the previous one",
                    self.source_id
                ));
                kept_types.insert(*media_type);
            }
        }
        let now = chrono::Utc::now().timestamp();
        let leftovers: Vec<Leftover> = self
            .known
            .drain()
            .filter(|((media_type, ..), _)| !kept_types.contains(media_type))
            .flat_map(|((media_type, name, url), ids)| {
                ids.into_iter().map(move |id| Leftover {
                    id,
                    name: name.clone(),
                    url: url.clone(),
                    media_type,
                })
            })
            .collect();
        for leftover in leftovers {
            self.remove(leftover, now)?;
        }
        self.restore_lost_channels()?;
        self.sweep_episodes()?;
        self.sweep_groups(now)?;
        self.restore_lost_groups(restore_locks)?;
        self.tx.execute(
            "DELETE FROM lost_state WHERE since < ?",
            params![now - LOST_STATE_KEEP_SECONDS],
        )?;
        Ok(())
    }

    /// Removes a channel that is gone. When the import added one of the same
    /// name, only its address changed: that one takes over everything.
    fn remove(&mut self, old: Leftover, now: i64) -> Result<()> {
        let tx = self.tx;
        let state = tx
            .prepare_cached(
                "SELECT favorite, favorite_position, last_watched, hidden FROM channels WHERE id = ?",
            )?
            .query_row(params![old.id], |row| {
                Ok(State {
                    favorite: row.get::<_, Option<bool>>(0)?.unwrap_or(false),
                    favorite_position: row.get(1)?,
                    last_watched: row.get(2)?,
                    hidden: row.get::<_, Option<bool>>(3)?.unwrap_or(false),
                })
            })?;
        let successor = self
            .added
            .get_mut(&(old.media_type, old.name.clone()))
            .and_then(VecDeque::pop_front);
        match successor {
            Some((id, url)) => {
                self.apply(id, &state)?;
                tx.prepare_cached(
                    "UPDATE OR IGNORE scheduled_recordings SET channel_id = ? WHERE channel_id = ?",
                )?
                .execute(params![id, old.id])?;
                if old.media_type == media_type::MOVIE {
                    tx.prepare_cached(
                        "UPDATE OR IGNORE watch_progress SET url = ? WHERE source_id = ? AND url = ?",
                    )?
                    .execute(params![url, self.source_id, old.url])?;
                }
            }
            None => {
                // A recording still to come keeps its channel: it may well
                // work, and otherwise fails with a message instead of
                // disappearing from the schedule without one.
                let needed: bool = tx
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM scheduled_recordings WHERE channel_id = ? AND status IN (0, 1))",
                    )?
                    .query_row(params![old.id], |row| row.get(0))?;
                if needed {
                    return Ok(());
                }
                if !state.is_empty() {
                    tx.prepare_cached(
                        r#"
                          INSERT INTO lost_state (source_id, is_group, name, media_type, favorite,
                            favorite_position, last_watched, hidden, locked, since)
                          VALUES (?, 0, ?, ?, ?, ?, ?, ?, 0, ?)
                        "#,
                    )?
                    .execute(params![
                        self.source_id,
                        old.name,
                        old.media_type,
                        state.favorite,
                        state.favorite_position,
                        state.last_watched,
                        state.hidden,
                        now
                    ])?;
                }
            }
        }
        // What points at the channel goes first.
        for query in [
            "DELETE FROM scheduled_recordings WHERE channel_id = ?",
            "DELETE FROM channel_http_headers WHERE channel_id = ?",
            "DELETE FROM channels WHERE id = ?",
        ] {
            tx.prepare_cached(query)?.execute(params![old.id])?;
        }
        Ok(())
    }

    fn apply(&self, id: i64, state: &State) -> Result<()> {
        if state.is_empty() {
            return Ok(());
        }
        self.tx
            .prepare_cached(
                r#"
                  UPDATE channels
                  SET favorite = ?, favorite_position = ?, last_watched = ?, hidden = ?
                  WHERE id = ?
                "#,
            )?
            .execute(params![
                state.favorite,
                state.favorite_position,
                state.last_watched,
                state.hidden,
                id
            ])?;
        Ok(())
    }

    /// Channels missing in an earlier refresh that are back now.
    fn restore_lost_channels(&mut self) -> Result<()> {
        let lost: Vec<(i64, u8, String, State)> = self
            .tx
            .prepare(
                r#"
                  SELECT id, media_type, name, favorite, favorite_position, last_watched, hidden
                  FROM lost_state WHERE source_id = ? AND is_group = 0
                  ORDER BY id
                "#,
            )?
            .query_map(params![self.source_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    State {
                        favorite: row.get(3)?,
                        favorite_position: row.get(4)?,
                        last_watched: row.get(5)?,
                        hidden: row.get(6)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (lost_id, media_type, name, state) in lost {
            let Some((id, _)) = self
                .added
                .get_mut(&(media_type, name))
                .and_then(VecDeque::pop_front)
            else {
                continue;
            };
            self.apply(id, &state)?;
            self.tx
                .execute("DELETE FROM lost_state WHERE id = ?", params![lost_id])?;
        }
        Ok(())
    }

    /// Episodes are loaded when their series is opened. They are fetched
    /// again after a refresh, except that those with state of their own (or
    /// half watched) stay: they are shown without opening the series.
    /// Seasons stay as long as their series, so an open one keeps its id.
    fn sweep_episodes(&self) -> Result<()> {
        self.tx.execute(
            "DELETE FROM series_loaded WHERE source_id = ?",
            params![self.source_id],
        )?;
        self.tx.execute(
            r#"
              DELETE FROM channels
              WHERE source_id = ? AND series_id IS NOT NULL
              AND COALESCE(favorite, 0) = 0 AND COALESCE(hidden, 0) = 0
              AND last_watched IS NULL
              AND NOT EXISTS (
                SELECT 1 FROM watch_progress w
                WHERE w.source_id = channels.source_id AND w.url = channels.url
                AND w.finished = 0
              )
            "#,
            params![self.source_id],
        )?;
        self.tx.execute(
            r#"
              DELETE FROM seasons
              WHERE source_id = ?1 AND id NOT IN (
                SELECT season_id FROM channels
                WHERE source_id = ?1 AND season_id IS NOT NULL
              )
              AND CAST(series_id AS TEXT) NOT IN (
                SELECT url FROM channels
                WHERE source_id = ?1 AND media_type = ?2 AND url IS NOT NULL
              )
            "#,
            params![self.source_id, media_type::SERIE],
        )?;
        Ok(())
    }

    fn sweep_groups(&self, now: i64) -> Result<()> {
        let touched: HashSet<i64> = self.groups.values().copied().collect();
        let gone: Vec<(i64, String, bool, bool)> = self
            .tx
            .prepare(
                r#"
                  SELECT id, name, COALESCE(hidden, 0), COALESCE(locked, 0) FROM groups
                  WHERE source_id = ?1
                  AND id NOT IN (
                    SELECT group_id FROM channels WHERE source_id = ?1 AND group_id IS NOT NULL
                  )
                "#,
            )?
            .query_map(params![self.source_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(id, ..)| !touched.contains(id))
            .collect();
        for (id, name, hidden, locked) in gone {
            if hidden || locked {
                self.tx.execute(
                    r#"
                      INSERT INTO lost_state (source_id, is_group, name, favorite, hidden, locked, since)
                      VALUES (?, 1, ?, 0, ?, ?, ?)
                    "#,
                    params![self.source_id, name, hidden, locked, now],
                )?;
            }
            self.tx
                .execute("DELETE FROM groups WHERE id = ?", params![id])?;
        }
        Ok(())
    }

    fn restore_lost_groups(&self, restore_locks: bool) -> Result<()> {
        for (name, id) in &self.added_groups {
            self.tx.execute(
                r#"
                  UPDATE groups SET
                    hidden = MAX(COALESCE(hidden, 0), COALESCE((SELECT MAX(hidden) FROM lost_state
                      WHERE source_id = ?1 AND is_group = 1 AND name = ?2), 0)),
                    locked = MAX(COALESCE(locked, 0), ?4 * COALESCE((SELECT MAX(locked) FROM lost_state
                      WHERE source_id = ?1 AND is_group = 1 AND name = ?2), 0))
                  WHERE id = ?3
                "#,
                params![self.source_id, name, id, restore_locks],
            )?;
            self.tx.execute(
                "DELETE FROM lost_state WHERE source_id = ? AND is_group = 1 AND name = ?",
                params![self.source_id, name],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test_import {
    use super::Import;
    use crate::types::Channel;
    use crate::{media_type, sql};
    use rusqlite::Connection;

    fn channel(name: &str, url: &str, media_type: u8, group: Option<&str>) -> Channel {
        Channel {
            id: None,
            name: name.into(),
            url: Some(url.into()),
            group: group.map(str::to_string),
            image: None,
            media_type,
            source_id: None,
            series_id: None,
            group_id: None,
            favorite: false,
            stream_id: None,
            tv_archive: None,
            season_id: None,
            episode_num: None,
            hidden: None,
            epg_channel_id: None,
            number: None,
            watch_position: None,
            watch_duration: None,
            watch_finished: None,
        }
    }

    fn live(name: &str, url: &str) -> Channel {
        channel(name, url, media_type::LIVESTREAM, Some("News"))
    }

    fn refresh(conn: &mut Connection, list: Vec<Channel>) -> anyhow::Result<()> {
        let tx = conn.transaction()?;
        let mut import = Import::begin(&tx, 1)?;
        for c in list {
            import.add(c, None)?;
        }
        import.finish_refresh(true, true)?;
        tx.commit()?;
        Ok(())
    }

    fn one<T: rusqlite::types::FromSql>(conn: &Connection, query: &str) -> T {
        conn.query_row(query, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn test_refresh_keeps_ids_and_state() {
        let mut conn = sql::test_db();
        refresh(&mut conn, vec![live("A", "a"), live("B", "b")]).unwrap();
        let id: i64 = one(&conn, "SELECT id FROM channels WHERE name = 'B'");
        conn.execute("UPDATE channels SET favorite = 1 WHERE name = 'B'", [])
            .unwrap();
        conn.execute("UPDATE groups SET locked = 1", []).unwrap();
        refresh(
            &mut conn,
            vec![live("C", "c"), live("B", "b"), live("A", "a")],
        )
        .unwrap();
        assert_eq!(
            one::<i64>(&conn, "SELECT id FROM channels WHERE name = 'B'"),
            id
        );
        assert_eq!(
            one::<i64>(&conn, "SELECT favorite FROM channels WHERE name = 'B'"),
            1
        );
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM channels"), 3);
        assert_eq!(one::<i64>(&conn, "SELECT locked FROM groups"), 1);
        // The provider's new order.
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT group_concat(name, '') FROM (SELECT name FROM channels ORDER BY position)"
            ),
            "CBA"
        );
    }

    #[test]
    fn test_an_empty_answer_changes_nothing() {
        let mut conn = sql::test_db();
        refresh(&mut conn, vec![live("A", "a")]).unwrap();
        assert!(refresh(&mut conn, vec![]).is_err());
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM channels"), 1);
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM groups"), 1);
    }

    #[test]
    fn test_an_empty_type_is_kept() {
        let mut conn = sql::test_db();
        let movie = channel("M", "m", media_type::MOVIE, Some("Films"));
        refresh(&mut conn, vec![live("A", "a"), movie]).unwrap();
        refresh(&mut conn, vec![live("B", "b")]).unwrap();
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT group_concat(name, '') FROM (SELECT name FROM channels ORDER BY name)"
            ),
            "BM"
        );
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM groups"), 2);
    }

    #[test]
    fn test_same_name_entries_keep_their_own_state() {
        let mut conn = sql::test_db();
        let list = || {
            vec![
                channel("Dune", "1", media_type::MOVIE, None),
                channel("Dune", "2", media_type::MOVIE, None),
                live("Dune", "3"),
            ]
        };
        refresh(&mut conn, list()).unwrap();
        conn.execute_batch(
            "UPDATE channels SET favorite = 1 WHERE url = '2'; UPDATE channels SET hidden = 1 WHERE url = '3';",
        )
        .unwrap();
        refresh(&mut conn, list()).unwrap();
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT group_concat(favorite || hidden, ' ') FROM (SELECT * FROM channels ORDER BY url)"
            ),
            "00 10 01"
        );
    }

    #[test]
    fn test_state_survives_a_missing_refresh() {
        let mut conn = sql::test_db();
        refresh(&mut conn, vec![live("A", "a"), live("B", "b")]).unwrap();
        conn.execute_batch(
            "UPDATE channels SET favorite = 1, last_watched = 5 WHERE name = 'B'; UPDATE groups SET locked = 1;",
        )
        .unwrap();
        // B and its group are gone once.
        refresh(
            &mut conn,
            vec![channel("A", "a", media_type::LIVESTREAM, None)],
        )
        .unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM channels"), 1);
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM groups"), 0);
        refresh(&mut conn, vec![live("A", "a"), live("B", "b")]).unwrap();
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT favorite || '-' || last_watched FROM channels WHERE name = 'B'"
            ),
            "1-5"
        );
        assert_eq!(one::<i64>(&conn, "SELECT locked FROM groups"), 1);
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM lost_state"), 0);
    }

    #[test]
    fn test_a_new_address_takes_everything_over() {
        let mut conn = sql::test_db();
        let movie = |url| channel("M", url, media_type::MOVIE, None);
        refresh(&mut conn, vec![live("A", "old"), movie("m-old")]).unwrap();
        conn.execute_batch(
            r#"
            UPDATE channels SET favorite = 1 WHERE name = 'A';
            INSERT INTO scheduled_recordings (channel_id, start_timestamp, end_timestamp, status)
              SELECT id, 10, 20, 0 FROM channels WHERE name = 'A';
            INSERT INTO watch_progress (source_id, url, position, updated) VALUES (1, 'm-old', 60, 1);
            "#,
        )
        .unwrap();
        refresh(&mut conn, vec![live("A", "new"), movie("m-new")]).unwrap();
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT url || favorite FROM channels WHERE name = 'A'"
            ),
            "new1"
        );
        assert_eq!(
            one::<i64>(
                &conn,
                "SELECT COUNT(*) FROM scheduled_recordings r JOIN channels c ON c.id = r.channel_id"
            ),
            1
        );
        assert_eq!(
            one::<String>(&conn, "SELECT url FROM watch_progress"),
            "m-new"
        );
    }

    #[test]
    fn test_a_scheduled_recording_keeps_its_channel() {
        let mut conn = sql::test_db();
        refresh(&mut conn, vec![live("A", "a"), live("B", "b")]).unwrap();
        conn.execute(
            "INSERT INTO scheduled_recordings (channel_id, start_timestamp, end_timestamp, status) SELECT id, 10, 20, 0 FROM channels WHERE name = 'B'",
            [],
        )
        .unwrap();
        refresh(&mut conn, vec![live("A", "a")]).unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM channels"), 2);
        conn.execute("UPDATE scheduled_recordings SET status = 2", [])
            .unwrap();
        refresh(&mut conn, vec![live("A", "a")]).unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM channels"), 1);
    }

    #[test]
    fn test_episodes_with_state_stay() {
        let mut conn = sql::test_db();
        let serie = || vec![channel("S", "77", media_type::SERIE, None)];
        refresh(&mut conn, serie()).unwrap();
        conn.execute_batch(
            r#"
            INSERT INTO seasons (id, name, season_number, series_id, source_id) VALUES (1, 'S1', 1, 77, 1), (2, 'S2', 2, 77, 1);
            INSERT INTO channels (name, url, source_id, media_type, series_id, season_id, episode_num, favorite)
              VALUES ('E1', 'e1', 1, 1, 77, 1, 1, 0), ('E2', 'e2', 1, 1, 77, 1, 2, 1), ('E3', 'e3', 1, 1, 77, 2, 1, 0);
            INSERT INTO series_loaded (source_id, series_id) VALUES (1, 77);
            "#,
        )
        .unwrap();
        refresh(&mut conn, serie()).unwrap();
        assert_eq!(
            one::<String>(
                &conn,
                "SELECT group_concat(name) FROM channels WHERE series_id IS NOT NULL"
            ),
            "E2"
        );
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM seasons"), 2);
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM series_loaded"), 0);
        // The series is gone: only what the favorite episode needs is left.
        refresh(&mut conn, vec![channel("T", "78", media_type::SERIE, None)]).unwrap();
        assert_eq!(one::<i64>(&conn, "SELECT COUNT(*) FROM seasons"), 1);
    }
}
