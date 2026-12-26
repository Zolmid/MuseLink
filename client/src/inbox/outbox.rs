//! Every transport sends the same immutable post. SQLite owns ordering until
//! the Room returns a definitive result, including after a daemon restart.
use super::Inbox;
use crate::language::tr;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS post_outbox(
            position INTEGER PRIMARY KEY,
            group_id TEXT NOT NULL,
            epoch TEXT NOT NULL,
            client_msg_id TEXT NOT NULL,
            frame TEXT NOT NULL,
            UNIQUE(group_id, epoch, client_msg_id)
         );
         CREATE INDEX IF NOT EXISTS post_drain ON post_outbox(group_id,epoch,position);",
    )?;
    Ok(())
}

pub(super) fn retire_stale(db: &Connection) -> Result<()> {
    // Run in the same transaction as the directory and inbox update. A
    // temporary offline state never edits subscriptions or discards a post.
    db.execute(
        "DELETE FROM post_outbox AS p WHERE NOT EXISTS
         (SELECT 1 FROM subscriptions s WHERE s.group_id=p.group_id AND s.epoch=p.epoch)",
        [],
    )?;
    Ok(())
}

fn current(db: &Connection, group: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT epoch FROM subscriptions WHERE group_id=?1
         AND NOT EXISTS (SELECT 1 FROM expired_groups WHERE group_id=?1)",
            [group],
            |row| row.get(0),
        )
        .optional()?)
}

impl Inbox {
    pub(crate) async fn membership_epoch(&self, group: &str) -> Result<Option<String>> {
        let group = group.to_owned();
        self.with(move |db| current(db, &group)).await
    }

    pub(crate) async fn queue_post(
        &self,
        group: &str,
        epoch: &str,
        frame: &Value,
    ) -> Result<Option<Value>> {
        let id = frame["client_msg_id"]
            .as_str()
            .context("missing post ID")?
            .to_owned();
        ensure!(
            frame["type"] == "post" && !id.is_empty(),
            "invalid outbox frame"
        );
        let (group, epoch, wire) = (group.to_owned(), epoch.to_owned(), frame.to_string());
        // Preserve the requesting socket's language across spawn_blocking.
        let stale = tr("Group membership changed", "群成员身份已变更");
        let conflict = tr(
            "This message ID is already queued with different content",
            "该消息 ID 已用于排队中的另一条消息",
        );
        self.with(move |db| {
            let tx = db.transaction()?;
            if current(&tx, &group)?.as_ref() != Some(&epoch) {
                return Ok(Some(json!({"op":"error","code":"stale_membership","message":stale,"client_msg_id":id})));
            }
            let inserted = tx.execute(
                "INSERT INTO post_outbox(group_id,epoch,client_msg_id,frame) VALUES(?,?,?,?)
                 ON CONFLICT(group_id,epoch,client_msg_id) DO NOTHING",
                params![group,epoch,id,wire],
            )?;
            if inserted == 0 {
                let matches:bool = tx.query_row(
                    "SELECT frame=?4 FROM post_outbox WHERE group_id=?1 AND epoch=?2 AND client_msg_id=?3",
                    params![group,epoch,id,wire], |row| row.get(0))?;
                if !matches {
                    return Ok(Some(json!({"op":"error","code":"id_conflict","message":conflict,"client_msg_id":id})));
                }
            }
            tx.commit()?;
            Ok(None)
        }).await
    }

