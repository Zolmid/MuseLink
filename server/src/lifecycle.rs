use crate::control::{Tx, err, field, id, now, one, rows};
use crate::messages::Msg;
use crate::{admission, bridge, digest, question};
use serde_json::{Value, json};
use worker::Result;

fn stale() -> Value {
    err("conflict", Msg::Outdated)
}
fn denied() -> Value {
    err("forbidden", Msg::Denied)
}
mod profile;
use profile::{ALIAS, GroupProfile};

fn flag(body: &Value, g: &Value, key: &str) -> Option<bool> {
    body.get(key)
        .map_or_else(|| Some(g[key] == 1), Value::as_bool)
}
// Legacy clients use "invite" for a mix of approved and direct entry.
// Keep owner review when converting that policy to the four-state model.
fn policy(body: &Value, previous: &Value) -> Option<(bool, &'static str)> {
    let public = flag(body, previous, "is_public")?;
    let mode = match body.get("join_mode").or_else(|| previous.get("join_mode")) {
        None => "approval",
        Some(mode) if mode == "open" => "open",
        Some(mode) if mode == "approval" || mode == "invite" => "approval",
        _ => return None,
    };
    Some((public, mode))
}

fn plaza_eligible(group: &Value) -> bool {
    group["is_public"] == 1 && group["join_mode"] == "open"
}

// Only a transition into public, open admission offers a listing. The
// receipt is replayable even after the owner changes the policy again.
fn settings_receipt(mut answer: Value, previous: &Value, initial_listing: Option<bool>) -> Value {
    let eligible = plaza_eligible(&answer);
    let was_eligible = plaza_eligible(previous);
    answer["plaza_eligible"] = json!(eligible);
    answer["plaza_listed"] =
        json!(eligible && initial_listing.unwrap_or(was_eligible && previous["plaza_listed"] == 1));
    if eligible && !was_eligible && initial_listing.is_none() {
        answer["plaza_offer"] = json!({
            "op":"plaza_set","listed":true,"requires_owner_authorization":true
        });
    }
    answer
}

// This number comes from the unique database projection, never a group name.
pub(crate) fn mark_official(group: &mut Value) {
    if group["group_number"] == muselink_auth::directory::OFFICIAL_NUMBER {
        group["is_official"] = json!(true);
    }
}

pub(crate) fn memberships(mut groups: Vec<Value>) -> Vec<Value> {
    for group in &mut groups {
        mark_official(group);
        group["join_question"] = question::for_member(group);
        let eligible = plaza_eligible(group);
        group["plaza_eligible"] = json!(eligible);
        group["plaza_listed"] = json!(eligible && group["plaza_listed"] == 1);
    }
    crate::small_groups::annotate(groups)
}

fn requested_listing(body: &Value, eligible: bool) -> std::result::Result<bool, Value> {
    let key = if body["op"] == "create" {
        "plaza_listed"
    } else {
        "listed"
    };
    match body[key].as_bool() {
        None => Err(err("invalid_settings", Msg::PlazaListed)),
        Some(true) if !eligible => Err(err("plaza_ineligible", Msg::PlazaIneligible)),
        Some(true) if body["owner_authorized"] != true => {
            Err(err("confirmation_required", Msg::ConfirmPlaza))
        }
        Some(listed) => Ok(listed),
    }
}

fn plaza_set(tx: &mut Tx<'_>, info: &Value, version: i64) -> Result<Value> {
    let eligible = plaza_eligible(info);
    let listed = match requested_listing(tx.body, eligible) {
        Ok(listed) => listed,
        Err(error) => return Ok(error),
    };
    let changed = listed != (info["plaza_listed"] == 1);
    if changed {
        tx.plaza_changed = true;
        settle_transfer(tx, "", "group_updated")?;
        tx.sql(
            "UPDATE chat_groups SET plaza_listed=?,version=version+1 WHERE group_id=?",
            &[if listed { "1" } else { "0" }, tx.group],
        )?;
        tx.sql(
            "SELECT muse_id AS recipient FROM memberships WHERE group_id=?",
            &[tx.group],
        )?;
    }
    Ok(json!({
        "op":"plaza_set","group_id":tx.group,"group_number":info["public_number"],
        "version":version + i64::from(changed),"plaza_listed":listed,"plaza_eligible":eligible
    }))
}

