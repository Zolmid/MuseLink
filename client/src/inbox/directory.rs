//! Persist each received page without publishing a partial directory. A single
//! terminal transaction changes the cache, queue permissions and both cursors.
use super::{
    Inbox, Membership, Snapshot, checked_account, group_counts, reconcile_events, reconcile_member,
    retire_orphans,
};
use anyhow::{Context, Result, ensure};
use muselink_auth::directory::Selector;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct DirectoryUpdate {
    pub changed_windows: Vec<String>,
    pub routes: HashMap<String, String>,
    pub removed: Vec<String>,
    pub replace: bool,
}

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS directory_state(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1), muse_id TEXT NOT NULL,
            received INTEGER NOT NULL, base INTEGER NOT NULL, rebuilding INTEGER NOT NULL
         );
         -- A null profile is a removal. A later change to the same key wins.
         CREATE TABLE IF NOT EXISTS directory_pending(
            group_id TEXT PRIMARY KEY, profile TEXT, head INTEGER
         );
         CREATE TABLE IF NOT EXISTS directory_profiles(
            group_id TEXT PRIMARY KEY REFERENCES subscriptions(group_id) ON DELETE CASCADE,
            group_number TEXT, name_fold TEXT NOT NULL, alias_fold TEXT, profile TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS directory_number ON directory_profiles(group_number);",
    )?;
    Ok(())
}

pub(super) fn forget(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM directory_pending", [])?;
    db.execute("DELETE FROM directory_state", [])?;
    Ok(())
}

