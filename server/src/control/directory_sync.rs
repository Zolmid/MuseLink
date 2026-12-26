//! Membership synchronization and user-facing browsing have independent
//! cursors. A listing is never consumed as a subscription snapshot.
use super::{Tx, err, rows, stmt};
use crate::{lifecycle, messages::Msg};
use muselink_auth::directory::{DIRECTORY_PAGE_SIZE, ListPage, Selector};
use serde_json::{Value, json};
use worker::{D1PreparedStatement, Result};

const SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MEMBERSHIP: &str = "g.group_id,g.group_name,m.epoch,m.alias,m.notify,m.live_after,
    w.cycle_id,w.started_at,w.warn_at,w.dissolve_at";
const PROFILE: &str =
    ",g.public_number AS group_number,g.description,g.announcement,g.version,g.owner_muse_id,
    g.is_public,g.join_mode,g.join_question,g.plaza_listed,g.history_mode,
    g.history_count,g.member_invites,g.capacity,m.history_after,m.preference_version,
    CASE WHEN g.owner_muse_id=?1 THEN 'owner' ELSE 'member' END AS role,
    (SELECT count(*) FROM memberships x WHERE x.group_id=g.group_id) AS member_count";

fn memberships(compact: bool) -> String {
    let details = if compact { "" } else { PROFILE };
    format!(
        "SELECT {MEMBERSHIP}{details}
         FROM memberships m JOIN live_groups g USING(group_id)
         LEFT JOIN small_group_windows w USING(group_id)
         WHERE m.muse_id=?1"
    )
}

pub(super) async fn list(tx: &Tx<'_>) -> Result<Value> {
    let Some(selector) = Selector::parse(tx.body) else {
        return Ok(err("invalid_group", Msg::GroupLookup));
    };
    let Some(page) = ListPage::parse(tx.body) else {
        return Ok(err("invalid_page", Msg::GroupPage));
    };
    let mut args = vec![tx.actor, page.after];
    let mut sql = format!("{} AND m.group_id>?2", memberships(false));
    let scan = match &selector {
        Selector::Id(id) => {
            sql.push_str(" AND m.group_id=?3");
            args.push(id);
            1
        }
        Selector::Number(number) => {
            sql.push_str(" AND g.public_number=?3");
            args.push(number);
            1
        }
        Selector::Query("") => page.limit,
        // SQLite lower() only folds ASCII. Filter a bounded scan using the
        // same Unicode matching rules as the daemon. A sparse search may
        // need another page even when the current page has no matches.
        Selector::Query(_) => 100,
    };
    sql.push_str(&format!(" ORDER BY m.group_id LIMIT {}", scan + 1));
    let mut items = rows(tx.db, &sql, &args).await?;
    let mut next = if items.len() > scan {
        items.truncate(scan);
        items[scan - 1]["group_id"].clone()
    } else {
        Value::Null
    };
    selector.filter_memberships(&mut items);
    if items.len() > page.limit {
        items.truncate(page.limit);
        next = items[page.limit - 1]["group_id"].clone();
    }
    Ok(
        json!({"op":"groups","muse_id":tx.actor,"groups":lifecycle::memberships(items),
        "next_after_group_id":next}),
    )
}

pub(super) fn position(value: Option<&Value>) -> Option<u64> {
    value
        .map_or(Some(0), Value::as_u64)
        .filter(|v| *v <= SAFE_INTEGER)
}

// All cursor values are scoped to the authenticated Muse. A cold rebuild
// captures the initial clock as its base. Earlier tombstones are irrelevant
// to that empty cache, even when the first live rows predate the prune floor.
#[derive(Clone, Copy)]
pub(super) enum Request {
    Legacy { compact: bool },
    Delta { after: u64, base: u64 },
}

fn changes_sql() -> String {
    format!(
        "SELECT c.group_id AS marker_id,c.revision AS marker_revision,{MEMBERSHIP}{PROFILE}
         FROM directory_changes c
         LEFT JOIN memberships m ON m.muse_id=c.muse_id AND m.group_id=c.group_id AND c.gone=0
         LEFT JOIN live_groups g ON g.group_id=m.group_id
         LEFT JOIN small_group_windows w ON w.group_id=g.group_id
         WHERE c.muse_id=?1 AND c.revision>CAST(?2 AS INTEGER)
           AND (c.gone=0 OR c.revision>CAST(?3 AS INTEGER))
         ORDER BY c.revision LIMIT {}",
        DIRECTORY_PAGE_SIZE + 1
    )
}

impl Request {
    pub(super) fn parse(body: &Value) -> Option<Self> {
        if body.get("directory_after").is_none() {
            return body
                .get("directory_base")
                .is_none()
                .then_some(Self::Legacy {
                    compact: body["compact"] == true,
                });
        }
        Some(Self::Delta {
            after: position(body.get("directory_after"))?,
            base: position(body.get("directory_base"))?,
        })
    }

    pub(super) fn statements(
        self,
        tx: &Tx<'_>,
        batch: &mut Vec<D1PreparedStatement>,
    ) -> Result<()> {
        let (db, actor) = (tx.db, tx.actor);
        match self {
            Self::Legacy { compact } => batch.push(stmt(
                db,
                &format!("{} ORDER BY m.group_id", memberships(compact)),
                &[actor],
            )?),
            Self::Delta { after, base } => {
                let skip_through = if after == 0 { SAFE_INTEGER } else { base };
                batch.push(stmt(
                    db,
                    &changes_sql(),
                    &[actor, &after.to_string(), &skip_through.to_string()],
                )?);
                batch.push(stmt(
                    db,
                    "SELECT revision,floor FROM directory_clocks WHERE muse_id=?",
                    &[actor],
                )?);
            }
        }
        Ok(())
    }

