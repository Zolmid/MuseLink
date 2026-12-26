//! Transfer state shares the daemon's identity-bound, FULL synchronous database.
//! URLs are transient. Only the durable session and confirmed offsets survive.
use super::*;
use anyhow::{bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

pub(super) async fn init(inbox: &Inbox) -> Result<()> {
    inbox.with(|db|{
        db.execute_batch("
            CREATE TABLE IF NOT EXISTS file_tasks(
                id TEXT PRIMARY KEY, data TEXT NOT NULL,
                direction TEXT GENERATED ALWAYS AS (json_extract(data,'$.direction')),
                state TEXT GENERATED ALWAYS AS (json_extract(data,'$.status')),
                priority INTEGER GENERATED ALWAYS AS (json_extract(data,'$.waiting')),
                ready INTEGER GENERATED ALWAYS AS (json_extract(data,'$.retry_at'))
            );
            CREATE INDEX IF NOT EXISTS file_runnable ON file_tasks(direction, ready)
                WHERE state NOT IN ('done','failed','cancelled');
            DROP INDEX IF EXISTS file_scheduler;
            CREATE INDEX IF NOT EXISTS file_by_hash ON file_tasks(
                json_extract(data,'$.group_id'),json_extract(data,'$.sha256'));
            CREATE INDEX IF NOT EXISTS file_by_ref ON file_tasks(json_extract(data,'$.file_ref'));
            CREATE TABLE IF NOT EXISTS file_operations(
                op_id TEXT PRIMARY KEY, digest TEXT NOT NULL, task_id TEXT NOT NULL REFERENCES file_tasks(id)
            );
            CREATE TABLE IF NOT EXISTS file_chunks(
                task_id TEXT NOT NULL REFERENCES file_tasks(id), number INTEGER NOT NULL,
                bytes INTEGER NOT NULL, etag TEXT, retries INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(task_id,number)
            );
            UPDATE file_tasks SET data=json_set(data,'$.status','queued')
              WHERE state IN ('uploading','downloading','verifying','hashing');
        ")?;
        Ok(())
    }).await
}

fn read(db: &Connection, id: &str) -> Result<Task> {
    let data: String = db
        .query_row("SELECT data FROM file_tasks WHERE id=?", [id], |row| {
            row.get(0)
        })
        .optional()?
        .ok_or_else(|| Fault::new("task_not_found"))?;
    Ok(serde_json::from_str(&data)?)
}

fn write(db: &Connection, t: &Task) -> Result<()> {
    db.execute("INSERT INTO file_tasks(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
          params![t.task_id,serde_json::to_string(t)?])?;
    Ok(())
}

fn replay(db: &Connection, id: &str, digest: &str) -> Result<Option<String>> {
    let op: Option<(String, String)> = db
        .query_row(
            "SELECT digest,task_id FROM file_operations WHERE op_id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((prev, task)) = op {
        ensure!(prev == digest, Fault::new("operation_conflict"));
        return Ok(Some(task));
    }
    Ok(None)
}

fn public(db: &Connection, t: &Task) -> Result<Value> {
    let (parts,bytes):(u32,u64)=db.query_row(
        "SELECT count(*), coalesce(sum(bytes),0) FROM file_chunks WHERE task_id=? AND etag IS NOT NULL",
        [&t.task_id],|r| Ok((r.get(0)?,r.get(1)?)))?;
    let queued = if t.status == "queued" {
        Some(db.query_row(
            "SELECT count(*)+1 FROM file_tasks f JOIN file_tasks t ON t.id=? AND f.direction=t.direction
             WHERE f.state NOT IN ('done','failed','cancelled') AND
             (f.state IN ('hashing','uploading','downloading','verifying') OR
             (f.state='queued' AND (f.priority>t.priority OR (f.priority=t.priority AND f.rowid<t.rowid))))",
            [&t.task_id],|row|row.get::<_,u64>(0))?)
    } else {
        None
    };
    let done = t.status == "done";
    let total_parts = if t.chunk_size_bytes == 0 {
        0
    } else {
        t.size
            .div_ceil(t.chunk_size_bytes)
            .max(u64::from(t.direction == Direction::Upload))
    };
    let progress = if done {
        100
    } else {
        bytes.saturating_mul(100) / t.size.max(1)
    };
    let mut v = json!({"task_id":t.task_id,"direction":t.direction,"status":t.status,
        "waiting":t.waiting,"queue_position":queued,"concurrency":t.concurrency,
        "retries":t.retries,"retry_at":t.retry_at,"session_restarts":t.generation,
        "error":t.error,"failed_part":t.failed_part,"size":t.size,
        "confirmed_bytes":if done {t.size} else {bytes},
        "confirmed_parts":if done {total_parts} else {u64::from(parts)},"total_parts":total_parts,
        "progress_percent":progress.min(100)
    });
    for (field, value) in [
        ("group_id", &t.group_id),
        ("sha256", &t.sha256),
        ("name", &t.name),
        ("file_ref", &t.file_ref),
        ("upload_id", &t.upload_id),
        ("detected_mime", &t.detected_mime),
    ] {
        if !value.is_empty() {
            v[field] = json!(value)
        }
    }
    if done {
        v["file"] = json!(t.file);
        if t.direction == Direction::Download {
            v["path"] = json!(t.path.to_string_lossy());
        }
    }
    if t.error.as_deref() == Some("file_too_large") {
        v["file_limits"] = json!(t.file_limits);
    }
    if t.cancel_pending {
        v["cancel_pending"] = json!(true);
    }
    Ok(v)
}

fn duplicate(db: &Connection, t: &Task) -> Result<Option<Task>> {
    let previous:Option<String>=match t.direction {
        Direction::Upload=>db.query_row(
            "SELECT data FROM file_tasks WHERE direction='upload' AND state NOT IN ('failed','done','cancelled','cancelling')
             AND json_extract(data,'$.group_id')=? AND ((?2<>'' AND json_extract(data,'$.sha256')=?2)
             OR ((?2='' OR json_extract(data,'$.sha256')='') AND json_extract(data,'$.source_stamp')=?3)) LIMIT 1",
            params![t.group_id,t.sha256,t.source_stamp],|r|r.get(0)).optional()?,
        Direction::Download=>db.query_row(
            "SELECT data FROM file_tasks WHERE direction='download' AND state NOT IN ('failed','done','cancelled','cancelling')
              AND json_extract(data,'$.file_ref')=? LIMIT 1",
            [&t.file_ref],|r|r.get(0)).optional()?,
    };
    previous
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(Into::into)
}

fn complete_event(db: &Connection, t: &Task) -> Result<()> {
    let id = format!("local_{}", t.task_id);
    let mut msg = json!({"kind":"system","scope":"local","msg_id":id,"event_id":id,
        "subtype":if t.direction==Direction::Upload {"upload_done"}else{"download_done"},
        "task_id":t.task_id,"group_id":t.group_id,"file_ref":t.file_ref,"notify":true});
    if t.direction == Direction::Download {
        msg["path"] = json!(t.path.to_string_lossy());
    }
    db.execute(
        "INSERT OR IGNORE INTO file_events(msg_id,envelope) VALUES(?,?)",
        params![id, msg.to_string()],
    )?;
    Ok(())
}

impl Files {
    pub(super) async fn replay(&self, operation: &str, digest: &str) -> Transfer<Option<String>> {
        let args = (operation.to_owned(), digest.to_owned());
        Ok(self.db.with(move |db| replay(db, &args.0, &args.1)).await?)
    }

    pub(super) async fn record(
        &self,
        op: &str,
        task: &mut Task,
        operation: String,
        digest: String,
    ) -> Transfer<()> {
        let action = op.to_owned();
        let mut t = task.clone();
        *task = self
            .db
            .with(move |db| {
                let tx = db.transaction()?;
                if let Some(id) = replay(&tx, &operation, &digest)? {
                    return read(&tx, &id);
                }
                if matches!(action.as_str(), "file_upload" | "file_download") {
                    if let Some(mut prior) = duplicate(&tx, &t)? {
                        prior.waiting |= t.waiting;
                        t = prior;
                    }
                } else {
                    t = read(&tx, &t.task_id)?;
                    match action.as_str() {
                        "file_cancel" if t.status != "done" => {
                            if t.status != "cancelled" {
                                t.cancel_pending = true;
                                t.pauses = 0;
                                t.status = "cancelling".into();
                                t.reset_errors();
                            }
                        }
                        "file_resume" if matches!(t.status.as_str(), "failed" | "paused") => {
                            t.status = if t.cancel_pending {
                                "cancelling"
                            } else {
                                "queued"
                            }
                            .into();
                            t.pauses = 0;
                            t.reset_errors();
                            tx.execute(
                                "UPDATE file_chunks SET retries=0 WHERE task_id=? AND etag IS NULL",
                                [&t.task_id],
                            )?;
                        }
                        _ => bail!(Fault::new("invalid_state")),
                    }
                }
                write(&tx, &t)?;
                tx.execute(
                    "INSERT INTO file_operations VALUES(?,?,?)",
                    params![operation, digest, t.task_id],
                )?;
                tx.commit()?;
                Ok(t)
            })
            .await?;
        Ok(())
    }

    pub(super) async fn status(&self, op: &str, id: Option<String>) -> Transfer<Value> {
        let mut result=self.db.with(move|db|{
            if let Some(id)=id {return public(db,&read(db,&id)?)}
            let mut stmt=db.prepare(
                "SELECT data FROM file_tasks ORDER BY
                  state IN ('cancelled','failed','done'), priority DESC,
                  CASE WHEN state IN ('cancelled','failed','done') THEN -rowid ELSE rowid END LIMIT 100")?;
            let mut tasks=vec![];
            for row in stmt.query_map([],|r|r.get::<_,String>(0))? {
                tasks.push(public(db,&serde_json::from_str(&row?)?)?);
            }
            Ok(json!({"tasks":tasks}))
        }).await?;
        result["op"] = json!(op);
        Ok(result)
    }

    pub(super) async fn next(&self, direction: Direction) -> Result<(Option<Task>, u64)> {
        self.db.with(move|db|{
            let direction=match direction {Direction::Upload=>"upload",Direction::Download=>"download"};
            let task:Option<String>=db.query_row(
                "SELECT data FROM file_tasks WHERE direction=? AND state NOT IN ('done','failed','cancelled')
                  AND ready<=unixepoch() ORDER BY state='cancelling' DESC, priority DESC,rowid LIMIT 1",
                [direction],|r|r.get(0)).optional()?;
            if let Some(data)=task { return Ok((Some(serde_json::from_str(&data)?),0)); }
            let delay:u64=db.query_row(
                "SELECT coalesce(max(1,min(ready)-unixepoch()),3600) FROM file_tasks
                  WHERE direction=? AND state NOT IN ('done','failed','cancelled')",
                [direction],|r|r.get(0))?;
            Ok((None,delay))
        }).await
    }

    pub(super) async fn cancelled(&self, t: &Task) -> Transfer<bool> {
        let id = t.task_id.clone();
        Ok(self
            .db
            .with(move |db| Ok(read(db, &id)?.status == "cancelling"))
            .await?)
    }

    // Merge any priority upgrade or cancellation accepted while a request was
    // in flight. Preserve a newly assigned upload_id even when cancelled.
    pub(super) async fn save(&self, t: &Task) -> Transfer<()> {
        self.persist(t, None).await
    }

    pub(super) async fn persist(&self, t: &Task, staged: Option<PathBuf>) -> Transfer<()> {
        let mut t = t.clone();
        let cancelled = self
            .db
            .with(move |db| {
                let tx = db.transaction()?;
                let prior = read(&tx, &t.task_id)?;
                t.waiting |= prior.waiting;
                let cancel =
                    prior.status == "cancelling" && !t.cancel_pending && t.status != "cancelled";
                if cancel {
                    t.cancel_pending = true;
                    t.pauses = 0;
                    t.status = "cancelling".into();
                    t.reset_errors();
                }
                write(&tx, &t)?;
                if t.status == "done" && t.waiting {
                    complete_event(&tx, &t)?
                }
                if t.generation != prior.generation
                    || matches!(t.status.as_str(), "done" | "cancelled")
                {
                    tx.execute("DELETE FROM file_chunks WHERE task_id=?", [&t.task_id])?;
                }
                // Serialize publication with file_cancel. A crash after rename
                // but before commit is recovered by verifying the final path.
                if !cancel && let Some(staged) = staged {
                    ensure!(
                        t.status == "done" && t.direction == Direction::Download,
                        protocol()
                    );
                    let dir = t.path.parent().ok_or_else(protocol)?;
                    std::fs::rename(staged, &t.path).map_err(Fault::from)?;
                    std::fs::File::open(dir)
                        .and_then(|dir| dir.sync_all())
                        .map_err(Fault::from)?;
                }
                tx.commit()?;
                Ok(cancel)
            })
            .await?;
        if cancelled {
            return Err(Fault::new("cancelled"));
        }
        Ok(())
    }

    pub(super) async fn clear_parts(&self, t: &Task) -> Transfer<()> {
        let id = t.task_id.clone();
        self.db
            .with(move |db| {
                db.execute("DELETE FROM file_chunks WHERE task_id=?", [id])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    // Upload recovery trusts R2's list rather than guessing which in-flight
    // requests survived a crash. Download recovery uses fsynced local ranges.
    pub(super) async fn parts(
        &self,
        t: &Task,
        remote: Option<Vec<(u32, u64, String)>>,
    ) -> Transfer<HashMap<u32, (bool, u32)>> {
        let id = t.task_id.clone();
        Ok(self.db.with(move|db|{
            let tx=db.transaction()?;
            if let Some(remote)=remote {
                tx.execute("DELETE FROM file_chunks WHERE task_id=? AND etag IS NOT NULL",[&id])?;
                let mut stmt=tx.prepare("INSERT INTO file_chunks(task_id,number,bytes,etag)
                    VALUES(?,?,?,?) ON CONFLICT(task_id,number) DO UPDATE SET bytes=excluded.bytes,etag=excluded.etag")?;
                for (n,bytes,etag) in remote {
                    stmt.execute(params![id,n,bytes,etag])?;
                }
            }
            let rows=tx.prepare("SELECT number,etag IS NOT NULL,retries FROM file_chunks WHERE task_id=?")?
                .query_map([id],|r|Ok((r.get(0)?,(r.get(1)?,r.get(2)?))))?
                .collect::<rusqlite::Result<HashMap<_,_>>>()?;
            tx.commit()?;
            Ok(rows)
        }).await?)
    }

    pub(super) async fn checkpoint(
        &self,
        t: &Task,
        n: u32,
        bytes: u64,
        etag: Option<String>,
        attempt: u32,
    ) -> Transfer<()> {
        let id = t.task_id.clone();
        self.db
            .with(move |db| {
                db.execute(
                    "INSERT INTO file_chunks VALUES(?,?,?,?,?) ON CONFLICT(task_id,number)
                 DO UPDATE SET bytes=excluded.bytes,etag=excluded.etag,retries=excluded.retries",
                    params![id, n, bytes, etag, attempt],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}