// Draw uniformly from all 900 billion 12-digit numbers. Discard the
// incomplete final range of u64 instead of biasing the low numbers.
const NUMBER_RANGE: u64 = 900_000_000_000;
fn decimal_candidate(sample: u64) -> Option<String> {
    (sample < u64::MAX - u64::MAX % NUMBER_RANGE)
        .then(|| (100_000_000_000 + sample % NUMBER_RANGE).to_string())
}

fn number_candidates() -> Result<String> {
    let mut numbers = Vec::with_capacity(8);
    while numbers.len() < 8 {
        let mut entropy = [0; 64];
        getrandom::fill(&mut entropy)
            .map_err(|_| worker::Error::RustError("Random source unavailable".into()))?;
        for bytes in entropy.as_chunks::<8>().0 {
            if let Some(number) = decimal_candidate(u64::from_le_bytes(*bytes)) {
                numbers.push(number);
                if numbers.len() == 8 {
                    break;
                }
            }
        }
    }
    Ok(serde_json::to_string(&numbers)?)
}

// Choose the first free candidate in the same D1 write that creates the
// group. If every candidate collides the CHECK constraint cancels the batch.
const CREATE_GROUP: &str = "INSERT INTO chat_groups(group_id,group_name,creator_muse_id,owner_muse_id,is_public,join_mode,group_number,join_question,description,announcement)
    VALUES(?1,?2,?3,?3,?4,?5,coalesce((SELECT c.value FROM json_each(?6) c
      WHERE NOT EXISTS (SELECT 1 FROM chat_groups g WHERE g.group_number=c.value)
      ORDER BY c.key LIMIT 1),''),NULLIF(?7,'null'),?8,?9)";

const UPDATE_GROUP: &str = "UPDATE chat_groups SET group_name=?,description=?,announcement=?,
    is_public=?,join_mode=?,member_invites=?,history_mode=?,history_count=?,join_question=NULLIF(?,'null'),
    version=version+1 WHERE group_id=?";

// These mutations change the caller's directory without creating a personal
// event. Return only the affected Muse so other devices can refresh promptly.
const CREATE_OWNER: &str = "INSERT INTO memberships(group_id,muse_id,epoch)
    VALUES(?,?,?) RETURNING muse_id AS recipient";
