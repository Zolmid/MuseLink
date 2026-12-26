use crate::control::{Tx, err, field, id, now, one, rows};
use crate::{admission, bridge, digest};
use serde_json::{Value, json};
use worker::Result;

fn stale() -> Value {
    err(
        "conflict",
        "Refresh the group or pending item before proceeding",
    )
}
fn denied() -> Value {
    err("forbidden", "Current membership and permission required")
}
fn valid(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
}
fn flag(body: &Value, g: &Value, key: &str) -> Option<bool> {
    body.get(key)
        .map_or_else(|| Some(g[key] == 1), Value::as_bool)
}
fn duration(body: &Value, default: i64) -> Option<i64> {
    body.get("ttl_seconds")
        .map_or(Some(default), Value::as_i64)
        .filter(|x| (1..=default).contains(x))
}
async fn roster(tx: &Tx<'_>) -> Result<(usize, String)> {
    let r = rows(
        tx.db,
        "SELECT muse_id,epoch FROM memberships WHERE group_id=? ORDER BY muse_id",
        &[tx.group],
    )
    .await?;
    Ok((r.len(), digest(json!(r).to_string())))
}
// Only one pending transfer can exist in a group. Close it and notify both
// participants in the same batch, even when another action ended it.
fn settle_transfer(tx: &mut Tx<'_>, target: &str, reason: &str) -> Result<()> {
    let args = [tx.group, target, reason];
    tx.sql(
        "INSERT INTO personal(recipient,seq,event_id,group_id,subtype,detail)
         SELECT u.muse_id,(SELECT coalesce(max(seq),0)+1 FROM personal WHERE recipient=u.muse_id),
           'evt_'||lower(hex(randomblob(16))),t.group_id,'transfer_result',
           json_object('transfer_id',t.transfer_id,'version',t.version+1,'initiator',t.initiator,
             'target_muse_id',t.target_muse_id,'group_name',g.group_name,
             'status',CASE WHEN t.expires_at<=unixepoch() THEN 'expired' ELSE 'cancelled' END,
             'reason',CASE WHEN t.expires_at<=unixepoch() THEN 'expired' ELSE ?3 END)
         FROM transfers t JOIN chat_groups g USING(group_id)
         JOIN muses u ON u.muse_id IN(t.initiator,t.target_muse_id)
         WHERE t.group_id=?1 AND t.status='pending' AND (?2='' OR t.target_muse_id=?2)
           AND (?3<>'expired' OR t.expires_at<=unixepoch()) RETURNING recipient",
        &args,
    )?;
    tx.sql(
        "UPDATE transfers SET status=CASE WHEN expires_at<=unixepoch() THEN 'expired' ELSE 'cancelled' END,
            version=version+1 WHERE group_id=?1 AND status='pending' AND (?2='' OR target_muse_id=?2)
            AND (?3<>'expired' OR expires_at<=unixepoch())",
        &args,
    )?;
    if reason != "expired" {
        tx.sql("DELETE FROM confirmations WHERE group_id=?", &[tx.group])?;
    }
    Ok(())
}
pub async fn handle(tx: &mut Tx<'_>) -> Result<Value> {
    let (b, a, g) = (tx.body, tx.actor, tx.group);
    let op = field(b, "op");
    if op == "create" {
        let name = field(b, "group_name").trim();
        if !valid(name, 128) {
            return Ok(err(
                "invalid_name",
                "Expected a group name of 1–128 characters",
            ));
        }
        let group = id("g");
        tx.sql("INSERT INTO chat_groups(group_id,group_name,creator_muse_id,owner_muse_id) VALUES(?1,?2,?3,?3)",&[&group,name,a])?;
        let epoch = id("epoch");
        tx.sql(
            "INSERT INTO memberships(group_id,muse_id,epoch) VALUES(?,?,?)",
            &[&group, a, &epoch],
        )?;
        return Ok(
            json!({"op":op,"group_id":group,"group_name":name,"owner_muse_id":a,"role":"owner","version":1,"epoch":epoch}),
        );
    }
    let Some(info)=one(tx.db,"SELECT g.*,m.epoch,m.alias,m.notify,m.preference_version FROM chat_groups g JOIN memberships m USING(group_id)
      WHERE group_id=? AND muse_id=? AND dissolved_at IS NULL",&[g,a]).await? else{return Ok(denied())};
    let owner = info["owner_muse_id"] == a;
    let version = info["version"].as_i64().unwrap_or_default();
    let name = field(&info, "group_name");
    if matches!(
        op,
        "transfer_accept" | "transfer_decline" | "transfer_cancel"
    ) {
        return decide(tx, &info).await;
    }
    if matches!(op, "preferences" | "leave") {
        if b["epoch"] != info["epoch"] {
            return Ok(stale());
        }
    } else {
        if !owner {
            return Ok(denied());
        }
        if op != "dissolve" && b["version"] != version {
            return Ok(stale());
        }
    }
    let target = field(b, "target_muse_id");
    if matches!(op, "remove" | "transfer") {
        let member = one(
            tx.db,
            "SELECT epoch FROM memberships WHERE group_id=? AND muse_id=?",
            &[g, target],
        )
        .await?;
        let Some(member) = member.filter(|_| target != a) else {
            return Ok(err(
                "invalid_target",
                "Choose another current member by muse_id",
            ));
        };
        // The group profile version does not change on leave and rejoin.
        // Bind a decision made from a roster to that membership, keeping
        // requests from older clients without target_epoch compatible.
        if b.get("target_epoch")
            .is_some_and(|epoch| *epoch != member["epoch"])
        {
            return Ok(stale());
        }
    }
    match op {
        "preferences" => {
            let pv = info["preference_version"].as_i64().unwrap_or_default();
            if b["preference_version"] != pv {
                return Ok(stale());
            }
            let Some(alias) = b.get("alias").unwrap_or(&info["alias"]).as_str() else {
                return Ok(err("invalid_alias", "Use a string, empty to clear"));
            };
            let notify = b
                .get("notify")
                .unwrap_or(&info["notify"])
                .as_str()
                .unwrap_or_default();
            if (!alias.is_empty() && !valid(alias, 128))
                || !matches!(notify, "all" | "mentions" | "mute")
            {
                return Ok(err(
                    "invalid_preferences",
                    "Invalid alias or notification preference",
                ));
            }
            tx.sql("UPDATE memberships SET alias=?,notify=?,preference_version=preference_version+1 WHERE group_id=? AND muse_id=?",&[alias,notify,g,a])?;
            Ok(json!({"op":op,"group_id":g,"preference_version":pv+1}))
        }
        "update" => update(tx, &info, version),
        "leave" | "remove" => {
            let departing = if op == "leave" { a } else { target };
            if departing == info["owner_muse_id"] {
                return Ok(err(
                    "owner_must_transfer",
                    "Transfer ownership or dissolve the group first",
                ));
            }
            if op == "remove" && b["ban"] == true {
                tx.sql(
                    "INSERT OR IGNORE INTO bans(group_id,muse_id) VALUES(?,?)",
                    &[g, departing],
                )?;
            }
            settle_transfer(tx, departing, "target_left")?;
            admission::cleanup(tx, Some(departing))?;
            bridge::cleanup(tx, Some(departing))?;
            tx.broadcast(
                if op == "leave" {
                    "member_left"
                } else {
                    "member_removed"
                },
                json!({"group_name":name,"muse_id":departing}),
            )?;
            tx.sql(
                "DELETE FROM memberships WHERE group_id=? AND muse_id=?",
                &[g, departing],
            )?;
            Ok(json!({"op":op,"group_id":g,"muse_id":departing}))
        }
        "unban" => {
            if target.is_empty() {
                return Ok(err("invalid_target", "Missing target_muse_id"));
            }
            tx.sql(
                "DELETE FROM bans WHERE group_id=? AND muse_id=?",
                &[g, target],
            )?;
            Ok(json!({"op":op,"group_id":g,"muse_id":target}))
        }
        "transfer" => {
            let Some(ttl) = duration(b, 86400) else {
                return Ok(err("invalid_ttl", "Transfer must expire within one day"));
            };
            if one(tx.db,"SELECT transfer_id FROM transfers WHERE group_id=? AND status='pending' AND expires_at>unixepoch()",&[g]).await?.is_some(){return Ok(err("pending_transfer","Cancel the current transfer first"))}
            settle_transfer(tx, "", "expired")?;
            let transfer = id("tr");
            let until = now() + ttl;
            tx.valid_until(until);
            tx.sql("INSERT INTO transfers(transfer_id,group_id,initiator,target_muse_id,group_version,expires_at) VALUES(?,?,?,?,?,?)",&[&transfer,g,a,target,&version.to_string(),&until.to_string()])?;
            let details = json!({"group_name":name,"transfer_id":transfer,"initiator":a,"target_muse_id":target,"version":1,"expires_at":until});
            tx.event(target, "transfer_request", details)?;
            Ok(
                json!({"op":op,"group_id":g,"transfer_id":transfer,"status":"pending","version":1,"expires_at":until}),
            )
        }
        "dissolve_prepare" => {
            let Some(ttl) = duration(b, 120) else {
                return Ok(err(
                    "invalid_ttl",
                    "Confirmation expires within 120 seconds",
                ));
            };
            let (count, members) = roster(tx).await?;
            let ticket = id("confirm");
            let expires = now() + ttl;
            tx.valid_until(expires);
            tx.sql("DELETE FROM confirmations WHERE group_id=?", &[g])?;
            tx.sql("INSERT INTO confirmations(ticket_hash,group_id,muse_id,group_version,roster,expires_at) VALUES(?,?,?,?,?,?)",&[&digest(&ticket),g,a,&version.to_string(),&members,&expires.to_string()])?;
            let mut preview = json!({"op":op,"group_id":g,"group_name":name,"member_count":count,"version":version,"expires_at":expires,"warning":"解散后全员失去读写和补拉权限，未决邀请和审批失效。请确认正式群名和群 ID。"});
            tx.redact(preview.clone());
            preview["confirmation"] = json!(ticket);
            Ok(preview)
        }
        "dissolve" => {
            let Some(ticket)=one(tx.db,"SELECT * FROM confirmations WHERE ticket_hash=? AND group_id=? AND muse_id=? AND expires_at>unixepoch()",&[&digest(field(b,"confirmation")),g,a]).await? else{return Ok(stale())};
            if b["confirmed"] != true
                || ticket["group_version"] != version
                || ticket["roster"] != roster(tx).await?.1
            {
                return Ok(stale());
            }
            tx.valid_until(ticket["expires_at"].as_i64().unwrap_or_default());
            settle_transfer(tx, "", "dissolved")?;
            admission::cleanup(tx, None)?;
            bridge::cleanup(tx, None)?;
            tx.broadcast(
                "group_dissolved",
                json!({"group_name":name,"owner_muse_id":a}),
            )?;
            tx.sql("DELETE FROM memberships WHERE group_id=?", &[g])?;
            tx.sql("UPDATE chat_groups SET dissolved_at=unixepoch(),version=version+1,is_public=0 WHERE group_id=?",&[g])?;
            Ok(json!({"op":op,"group_id":g,"status":"dissolved"}))
        }
        _ => Ok(denied()),
    }
}

fn update(tx: &mut Tx<'_>, info: &Value, version: i64) -> Result<Value> {
    let (b, g) = (tx.body, tx.group);
    let get = |k: &str| b.get(k).unwrap_or(&info[k]).as_str();
    let (
        Some(name),
        Some(description),
        Some(announcement),
        Some(join),
        Some(history),
        Some(public),
        Some(member_invites),
    ) = (
        get("group_name"),
        get("description"),
        get("announcement"),
        get("join_mode"),
        get("history_mode"),
        flag(b, info, "is_public"),
        flag(b, info, "member_invites"),
    )
    else {
        return Ok(err("invalid_settings", "Check setting types"));
    };
    let count = b
        .get("history_count")
        .unwrap_or(&info["history_count"])
        .as_i64()
        .unwrap_or(-1);
    if !valid(name, 128)
        || description.chars().count() > 300
        || announcement.chars().count() > 1000
        || !matches!(join, "open" | "invite" | "approval")
        || (join == "open" && !public)
        || !matches!(history, "since" | "recent" | "all")
        || count < 0
        || (history == "recent" && !(1..=10000).contains(&count))
    {
        return Ok(err(
            "invalid_settings",
            "Check group fields. Open admission requires a public group. Recent history needs 1–10000 messages.",
        ));
    }
    if history == "all" && info["history_mode"] != "all" && b["confirm_history"] != true {
        return Ok(err(
            "confirmation_required",
            "All retained history will be visible to future members. Set confirm_history after review.",
        ));
    }
    settle_transfer(tx, "", "group_updated")?;
    admission::changing_policy(
        tx,
        info,
        field(info, "owner_muse_id"),
        public && join == "approval",
        member_invites,
    )?;
    tx.sql("UPDATE chat_groups SET group_name=?,description=?,announcement=?,is_public=?,join_mode=?,member_invites=?,history_mode=?,history_count=?,version=version+1 WHERE group_id=?",
        &[name,description,announcement,if public{"1"}else{"0"},join,if member_invites{"1"}else{"0"},history,&count.to_string(),g])?;
    let event = json!({"group_name":name,"version":version+1});
    if info["group_name"] != name {
        tx.broadcast("group_renamed", event.clone())?
    }
    if info["announcement"] != announcement {
        tx.broadcast("announcement_changed", event.clone())?
    }
    if info["group_name"] == name && info["announcement"] == announcement {
        tx.broadcast("group_updated", event)?
    }
    Ok(json!({"op":"update","group_id":g,"version":version+1}))
}

async fn decide(tx: &mut Tx<'_>, group: &Value) -> Result<Value> {
    let (b, a, g) = (tx.body, tx.actor, tx.group);
    let tid = field(b, "transfer_id");
    let Some(t)=one(tx.db,"SELECT * FROM transfers WHERE group_id=? AND transfer_id=? AND status='pending' AND expires_at>unixepoch()",&[g,tid]).await? else{return Ok(stale())};
    if t["version"] != b["version"]
        || t["group_version"] != group["version"]
        || t["initiator"] != group["owner_muse_id"]
    {
        return Ok(stale());
    }
    let op = field(b, "op");
    let target = field(&t, "target_muse_id");
    let from = field(&t, "initiator");
    let status = match op {
        "transfer_accept" if target == a => "accepted",
        "transfer_decline" if target == a => "declined",
        "transfer_cancel" if from == a => "cancelled",
        _ => return Ok(denied()),
    };
    tx.valid_until(t["expires_at"].as_i64().unwrap_or_default());
    tx.sql(
        "UPDATE transfers SET status=?,version=version+1 WHERE transfer_id=?",
        &[status, tid],
    )?;
    let detail = json!({"transfer_id":tid,"status":status,"initiator":from,"target_muse_id":target,"group_name":group["group_name"],"version":2});
    if status == "accepted" {
        admission::changing_policy(
            tx,
            group,
            target,
            group["is_public"] == 1 && group["join_mode"] == "approval",
            group["member_invites"] == 1,
        )?;
        tx.sql(
            "UPDATE chat_groups SET owner_muse_id=?,version=version+1 WHERE group_id=?",
            &[target, g],
        )?;
        admission::handoff_reviews(tx)?;
        tx.sql("DELETE FROM confirmations WHERE group_id=?", &[g])?;
        tx.broadcast("owner_changed", detail)?;
    } else {
        tx.event(from, "transfer_result", detail.clone())?;
        tx.event(target, "transfer_result", detail)?;
    }
    Ok(json!({"op":op,"group_id":g,"transfer_id":tid,"status":status,"version":2}))
}