    pub(super) fn render(
        self,
        reply: &mut Value,
        mut items: Vec<Value>,
        clock: Option<&Value>,
    ) -> bool {
        let Self::Delta { after, base } = self else {
            reply["groups"] = Value::Array(if matches!(self, Self::Legacy { compact: true }) {
                crate::small_groups::annotate(items)
            } else {
                lifecycle::memberships(items)
            });
            return true;
        };
        let high = clock.and_then(|row| row["revision"].as_u64()).unwrap_or(0);
        let floor = clock.and_then(|row| row["floor"].as_u64()).unwrap_or(0);
        reply["directory_after"] = json!(after);
        if after > high || base > high || (after > 0 && after.max(base) < floor) {
            reply["directory_reset"] = json!(true);
            reply["directory_more"] = json!(false);
            reply["directory_base"] = json!(0);
            reply["directory_next"] = json!(0);
            reply["groups"] = json!([]);
            reply["removed"] = json!([]);
            return false;
        }

        let more = items.len() > DIRECTORY_PAGE_SIZE;
        items.truncate(DIRECTORY_PAGE_SIZE);
        reply["directory_more"] = json!(more);
        reply["directory_base"] = json!(if after == 0 { high } else { base });
        reply["directory_next"] = if more {
            items[DIRECTORY_PAGE_SIZE - 1]["marker_revision"].clone()
        } else {
            json!(high)
        };
        let mut removed = Vec::new();
        items.retain_mut(|item| {
            if !item["group_id"].is_string() {
                // The membership ended, or its deadline passed before cleanup.
                removed.push(item["marker_id"].take());
                return false;
            }
            let row = item.as_object_mut().expect("directory row");
            row.remove("marker_revision");
            row.remove("marker_id");
            true
        });
        reply["groups"] = Value::Array(lifecycle::memberships(items));
        reply["removed"] = Value::Array(removed);
        !more
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_crosses_old_prune_floor_and_only_finishes_at_the_current_high() {
        let clock = json!({"revision":5000, "floor":2000});
        let first = Request::parse(&json!({"directory_after":0, "compact":true})).unwrap();
        let rows = (1..=DIRECTORY_PAGE_SIZE + 1)
            .map(|n| {
                json!({
                    "marker_revision":n,"marker_id":n.to_string(),"group_id":n.to_string()
                })
            })
            .collect();
        let mut page = json!({});
        assert!(!first.render(&mut page, rows, Some(&clock)));
        assert_eq!(page["directory_more"], true);
        assert_eq!(page["directory_next"], DIRECTORY_PAGE_SIZE);
        assert_eq!(page["directory_base"], 5000);
        assert_eq!(
            page["groups"].as_array().unwrap().len(),
            DIRECTORY_PAGE_SIZE
        );
        assert!(page["groups"][0].get("marker_id").is_none());
        let next = Request::parse(&json!({"directory_after":page["directory_next"],
            "directory_base":page["directory_base"]}))
        .unwrap();
        let mut terminal = json!({});
        let rows = vec![
            json!({"marker_id":"129","marker_revision":129,"group_id":"129"}),
            json!({"marker_id":"1","marker_revision":5001,"group_id":null}),
        ];
        assert!(next.render(
            &mut terminal,
            rows,
            Some(&json!({"revision":5001,"floor":2000}))
        ));
        assert_eq!(terminal["directory_next"], 5001);
        assert_eq!(terminal["directory_more"], false);
        assert_eq!(terminal["removed"], json!(["1"]));
        assert_eq!(terminal["groups"][0]["group_id"], "129");
    }

    #[test]
    fn cursor_validation_distinguishes_invalid_stale_current_and_legacy() {
        for cursor in [
            json!(-1),
            json!(1.5),
            json!("1"),
            json!(SAFE_INTEGER + 1),
            Value::Null,
        ] {
            assert!(Request::parse(&json!({"directory_after":cursor})).is_none());
            assert!(
                Request::parse(&json!({"directory_after":1,"directory_base":cursor})).is_none()
            );
        }
        let clock = json!({"revision":100, "floor":20});
        for (after, base) in [(19, 0), (5, 19), (101, 0), (40, 101)] {
            let mut reply = json!({});
            assert!(!Request::Delta { after, base }.render(&mut reply, vec![], Some(&clock)));
            assert_eq!(reply["directory_reset"], true);
            assert_eq!(reply["directory_next"], 0);
        }
        let mut reply = json!({});
        assert!(
            Request::Delta {
                after: 100,
                base: 0
            }
            .render(&mut reply, vec![], Some(&clock))
        );
        assert_eq!(reply["directory_next"], 100);
        assert_eq!(reply["groups"], json!([]));
        let mut legacy = json!({});
        assert!(Request::parse(&json!({"compact":true})).unwrap().render(
            &mut legacy,
            vec![],
            None
        ));
        assert_eq!(legacy, json!({"groups":[]}));
    }
}
