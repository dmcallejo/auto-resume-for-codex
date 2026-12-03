use crate::attach::Attachment;
use crate::model::{FireKind, Run, Schedule, ScheduleState};
use crate::paths;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::Path;

pub struct Store {
    conn: Connection,
}

fn ts(dt: DateTime<Utc>) -> i64 {
    dt.timestamp()
}
fn dt(ts: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(ts, 0).unwrap_or_else(Utc::now)
}

impl Store {
    pub fn open() -> Result<Self> {
        Self::open_at(&paths::db_path()?)
    }

    pub fn open_at(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open schedule database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        // Deleted image blobs should not linger in freed database pages. This is
        // best-effort (a WAL/backup can still hold older copies).
        conn.pragma_update(None, "secure_delete", "ON").ok();
        // Two processes (e.g. a `run` loop and a `run --once`) may share the
        // database; wait for a lock instead of failing immediately.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let store = Self { conn };
        store.init()?;
        Ok(store)
    }

    fn init(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS schedules (
                id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                message TEXT NOT NULL,
                fire_kind TEXT NOT NULL,
                fire_at INTEGER,
                state TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                queue_item_id TEXT,
                wake_at INTEGER,
                wake_registered INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS runs (
                id TEXT PRIMARY KEY,
                schedule_id TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                finished_at INTEGER,
                outcome TEXT NOT NULL,
                detail TEXT,
                queue_item_id TEXT
            );
            CREATE INDEX IF NOT EXISTS runs_schedule ON runs(schedule_id, started_at);
            CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            -- Files and images sent with a schedule (see attach.rs). An image's data is
            -- dropped once the schedule is sent or canceled; the row records what was attached.
            CREATE TABLE IF NOT EXISTS attachments (
                schedule_id TEXT NOT NULL,
                position INTEGER NOT NULL,
                kind TEXT NOT NULL,
                name TEXT NOT NULL,
                path TEXT,
                mime TEXT,
                data BLOB,
                PRIMARY KEY (schedule_id, position)
            );
            "#,
        )?;
        self.migrate()?;
        Ok(())
    }

