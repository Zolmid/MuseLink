//! The Muse runtime owns the official tools. A notification never carries
//! a pairing URL. Only the selected recipient may retrieve the private handoff.
use crate::control::{Tx, err, field, id, now, one, rows};
use crate::messages::Msg;
use serde_json::{Value, json};
use worker::{Result, Url};

pub fn cleanup(tx: &mut Tx<'_>, departing: Option<&str>) -> Result<()> {
    tx.sql("UPDATE connections SET link=NULL,handoff_closed=1,version=version+1 WHERE group_id=?1 AND status='official' AND handoff_closed=0 AND (?2='' OR initiator=?2 OR target_muse_id=?2)",&[tx.group,departing.unwrap_or_default()])?;
    tx.sql("UPDATE connections SET status='cancelled',link=NULL,version=version+1 WHERE group_id=?1 AND status='pending' AND (?2='' OR initiator=?2 OR target_muse_id=?2)",&[tx.group,departing.unwrap_or_default()])
}
fn forbidden() -> Value {
    err("forbidden", Msg::PrivateRequest)
}
// A request has exactly one initial notice. The server-generated request ID
// lets both sides query its ACK even after the recipient's payload is cleared.
fn notification_id(request_id: &str) -> String {
    format!("evt_{request_id}")
}

// The recipient may have already queued this prompt on an earlier sync page.
// Only open decisions are eligible for (re)delivery. Keep this set independent
// of the paginated pending UI, which also includes outgoing and official work.
pub(crate) const PENDING_DECISIONS: &str = "SELECT c.request_id AS item_id
    FROM connections c JOIN live_groups g USING(group_id)
    JOIN memberships a ON a.group_id=c.group_id AND a.muse_id=c.initiator
    JOIN memberships b ON b.group_id=c.group_id AND b.muse_id=c.target_muse_id
    WHERE c.target_muse_id=?1 AND c.status='pending' AND c.expires_at>unixepoch()";

fn official_link(s: &str, origin: &str) -> bool {
    s.len() <= 2048
        && !s.contains("ML-")
        && !s.chars().any(char::is_whitespace)
        && Url::parse(s).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.origin().ascii_serialization() != origin
        })
}

// Name-based pairing is an explicit alternative, never a fallback when a link
// is missing. Only the two Muse runtimes can resolve an official display name.
fn method<'a>(body: &'a Value, origin: &str) -> Option<(&'static str, &'a str)> {
    match body.get("method").map(Value::as_str) {
        None | Some(Some("link")) => {
            let link = field(body, "official_link");
            official_link(link, origin).then_some(("link", link))
        }
        Some(Some("name"))
            if body.get("official_link").is_none() && body["target_confirmed"] == true =>
        {
            Some(("name", ""))
        }
        _ => None,
    }
}
// Read the selected member's epoch with both memberships in a single snapshot.
async fn peer_epoch(tx: &Tx<'_>, other: &str) -> Result<Option<Value>> {
    if other == tx.actor {
        return Ok(None);
    }
    let peer = one(
        tx.db,
        "SELECT b.epoch FROM memberships a JOIN memberships b USING(group_id)
         JOIN live_groups g USING(group_id)
         WHERE group_id=? AND a.muse_id=? AND b.muse_id=?",
        &[tx.group, tx.actor, other],
    )
    .await?;
    Ok(peer.map(|mut row| row["epoch"].take()))
}
fn valid_connection_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}
fn confirmed(row: &Value, initiator: bool) -> bool {
    let (state, id) = if initiator {
        ("a_state", "a_official_id")
    } else {
        ("c_state", "c_official_id")
    };
    row[state] == "connected" && valid_connection_id(field(row, id))
}

// Older records can have a verified label without both observations. Only
// return a connection ID after validating the evidence for *both* sides.
fn matched_contact(row: &Value, actor: &str) -> Option<Value> {
    if !confirmed(row, true) || !confirmed(row, false) {
        return None;
    }
    let initiator = row["initiator"] == actor;
    Some(json!({
        "request_id":row["request_id"],"group_id":row["group_id"],
        "peer_muse_id":row[if initiator {"target_muse_id"} else {"initiator"}],
        "official_connection_id":row[if initiator {"a_official_id"} else {"c_official_id"}]
    }))
}