    pub(crate) async fn next_post(&self, group: &str, epoch: &str) -> Result<Option<Value>> {
        let (group, epoch) = (group.to_owned(), epoch.to_owned());
        self.with(move |db| {
            let wire: Option<String> = db
                .query_row(
                    "SELECT p.frame FROM post_outbox p JOIN subscriptions s USING(group_id,epoch)
                 WHERE p.group_id=?1 AND p.epoch=?2
                   AND NOT EXISTS(SELECT 1 FROM expired_groups WHERE group_id=?1)
                 ORDER BY p.position LIMIT 1",
                    params![group, epoch],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(wire.as_deref().map(serde_json::from_str).transpose()?)
        })
        .await
    }

    pub(crate) async fn finish_post(&self, group: &str, epoch: &str, frame: &Value) -> Result<()> {
        let id = frame["client_msg_id"]
            .as_str()
            .context("missing post ID")?
            .to_owned();
        let (group, epoch, wire) = (group.to_owned(), epoch.to_owned(), frame.to_string());
        self.with(move |db| {
            db.execute(
                "DELETE FROM post_outbox WHERE group_id=? AND epoch=? AND client_msg_id=? AND frame=?",
                params![group,epoch,id,wire],
            )?;
            Ok(())
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    async fn directory(db: &Inbox, epoch: &str) -> Result<()> {
        let groups = if epoch.is_empty() {
            json!([])
        } else {
            json!([{"group_id":"a","group_name":"A","notify":"all","epoch":epoch,"live_after":0}])
        };
        db.reconcile(
            serde_json::from_value(
                json!({"groups":groups,"muse_id":"m","events":[],"more":false}),
            )?,
            HashMap::new(),
        )
        .await
        .map(drop)
    }
    fn post(id: &str, text: &str) -> Value {
        json!({"type":"post","client_msg_id":id,"text":text})
    }

    #[tokio::test]
    async fn post_order_and_content_survive_a_crash_and_duplicate_attempts() -> Result<()> {
        let home = tempfile::tempdir()?;
        let file = home.path().join("inbox.sqlite3");
        let first = post("one", "hello");
        let second = post("two", "hello");
        let conflict = post("one", "different");
        {
            let db = Inbox::open(&file)?;
            db.bind_identity("host".into(), "device".into()).await?;
            directory(&db, "A").await?;
            let (one, two) = tokio::join!(
                db.queue_post("a", "A", &first),
                db.queue_post("a", "A", &first)
            );
            assert!(one?.is_none() && two?.is_none());
            assert_eq!(
                db.queue_post("a", "A", &conflict).await?.unwrap()["code"],
                "id_conflict"
            );
            assert!(db.queue_post("a", "A", &second).await?.is_none());
            db.finish_post("a", "A", &conflict).await?;
            assert_eq!(db.next_post("a", "A").await?, Some(first.clone()));
        }
        let db = Inbox::open(&file)?;
        db.bind_identity("host".into(), "device".into()).await?;
        directory(&db, "A").await?;
        assert_eq!(db.next_post("a", "A").await?, Some(first.clone()));
        db.finish_post("a", "A", &first).await?;
        db.finish_post("a", "A", &first).await?;
        assert_eq!(db.next_post("a", "A").await?, Some(second.clone()));
        db.finish_post("a", "A", &second).await?;
        assert!(db.next_post("a", "A").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn rejoin_fences_old_writes_and_delayed_receipts() -> Result<()> {
        let db = Inbox::open(":memory:".as_ref())?;
        let frame = post("id", "hello");
        directory(&db, "A").await?;
        assert_eq!(db.membership_epoch("a").await?.as_deref(), Some("A"));
        db.queue_post("a", "A", &frame).await?;
        directory(&db, "B").await?;
        assert!(db.next_post("a", "A").await?.is_none());
        assert!(db.next_post("a", "B").await?.is_none());
        assert_eq!(
            db.queue_post("a", "A", &frame).await?.unwrap()["code"],
            "stale_membership"
        );
        db.queue_post("a", "B", &frame).await?;
        db.finish_post("a", "A", &frame).await?;
        assert_eq!(db.next_post("a", "B").await?, Some(frame));
        directory(&db, "").await?;
        assert!(db.membership_epoch("a").await?.is_none());
        assert_eq!(
            db.with(
                |db| Ok(db.query_row("SELECT count(*) FROM post_outbox", [], |r| r
                    .get::<_, i64>(0))?)
            )
            .await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn deadline_pauses_outbox_until_confirmed_by_a_fresh_directory() -> Result<()> {
        let db = Inbox::open(":memory:".as_ref())?;
        directory(&db, "A").await?;
        let frame = post("id", "hello");
        db.queue_post("a", "A", &frame).await?;
        db.with(|db| {
            db.execute(
                "INSERT INTO small_group_windows VALUES('a','cycle',unixepoch())",
                [],
            )?;
            Ok(())
        })
        .await?;
        assert!(db.membership_epoch("a").await?.is_none());
        assert!(db.next_post("a", "A").await?.is_none());
        directory(&db, "A").await?;
        assert_eq!(db.next_post("a", "A").await?, Some(frame));
        Ok(())
    }
}