    /// Add columns introduced after the first schema. Each step is idempotent.
    fn migrate(&self) -> Result<()> {
        // Lookups by schedule use the primary key's index. An earlier build made
        // a separate index on schedule_id that duplicated it unused.
        self.conn.execute("DROP INDEX IF EXISTS attachments_schedule", [])?;
        let has_keep_awake: bool = self
            .conn
            .prepare("SELECT 1 FROM pragma_table_info('schedules') WHERE name='keep_awake'")?
            .exists([])?;
        self.conn.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES ('stagger_minutes', '2')",
            [],
        )?;
        let has_stagger_at: bool = self
            .conn
            .prepare("SELECT 1 FROM pragma_table_info('schedules') WHERE name='stagger_at'")?
            .exists([])?;
        if !has_stagger_at {
            self.conn.execute_batch(
                "ALTER TABLE schedules ADD COLUMN stagger_at INTEGER;",
            )?;
        }
        if !has_keep_awake {
            // Early builds stored the keep-awake opt-in in `wake_registered`, which is
            // reserved for a future OS wake event. Move it to its own column.
            self.conn.execute_batch(
                "BEGIN;
                 ALTER TABLE schedules ADD COLUMN keep_awake INTEGER NOT NULL DEFAULT 0;
                 UPDATE schedules SET keep_awake = wake_registered, wake_registered = 0;
                 COMMIT;",
            )?;
        }
        let has_resume_goal: bool = self
            .conn
            .prepare("SELECT 1 FROM pragma_table_info('schedules') WHERE name='resume_goal'")?
            .exists([])?;
        if !has_resume_goal {
            self.conn.execute_batch(
                "ALTER TABLE schedules ADD COLUMN resume_goal INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        Ok(())
    }

    pub fn add(&self, s: &Schedule) -> Result<()> {
        self.conn.execute(
            "INSERT INTO schedules (id, thread_id, message, fire_kind, fire_at, state, attempts,
             last_error, queue_item_id, wake_at, wake_registered, created_at, updated_at, keep_awake, stagger_at,
             resume_goal)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                s.id,
                s.thread_id,
                s.message,
                s.fire_kind.as_str(),
                s.fire_at.map(ts),
                s.state.as_str(),
                s.attempts,
                s.last_error,
                s.queue_item_id,
                s.wake_at.map(ts),
                s.wake_registered as i64,
                ts(s.created_at),
                ts(s.updated_at),
                s.keep_awake as i64,
                s.stagger_at.map(ts),
                s.resume_goal as i64,
            ],
        )?;
        Ok(())
    }

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Schedule> {
        Ok(Schedule {
            id: r.get(0)?,
            thread_id: r.get(1)?,
            message: r.get(2)?,
            fire_kind: FireKind::parse(&r.get::<_, String>(3)?).unwrap_or(FireKind::AfterReset),
            fire_at: r.get::<_, Option<i64>>(4)?.map(dt),
            stagger_at: r.get::<_, Option<i64>>(14)?.map(dt),
            state: ScheduleState::parse(&r.get::<_, String>(5)?).unwrap_or(ScheduleState::Unknown),
            attempts: r.get(6)?,
            last_error: r.get(7)?,
            queue_item_id: r.get(8)?,
            wake_at: r.get::<_, Option<i64>>(9)?.map(dt),
            wake_registered: r.get::<_, i64>(10)? != 0,
            created_at: dt(r.get(11)?),
            updated_at: dt(r.get(12)?),
            keep_awake: r.get::<_, i64>(13)? != 0,
            resume_goal: r.get::<_, i64>(15)? != 0,
        })
    }

    /// Add a schedule and its attachments in one transaction, so the scheduler never
    /// sees the schedule without them.
    pub fn add_with(&self, s: &Schedule, attachments: &[Attachment]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.add(s)?;
        self.insert_attachments(&s.id, attachments)?;
        tx.commit()?;
        Ok(())
    }

    fn insert_attachments(&self, schedule_id: &str, attachments: &[Attachment]) -> Result<()> {
        let id = schedule_id;
        for (i, a) in attachments.iter().enumerate() {
            match a {
                Attachment::File { name, path } => self.conn.execute(
                    "INSERT INTO attachments (schedule_id, position, kind, name, path) VALUES (?1,?2,'file',?3,?4)",
                    params![id, i as i64, name, path],
                )?,
                Attachment::Image { name, mime, data } => self.conn.execute(
                    "INSERT INTO attachments (schedule_id, position, kind, name, mime, data) VALUES (?1,?2,'image',?3,?4,?5)",
                    params![id, i as i64, name, mime, data],
                )?,
                Attachment::Unknown { kind, name } => self.conn.execute(
                    "INSERT INTO attachments (schedule_id, position, kind, name) VALUES (?1,?2,?3,?4)",
                    params![id, i as i64, kind, name],
                )?,
            };
        }
        Ok(())
    }

    /// `update_pending`, and replace the schedule's attachments, in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn update_pending_with(
        &self,
        id: &str,
        thread_id: &str,
        message: &str,
        fire_kind: FireKind,
        fire_at: Option<DateTime<Utc>>,
        keep_awake: bool,
        resume_goal: bool,
        attachments: &[Attachment],
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        if !self.update_pending(id, thread_id, message, fire_kind, fire_at, keep_awake, resume_goal)? {
            return Ok(false);
        }
        self.conn.execute("DELETE FROM attachments WHERE schedule_id=?1", params![id])?;
        self.insert_attachments(id, attachments)?;
        tx.commit()?;
        Ok(true)
    }

    /// A schedule's attachments in order. An image whose data was dropped (sent or
    /// canceled) comes back with empty `data`.
    pub fn attachments(&self, id: &str) -> Result<Vec<Attachment>> {
        let mut stmt = self.conn.prepare(
            "SELECT kind, name, path, mime, data FROM attachments WHERE schedule_id=?1 ORDER BY position",
        )?;
        let rows = stmt.query_map(params![id], |r| {
            let kind: String = r.get(0)?;
            let name: String = r.get(1)?;
            Ok(match kind.as_str() {
                "image" => Attachment::Image {
                    name,
                    mime: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    data: r.get::<_, Option<Vec<u8>>>(4)?.unwrap_or_default(),
                },
                "file" => Attachment::File {
                    name,
                    path: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                },
                // A newer writer added an attachment type this build doesn't know.
                // Preserve it rather than misreading it as a file.
                _ => Attachment::Unknown { kind, name },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Drop one schedule's image data (sent, failed, unknown, refused or
    /// canceled). The row and its metadata stay so `list` can still show what was
    /// attached; the blob is not needed after delivery.
    fn drop_image_data(&self, schedule_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE attachments SET data=NULL WHERE schedule_id=?1 AND data IS NOT NULL",
            params![schedule_id],
        )?;
        Ok(())
    }

    const COLS: &'static str = "id, thread_id, message, fire_kind, fire_at, state, attempts, last_error, queue_item_id, wake_at, wake_registered, created_at, updated_at, keep_awake, stagger_at, resume_goal";

    pub fn list(&self) -> Result<Vec<Schedule>> {
        let sql = format!("SELECT {} FROM schedules ORDER BY created_at DESC", Self::COLS);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], Self::row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn active(&self) -> Result<Vec<Schedule>> {
        let sql = format!(
            "SELECT {} FROM schedules WHERE state IN ('pending','waiting_reset') ORDER BY created_at",
            Self::COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], Self::row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn set_fire_at(&self, id: &str, fire_at: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "UPDATE schedules SET fire_at=?2, state='waiting_reset', updated_at=?3 WHERE id=?1",
            params![id, ts(fire_at), Utc::now().timestamp()],
        )?;
        Ok(())
    }

    /// Atomically claim a schedule for insertion. Returns `true` only for the one
    /// caller that moved it from `pending`/`waiting_reset` to `queueing`; any other
    /// process (or a canceled schedule) gets `false` and must not queue it.
    pub fn claim(&self, id: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE schedules SET state='queueing', attempts=attempts+1, updated_at=?2
             WHERE id=?1 AND state IN ('pending','waiting_reset')",
            params![id, Utc::now().timestamp()],
        )?;
        Ok(n == 1)
    }

    /// Rows left in `queueing` longer than `older_than_secs` mean the tool stopped
    /// while `codex queue` was running. Whether the message was queued is unknown,
    /// so they become `unknown` and are never retried automatically.
    pub fn recover_interrupted(&self, older_than_secs: i64) -> Result<usize> {
        let now = Utc::now().timestamp();
        let old = now - older_than_secs;
        let ids: Vec<String> = self
            .conn
            .prepare("SELECT id FROM schedules WHERE state='queueing' AND updated_at < ?1")?
            .query_map(params![old], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let n = self.conn.execute(
            "UPDATE schedules SET state='unknown',
               last_error='interrupted while queueing; it may or may not have been queued. Not retried: check the chat in Codex.',
               updated_at=?1
             WHERE state='queueing' AND updated_at < ?2",
            params![now, old],
        )?;
        for id in ids {
            self.drop_image_data(&id)?;
        }
        Ok(n)
    }

    pub fn finish(
        &self,
        id: &str,
        state: ScheduleState,
        error: Option<&str>,
        queue_item_id: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE schedules SET state=?2, last_error=?3, queue_item_id=?4, updated_at=?5 WHERE id=?1",
            params![id, state.as_str(), error, queue_item_id, Utc::now().timestamp()],
        )?;
        self.drop_image_data(id)
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        let v = self
            .conn
            .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0));
        match v {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn stagger_minutes(&self) -> Result<i64> {
        let v = self.setting("stagger_minutes")?.unwrap_or_else(|| "2".into());
        Ok(v.parse::<i64>().unwrap_or(2).clamp(0, 60))
    }

    pub fn set_stagger_minutes(&self, n: i64) -> Result<()> {
        self.set_setting("stagger_minutes", &n.clamp(0, 60).to_string())
    }

    /// The most recent stagger reference point: the latest slot already assigned
    /// to a waiting schedule, or the latest insertion within the last
    /// `window_secs`. Returns its time and chat, so a newly due schedule for a
    /// different chat is spaced after it, and one for the same chat isn't.
    pub fn stagger_anchor(&self, window_secs: i64) -> Result<Option<(DateTime<Utc>, String)>> {
        let since = Utc::now().timestamp() - window_secs;
        let row = self.conn.query_row(
            "SELECT t, thread_id FROM (
               SELECT stagger_at AS t, thread_id FROM schedules
                 WHERE state IN ('pending','waiting_reset') AND stagger_at IS NOT NULL
                   AND stagger_at >= ?1
               UNION ALL
               SELECT updated_at AS t, thread_id FROM schedules
                 WHERE state = 'queued' AND updated_at >= ?1
             ) ORDER BY t DESC LIMIT 1",
            params![since],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        );
        match row {
            Ok((t, thread)) => Ok(Some((dt(t), thread))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn set_stagger_at(&self, id: &str, at: Option<DateTime<Utc>>) -> Result<()> {
        self.conn.execute(
            "UPDATE schedules SET stagger_at=?2, updated_at=?3 WHERE id=?1",
            params![id, at.map(ts), Utc::now().timestamp()],
        )?;
        Ok(())
    }

    /// Modify a schedule only while it is still pending or waiting for a reset.
    /// Queued/terminal rows are never rewritten.
    #[allow(clippy::too_many_arguments)]
    pub fn update_pending(
        &self,
        id: &str,
        thread_id: &str,
        message: &str,
        fire_kind: FireKind,
        fire_at: Option<DateTime<Utc>>,
        keep_awake: bool,
        resume_goal: bool,
    ) -> Result<bool> {
        // An after-reset schedule that stays after-reset keeps its pinned fire time:
        // right after a reset the live limits already point to the next window, so
        // letting the scheduler recompute it would push the send back by a window.
        let n = self.conn.execute(
            "UPDATE schedules
             SET thread_id=?2, message=?3, fire_kind=?4,
                 fire_at=CASE WHEN ?4='after_reset' AND fire_kind='after_reset' THEN fire_at ELSE ?5 END,
                 state='pending',
                 keep_awake=?6, stagger_at=NULL, attempts=0, last_error=NULL,
                 queue_item_id=NULL, updated_at=?7, resume_goal=?8
             WHERE id=?1 AND state IN ('pending','waiting_reset')",
            params![
                id,
                thread_id,
                message,
                fire_kind.as_str(),
                fire_at.map(ts),
                keep_awake as i64,
                Utc::now().timestamp(),
                resume_goal as i64,
            ],
        )?;
        Ok(n > 0)
    }

    pub fn cancel(&self, id: &str) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE schedules SET state='canceled', updated_at=?2 WHERE id=?1 AND state IN ('pending','waiting_reset')",
            params![id, Utc::now().timestamp()],
        )?;
        if n > 0 {
            self.drop_image_data(id)?;
        }
        Ok(n > 0)
    }

    /// Until when a keep-awake assertion is needed: the latest fire time of a
    /// waiting opt-in schedule plus `wait_grace_secs`, or `queued_grace_secs` after
    /// an opt-in schedule was queued (so Codex has time to pick the item up; while
    /// the turn runs, Codex's own "keep awake while running" setting takes over).
    pub fn keep_awake_until(
        &self,
        wait_grace_secs: i64,
        queued_grace_secs: i64,
    ) -> Result<Option<DateTime<Utc>>> {
        let now = Utc::now().timestamp();
        let v: Option<i64> = self.conn.query_row(
            "SELECT MAX(t) FROM (
               SELECT fire_at + ?1 AS t FROM schedules
                 WHERE keep_awake = 1 AND state IN ('pending','waiting_reset','queueing')
                   AND fire_at IS NOT NULL
               UNION ALL
               SELECT updated_at + ?2 AS t FROM schedules
                 WHERE keep_awake = 1 AND state = 'queued' AND updated_at + ?2 > ?3
             )",
            params![wait_grace_secs, queued_grace_secs, now],
            |r| r.get(0),
        )?;
        Ok(v.map(dt))
    }

    /// Recent insertion records, newest first.
    pub fn runs(&self, limit: i64) -> Result<Vec<Run>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, schedule_id, started_at, finished_at, outcome, detail, queue_item_id
             FROM runs ORDER BY started_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit.clamp(1, 500)], |r| {
            Ok(Run {
                id: r.get(0)?,
                schedule_id: r.get(1)?,
                started_at: dt(r.get(2)?),
                finished_at: r.get::<_, Option<i64>>(3)?.map(dt),
                outcome: r.get(4)?,
                detail: r.get(5)?,
                queue_item_id: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Threads with a live (pending/waiting/queueing/queued) schedule.
    pub fn scheduled_threads(&self) -> Result<HashMap<String, Option<DateTime<Utc>>>> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, MAX(fire_at) FROM schedules
             WHERE state IN ('pending','waiting_reset','queueing','queued')
             GROUP BY thread_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<i64>>(1)?.map(dt),
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
    }

    pub fn insert_run(&self, r: &Run) -> Result<()> {
        self.conn.execute(
            "INSERT INTO runs (id, schedule_id, started_at, finished_at, outcome, detail, queue_item_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                r.id,
                r.schedule_id,
                ts(r.started_at),
                r.finished_at.map(ts),
                r.outcome,
                r.detail,
                r.queue_item_id,
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FireKind, ScheduleState};
    use chrono::Utc;

    fn sample(id: &str) -> Schedule {
        Schedule {
            id: id.into(),
            thread_id: "thread-1".into(),
            message: "hello".into(),
            fire_kind: FireKind::AfterReset,
            fire_at: None,
            stagger_at: None,
            state: ScheduleState::Pending,
            attempts: 0,
            last_error: None,
            queue_item_id: None,
            wake_at: None,
            wake_registered: false,
            keep_awake: false,
            resume_goal: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn round_trips_schedule_and_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        store.add(&sample("s1")).unwrap();
        let got = store.list().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].thread_id, "thread-1");
        assert_eq!(got[0].fire_kind, FireKind::AfterReset);
        store
            .finish("s1", ScheduleState::Queued, None, Some("q1"))
            .unwrap();
        assert_eq!(store.list().unwrap()[0].queue_item_id.as_deref(), Some("q1"));
        let run = Run {
            id: "r1".into(),
            schedule_id: "s1".into(),
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            outcome: "queued".into(),
            detail: None,
            queue_item_id: Some("q1".into()),
        };
        store.insert_run(&run).unwrap();
    }

    #[test]
    fn pending_update_rewrites_fields_and_stops_after_claim() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        store.add(&sample("s1")).unwrap();
        let when = Utc::now() + chrono::Duration::minutes(30);
        assert!(store
            .update_pending(
                "s1",
                "thread-2",
                "updated",
                FireKind::Absolute,
                Some(when),
                true,
                true,
            )
            .unwrap());
        let s = store.list().unwrap().remove(0);
        assert_eq!(s.thread_id, "thread-2");
        assert_eq!(s.message, "updated");
        assert_eq!(s.fire_kind, FireKind::Absolute);
        assert_eq!(s.fire_at.unwrap().timestamp(), when.timestamp());
        assert!(s.keep_awake);
        assert!(s.resume_goal);
        assert_eq!(s.state, ScheduleState::Pending);
        assert!(store.claim("s1").unwrap());
        assert!(!store
            .update_pending("s1", "thread-3", "late", FireKind::AfterReset, None, false, false)
            .unwrap());
    }

    #[test]
    fn editing_an_after_reset_schedule_keeps_its_pinned_time() {
        // Right after a reset the live limits already point to the next window, so
        // an edit that cleared fire_at would push the send back by a whole window.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        store.add(&sample("s1")).unwrap();
        let pinned = Utc::now() + chrono::Duration::minutes(1);
        store.set_fire_at("s1", pinned).unwrap();
        // Still after-reset, new text: the pinned time stays.
        assert!(store
            .update_pending("s1", "thread-1", "edited", FireKind::AfterReset, None, false, false)
            .unwrap());
        let s = store.list().unwrap().remove(0);
        assert_eq!(s.message, "edited");
        assert_eq!(s.fire_at.map(|t| t.timestamp()), Some(pinned.timestamp()));
        // Switched to a fixed time: that time replaces it.
        let at = Utc::now() + chrono::Duration::hours(3);
        assert!(store
            .update_pending("s1", "thread-1", "edited", FireKind::Absolute, Some(at), false, false)
            .unwrap());
        assert_eq!(store.list().unwrap()[0].fire_at.map(|t| t.timestamp()), Some(at.timestamp()));
        // Back to after-reset from a fixed time: no pinned reset yet, the scheduler sets one.
        assert!(store
            .update_pending("s1", "thread-1", "edited", FireKind::AfterReset, None, false, false)
            .unwrap());
        assert!(store.list().unwrap()[0].fire_at.is_none());
    }

    #[test]
    fn attachments_are_saved_with_the_schedule_and_images_dropped_when_done() {
        use crate::attach::Attachment;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        let file = Attachment::File { name: "a.txt".into(), path: "/x/a.txt".into() };
        let img = Attachment::Image { name: "s.png".into(), mime: "image/png".into(), data: vec![1, 2, 3] };
        store.add_with(&sample("s1"), &[file.clone(), img.clone()]).unwrap();
        store.add(&sample("s2")).unwrap();
        assert_eq!(store.attachments("s1").unwrap(), vec![file.clone(), img]);
        assert!(store.attachments("s2").unwrap().is_empty());
        // Sent: the image data goes, the record of what was attached stays.
        store.finish("s1", ScheduleState::Queued, None, Some("q1")).unwrap();
        let after = store.attachments("s1").unwrap();
        assert_eq!(after[0], file);
        assert!(matches!(&after[1], Attachment::Image { name, data, .. } if name == "s.png" && data.is_empty()));
        // Canceled: the same.
        let img2 = Attachment::Image { name: "t.png".into(), mime: "image/png".into(), data: vec![9] };
        store.add_with(&sample("s3"), &[img2]).unwrap();
        assert!(store.cancel("s3").unwrap());
        assert!(matches!(&store.attachments("s3").unwrap()[0], Attachment::Image { data, .. } if data.is_empty()));
    }

    #[test]
    fn editing_replaces_attachments_together_with_the_schedule() {
        use crate::attach::Attachment;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        let a = Attachment::File { name: "a.txt".into(), path: "/x/a.txt".into() };
        let b = Attachment::Image { name: "b.png".into(), mime: "image/png".into(), data: vec![7] };
        store.add_with(&sample("s1"), &[a.clone()]).unwrap();
        assert!(store
            .update_pending_with("s1", "thread-1", "edited", FireKind::AfterReset, None, false, false, &[b.clone(), a.clone()])
            .unwrap());
        assert_eq!(store.attachments("s1").unwrap(), vec![b, a.clone()]);
        assert_eq!(store.list().unwrap()[0].message, "edited");
        // A schedule that can no longer be edited keeps its attachments as they were.
        assert!(store.claim("s1").unwrap());
        assert!(!store
            .update_pending_with("s1", "thread-1", "late", FireKind::AfterReset, None, false, false, &[])
            .unwrap());
        assert_eq!(store.attachments("s1").unwrap().len(), 2);
    }

    #[test]
    fn unknown_attachment_kind_is_preserved_not_read_as_a_file() {
        use crate::attach::Attachment;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        store.add(&sample("u1")).unwrap();
        store.conn.execute(
            "INSERT INTO attachments (schedule_id, position, kind, name) VALUES ('u1', 0, 'future', 'x')",
            [],
        ).unwrap();
        let got = store.attachments("u1").unwrap();
        assert!(matches!(&got[0], Attachment::Unknown { kind, name } if kind == "future" && name == "x"));
    }

    #[test]
    fn only_one_claim_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let a = Store::open_at(&path).unwrap();
        let b = Store::open_at(&path).unwrap();
        a.add(&sample("s1")).unwrap();
        assert!(a.claim("s1").unwrap());
        assert!(!b.claim("s1").unwrap(), "a second process must not claim it");
        assert!(!a.cancel("s1").unwrap(), "a claimed schedule is not cancellable");
    }

    #[test]
    fn canceled_schedule_cannot_be_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        store.add(&sample("s1")).unwrap();
        assert!(store.cancel("s1").unwrap());
        assert!(!store.claim("s1").unwrap());
    }

    #[test]
    fn recovers_only_stale_queueing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        let mut stale = sample("stale");
        stale.state = ScheduleState::Queueing;
        stale.updated_at = Utc::now() - chrono::Duration::minutes(10);
        store.add(&stale).unwrap();
        let mut live = sample("live");
        live.state = ScheduleState::Queueing;
        store.add(&live).unwrap();

        assert_eq!(store.recover_interrupted(300).unwrap(), 1);
        let states: HashMap<_, _> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|s| (s.id, s.state))
            .collect();
        assert_eq!(states["stale"], ScheduleState::Unknown);
        assert_eq!(states["live"], ScheduleState::Queueing);
    }

    #[test]
    fn migrates_keep_awake_out_of_wake_registered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        {
            // Old schema: no keep_awake column; opt-in stored in wake_registered.
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE schedules (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,
                   message TEXT NOT NULL, fire_kind TEXT NOT NULL, fire_at INTEGER,
                   state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT,
                   queue_item_id TEXT, wake_at INTEGER,
                   wake_registered INTEGER NOT NULL DEFAULT 0,
                   created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                 INSERT INTO schedules VALUES ('old','t','m','absolute',NULL,'pending',0,NULL,NULL,NULL,1,0,0);",
            )
            .unwrap();
        }
        let store = Store::open_at(&path).unwrap();
        let s = &store.list().unwrap()[0];
        assert!(s.keep_awake);
        assert!(!s.wake_registered);
        // Schedules from before the goal opt-in don't touch goals.
        assert!(!s.resume_goal);
        // Reopening is a no-op.
        drop(store);
        assert!(Store::open_at(&path).unwrap().list().unwrap()[0].keep_awake);
    }

    #[test]
    fn keep_awake_window_covers_waiting_and_recently_queued() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        assert_eq!(store.keep_awake_until(600, 300).unwrap(), None);

        let fire = Utc::now() + chrono::Duration::minutes(30);
        let mut waiting = sample("waiting");
        waiting.keep_awake = true;
        waiting.fire_at = Some(fire);
        store.add(&waiting).unwrap();
        let mut plain = sample("plain"); // not opted in: ignored
        plain.fire_at = Some(fire + chrono::Duration::hours(5));
        store.add(&plain).unwrap();
        let until = store.keep_awake_until(600, 300).unwrap().unwrap();
        assert_eq!(until.timestamp(), fire.timestamp() + 600);

        // Once queued, the window shrinks to the short post-queue grace.
        store.finish("waiting", ScheduleState::Queued, None, Some("q")).unwrap();
        let until = store.keep_awake_until(600, 300).unwrap().unwrap();
        let expected = Utc::now().timestamp() + 300;
        assert!((until.timestamp() - expected).abs() <= 2);

        // Long after queueing: nothing to hold.
        let mut old = sample("old");
        old.keep_awake = true;
        old.state = ScheduleState::Queued;
        old.updated_at = Utc::now() - chrono::Duration::hours(1);
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Store::open_at(&dir2.path().join("db.sqlite")).unwrap();
        store2.add(&old).unwrap();
        assert_eq!(store2.keep_awake_until(600, 300).unwrap(), None);
    }

    #[test]
    fn stagger_anchor_is_latest_slot_or_recent_insertion() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        assert!(store.stagger_anchor(120).unwrap().is_none());

        let mut queued = sample("q");
        queued.thread_id = "A".into();
        store.add(&queued).unwrap();
        store.finish("q", ScheduleState::Queued, None, None).unwrap();
        assert_eq!(store.stagger_anchor(120).unwrap().unwrap().1, "A");

        let mut waiting = sample("w");
        waiting.thread_id = "B".into();
        store.add(&waiting).unwrap();
        store
            .set_stagger_at("w", Some(Utc::now() + chrono::Duration::minutes(2)))
            .unwrap();
        assert_eq!(store.stagger_anchor(120).unwrap().unwrap().1, "B");

        // An insertion older than the window doesn't count.
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Store::open_at(&dir2.path().join("db.sqlite")).unwrap();
        let mut old = sample("old");
        old.state = ScheduleState::Queued;
        old.updated_at = Utc::now() - chrono::Duration::minutes(10);
        store2.add(&old).unwrap();
        assert!(store2.stagger_anchor(120).unwrap().is_none());
    }
}