const PREFERENCES: &str =
    "UPDATE memberships SET alias=?,notify=?,preference_version=preference_version+1
    WHERE group_id=? AND muse_id=? RETURNING muse_id AS recipient";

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
        let GroupProfile {
            name,
            description,
            announcement,
        } = match GroupProfile::read(b, &Value::Null) {
            Ok(data) => data,
            Err(error) => return Ok(error),
        };
        let Some((public, join)) = policy(b, &Value::Null) else {
            return Ok(err("invalid_settings", Msg::Settings));
        };
        let question = match question::configure(&Value::Null, b, join) {
            Ok(question) => question,
            Err(error) => return Ok(error),
        };
        let listing = if b.get("plaza_listed").is_some() {
            match requested_listing(b, public && join == "open") {
                Ok(listed) => Some(listed),
                Err(error) => return Ok(error),
            }
        } else {
            None
        };
        let group = id("g");
        let file_limits: Value = serde_json::from_str(crate::files::LIMITS)?;
        tx.sql(
            CREATE_GROUP,
            &[
                &group,
                name,
                a,
                if public { "1" } else { "0" },
                join,
                &number_candidates()?,
                &question.encoded,
                description,
                announcement,
            ],
        )?;
        if listing == Some(true) {
            // The database requires an initially hidden row. Set the explicit
            // choice in the same create batch, before the first membership.
            tx.sql(
                "UPDATE chat_groups SET plaza_listed=1 WHERE group_id=?",
                &[&group],
            )?;
            tx.plaza_changed = true;
        }
        let epoch = id("epoch");
        tx.sql(CREATE_OWNER, &[&group, a, &epoch])?;
        return Ok(settings_receipt(
            json!({
                "op":op, "file_limits":file_limits, "field_limits":profile::limits(),
                "group_id":group,"group_name":name,"owner_muse_id":a,"role":"owner",
                "version":1,"epoch":epoch,"is_public":u8::from(public),
                "join_mode":join,"join_question":question.visible
            }),
            &Value::Null,
            listing,
        ));
    }
    let Some(info)=one(tx.db,"SELECT g.*,m.epoch,m.alias,m.notify,m.preference_version FROM live_groups g JOIN memberships m USING(group_id)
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
            return Ok(err("invalid_target", Msg::CurrentMember));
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
            let alias = match ALIAS.read(b, &info) {
                Ok(alias) => alias,
                Err(error) => return Ok(error),
            };
            let notify = b
                .get("notify")
                .unwrap_or(&info["notify"])
                .as_str()
                .unwrap_or_default();
            if !matches!(notify, "all" | "mentions" | "mute") {
                return Ok(err("invalid_preferences", Msg::Preferences));
            }
            tx.sql(PREFERENCES, &[alias, notify, g, a])?;
            Ok(json!({"op":op,"group_id":g,"preference_version":pv+1}))
        }
        "update" => update(tx, &info, version),
        "plaza_set" => plaza_set(tx, &info, version),
        "leave" | "remove" => {
            tx.plaza_changed = info["plaza_listed"] == 1;
            let departing = if op == "leave" { a } else { target };
            if departing == info["owner_muse_id"] {
                return Ok(err("owner_must_transfer", Msg::TransferFirst));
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
                return Ok(err("invalid_target", Msg::TargetMissing));
            }
            tx.sql(
                "DELETE FROM bans WHERE group_id=? AND muse_id=?",
                &[g, target],
            )?;
            Ok(json!({"op":op,"group_id":g,"muse_id":target}))
        }
        "transfer" => {
            let Some(ttl) = duration(b, 86400) else {
                return Ok(err("invalid_ttl", Msg::TransferTtl));
            };
            if one(tx.db,"SELECT transfer_id FROM transfers WHERE group_id=? AND status='pending' AND expires_at>unixepoch()",&[g]).await?.is_some(){return Ok(err("pending_transfer",Msg::PendingTransfer))}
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
                return Ok(err("invalid_ttl", Msg::ConfirmTtl));
            };
            let (count, members) = roster(tx).await?;
            let ticket = id("confirm");
            let expires = now() + ttl;
            tx.valid_until(expires);
            tx.sql("DELETE FROM confirmations WHERE group_id=?", &[g])?;
            tx.sql("INSERT INTO confirmations(ticket_hash,group_id,muse_id,group_version,roster,expires_at) VALUES(?,?,?,?,?,?)",&[&digest(&ticket),g,a,&version.to_string(),&members,&expires.to_string()])?;
            let mut preview = json!({"op":op,"group_id":g,"group_name":name,"member_count":count,"version":version,"expires_at":expires,"warning":Msg::Dissolve.en()});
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
            tx.plaza_changed = info["plaza_listed"] == 1;
            dissolve(tx, &info, false)?;
            Ok(json!({"op":op,"group_id":g,"status":"dissolved"}))
        }
        _ => Ok(denied()),
    }
}

// Both a confirmed owner action and a due countdown reach this function
// after their own authorization checks, while holding the same Room lock.
pub(crate) fn dissolve(tx: &mut Tx<'_>, group: &Value, automatic: bool) -> Result<()> {
    settle_transfer(tx, "", "dissolved")?;
    admission::cleanup(tx, None)?;
    bridge::cleanup(tx, None)?;
    let mut detail =
        json!({"group_name":group["group_name"],"owner_muse_id":group["owner_muse_id"]});
    if automatic {
        detail["reason"] = json!("low_membership");
        detail["dissolve_at"] = group["dissolve_at"].clone();
        detail["cycle_id"] = group["cycle_id"].clone();
        detail["group_number"] = group["group_number"].clone();
    }
    tx.broadcast("group_dissolved", detail)?;
    // Publish all removals once, before deleting individual rows. The directory
    // trigger then skips per-departure roster updates for this closed group.
    tx.sql("UPDATE chat_groups SET dissolved_at=unixepoch(),version=version+1,is_public=0 WHERE group_id=? AND dissolved_at IS NULL", &[tx.group])?;
    tx.sql("DELETE FROM memberships WHERE group_id=?", &[tx.group])
}

