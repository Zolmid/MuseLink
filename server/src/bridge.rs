//! The Muse runtime owns the official tools. A notification never carries
//! a pairing URL. Only the selected recipient may retrieve the private handoff.
use crate::control::{Tx, err, field, id, now, one, rows};
use serde_json::{Value, json};
use worker::{Result, Url};

pub fn cleanup(tx: &mut Tx<'_>, departing: Option<&str>) -> Result<()> {
    tx.sql("UPDATE connections SET link=NULL,handoff_closed=1,version=version+1 WHERE group_id=?1 AND status='official' AND handoff_closed=0 AND (?2='' OR initiator=?2 OR target_muse_id=?2)",&[tx.group,departing.unwrap_or_default()])?;
    tx.sql("UPDATE connections SET status='cancelled',link=NULL,version=version+1 WHERE group_id=?1 AND status='pending' AND (?2='' OR initiator=?2 OR target_muse_id=?2)",&[tx.group,departing.unwrap_or_default()])
}
fn forbidden() -> Value {
    err("forbidden", "Private request unavailable")
}
// A request has exactly one initial notice. The server-generated request ID
// lets both sides query its ACK even after the recipient's payload is cleared.
fn notification_id(request_id: &str) -> String {
    format!("evt_{request_id}")
}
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
async fn common(tx: &Tx<'_>, other: &str) -> Result<bool> {
    Ok(other!=tx.actor && one(tx.db,"SELECT 1 AS ok FROM memberships a JOIN memberships b USING(group_id)
        JOIN chat_groups g USING(group_id) WHERE group_id=? AND a.muse_id=? AND b.muse_id=? AND dissolved_at IS NULL",
        &[tx.group,tx.actor,other]).await?.is_some())
}
fn view(row: &Value, actor: &str) -> Value {
    let status = if row["expires_at"].as_i64().unwrap_or(0) <= now()
        && matches!(field(row, "status"), "pending" | "official")
    {
        "expired"
    } else {
        field(row, "status")
    };
    let initiator = row["initiator"] == actor;
    let mut value = json!({"request_id":row["request_id"],"group_id":row["group_id"],"version":row["version"],"status":status,
        "method":row["method"],"side":if initiator{"initiator"}else{"recipient"},
        "peer_muse_id":row[if initiator{"target_muse_id"}else{"initiator"}],"expires_at":row["expires_at"],
        "official_status":"unverified","message":"请在官方渠道核实"});
    value["my_report"] = row[if initiator { "a_state" } else { "c_state" }].clone();
    if status == "official" {
        value["next_tool"] = json!("connection.list");
        value["handoff_closed"] = json!(row["handoff_closed"] == 1);
        if row["method"] == "name" && row["handoff_closed"] == 0 {
            value["message"] = if initiator {
                json!("已同意按姓名邀请，等待发起方提交。")
            } else {
                json!("等待对方发出官方邀请。")
            };
        }
        if value["my_report"] == "pending" {
            value["message"] = json!("上次查询时官方邀请仍在等待。");
        }
    }
    if status == "verified" {
        value["official_status"] = json!("both_reported_connected");
        value["official_connection_id"] = row[if initiator {
            "a_official_id"
        } else {
            "c_official_id"
        }]
        .clone();
        value["message"] = json!("双方已确认建联。");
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
        return Ok(err(
            "invalid_query",
            "Expected stable non-empty identifiers",
        ));
    }
    let mut items = rows(
        tx.db,
        "SELECT request_id,group_id,
          CASE WHEN initiator=?1 THEN target_muse_id ELSE initiator END AS peer_muse_id,
          CASE WHEN initiator=?1 THEN a_official_id ELSE c_official_id END AS official_connection_id
        FROM connections WHERE status='verified' AND a_state='connected' AND c_state='connected'
          AND ((initiator=?1 AND (?2='' OR target_muse_id=?2))
            OR (target_muse_id=?1 AND (?2='' OR initiator=?2))) AND request_id>?3
        ORDER BY request_id LIMIT 41",
        &[tx.actor, peer, after],
    )
    .await?;
    let next = if items.len() > 40 {
        items[39]["request_id"].clone()
    } else {
        Value::Null
    };
    items.truncate(40);
    Ok(
        json!({"op":"connect_history","items":items,"next_after_id":next,
        "requires_official_recheck":true, "next_tool":"connection.list",
        "message":"已确认的建联历史。"}),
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
        if b["owner_authorized"] != true || !common(tx, target).await? {
            return Ok(forbidden());
        }
        if let Some(epoch) = b.get("target_epoch") {
            let Some(member) = one(
                tx.db,
                "SELECT epoch FROM memberships WHERE group_id=? AND muse_id=?",
                &[g, target],
            )
            .await?
            else {
                return Ok(forbidden());
            };
            if epoch != &member["epoch"] {
                return Ok(err(
                    "conflict",
                    "Refresh the group roster and confirm the target",
                ));
            }
        }
        if one(tx.db,"SELECT request_id FROM connections WHERE group_id=?1 AND ((initiator=?2 AND target_muse_id=?3) OR (initiator=?3 AND target_muse_id=?2)) AND status IN ('pending','official') AND expires_at>unixepoch()",&[g,a,target]).await?.is_some(){return Ok(err("pending_connection","Check the existing request"))}
        let rid = id("connect");
        let until = now() + 86400;
        tx.sql("UPDATE connections SET status='expired',link=NULL,version=version+1 WHERE group_id=? AND status IN ('pending','official') AND expires_at<=unixepoch()",&[g])?;
        tx.sql("INSERT INTO connections(request_id,group_id,initiator,target_muse_id,link,expires_at,method) VALUES(?,?,?,?,nullif(?,''),?,?)",&[&rid,g,a,target,link,&until.to_string(),method])?;
        tx.event_with_id(&notification_id(&rid),target,"connect_request",json!({"initiator":a,"target_muse_id":target,"request_id":rid,"method":method,"version":1,"expires_at":until,"owner_decision_required":true}))?;
        return Ok(
            json!({"op":op,"group_id":g,"request_id":rid,"method":method,"version":1,"status":"pending","delivery":"queued","expires_at":until}),
        );
    }
    let rid = field(b, "request_id");
    let Some(row)=one(tx.db,"SELECT * FROM connections WHERE request_id=?1 AND group_id=?2 AND (initiator=?3 OR target_muse_id=?3)",&[rid,g,a]).await? else{return Ok(forbidden())};
    let mut result = view(&row, a);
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
            Some(_) => "queued",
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
            || row["handoff_closed"] != 0
            || row["link"].is_null()
            || !common(tx, &peer).await?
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
        return Ok(err("conflict", "Refresh connect_status"));
    }
    let next = row["version"].as_i64().unwrap_or_default() + 1;
    tx.valid_until(row["expires_at"].as_i64().unwrap_or_default());
    let status = match op {
        "connect_cancel" if sender && row["status"] == "pending" => "cancelled",
        "connect_decide"
            if !sender && row["status"] == "pending" && b["owner_authorized"] == true =>
        {
            match b["approve"].as_bool() {
                Some(true) if common(tx, &peer).await? => {
                    if row["method"] == "link" {
                        result["next_tool"] = json!("connection.invite accept");
                        result["retrieve_with"] = json!("connect_link");
                    } else {
                        result["next_tool"] = json!("connection.list");
                        result["message"] = json!("已同意对接，等待官方邀请。");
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
                        && !connection.trim().is_empty()
                        && connection.len() <= 256
                        && !connection.chars().any(char::is_control) =>
                {
                    true
                }
                "pending" | "unknown" => false,
                _ => return Ok(err("unverified", "请在官方渠道核实")),
            };
            let own = if sender {
                "a_official_id"
            } else {
                "c_official_id"
            };
            let their = if sender {
                "c_official_id"
            } else {
                "a_official_id"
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
                json!("上次查询时官方邀请仍在等待。")
            } else {
                json!("请在官方渠道核实")
            };
            if established && row[their].is_string() {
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
        result["official_status"] = json!("both_reported_connected");
        result["next_tool"] = json!("connection.get");
        result["message"] = json!("双方已核对，使用 connect_status 读取自己的连接 ID");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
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