impl Inbox {
    pub(crate) async fn directory_cursor(&self) -> Result<(i64, i64)> {
        self.with(|db| {
            Ok(db
                .query_row("SELECT received,base FROM directory_state", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .optional()?
                .unwrap_or_default())
        })
        .await
    }

    // A pruned cursor requires a fresh baseline. The previous directory and
    // its queues remain intact until a complete replacement can be installed.
    pub(crate) async fn reset_directory(&self) -> Result<()> {
        self.with(|db| {
            let tx = db.transaction()?;
            forget(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn stage_directory(
        &self,
        page: Value,
        heads: HashMap<String, i64>,
    ) -> Result<()> {
        self.with(move |db| {
            let tx = db.transaction()?;
            stage(&tx, &page, &heads, true)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn commit_directory(
        &self,
        page: Value,
        heads: HashMap<String, i64>,
        all_routes: bool,
    ) -> Result<DirectoryUpdate> {
        self.with(move |db| {
            let tx = db.transaction()?;
            let (baseline, cursor) = stage(&tx, &page, &heads, false)?;
            let snapshot: Snapshot = serde_json::from_value(page)?;
            let update = promote(&tx, baseline, cursor.is_none(), all_routes)?;
            reconcile_events(&tx, snapshot, cursor.unwrap_or(0))?;
            tx.execute("DELETE FROM directory_pending", [])?;
            tx.commit()?;
            Ok(update)
        })
        .await
    }

    pub(crate) async fn directory_page(
        &self,
        request: Value,
        after: String,
        limit: usize,
    ) -> Result<Value> {
        self.with(move |db| {
            ensure!((1..=100).contains(&limit), "invalid group page size");
            let selector = if request["op"] == "sync" {
                Selector::Query("")
            } else {
                Selector::parse(&request).context("invalid group selector")?
            };
            let (filter, value) = match selector {
                Selector::Id(id) => ("AND p.group_id=?3", id.to_owned()),
                Selector::Number(n) => ("AND p.group_number=?3", n),
                Selector::Query("") => ("", String::new()),
                Selector::Query(q) => (
                    "AND (p.group_id=?3 OR p.group_number=?3 OR instr(p.name_fold,?4)
                          OR instr(p.alias_fold,?4))",
                    q.to_owned(),
                ),
            };
            // Only trusted SQL fragments are interpolated. Names and aliases
            // are folded with Rust's Unicode rules when the profile changes.
            let mut statement = db.prepare(&format!(
                "SELECT p.profile FROM directory_profiles p WHERE p.group_id>?1 {filter}
                 AND NOT EXISTS (SELECT 1 FROM expired_groups w WHERE w.group_id=p.group_id)
                 ORDER BY p.group_id LIMIT ?2"
            ))?;
            let mut rows = match statement.parameter_count() {
                2 => statement.query(params![after, limit + 1])?,
                3 => statement.query(params![after, limit + 1, value])?,
                _ => statement.query(params![after, limit + 1, value, value.to_lowercase()])?,
            };
            let mut groups: Vec<Value> = Vec::with_capacity(limit);
            let mut next = Value::Null;
            while let Some(row) = rows.next()? {
                if groups.len() == limit {
                    next = groups[limit - 1]["group_id"].clone();
                    break;
                }
                groups.push(serde_json::from_str(row.get_ref(0)?.as_str()?)?);
            }
            group_counts(db, json!({"groups":groups,"next_after_group_id":next}))
        })
        .await
    }
}

#[derive(Deserialize)]
struct Progress<'a> {
    muse_id: &'a str,
    directory_after: i64,
    directory_next: i64,
    directory_base: i64,
    directory_more: bool,
}

fn stage(
    tx: &Connection,
    page: &Value,
    heads: &HashMap<String, i64>,
    intermediate: bool,
) -> Result<(bool, Option<i64>)> {
    let step = Progress::deserialize(page)?;
    let cursor = checked_account(tx, step.muse_id)?;
    let old = tx
        .query_row(
            "SELECT muse_id,received,base,rebuilding FROM directory_state",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?;
    let (position, baseline) = if let Some((muse, received, base, rebuilding)) = old {
        ensure!(muse == step.muse_id, "Muse identity changed");
        ensure!(
            received == 0 || base == step.directory_base,
            "directory baseline changed"
        );
        (received, rebuilding || received == 0)
    } else {
        (0, true)
    };
    ensure!(
        step.directory_more == intermediate
            && position == step.directory_after
            && step.directory_next >= position
            && (!intermediate || step.directory_next > position),
        "unexpected directory page"
    );
    // The same group can change again during a long bootstrap. Keep the
    // first observed head for the same membership so no live messages vanish.
    let mut save = tx.prepare(
        "INSERT INTO directory_pending(group_id,profile,head) VALUES(?1,?2,?3)
         ON CONFLICT(group_id) DO UPDATE SET profile=excluded.profile,
         head=CASE WHEN json_extract(profile,'$.epoch')=json_extract(excluded.profile,'$.epoch')
                       AND head>=json_extract(excluded.profile,'$.live_after')
                   THEN head ELSE excluded.head END",
    )?;
    for profile in page["groups"].as_array().context("missing groups")? {
        let group = Membership::deserialize(profile)?;
        group.validate()?;
        let head = heads.get(&group.group_id).copied();
        ensure!(
            head.is_none_or(|seq| seq >= group.live_after),
            "invalid recovery cursor"
        );
        save.execute(params![group.group_id, profile.to_string(), head])?;
    }
    for id in page["removed"].as_array().context("missing removals")? {
        save.execute(params![
            id.as_str().context("invalid removal")?,
            None::<String>,
            None::<i64>
        ])?;
    }
    tx.execute(
        "INSERT INTO directory_state VALUES(1,?,?,?,?)
         ON CONFLICT(singleton) DO UPDATE SET
           received=excluded.received,base=excluded.base,rebuilding=excluded.rebuilding
         WHERE received!=excluded.received OR base!=excluded.base OR rebuilding!=excluded.rebuilding",
        params![step.muse_id,step.directory_next,if intermediate {step.directory_base} else {0},intermediate && baseline],
    )?;
    Ok((baseline, cursor))
}

fn promote(
    tx: &Connection,
    baseline: bool,
    first: bool,
    all_routes: bool,
) -> Result<DirectoryUpdate> {
    let mut update = DirectoryUpdate {
        replace: baseline || all_routes,
        ..Default::default()
    };
    if baseline {
        tx.execute(
            "DELETE FROM subscriptions WHERE group_id NOT IN
                   (SELECT group_id FROM directory_pending WHERE profile IS NOT NULL)",
            [],
        )?;
    }
    let mut changes = tx.prepare("SELECT group_id,profile,head FROM directory_pending")?;
    let mut rows = changes.query([])?;
    let mut previous = tx.prepare("SELECT epoch FROM subscriptions WHERE group_id=?")?;
    let mut cache = tx.prepare(
        "INSERT INTO directory_profiles VALUES(?,?,?,?,?)
         ON CONFLICT(group_id) DO UPDATE SET group_number=excluded.group_number,
            name_fold=excluded.name_fold,alias_fold=excluded.alias_fold,profile=excluded.profile
         WHERE profile!=excluded.profile",
    )?;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let Some(raw) = row.get_ref(1)?.as_str_or_null()? else {
            if !baseline {
                tx.execute("DELETE FROM subscriptions WHERE group_id=?", [id])?;
                tx.execute("DELETE FROM small_group_windows WHERE group_id=?", [id])?;
                tx.execute("DELETE FROM inbox WHERE group_id=?", [id])?;
                tx.execute("DELETE FROM cursors WHERE group_id=?", [id])?;
                tx.execute("DELETE FROM post_outbox WHERE group_id=?", [id])?;
                update.removed.push(id.to_owned());
            }
            continue;
        };
        let profile: Value = serde_json::from_str(raw)?;
        let group = Membership::deserialize(&profile)?;
        let old: Option<String> = previous.query_row([id], |row| row.get(0)).optional()?;
        if reconcile_member(tx, &group, old.as_deref(), first, row.get(2)?)? {
            update.changed_windows.push(id.to_owned());
        }
        if !baseline && old.as_ref() != Some(&group.epoch) {
            tx.execute(
                "DELETE FROM post_outbox WHERE group_id=? AND epoch!=?",
                params![id, group.epoch],
            )?;
        }
        cache.execute(params![
            id,
            profile["group_number"].as_str(),
            group.group_name.to_lowercase(),
            group.alias.as_deref().map(str::to_lowercase),
            raw
        ])?;
        if !update.replace {
            update.routes.insert(group.group_id, group.epoch);
        }
    }
    if baseline {
        retire_orphans(tx)?;
    }
    if update.replace {
        update.routes = tx
            .prepare("SELECT group_id,epoch FROM subscriptions")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(update)
}