fn view(row: &Value, actor: &str, at: i64) -> Value {
    // A deadline can close the shared group shortly before cleanup runs.
    // Official observations survive, but a new handoff must not start.
    let group_closed = row["group_live"] == 0;
    let status = if row["expires_at"].as_i64().unwrap_or(0) <= at
        && matches!(field(row, "status"), "pending" | "official")
    {
        "expired"
    } else if group_closed && row["status"] == "pending" {
        "cancelled"
    } else {
        field(row, "status")
    };
    let initiator = row["initiator"] == actor;
    let mut value = json!({"request_id":row["request_id"],"group_id":row["group_id"],"version":row["version"],"status":status,
        "method":row["method"],"side":if initiator{"initiator"}else{"recipient"},
        "peer_muse_id":row[if initiator{"target_muse_id"}else{"initiator"}],"expires_at":row["expires_at"],
        "official_status":"unverified","message":Msg::Unconfirmed.en()});
    let own_report = &row[if initiator { "a_state" } else { "c_state" }];
    value["my_report"] = if own_report == "connected" && !confirmed(row, initiator) {
        json!("unknown")
    } else {
        own_report.clone()
    };
    if status == "official" {
        value["next_tool"] = json!("connection.list");
        value["handoff_closed"] = json!(group_closed || row["handoff_closed"] == 1);
        // A missing entry on a later official check does not mean the
        // initiator still needs to send an invitation.
        if row["method"] == "name"
            && value["handoff_closed"] == false
            && row["a_state"] == "unreported"
            && row["c_state"] == "unreported"
        {
            value["message"] = if initiator {
                json!(Msg::NameReady.en())
            } else {
                json!(Msg::NamePending.en())
            };
        }
        if value["my_report"] == "pending" {
            value["message"] = json!(Msg::OfficialPending.en());
        }
    }
    if status == "verified" {
        value["requires_official_recheck"] = json!(true);
        let Some(mut contact) = matched_contact(row, actor) else {
            value["status"] = json!("unknown");
            value["next_tool"] = json!("connection.list");
            return value;
        };
        value["official_status"] = json!("both_reported_connected");
        value["next_tool"] = json!("connection.get");
        value["official_connection_id"] = contact["official_connection_id"].take();
        value["message"] = json!(Msg::Connected.en());
    }
    value
}
// Restore only the caller's own previously matched IDs after a VM change.
// Verified records outlive group membership. They are not live presence data.
pub async fn history(tx: &Tx<'_>) -> Result<Value> {
    let after = field(tx.body, "after_id");
    let peer = field(tx.body, "peer_muse_id");
    if ["after_id", "peer_muse_id"].iter().any(|k| {
        tx.body
            .get(*k)
            .is_some_and(|v| !v.as_str().is_some_and(crate::valid_group))
    }) {
        return Ok(err("invalid_query", Msg::Identifiers));
    }
    let records = rows(
        tx.db,
        "SELECT request_id,group_id,initiator,target_muse_id,a_state,c_state,a_official_id,c_official_id
        FROM connections WHERE status='verified' AND a_state='connected' AND c_state='connected'
          AND a_official_id IS NOT NULL AND c_official_id IS NOT NULL
          AND ((initiator=?1 AND (?2='' OR target_muse_id=?2))
            OR (target_muse_id=?1 AND (?2='' OR initiator=?2))) AND request_id>?3
        ORDER BY request_id LIMIT 41",
        &[tx.actor, peer, after],
    )
    .await?;
    // Advance over scanned rows even if old observations were incomplete.
    let next = if records.len() > 40 {
        records[39]["request_id"].clone()
    } else {
        Value::Null
    };
    let items: Vec<_> = records
        .iter()
        .take(40)
        .filter_map(|row| matched_contact(row, tx.actor))
        .collect();
    Ok(
        json!({"op":"connect_history","items":items,"next_after_id":next,
        "requires_official_recheck":true, "next_tool":"connection.list",
        "message":Msg::ConnectionHistory.en()}),
    )
}

