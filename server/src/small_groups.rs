//! The database owns the clock. A tick is only a wake-up for the Room:
//! it cannot select a deadline, an owner, or a set of recipients.
mod sql;

use crate::control::{Tx, field, one, rows};
use crate::{lifecycle, locale::Locale};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use worker::{D1Database, Env, Error, Method, Request, RequestInit, Result};

// Save the exact membership window and limits in the original create receipt.
// Retrying create after a policy or roster change cannot reset the timer.
pub(crate) const CREATE_RECEIPT: &str = "(SELECT json_set(?5,
    '$.group_number',g.group_number,'$.member_count',1,
    '$.group_limits',json_object('min_members',3,'capacity',g.capacity,
        'grace_seconds',w.dissolve_at-w.started_at,'warning_before_seconds',w.dissolve_at-w.warn_at),
    '$.small_group',json_object('cycle_id',w.cycle_id,'started_at',w.started_at,
        'warn_at',w.warn_at,'dissolve_at',w.dissolve_at))
    FROM chat_groups g JOIN small_group_windows w USING(group_id)
    WHERE g.group_id=json_extract(?5,'$.group_id'))";

pub(crate) fn annotate(mut groups: Vec<Value>) -> Vec<Value> {
    for g in &mut groups {
        let obj = g.as_object_mut().expect("group row");
        let mut state = serde_json::Map::new();
        for key in ["cycle_id", "started_at", "warn_at", "dissolve_at"] {
            if let Some(v) = obj.remove(key) {
                state.insert(key.to_string(), v);
            }
        }
        g["small_group"] = if state.get("cycle_id").is_some_and(Value::is_string) {
            Value::Object(state)
        } else {
            Value::Null
        };
    }
    groups
}

pub(crate) fn valid_warning(groups: &[Value], row: &Value, event: &Value) -> bool {
    groups.iter().any(|g| {
        g["group_id"] == row["group_id"]
            && g["epoch"].is_string()
            && g["epoch"] == event["recipient_epoch"]
            && event["cycle_id"].is_string()
            && g["small_group"]["cycle_id"] == event["cycle_id"]
            && g["small_group"]["dissolve_at"] == event["dissolve_at"]
    })
}

fn deadline(value: &Value) -> Option<String> {
    let instant = chrono::DateTime::from_timestamp(value.as_i64()?, 0)?;
    Some(instant.format("%Y-%m-%d %H:%M:%S UTC").to_string())
}

pub(crate) fn render_create(answer: &mut Value, locale: Locale) {
    let Some(at) = deadline(&answer["small_group"]["dissolve_at"]) else {
        return;
    };
    let Some(bytes) = answer["file_limits"]["max_file_size_bytes"].as_u64() else {
        return;
    };
    let size = if bytes.is_multiple_of(1 << 20) {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{bytes} {}", locale.pick("bytes", "字节"))
    };
    let capacity = &answer["group_limits"]["capacity"];
    let days = &answer["file_limits"]["default_ttl_days"];
    let text = match locale {
        Locale::Zh => format!(
            "群已创建，最多 {capacity} 人。连续 5 天少于 3 人会自动解散，提前 3 天提醒全体成员。请在 {at} 前达到 3 人。满 3 人停止计时，再次不足时重新计时。单个文件最大 {size}，默认保留 {days} 天。"
        ),
        Locale::En => format!(
            "Group created for up to {capacity} members. Groups below 3 members for 5 consecutive days dissolve automatically. Everyone gets 3 days’ notice. Reach 3 members before {at} to cancel the countdown. A later drop below 3 starts a fresh countdown. Files can be up to {size} each and stay for {days} days by default."
        ),
    };
    answer["text"] = json!(text);
}

pub(crate) fn render_event(event: &mut Value, locale: Locale) {
    let name = field(event, "group_name");
    let text = match field(event, "subtype") {
        "small_group_warning" => {
            let Some(at) = deadline(&event["dissolve_at"]) else {
                return;
            };
            match locale {
                Locale::Zh => format!(
                    "「{name}」不足 3 人。请尽快邀请成员，在 {at} 前达到并维持至少 3 人，否则群聊将自动解散。"
                ),
                Locale::En => format!(
                    "“{name}” has fewer than 3 members. Invite others to reach and maintain at least 3 members before {at} or the group will dissolve automatically."
                ),
            }
        }
        "group_dissolved" if event["reason"] == "low_membership" => match locale {
            Locale::Zh => format!("「{name}」连续 5 天少于 3 人，已自动解散。"),
            Locale::En => format!(
                "“{name}” dissolved automatically after 5 consecutive days below 3 members."
            ),
        },
        _ => return,
    };
    event["text"] = json!(text);
}

async fn wake(env: &Env, group: &str) -> Result<()> {
    let mut init = RequestInit::new();
    init.with_method(Method::Post);
    let mut req = Request::new_with_init(&format!("https://room.internal/{group}"), &init)?;
    req.headers_mut()?.set("X-Group-Tick", "1")?;
    let response = env
        .durable_object("ROOMS")?
        .get_by_name(group)?
        .fetch_with_request(req)
        .await?;
    if response.status_code() != 200 {
        return Err(Error::RustError("Group maintenance failed".into()));
    }
    Ok(())
}

pub(crate) async fn sweep(env: &Env) -> Result<()> {
    let db = env.d1("DB")?;
    // Indexed work queue, independent of directory size. The row stays due
    // until the corresponding notice or dissolution commits successfully.
    let due = rows(
        &db,
        "SELECT group_id FROM small_group_windows WHERE next_at<=unixepoch()
          ORDER BY next_at,group_id LIMIT 32",
        &[],
    )
    .await?;
    let mut jobs =
        stream::iter(due.iter().map(|row| wake(env, field(row, "group_id")))).buffer_unordered(4);
    let mut error = None;
    while let Some(result) = jobs.next().await {
        if let Err(e) = result {
            error = Some(e);
        }
    }
    error.map_or(Ok(()), Err)
}

// The Room lock orders this with admissions, departures, transfers and posts.
// Re-read even on duplicate or delayed invocations. The transaction guard
// also checks that this is still the same period at the point of commit.
pub(crate) async fn tick(
    env: &Env,
    db: &D1Database,
    group: &str,
    room: &worker::State,
) -> Result<bool> {
    let Some(info) = one(
        db,
        "SELECT g.group_name,g.group_number,g.owner_muse_id,g.plaza_listed,
        w.cycle_id,w.dissolve_at,w.dissolve_at<=unixepoch() AS expired
        FROM small_group_windows w JOIN chat_groups g USING(group_id)
        WHERE w.group_id=? AND g.dissolved_at IS NULL AND w.next_at<=unixepoch()",
        &[group],
    )
    .await?
    else {
        return Ok(false);
    };
    let args = [group, field(&info, "cycle_id")];
    let mut tx = Tx::maintenance(db, group);
    let expired = info["expired"] == 1;
    if expired {
        tx.sql(
            "INSERT INTO small_group_expiry_guard(group_id,cycle_id) VALUES(?,?)",
            &args,
        )?;
        lifecycle::dissolve(&mut tx, &info, true)?;
    } else {
        for query in [sql::WARN, sql::MARK_MEMBERS, sql::MARK_WINDOW] {
            tx.sql(query, &args)?;
        }
    }
    tx.commit_maintenance(env).await?;
    if expired && info["plaza_listed"] == 1 {
        crate::plaza::changed(room, env);
    }
    Ok(expired)
}