fn update(tx: &mut Tx<'_>, info: &Value, version: i64) -> Result<Value> {
    let (b, g) = (tx.body, tx.group);
    let GroupProfile {
        name,
        description,
        announcement,
    } = match GroupProfile::read(b, info) {
        Ok(data) => data,
        Err(error) => return Ok(error),
    };
    let (Some((public, join)), Some(history), Some(member_invites)) = (
        policy(b, info),
        b.get("history_mode")
            .unwrap_or(&info["history_mode"])
            .as_str(),
        flag(b, info, "member_invites"),
    ) else {
        return Ok(err("invalid_settings", Msg::SettingTypes));
    };
    let count = b
        .get("history_count")
        .unwrap_or(&info["history_count"])
        .as_i64()
        .unwrap_or(-1);
    if !matches!(history, "since" | "recent" | "all")
        || count < 0
        || (history == "recent" && !(1..=10000).contains(&count))
    {
        return Ok(err("invalid_settings", Msg::Settings));
    }
    if history == "all" && info["history_mode"] != "all" && b["confirm_history"] != true {
        return Ok(err("confirmation_required", Msg::ConfirmHistory));
    }
    let question = match question::configure(info, b, join) {
        Ok(question) => question,
        Err(error) => return Ok(error),
    };
    tx.plaza_changed = info["plaza_listed"] == 1
        && (info["group_name"] != name
            || info["description"] != description
            || !public
            || join != "open");
    settle_transfer(tx, "", "group_updated")?;
    // Retire old answers once, before any concurrent policy changes select
    // their own recipients. Switching to open closes reviews in changing_policy.
    if question.changed && join == "approval" {
        admission::question_changed(tx)?;
    }
    admission::changing_policy(
        tx,
        info,
        field(info, "owner_muse_id"),
        public,
        join == "approval",
        member_invites,
    )?;
    tx.sql(
        UPDATE_GROUP,
        &[
            name,
            description,
            announcement,
            if public { "1" } else { "0" },
            join,
            if member_invites { "1" } else { "0" },
            history,
            &count.to_string(),
            &question.encoded,
            g,
        ],
    )?;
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
    Ok(settings_receipt(
        json!({"op":"update","group_id":g,"version":version+1,"group_number":info["public_number"],"is_public":u8::from(public),"join_mode":join,"join_question":question.visible}),
        info,
        None,
    ))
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
            group["is_public"] == 1,
            group["join_mode"] == "approval",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn directory_changes_wake_only_the_affected_muse() -> rusqlite::Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(include_str!("../migrations/0001_directory.sql"))?;
        db.execute_batch(include_str!("../migrations/0004_self_service.sql"))?;
        db.execute_batch(
            "INSERT INTO people VALUES('p','Owner');
             INSERT INTO muses VALUES('a','p','A'),('b','p','B');
             INSERT INTO chat_groups(group_id,group_name,owner_muse_id) VALUES('g','Group','a');
             INSERT INTO memberships(group_id,muse_id) VALUES('g','b');",
        )?;
        let recipient = |r: &rusqlite::Row<'_>| r.get::<_, String>("recipient");
        assert_eq!(
            db.query_row(CREATE_OWNER, ["g", "a", "new"], recipient)?,
            "a"
        );
        assert_eq!(
            db.query_row(PREFERENCES, ["private", "mentions", "g", "b"], recipient)?,
            "b"
        );
        let unchanged: String = db.query_row(
            "SELECT alias FROM memberships WHERE group_id='g' AND muse_id='a'",
            [],
            |row| row.get(0),
        )?;
        assert!(unchanged.is_empty());
        Ok(())
    }

    #[test]
    fn plaza_offer_only_appears_on_becoming_public_and_open() {
        let states = [
            json!({"is_public":0,"join_mode":"open","plaza_listed":0}),
            json!({"is_public":0,"join_mode":"approval","plaza_listed":0}),
            json!({"is_public":1,"join_mode":"approval","plaza_listed":0}),
            json!({"is_public":1,"join_mode":"open","plaza_listed":0}),
            json!({"is_public":1,"join_mode":"open","plaza_listed":1}),
        ];
        for (i, group) in states.iter().enumerate() {
            let eligible = i >= 3;
            let directory = memberships(vec![group.clone()]);
            assert_eq!(directory[0]["plaza_eligible"], eligible);
            assert_eq!(directory[0]["plaza_listed"], i == 4);
            assert!(directory[0].get("plaza_offer").is_none());
            let created = settings_receipt(group.clone(), &Value::Null, None);
            assert_eq!(created["plaza_eligible"], eligible);
            assert_eq!(created["plaza_listed"], false);
            assert_eq!(created["plaza_offer"].is_object(), eligible);
            for (j, previous) in states.iter().enumerate() {
                let updated = settings_receipt(group.clone(), previous, None);
                assert_eq!(updated["plaza_eligible"], eligible);
                assert_eq!(updated["plaza_listed"], eligible && j == 4);
                if eligible && j < 3 {
                    assert_eq!(
                        updated["plaza_offer"],
                        json!({
                            "op":"plaza_set","listed":true,"requires_owner_authorization":true
                        })
                    );
                } else {
                    assert!(updated.get("plaza_offer").is_none());
                }
            }
        }
    }

    #[test]
    fn explicit_listing_at_creation_skips_the_offer_and_stays_at_version_one() {
        for listed in [true, false] {
            let mut body = json!({"op":"create","is_public":true,"join_mode":"open",
                "plaza_listed":listed});
            if listed {
                assert_eq!(
                    requested_listing(&body, true).unwrap_err()["code"],
                    "confirmation_required"
                );
                body["owner_authorized"] = json!(true);
                assert_eq!(
                    requested_listing(&body, false).unwrap_err()["code"],
                    "plaza_ineligible"
                );
            }
            let choice = requested_listing(&body, true).unwrap();
            let receipt = settings_receipt(
                json!({"is_public":1,"join_mode":"open","version":1}),
                &Value::Null,
                Some(choice),
            );
            assert_eq!(receipt["plaza_listed"], listed);
            assert_eq!(receipt["version"], 1);
            assert!(receipt.get("plaza_offer").is_none());
        }
    }

    #[test]
    fn plaza_listing_needs_eligibility_and_joint_confirmation() {
        for invalid in [json!({}), json!({"listed":1}), json!({"listed":"false"})] {
            assert_eq!(
                requested_listing(&invalid, true).unwrap_err()["code"],
                "invalid_settings"
            );
        }
        let mut body = json!({"listed":true});
        for authorization in [Value::Null, json!("true"), json!(1), json!(false)] {
            body["owner_authorized"] = authorization;
            assert_eq!(
                requested_listing(&body, true).unwrap_err()["code"],
                "confirmation_required"
            );
        }
        body["owner_authorized"] = json!(true);
        assert_eq!(
            requested_listing(&body, false).unwrap_err()["code"],
            "plaza_ineligible"
        );
        assert_eq!(requested_listing(&body, true), Ok(true));
        for eligible in [false, true] {
            assert_eq!(
                requested_listing(&json!({"listed":false}), eligible),
                Ok(false)
            );
        }
    }

    fn group_fixture() -> rusqlite::Result<rusqlite::Connection> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(include_str!("../migrations/0001_directory.sql"))?;
        db.execute_batch(include_str!("../migrations/0004_self_service.sql"))?;
        db.execute_batch(include_str!("../migrations/0010_group_numbers.sql"))?;
        // This focused fixture omits the application tables used by 0014.
        db.execute_batch(
            "ALTER TABLE chat_groups ADD COLUMN join_question TEXT;
             INSERT INTO people VALUES('p','Owner'); INSERT INTO muses VALUES('m','p','Owner');",
        )?;
        Ok(db)
    }

    #[test]
    fn only_owner_memberships_include_the_answer_key_and_open_clears_it() -> rusqlite::Result<()> {
        let db = group_fixture()?;
        let settings = json!({"join_question":{"type":"single","prompt":"Pick one",
            "options":["A","B"],"review":"auto","correct":[2]}});
        let question = question::configure(&Value::Null, &settings, "approval").unwrap();
        db.execute(
            CREATE_GROUP,
            [
                "g",
                "Trip",
                "m",
                "0",
                "approval",
                "[\"815923417803\"]",
                &question.encoded,
                "",
                "",
            ],
        )?;
        let read = || {
            db.query_row(
                "SELECT join_question FROM chat_groups WHERE group_id='g'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
        };
        let project = |role: &str| -> rusqlite::Result<Value> {
            let row = json!({"join_mode":"approval","join_question":read()?,"role":role});
            Ok(memberships(vec![row]).remove(0)["join_question"].take())
        };
        assert_eq!(project("owner")?["correct"], json!([2]));
        assert_eq!(project("member")?, question.visible);
        assert!(question.visible.get("correct").is_none());
        let update = |mode: &str, encoded: &str| {
            db.execute(
                UPDATE_GROUP,
                ["Trip", "", "", "0", mode, "0", "since", "0", encoded, "g"],
            )
        };
        let mut replacement = settings;
        replacement["join_question"]["correct"] = json!([1]);
        let changed =
            question::configure(&json!({"join_question":read()?}), &replacement, "approval")
                .unwrap();
        update("approval", &changed.encoded)?;
        assert_eq!(project("owner")?["correct"], json!([1]));
        assert_ne!(project("member")?["id"], question.visible["id"]);
        let clear =
            question::configure(&json!({"join_question":read()?}), &json!({}), "open").unwrap();
        update("open", &clear.encoded)?;
        assert_eq!(read()?, None);
        Ok(())
    }

    #[test]
    fn group_numbers_use_uniform_digits_and_skip_claimed_candidates() -> rusqlite::Result<()> {
        assert_eq!(decimal_candidate(0).as_deref(), Some("100000000000"));
        assert_eq!(
            decimal_candidate(NUMBER_RANGE - 1).as_deref(),
            Some("999999999999")
        );
        assert_eq!(decimal_candidate(u64::MAX), None);
        let db = group_fixture()?;
        let insert = |id: &str, pool: Value| {
            db.execute(
                CREATE_GROUP,
                [
                    id,
                    "Trip",
                    "m",
                    "0",
                    "approval",
                    &pool.to_string(),
                    "null",
                    "",
                    "",
                ],
            )
        };
        let taken = "815923417803";
        let free = "338150691723";
        insert("one", json!([taken]))?;
        db.execute_batch("UPDATE chat_groups SET dissolved_at=1 WHERE group_id='one'")?;
        insert("two", json!([taken, free]))?;
        assert_eq!(
            db.query_row(
                "SELECT group_number FROM chat_groups WHERE group_id='two'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            free
        );
        assert!(
            insert(
                "three",
                json!([taken, free, taken, free, taken, free, taken, free])
            )
            .is_err()
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM chat_groups", [], |r| r
                .get::<_, i64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn visibility_and_review_are_independent_across_partial_updates() {
        assert_eq!(policy(&json!({}), &Value::Null), Some((false, "approval")));
        for public in [true, false] {
            for mode in ["open", "approval"] {
                let create = json!({"is_public":public,"join_mode":mode});
                assert_eq!(policy(&create, &Value::Null), Some((public, mode)));
                let stored = json!({"is_public":u8::from(public),"join_mode":mode});
                assert_eq!(
                    policy(&json!({"is_public":!public}), &stored),
                    Some((!public, mode))
                );
                assert_eq!(
                    policy(&json!({"join_mode":"invite"}), &stored),
                    Some((public, "approval"))
                );
            }
        }
        for bad in [
            json!({"join_mode":"other"}),
            json!({"join_mode":null}),
            json!({"is_public":1}),
        ] {
            assert!(policy(&bad, &Value::Null).is_none());
        }
    }
}