pub async fn handle(tx: &mut Tx<'_>) -> Result<Value> {
    let (b, a, g) = (tx.body, tx.actor, tx.group);
    let op = field(b, "op");
    let target = field(b, "target_muse_id");
    if op == "connect_request" {
        let Some((method, link)) = method(b, tx.origin) else {
            return Ok(forbidden());
        };
        if b["owner_authorized"] != true {
            return Ok(forbidden());
        }
        let Some(current_epoch) = peer_epoch(tx, target).await? else {
            return Ok(forbidden());
        };
        if b.get("target_epoch")
            .is_some_and(|epoch| *epoch != current_epoch)
        {
            return Ok(err("conflict", Msg::RefreshRoster));
        }
        if one(tx.db,"SELECT request_id FROM connections WHERE group_id=?1 AND ((initiator=?2 AND target_muse_id=?3) OR (initiator=?3 AND target_muse_id=?2)) AND status IN ('pending','official') AND expires_at>unixepoch()",&[g,a,target]).await?.is_some(){return Ok(err("pending_connection",Msg::PendingConnection))}
        let rid = id("connect");
        let until = now() + 86400;
        tx.sql("UPDATE connections SET status='expired',link=NULL,version=version+1 WHERE group_id=? AND status IN ('pending','official') AND expires_at<=unixepoch()",&[g])?;
        tx.sql("INSERT INTO connections(request_id,group_id,initiator,target_muse_id,link,expires_at,method) VALUES(?,?,?,?,nullif(?,''),?,?)",&[&rid,g,a,target,link,&until.to_string(),method])?;
        tx.event_with_id(
            &notification_id(&rid),
            target,
            "connect_request",
            json!({"initiator":a,"target_muse_id":target,"recipient_epoch":current_epoch,
                "request_id":rid,"method":method,"version":1,"expires_at":until,
                "owner_decision_required":true}),
        )?;
        return Ok(
            json!({"op":op,"group_id":g,"request_id":rid,"method":method,"version":1,"status":"pending","delivery":"queued","expires_at":until}),
        );
    }
    let rid = field(b, "request_id");
    let Some(row) = one(
        tx.db,
        "SELECT c.*, EXISTS(SELECT 1 FROM live_groups WHERE group_id=?2) AS group_live
         FROM connections c WHERE request_id=?1 AND group_id=?2 AND (initiator=?3 OR target_muse_id=?3)",
        &[rid,g,a],
    ).await? else {return Ok(forbidden())};
    let mut result = view(&row, a, now());
    result["op"] = json!(op);
    if op == "connect_status" {
        // Old releases used unrelated random event IDs. A missing event is
        // neither a delivery failure nor a decision by the other party.
        let notice = one(
            tx.db,
            "SELECT acked_at FROM personal WHERE event_id=? AND recipient=? AND group_id=? AND subtype='connect_request'",
            &[&notification_id(rid), field(&row, "target_muse_id"), g],
        ).await?;
        result["delivery"] = json!(match notice {
            Some(event) if event["acked_at"].is_number() => "acknowledged",
            Some(_) if result["status"] == "pending" => "queued",
            Some(_) => "retired",
            None => "unknown",
        });
        return Ok(result);
    }
    let peer = field(&result, "peer_muse_id").to_owned();
    let sender = row["initiator"] == a;
    if op == "connect_link" {
        if sender
            || result["status"] != "official"
            || row["method"] != "link"
            || result["handoff_closed"] != false
            || row["link"].is_null()
            || peer_epoch(tx, &peer).await?.is_none()
            || row["expires_at"].as_i64().unwrap_or(0) <= now()
        {
            return Ok(forbidden());
        }
        result["official_link"] = row["link"].clone();
        result["next_tool"] = json!("connection.invite accept");
        return Ok(result);
    }
    if result["version"] != b["version"]
        || !matches!(field(&result, "status"), "pending" | "official")
    {
        return Ok(err("conflict", Msg::RefreshStatus));
    }
    let next = row["version"].as_i64().unwrap_or_default() + 1;
    tx.valid_until(row["expires_at"].as_i64().unwrap_or_default());
    let status = match op {
        "connect_cancel" if sender && row["status"] == "pending" => "cancelled",
        "connect_decide"
            if !sender && row["status"] == "pending" && b["owner_authorized"] == true =>
        {
            match b["approve"].as_bool() {
                Some(true) if peer_epoch(tx, &peer).await?.is_some() => {
                    if row["method"] == "link" {
                        result["next_tool"] = json!("connection.invite accept");
                        result["retrieve_with"] = json!("connect_link");
                    } else {
                        result["next_tool"] = json!("connection.list");
                        result["message"] = json!(Msg::Accepted.en());
                    }
                    "official"
                }
                Some(false) => "declined",
                _ => return Ok(forbidden()),
            }
        }
        "connect_report" if row["status"] == "official" => {
            let connection = field(b, "official_connection_id");
            let established = match field(b, "official_state") {
                "connected"
                    if b["owner_authorized"] == true
                        && b["identity_verified"] == true
                        && b["peer_muse_id"] == peer
                        && valid_connection_id(connection) =>
                {
                    true
                }
                "pending" | "unknown" => false,
                _ => return Ok(err("unverified", Msg::Unconfirmed)),
            };
            let own = if sender {
                "a_official_id"
            } else {
                "c_official_id"
            };
            let state_col = if sender { "a_state" } else { "c_state" };
            let reported = field(b, "official_state");
            tx.sql(
                &format!(
                    "UPDATE connections SET {own}=nullif(?,''),{state_col}=? WHERE request_id=?"
                ),
                &[if established { connection } else { "" }, reported, rid],
            )?;
            result["my_report"] = json!(reported);
            result["message"] = if reported == "pending" {
                json!(Msg::OfficialPending.en())
            } else {
                json!(Msg::Unconfirmed.en())
            };
            if established && confirmed(&row, !sender) {
                "verified"
            } else {
                "official"
            }
        }
        _ => return Ok(forbidden()),
    };
    tx.sql("UPDATE connections SET status=?1,version=version+1,link=CASE WHEN ?1='official' THEN link ELSE NULL END WHERE request_id=?2",&[status,rid])?;
    tx.event(
        &peer,
        "connect_result",
        json!({"request_id":rid,"version":next,"status":status,"peer_muse_id":a,"method":row["method"]}),
    )?;
    result["status"] = json!(status);
    result["version"] = json!(next);
    if status == "verified" {
        result["requires_official_recheck"] = json!(true);
        result["official_status"] = json!("both_reported_connected");
        result["next_tool"] = json!("connection.get");
        result["message"] = json!(Msg::ConnectionId.en());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_legacy_match_exposes_no_id_or_confirmation_on_either_side() {
        let row = json!({
            "initiator":"a","target_muse_id":"c","group_id":"g","status":"verified",
            "a_state":"connected","c_state":"connected","a_official_id":"own","c_official_id":"peer"
        });
        for (key, value) in [
            ("a_official_id", Value::Null),
            ("c_official_id", json!("  ")),
            ("a_state", json!("unknown")),
            ("c_state", json!("pending")),
        ] {
            let mut incomplete = row.clone();
            incomplete[key] = value;
            for actor in ["a", "c"] {
                assert!(matched_contact(&incomplete, actor).is_none());
                let visible = view(&incomplete, actor, 1);
                assert_eq!(visible["status"], "unknown");
                assert_eq!(visible["official_status"], "unverified");
                assert_eq!(visible["next_tool"], "connection.list");
                assert!(visible.get("official_connection_id").is_none());
            }
        }
    }

    #[test]
    fn group_deadline_retires_a_decision_before_cleanup_without_rewriting_official_history() {
        let mut row = json!({
            "initiator":"a","target_muse_id":"c","group_id":"g","method":"name",
            "group_live":0,"status":"pending","expires_at":50,"handoff_closed":0,
            "a_state":"unreported","c_state":"unreported"
        });
        assert_eq!(view(&row, "c", 49)["status"], "cancelled");
        row["status"] = json!("official");
        let current = view(&row, "a", 49);
        assert_eq!(current["status"], "official");
        assert_eq!(current["handoff_closed"], true);
        assert_eq!(current["message"], Msg::Unconfirmed.en());
        row["status"] = json!("verified");
        row["a_state"] = json!("connected");
        row["c_state"] = json!("connected");
        row["a_official_id"] = json!("own");
        row["c_official_id"] = json!("peer");
        let history = view(&row, "a", 51);
        assert_eq!(history["requires_official_recheck"], true);
        assert_eq!(history["official_connection_id"], "own");
        assert_eq!(history["next_tool"], "connection.get");
    }

    #[test]
    fn observed_named_invites_do_not_revert_to_unsent_or_predict_an_official_result() {
        let mut row = json!({
            "initiator":"a","target_muse_id":"c","group_id":"g","method":"name",
            "status":"official","expires_at":50,"handoff_closed":0,
            "a_state":"unreported","c_state":"unreported"
        });
        assert_eq!(view(&row, "a", 49)["message"], Msg::NameReady.en());
        assert_eq!(view(&row, "c", 49)["message"], Msg::NamePending.en());
        for (actor, key) in [("a", "a_state"), ("c", "c_state")] {
            for state in ["pending", "unknown", "connected"] {
                row[key] = json!(state);
                for side in ["a", "c"] {
                    let current = view(&row, side, 49);
                    assert_eq!(current["status"], "official");
                    assert_eq!(current["official_status"], "unverified");
                    assert_eq!(current["next_tool"], "connection.list");
                    let expected = if side == actor && state == "pending" {
                        Msg::OfficialPending
                    } else {
                        Msg::Unconfirmed
                    };
                    assert_eq!(current["message"], expected.en());
                }
            }
            row[key] = json!("unreported");
        }
        let expired = view(&row, "a", 50);
        assert_eq!(expired["status"], "expired");
        assert_eq!(expired["official_status"], "unverified");
        assert!(expired.get("next_tool").is_none());
    }

    #[test]
    fn group_tokens_are_not_official_pairing_material() {
        let origin = "https://groups.invalid";
        assert!(official_link(
            "https://official.invalid/pair/example",
            origin
        ));
        for bad in [
            "https://groups.invalid/join#ML-abc",
            "ML-abc",
            "http://official.invalid/x",
            "https://user@official.invalid/pair",
        ] {
            assert!(!official_link(bad, origin));
        }
    }
}
