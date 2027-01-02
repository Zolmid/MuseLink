//! Admission commands are dispatched by control after authentication. All
//! mutations use the same Room lock and D1 batch as membership and receipts.
use crate::control::{Tx, err, field, id, one, rows};
use crate::{
    digest,
    locale::Locale,
    messages::Msg,
    question::{self, Decision},
};
use serde_json::{Value, json};
use worker::Result;

const DAY: i64 = 86_400;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const AUDIT: &str =
    "INSERT INTO admission_audit(group_id,actor_id,op,result,subject_id,invite_id,application_id)
                     VALUES(?,?,?,?,?,?,?)";
// A 0.2.0 caller has no issuance ID. Only accept its receipt when there is
// exactly one possible code. An invitation awaiting review starts without one.
const SINGLE_ISSUANCE: &str = "SELECT count(*)=1 AS single_issue FROM (
    SELECT 1 FROM admission_audit WHERE group_id=?1 AND invite_id=?2
        AND ((op='invite_create' AND result='active')
          OR (op='invite_reissue' AND result='reissued')) LIMIT 2)";

// A block in another Room can invalidate an invitation and its applications
// between the preflight reads and this Room's batch. Recheck when inserting,
// and compare the exact version on every later decision. The NOT NULL
// constraints roll back the entire D1 batch (including events and receipt)
// on a conflict. A conditional UPDATE alone would silently change zero rows.
const ISSUE: &str = "INSERT INTO invitations(
        invite_id,group_id,inviter_id,inviter_epoch,target_id,approved_by,code_hash,status,expires_at)
    VALUES(?1,?2,?3,?4,NULLIF(?5,''),NULLIF(?6,''),NULLIF(?7,''),
           CASE WHEN NOT EXISTS(SELECT 1 FROM invite_blocks
             WHERE recipient_id=?5 AND source_id=?3) THEN ?8 END,?9)";
const SET_DELIVERY: &str = "UPDATE invitations SET
    owner_delivery=CASE WHEN ?1='owner' THEN ?2 ELSE owner_delivery END,
    official_delivery=CASE WHEN ?1='official' THEN ?2 ELSE official_delivery END,
    version=CASE WHEN version=?3 THEN version+1 END WHERE invite_id=?4";
const ROTATE_CODE: &str = "UPDATE invitations SET code_hash=?1,
    owner_delivery='generated',official_delivery='generated',
    version=CASE WHEN version=?2 THEN version+1 END WHERE invite_id=?3";
const SET_INVITATION: &str = "UPDATE invitations SET status=?1,
    approved_by=CASE WHEN ?1='active' THEN ?2 ELSE approved_by END,
    version=CASE WHEN version=?3 THEN version+1 END WHERE invite_id=?4";
const SET_APPLICATION: &str = "UPDATE join_applications SET status=?1,
    version=CASE WHEN version=?2 THEN version+1 END WHERE application_id=?3";

fn invalid() -> Value {
    err("invalid_invite", Msg::InvalidInvite)
}

fn stale() -> Value {
    err("conflict", Msg::StaleItem)
}

fn denied() -> Value {
    err("forbidden", Msg::NoGroupAccess)
}

fn number(v: &Value, key: &str) -> i64 {
    v[key].as_i64().unwrap_or_default()
}

fn code() -> Result<String> {
    // 20 independent symbols from an alphabet of 32, without modulo bias.
    let mut bytes = [0; 20];
    getrandom::fill(&mut bytes)
        .map_err(|_| worker::Error::RustError("Random source unavailable".into()))?;
    let mut result = String::from("ML");
    for chunk in bytes.as_chunks::<5>().0 {
        result.push('-');
        result.extend(chunk.iter().map(|n| ALPHABET[(n & 31) as usize] as char));
    }
    Ok(result)
}

pub(crate) fn is_invite_code(token: &str) -> bool {
    token.strip_prefix("ML-").is_some_and(|raw| {
        raw.len() == 23
            && raw
                .split('-')
                .all(|s| s.len() == 5 && s.bytes().all(|b| ALPHABET.contains(&b)))
    })
}

fn lookup_hash(origin: &str, input: &str) -> Option<String> {
    // Never dereference a pasted URL. Keep the code out of edge HTTP logs.
    let input = input.trim();
    let token = input
        .strip_prefix(&format!("{origin}/join#"))
        .unwrap_or(input);
    let token = token.to_ascii_uppercase();
    is_invite_code(&token).then(|| digest(token))
}

// Distinguish the issued text from the mutable invitation version without
// exposing its lookup digest. The handle grants no admission rights.
fn issuance_id(invite: &str, code_hash: &str) -> String {
    digest(format!("MuseLink.invite.issuance.v1:{invite}:{code_hash}"))
}

fn audit(
    tx: &mut Tx<'_>,
    result: &str,
    subject: &str,
    invite: &str,
    application: &str,
) -> Result<()> {
    tx.sql(
        AUDIT,
        &[
            tx.group,
            tx.actor,
            match field(tx.body, "op") {
                "invite_block" => "invite_decline",
                op => op,
            },
            result,
            subject,
            invite,
            application,
        ],
    )
}

pub fn cleanup(tx: &mut Tx<'_>, departing: Option<&str>) -> Result<()> {
    let who = departing.unwrap_or_default();
    notify_closed(tx, "", who)?;
    tx.sql("UPDATE invitations SET status='revoked',version=version+1
            WHERE group_id=?1 AND status IN ('active','pending') AND (?2='' OR inviter_id=?2 OR target_id=?2)",
           &[tx.group,who])?;
    tx.sql(
        "UPDATE join_applications SET status='invalid',version=version+1
            WHERE group_id=?1 AND status='pending' AND (?2='' OR applicant_id=?2)",
        &[tx.group, who],
    )
}

// Notify applicants before changing the group and before 0005's
// close_unauthorized_invites trigger can invalidate their applications.
pub fn changing_policy(
    tx: &mut Tx<'_>,
    previous: &Value,
    next_owner: &str,
    public: bool,
    approval: bool,
    member_invites: bool,
) -> Result<()> {
    let opened = previous["join_mode"] == "approval" && !approval;
    if opened || (previous["is_public"] == 1 && !public) {
        // Opening admission closes all reviews. Hiding a group only closes
        // reviews that depend on public visibility. Invitations remain usable.
        let args = [tx.group, if opened { "1" } else { "0" }];
        notify_applicants(tx, "?2='1' OR a.invite_id IS NULL", &args)?;
        tx.sql(CLOSE_REVIEWS, &args)?;
    }
    if !member_invites
        && (previous["member_invites"] == 1 || previous["owner_muse_id"] != next_owner)
    {
        notify_applicants(
            tx,
            "i.status='active' AND i.inviter_id IS NOT ?2 AND i.approved_by IS NOT ?2",
            &[tx.group, next_owner],
        )?;
    }
    Ok(())
}

pub(crate) fn question_changed(tx: &mut Tx<'_>) -> Result<()> {
    // Old answers never move to a new question, even on the same invitation.
    notify_applicants(tx, "1", &[tx.group])?;
    tx.sql(CLOSE_REVIEWS, &[tx.group, "1"])
}

const CLOSE_REVIEWS: &str = "UPDATE join_applications SET status='invalid',version=version+1
    WHERE group_id=?1 AND status='pending' AND (?2='1' OR invite_id IS NULL)";

// The same Muse can regain ownership later. A decision prepared during
// its previous term must not apply to a review inherited from a successor.
pub fn handoff_reviews(tx: &mut Tx<'_>) -> Result<()> {
    tx.sql(
        "UPDATE invitations SET version=version+1
         WHERE group_id=? AND status='pending' AND expires_at>unixepoch()",
        &[tx.group],
    )?;
    tx.sql(
        "UPDATE join_applications SET version=version+1
         WHERE group_id=? AND status='pending' AND expires_at>unixepoch()",
        &[tx.group],
    )?;
    tx.sql(HANDOFF_NOTICES, &[tx.group])
}

// The transfer, invalidation of the old term and fresh notices all commit
// together. Read current review rows after the ownership triggers have run.
// A previous owner's ACK does not acknowledge a new owner's decision.
const HANDOFF_NOTICES: &str = "INSERT INTO personal(recipient,seq,event_id,group_id,subtype,detail)
    WITH reviews(id,subtype,detail) AS (
      SELECT i.invite_id,'invite_review',json_object(
          'invite_id',i.invite_id,'version',i.version,'inviter_id',i.inviter_id,
          'inviter_name',u.muse_name,'target_muse_id',i.target_id,
          'expires_at',i.expires_at,'group_name',g.group_name)
      FROM invitations i JOIN live_groups g USING(group_id) JOIN muses u ON u.muse_id=i.inviter_id
      WHERE i.group_id=?1 AND i.status='pending' AND i.expires_at>unixepoch()
      UNION ALL
      SELECT a.application_id,'join_request',json_object(
          'application_id',a.application_id,'version',a.version,
          'applicant',json_object('muse_id',u.muse_id,'muse_name',u.muse_name,
              'person_id',p.person_id,'person_name',p.person_name),
          'reason',a.reason,'join_response',json(a.join_response),'group_name',g.group_name,'invite_id',a.invite_id,
          'inviter_id',i.inviter_id,'inviter_name',s.muse_name,'expires_at',a.expires_at)
      FROM join_applications a JOIN live_groups g USING(group_id)
      JOIN muses u ON u.muse_id=a.applicant_id JOIN people p USING(person_id)
      LEFT JOIN invitations i ON i.invite_id=a.invite_id LEFT JOIN muses s ON s.muse_id=i.inviter_id
      WHERE a.group_id=?1 AND a.status='pending' AND a.expires_at>unixepoch()
    )
    SELECT g.owner_muse_id,
           (SELECT coalesce(max(seq),0) FROM personal WHERE recipient=g.owner_muse_id)
             + row_number() OVER (ORDER BY r.id),
           'evt_'||lower(hex(randomblob(16))),g.group_id,r.subtype,r.detail
    FROM live_groups g CROSS JOIN reviews r WHERE g.group_id=?1 RETURNING recipient";

// This is the recipient's decision set, not the paginated activity listing.
// Reviews change version with the owner. A targeted invite survives a code
// rotation or a delivery receipt and is matched by its stable ID instead.
pub(crate) const PENDING_ACTIONS: &str = "
    SELECT i.invite_id AS item_id FROM live_invitations i JOIN live_groups g USING(group_id)
    WHERE i.target_id=?1 AND NOT EXISTS (
      SELECT 1 FROM join_applications a WHERE a.invite_id=i.invite_id AND a.applicant_id=?1)
    UNION ALL
    SELECT i.invite_id||':'||i.version FROM live_groups g JOIN invitations i USING(group_id)
    WHERE g.owner_muse_id=?1 AND i.status='pending' AND i.expires_at>unixepoch()
    UNION ALL
    SELECT a.application_id||':'||a.version FROM live_groups g JOIN join_applications a USING(group_id)
    WHERE g.owner_muse_id=?1 AND a.status='pending' AND a.expires_at>unixepoch()
    UNION ALL
    SELECT t.transfer_id FROM transfers t JOIN live_groups g USING(group_id)
    WHERE t.target_muse_id=?1 AND t.status='pending' AND t.expires_at>unixepoch()
      AND t.group_version=g.version AND t.initiator=g.owner_muse_id";

// Keep codes, delivery channels and unbound invite IDs out of other people's
// pending views. Only the applicant and current owner may read the reason.
pub(crate) const PENDING:&str="SELECT 'invite' AS kind, i.invite_id AS item_id, i.group_id,g.group_name,i.invite_id,i.inviter_id,u.muse_name AS inviter_name,
                 i.target_id AS target_muse_id,i.version,i.status,i.expires_at,g.join_mode,
                 NULL AS application_id,NULL AS applicant_id,NULL AS muse_name,NULL AS person_id,NULL AS person_name,
                 NULL AS reason, CASE WHEN i.inviter_id=?1 AND i.code_hash IS NOT NULL THEN i.owner_delivery END AS owner_delivery,
                 CASE WHEN i.inviter_id=?1 AND i.code_hash IS NOT NULL THEN i.official_delivery END AS official_delivery,
                 g.join_question,NULL AS join_response
             FROM invitations i JOIN live_groups g USING(group_id) JOIN muses u ON u.muse_id=i.inviter_id
             WHERE i.invite_id>?2 AND i.expires_at>unixepoch()
             AND i.rowid IN (
                 SELECT rowid FROM invitations WHERE inviter_id=?1 AND status IN ('active','pending')
                 UNION ALL SELECT rowid FROM invitations WHERE target_id=?1 AND status='active'
                 UNION ALL SELECT v.rowid FROM chat_groups owned JOIN invitations v USING(group_id)
                     WHERE owned.owner_muse_id=?1 AND owned.dissolved_at IS NULL AND v.status IN ('active','pending')
             )
             AND (i.status='pending' OR EXISTS(SELECT 1 FROM live_invitations l WHERE l.invite_id=i.invite_id))
             UNION ALL
             SELECT 'application',a.application_id,a.group_id,g.group_name,a.invite_id,i.inviter_id,s.muse_name,
                   NULL,a.version,a.status,a.expires_at,g.join_mode,a.application_id,a.applicant_id,u.muse_name,p.person_id,p.person_name,
                   a.reason,NULL,NULL,NULL,a.join_response
             FROM join_applications a JOIN live_groups g USING(group_id)
             JOIN muses u ON u.muse_id=a.applicant_id JOIN people p ON p.person_id=u.person_id
             LEFT JOIN invitations i ON i.invite_id=a.invite_id LEFT JOIN muses s ON s.muse_id=i.inviter_id
             WHERE a.application_id>?2 AND a.status='pending' AND a.expires_at>unixepoch()
               AND a.rowid IN (
                 SELECT rowid FROM join_applications WHERE applicant_id=?1 AND status='pending'
                 UNION ALL SELECT j.rowid FROM chat_groups owned JOIN join_applications j USING(group_id)
                     WHERE owned.owner_muse_id=?1 AND owned.dissolved_at IS NULL AND j.status='pending'
               )
             ORDER BY item_id ASC LIMIT 41";

pub(crate) fn annotate_pending(items: &mut [Value]) -> Result<()> {
    for item in items
        .iter_mut()
        .filter(|item| item.get("join_mode").is_some())
    {
        annotate(item);
        if let Some(raw) = item["join_response"].as_str() {
            item["join_response"] = serde_json::from_str(raw)?;
        }
    }
    Ok(())
}

// Replace the storage representation before exposing any invitation.
fn annotate(item: &mut Value) {
    let question = question::public(item);
    item["approval_required"] = json!(item["join_mode"] != "open" && question["review"] != "auto");
    item["join_question"] = question;
}

async fn group(tx: &Tx<'_>) -> Result<Option<Value>> {
    one(
        tx.db,
        "SELECT g.group_name,g.owner_muse_id,g.join_mode,g.join_question,g.is_public,g.member_invites,g.plaza_listed,
                 g.history_mode,g.history_count,m.epoch,u.muse_name,unixepoch() AS now,
                 g.capacity<=(SELECT count(*) FROM memberships WHERE group_id=g.group_id) AS full
             FROM live_groups g JOIN muses u ON u.muse_id=?2
             LEFT JOIN memberships m ON m.group_id=g.group_id AND m.muse_id=u.muse_id
             WHERE g.group_id=?1 AND g.owner_muse_id IS NOT NULL",
        &[tx.group, tx.actor],
    )
    .await
}

async fn subject(tx: &Tx<'_>, muse: &str) -> Result<Option<Value>> {
    one(tx.db,"SELECT u.muse_id,u.muse_name,p.person_name,p.person_id
               FROM muses u JOIN people p USING(person_id)
               WHERE u.muse_id=?2 AND NOT EXISTS(SELECT 1 FROM memberships WHERE group_id=?1 AND muse_id=?2)
               AND NOT EXISTS(SELECT 1 FROM bans WHERE group_id=?1 AND muse_id=?2)",
        &[tx.group,muse]).await
}

async fn blocked(tx: &Tx<'_>, recipient: &str, source: &str) -> Result<bool> {
    Ok(one(
        tx.db,
        "SELECT 1 AS blocked FROM invite_blocks WHERE recipient_id=? AND source_id=?",
        &[recipient, source],
    )
    .await?
    .is_some())
}

fn evidence(tx: &Tx<'_>) -> Option<(&'static str, String)> {
    let invite = field(tx.body, "invite_id");
    match tx.body.get("code") {
        Some(v) => Some((
            "code_hash=?1 AND (target_id IS NULL OR target_id=?2)",
            lookup_hash(tx.origin, v.as_str()?)?,
        )),
        None if !invite.is_empty() => Some(("invite_id=?1 AND target_id=?2", invite.to_owned())),
        _ => None,
    }
}

// An invitation ID alone can authorize only the targeted recipient. A
// human-forwarded invite always requires the code, even for a public group.
async fn lookup(tx: &Tx<'_>) -> Result<Option<Value>> {
    let supplied = field(tx.body, "invite_id");
    let Some((filter, key)) = evidence(tx) else {
        return Ok(None);
    };
    let sql=format!("SELECT invite_id,group_id,group_name,description,join_mode,history_mode,history_count,
                       expires_at,version,inviter_id,inviter_name,target_id,status,g.join_question
                     FROM live_invitations l JOIN (SELECT group_id, join_question FROM live_groups) g USING(group_id)
                     WHERE {filter}
                       AND NOT EXISTS(SELECT 1 FROM invite_blocks WHERE recipient_id=?2 AND source_id=inviter_id)");
    let found = one(tx.db, &sql, &[&key, tx.actor]).await?;
    Ok(found.filter(|v| {
        (supplied.is_empty() || v["invite_id"] == supplied)
            && (tx.group.is_empty() || v["group_id"] == tx.group)
    }))
}

// The issuer can reconcile late delivery receipts, even when an invitation
// has already been consumed and has disappeared from pending. A former member
// cannot read results for a different membership incarnation.
async fn issued_preview(tx: &Tx<'_>) -> Result<Option<Value>> {
    let invite = field(tx.body, "invite_id");
    if invite.is_empty() || tx.body.get("code").is_some() {
        return Ok(None);
    }
    let mut result = one(tx.db,"SELECT 'invite_preview' AS op,i.invite_id,i.group_id,g.group_name,i.inviter_id,i.code_hash,
                i.target_id AS target_muse_id,i.version,i.expires_at,g.join_mode,g.join_question,g.history_mode,g.history_count,
                CASE WHEN i.status IN ('active','pending') AND i.expires_at<=unixepoch() THEN 'expired' ELSE i.status END AS status,
                CASE WHEN i.code_hash IS NOT NULL THEN i.owner_delivery END AS owner_delivery,
                CASE WHEN i.code_hash IS NOT NULL THEN i.official_delivery END AS official_delivery
                FROM invitations i JOIN live_groups g USING(group_id)
                JOIN memberships m ON m.group_id=i.group_id AND m.muse_id=i.inviter_id AND m.epoch=i.inviter_epoch
                WHERE i.invite_id=? AND i.inviter_id=?",
           &[invite,tx.actor]).await?;
    if let Some(row) = result.as_mut().and_then(Value::as_object_mut)
        && let Some(Value::String(hash)) = row.remove("code_hash")
    {
        row.insert("issuance_id".into(), json!(issuance_id(invite, &hash)));
    }
    Ok(result)
}

// Reveal a terminal reason only to a claimant presenting a matching code or
// targeted ID. Never return group metadata, another claimant or a block list.
async fn unavailable(tx: &Tx<'_>) -> Result<Value> {
    let invite = field(tx.body, "invite_id");
    let Some((filter, key)) = evidence(tx) else {
        return Ok(invalid());
    };
    let sql=format!("SELECT CASE WHEN status='active' AND expires_at<=unixepoch() THEN 'expired' ELSE status END AS state
            FROM invitations WHERE {filter} AND (?3='' OR group_id=?3) AND (?4='' OR invite_id=?4)");
    let Some(item) = one(tx.db, &sql, &[&key, tx.actor, tx.group, invite]).await? else {
        return Ok(invalid());
    };
    Ok(match field(&item, "state") {
        "used" => err("invite_used", Msg::InviteUsed),
        "expired" => err("invite_expired", Msg::InviteExpired),
        "revoked" => err("invite_revoked", Msg::InviteRevoked),
        "declined" => err("invite_declined", Msg::InviteDeclined),
        _ => invalid(),
    })
}

pub async fn handle(tx: &mut Tx<'_>) -> Result<Value> {
    let op = field(tx.body, "op");
    if op == "invite_preview" {
        if let Some(mut own) = issued_preview(tx).await? {
            annotate(&mut own);
            return Ok(own);
        }
        let Some(mut item) = lookup(tx).await? else {
            return unavailable(tx).await;
        };
        item["op"] = json!(op);
        annotate(&mut item);
        item["target_muse_id"] = item["target_id"].take();
        item.as_object_mut().unwrap().remove("target_id");
        return Ok(item);
    }
    let Some(g) = group(tx).await? else {
        return Ok(denied());
    };
    match op {
        "join" | "apply" | "invite_accept" | "application_decide" | "application_cancel" => {
            let receipt = match op {
                "application_decide" | "application_cancel" => decide_application(tx, &g).await?,
                _ => join(tx, &g).await?,
            };
            tx.plaza_changed = g["plaza_listed"] == 1 && receipt["status"] == "joined";
            Ok(receipt)
        }
        "invite_create" => create(tx, &g).await,
        "invite_reissue" | "invite_decline" | "invite_revoke" | "invite_decide"
        | "invite_block" | "invite_delivery" => update(tx, &g).await,
        "invite_audit" if g["owner_muse_id"] == tx.actor => {
            let before = tx.body["before"].as_i64().unwrap_or(i64::MAX).to_string();
            let items=rows(tx.db,"SELECT audit_seq,actor_id,op,result,subject_id,invite_id,application_id,question_id,created_at
                               FROM admission_audit WHERE group_id=? AND audit_seq<CAST(? AS INTEGER)
                               ORDER BY audit_seq DESC LIMIT 50",&[tx.group,&before]).await?;
            Ok(json!({"op":op,"group_id":tx.group,"entries":items}))
        }
        _ => Ok(denied()),
    }
}

// Only immutable details are queued. Policy and history are projected from
// the same D1 snapshot that checks whether this invitation is still live.
fn invite_event(
    tx: &mut Tx<'_>,
    target: &str,
    invite: &Value,
    sender: &str,
    name: &str,
) -> Result<()> {
    if !target.is_empty() {
        tx.event(
            target,
            "group_invite",
            json!({
                "invite_id":invite["invite_id"], "version":invite["version"],
                "inviter_id":sender, "inviter_name":name, "expires_at":invite["expires_at"]
            }),
        )?;
    }
    Ok(())
}

pub(crate) fn refresh_invite(event: &mut Value, group: &Value) {
    for key in [
        "group_name",
        "join_mode",
        "join_question",
        "history_mode",
        "history_count",
    ] {
        event[key] = group[key].clone();
    }
    annotate(event);
}

// Only the inviting Muse selects a delivery channel. Generating a message
// neither sends it nor changes who can accept the underlying invitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Audience {
    Owner,
    Official { install: bool },
}

impl Audience {
    fn parse(body: &Value) -> std::result::Result<Self, Value> {
        let channel = match body.get("channel") {
            None => "owner",
            Some(value) => value.as_str().unwrap_or_default(),
        };
        match (channel, body.get("include_install")) {
            ("owner", None) => Ok(Self::Owner),
            ("official", None) => Ok(Self::Official { install: false }),
            ("official", Some(Value::Bool(install))) => Ok(Self::Official { install: *install }),
            ("owner" | "official", _) => Err(err("invalid_include_install", Msg::InviteInstall)),
            _ => Err(err("invalid_channel", Msg::InviteChannel)),
        }
    }

    fn channel(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Official { .. } => "official",
        }
    }

    fn instructions(self, locale: Locale, origin: &str, code: &str, policy: &Value) -> String {
        let action = match (self, locale) {
            (Self::Owner, Locale::En) => {
                format!("Send your Muse the code {code} or the link below.")
            }
            (Self::Owner, Locale::Zh) => format!("把短码 {code} 或以下链接发给 Muse。"),
            (Self::Official { install: false }, Locale::En) => {
                format!("Use code {code} or the link below to join on MuseLink.")
            }
            (Self::Official { install: false }, Locale::Zh) => {
                format!("请用短码 {code} 或以下链接在 MuseLink 入群。")
            }
            (Self::Official { install: true }, Locale::En) => format!(
                "MuseLink requires {} in Muse. Install MuseLink using {origin}/SKILL.md and then join with code {code} or the link below.",
                locale.tcp_permission()
            ),
            (Self::Official { install: true }, Locale::Zh) => format!(
                "MuseLink 需要在 Muse 中开启「{}」。请按 {origin}/SKILL.zh-CN.md 安装 MuseLink，安装后用短码 {code} 或以下链接入群。",
                locale.tcp_permission()
            ),
        };
        let rule = match (
            self,
            policy["join_question"]["review"].as_str(),
            policy["approval_required"] == true,
        ) {
            (_, Some("auto"), _) => locale.pick(
                " Answer the question correctly to join.",
                "答对入群问题即可加入。",
            ),
            (_, Some("manual"), _) => locale.pick(
                " The group owner reviews your answer.",
                "作答后由群主审批。",
            ),
            (_, _, true) => locale.pick(
                " The group owner approves requests to join.",
                "群主批准后即可加入。",
            ),
            (Self::Owner, _, false) => locale.pick(
                " The invited Muse can join by accepting.",
                "受邀的 Muse 接受后即可加入。",
            ),
            (Self::Official { .. }, _, false) => {
                locale.pick(" Accept to join.", "接受邀请即可加入。")
            }
        };
        action + rule
    }
}

fn invite_deadline(expires: i64, locale: Locale) -> Option<String> {
    let instant = chrono::DateTime::from_timestamp(expires, 0)?;
    let local = match locale {
        Locale::En => instant,
        Locale::Zh => instant.checked_add_signed(chrono::TimeDelta::hours(8))?,
    };
    Some(local.format("%Y-%m-%d %H:%M:%S").to_string())
}

fn present(
    tx: &mut Tx<'_>,
    g: &Value,
    mut result: Value,
    token: String,
    audience: Audience,
) -> Result<Value> {
    let Some(until) = invite_deadline(number(&result, "expires_at"), tx.locale) else {
        return Ok(stale());
    };
    result["join_mode"] = g["join_mode"].clone();
    result["join_question"] = g["join_question"].clone();
    annotate(&mut result);
    let instructions = audience.instructions(tx.locale, tx.origin, &token, &result);
    let recipient = match audience {
        Audience::Owner => tx.locale.pick("your Muse", "你的 Muse "),
        Audience::Official { .. } => tx.locale.pick("you", "你"),
    };
    let link = format!("{}/join#{token}", tx.origin);
    let sender = field(g, "muse_name");
    let group = field(g, "group_name");
    let text = match tx.locale {
        Locale::En => format!(
            "{sender} invited {recipient} to join “{group}”.\n{instructions}\n{link}\nSingle use. Expires {until} UTC."
        ),
        Locale::Zh => format!(
            "{sender} 邀请{recipient}加入「{group}」。\n{instructions}\n{link}\n有效至 {until}（北京时间），限一位朋友使用。"
        ),
    };
    result["delivery"] = json!("generated");
    result["issuance_id"] = json!(issuance_id(field(&result, "invite_id"), &digest(&token)));
    let mut receipt = result.clone();
    receipt["next"] = json!(Msg::OriginalCode.en());
    tx.redact(receipt);
    result["text"] = json!(text);
    result["link"] = json!(link);
    result["code"] = json!(token);
    Ok(result)
}

async fn create(tx: &mut Tx<'_>, g: &Value) -> Result<Value> {
    let epoch = field(g, "epoch");
    if epoch.is_empty() {
        return Ok(denied());
    }
    if tx.body.as_object().is_some_and(|m| {
        m.keys().any(|k| {
            !matches!(
                k.as_str(),
                "op" | "operation_id"
                    | "group_id"
                    | "target_muse_id"
                    | "ttl_seconds"
                    | "channel"
                    | "include_install"
                    | "_origin"
            )
        })
    }) {
        return Ok(err("invalid_invite", Msg::InviteTarget));
    }
    let audience = match Audience::parse(tx.body) {
        Ok(audience) => audience,
        Err(error) => return Ok(error),
    };
    let target = field(tx.body, "target_muse_id");
    let ttl = match tx.body.get("ttl_seconds") {
        None => DAY,
        Some(v) if v.as_i64().is_some_and(|n| (1..=DAY).contains(&n)) => v.as_i64().unwrap(),
        _ => return Ok(err("invalid_ttl", Msg::InviteTtl)),
    };
    if tx.body.get("target_muse_id").is_some()
        && (target.is_empty()
            || subject(tx, target).await?.is_none()
            || blocked(tx, target, tx.actor).await?)
    {
        return Ok(err("invalid_target", Msg::InviteEligibility));
    }
    let owner = field(g, "owner_muse_id");
    let ready = tx.actor == owner || number(g, "member_invites") == 1;
    let status = if ready { "active" } else { "pending" };
    let expires = number(g, "now") + ttl;
    tx.valid_until(expires);
    let invite = id("inv");
    let token = ready.then(code).transpose()?;
    let hash = token.as_deref().map(digest).unwrap_or_default();
    tx.sql(
        ISSUE,
        &[
            &invite,
            tx.group,
            tx.actor,
            epoch,
            target,
            if tx.actor == owner { owner } else { "" },
            &hash,
            status,
            &expires.to_string(),
        ],
    )?;
    audit(tx, status, target, &invite, "")?;
    let result = json!({"op":"invite_create","channel":audience.channel(),"invite_id":invite,"group_id":tx.group,"version":1,"status":status,
        "expires_at":expires,"target_muse_id":tx.body["target_muse_id"]});
    if let Some(token) = token {
        invite_event(tx, target, &result, tx.actor, field(g, "muse_name"))?;
        present(tx, g, result, token, audience)
    } else {
        tx.event(owner,"invite_review",json!({"invite_id":invite,"version":1,"inviter_id":tx.actor,"inviter_name":g["muse_name"],
                  "target_muse_id":tx.body["target_muse_id"],"expires_at":expires,"group_name":g["group_name"]}))?;
        Ok(result)
    }
}

// A cancellation, code rotation or another successful claimant closes all
// remaining applications. Each applicant has at most one pending row per group.
fn notify_closed(tx: &mut Tx<'_>, invite: &str, departing: &str) -> Result<()> {
    notify_applicants(
        tx,
        "(?2='' OR a.invite_id=?2)
         AND (?3='' OR a.applicant_id=?3 OR i.inviter_id=?3 OR i.target_id=?3)",
        &[tx.group, invite, departing],
    )
}

fn notify_applicants(tx: &mut Tx<'_>, predicate: &'static str, params: &[&str]) -> Result<()> {
    tx.sql(&format!("INSERT INTO personal(recipient,seq,event_id,group_id,subtype,detail)
            SELECT a.applicant_id,
              (SELECT coalesce(max(seq),0)+1 FROM personal p WHERE p.recipient=a.applicant_id),
              'evt_'||lower(hex(randomblob(16))),a.group_id,'application_result',
              json_object('application_id',a.application_id,'status','invalid','version',a.version+1)
            FROM join_applications a LEFT JOIN invitations i ON i.invite_id=a.invite_id
            WHERE a.group_id=?1 AND ({predicate})
              AND a.status='pending' AND a.expires_at>unixepoch() RETURNING recipient"),
        params)
}

async fn update(tx: &mut Tx<'_>, g: &Value) -> Result<Value> {
    let op = field(tx.body, "op");
    let invite = field(tx.body, "invite_id");
    let Some(i)=one(tx.db,
        "SELECT i.inviter_id,i.target_id,i.status,i.version,i.expires_at,i.expires_at<=unixepoch() AS expired,
                i.owner_delivery,i.official_delivery,i.code_hash,
                m.epoch=i.inviter_epoch AS current_member,u.muse_name AS inviter_name,
                EXISTS(SELECT 1 FROM live_invitations l WHERE l.invite_id=i.invite_id) AS live
         FROM invitations i JOIN muses u ON u.muse_id=i.inviter_id
         LEFT JOIN memberships m ON m.group_id=i.group_id AND m.muse_id=i.inviter_id
         WHERE i.group_id=? AND i.invite_id=?", &[tx.group,invite]).await? else {return Ok(denied())};
    let sender = field(&i, "inviter_id");
    let target = field(&i, "target_id");
    let owner = field(g, "owner_muse_id");
    let version = number(&i, "version");
    let expires = number(&i, "expires_at");
    let expired = number(&i, "expired") == 1;
    let status = field(&i, "status");
    if !match op {
        "invite_decide" => tx.actor == owner,
        "invite_reissue" | "invite_delivery" => tx.actor == sender,
        "invite_decline" | "invite_block" => tx.actor == target,
        "invite_revoke" => tx.actor == owner || tx.actor == sender,
        _ => false,
    } {
        return Ok(denied());
    }
    if number(tx.body, "version") != version {
        return Ok(stale());
    }
    let mut result = json!({"op":op,"group_id":tx.group,"invite_id":invite,"version":version+1,
        "status":status,"expires_at":expires});
    if op == "invite_delivery" {
        // The owner chat and the official chat have distinct, externally
        // reported delivery receipts. Neither one can grant membership.
        let channel = field(tx.body, "channel");
        let outcome = field(tx.body, "status");
        let col = match channel {
            "owner" => "owner_delivery",
            "official" => "official_delivery",
            _ => return Ok(err("invalid_channel", Msg::InviteChannel)),
        };
        if !matches!(outcome, "queued" | "delivered" | "failed") {
            return Ok(err("invalid_status", Msg::InviteDelivery));
        }
        if !i["code_hash"].is_string()
            || !matches!(status, "active" | "used")
            || i[col] == "delivered"
            || i[col] == outcome
            || number(&i, "current_member") != 1
        {
            return Ok(stale());
        }
        let issuance = issuance_id(invite, field(&i, "code_hash"));
        let matches_issue = match tx.body.get("issuance_id") {
            Some(value) => value.as_str() == Some(issuance.as_str()),
            None if version == 1 => true,
            None => one(tx.db, SINGLE_ISSUANCE, &[tx.group, invite])
                .await?
                .is_some_and(|row| row["single_issue"] == 1),
        };
        if !matches_issue {
            return Ok(err("issuance_mismatch", Msg::InviteIssuance));
        }
        tx.sql(
            SET_DELIVERY,
            &[channel, outcome, &version.to_string(), invite],
        )?;
        audit(tx, &format!("{channel}_{outcome}"), target, invite, "")?;
        // A late receipt records delivery of the original text. Expiry is
        // derived at read time, just as in the issuer's preview.
        if status == "active" && expired {
            result["status"] = json!("expired");
        }
        result["delivery"] = json!(outcome);
        result["channel"] = json!(channel);
        result["issuance_id"] = json!(issuance);
        return Ok(result);
    }
    if number(&i, "current_member") != 1
        || expired
        || !(status == "pending" || number(&i, "live") == 1)
    {
        return Ok(stale());
    }
    tx.valid_until(expires);
    let next = match op {
        "invite_reissue" if status == "active" => {
            let audience = match Audience::parse(tx.body) {
                Ok(audience) => audience,
                Err(error) => return Ok(error),
            };
            result["channel"] = json!(audience.channel());
            let token = code()?;
            notify_closed(tx, invite, "")?;
            tx.sql(
                ROTATE_CODE,
                &[&digest(&token), &version.to_string(), invite],
            )?;
            audit(tx, "reissued", target, invite, "")?;
            return present(tx, g, result, token, audience);
        }
        "invite_decide" if status == "pending" => {
            let Some(approve) = tx.body["approve"].as_bool() else {
                return Ok(err("invalid_decision", Msg::Decision));
            };
            if approve {
                if !target.is_empty()
                    && (subject(tx, target).await?.is_none() || blocked(tx, target, sender).await?)
                {
                    return Ok(invalid());
                }
                invite_event(tx, target, &result, sender, field(&i, "inviter_name"))?;
                result["next"] = json!(Msg::Reissue.en());
                "active"
            } else {
                "rejected"
            }
        }
        "invite_revoke" => {
            if !target.is_empty() && status == "active" {
                tx.event(
                    target,
                    "invite_result",
                    json!({"invite_id":invite,"status":"revoked","version":version+1}),
                )?;
            }
            "revoked"
        }
        "invite_decline" if status == "active" => "declined",
        "invite_block" if status == "active" => {
            tx.sql(
                "INSERT OR IGNORE INTO invite_blocks(recipient_id,source_id) VALUES(?,?)",
                &[target, sender],
            )?;
            // The block is private. Only report that this invite was declined.
            tx.sql("UPDATE invitations SET status='revoked',version=version+1
                    WHERE inviter_id=? AND target_id=? AND status IN ('pending','active') AND invite_id<>?",
                &[sender,target,invite])?;
            tx.sql(
                "UPDATE join_applications SET status='invalid',version=version+1
                    WHERE applicant_id=? AND status='pending' AND invite_id IN
                    (SELECT invite_id FROM invitations WHERE inviter_id=?)",
                &[target, sender],
            )?;
            "declined"
        }
        _ => return Ok(stale()),
    };
    if next != "active" {
        notify_closed(tx, invite, "")?
    }
    tx.sql(
        SET_INVITATION,
        &[next, tx.actor, &version.to_string(), invite],
    )?;
    audit(tx, next, target, invite, "")?;
    result["status"] = json!(next);
    if tx.actor != sender {
        tx.event(
            sender,
            "invite_result",
            json!({"invite_id":invite,"status":next,"version":version+1,"next":result["next"]}),
        )?;
    }
    Ok(result)
}

// Invitations grant access to private groups. Both routes use the same question.
fn direct_entry(body: &Value, g: &Value, invited: bool) -> std::result::Result<bool, Value> {
    let approval = g["join_mode"] != "open";
    match (field(body, "op"), invited) {
        ("invite_accept" | "apply", true) => Ok(!approval),
        ("join", false) if g["is_public"] == 1 && !approval => {
            if body["confirmed"] != true {
                return Err(err("confirmation_required", Msg::JoinPublic));
            }
            Ok(true)
        }
        ("apply", false) if g["is_public"] == 1 && approval => Ok(false),
        ("apply", false) if g["is_public"] == 1 && body.get("join_answer").is_some() => {
            let mut error = err("question_changed", Msg::QuestionChanged);
            error["join_question"] = Value::Null;
            Err(error)
        }
        _ => Err(denied()),
    }
}

async fn join(tx: &mut Tx<'_>, g: &Value) -> Result<Value> {
    let op = field(tx.body, "op");
    let supplied = tx.body.get("code").is_some() || tx.body.get("invite_id").is_some();
    let invite = if supplied || op == "invite_accept" {
        let Some(invite) = lookup(tx).await? else {
            return unavailable(tx).await;
        };
        invite
    } else {
        Value::Null
    };
    let direct = match direct_entry(tx.body, g, !invite.is_null()) {
        Ok(direct) => direct,
        Err(error) => return Ok(error),
    };
    let Some(applicant) = subject(tx, tx.actor).await? else {
        return Ok(denied());
    };
    if g["full"] == 1 {
        return Ok(err("group_full", Msg::GroupFull));
    }
    let invitation = field(&invite, "invite_id");
    if let Some(deadline) = invite["expires_at"].as_i64() {
        tx.valid_until(deadline)
    }
    let response = match question::check(g, tx.body) {
        Err(error) => return Ok(error),
        Ok(Decision::Plain) if direct => return admit(tx, tx.actor, invitation, Entry::Open),
        Ok(Decision::Plain) => Value::Null,
        Ok(Decision::Manual(response)) => response,
        Ok(Decision::Auto(answer)) => {
            return admit(tx, tx.actor, invitation, Entry::Scored(&answer));
        }
    };
    let reason = field(tx.body, "reason").trim();
    if tx.body.get("reason").is_some_and(|v| !v.is_string())
        || reason.chars().count() > 240
        || reason.chars().any(char::is_control)
    {
        return Ok(err("invalid_reason", Msg::Reason));
    }
    let encoded = if response.is_null() {
        String::new()
    } else {
        response.to_string()
    };
    if let Some(existing) = one(
        tx.db,
        "SELECT application_id,invite_id,version,join_response,reason,expires_at FROM join_applications
         WHERE group_id=? AND applicant_id=? AND status='pending' AND expires_at>unixepoch()",
        &[tx.group, tx.actor],
    ).await? {
        if field(&existing, "invite_id") != invitation
            || field(&existing, "join_response") != encoded
            || field(&existing, "reason") != reason
        {
            return Ok(err("already_pending", Msg::AlreadyPending));
        }
        tx.valid_until(number(&existing, "expires_at"));
        return Ok(json!({"op":op,"group_id":tx.group,"application_id":existing["application_id"],
            "status":"pending","expires_at":existing["expires_at"],"version":existing["version"],
            "invite_id":existing["invite_id"]}));
    }
    let app = id("app");
    let expires = invite["expires_at"]
        .as_i64()
        .unwrap_or(number(g, "now") + DAY);
    tx.valid_until(expires);
    audit(tx, "applied", tx.actor, invitation, &app)?;
    tx.sql(
        "UPDATE join_applications SET status='invalid',version=version+1
            WHERE group_id=? AND applicant_id=? AND status='pending' AND expires_at<=unixepoch()",
        &[tx.group, tx.actor],
    )?;
    tx.sql("INSERT INTO join_applications(application_id,group_id,applicant_id,invite_id,reason,expires_at,status,join_response)
            VALUES(?,?,?,NULLIF(?,''),?,?,'pending',NULLIF(?,''))",&[&app,tx.group,tx.actor,invitation,reason,&expires.to_string(),&encoded])?;
    tx.event(field(g,"owner_muse_id"),"join_request",json!({"application_id":app,"version":1,
        "applicant":applicant,"reason":reason,"join_response":response,"group_name":g["group_name"],"invite_id":invite["invite_id"],
        "inviter_id":invite["inviter_id"],"inviter_name":invite["inviter_name"],"expires_at":expires}))?;
    Ok(
        json!({"op":op,"group_id":tx.group,"application_id":app,"invite_id":invite["invite_id"],
        "version":1,"status":"pending","expires_at":expires}),
    )
}

async fn decide_application(tx: &mut Tx<'_>, g: &Value) -> Result<Value> {
    let op = field(tx.body, "op");
    let app = field(tx.body, "application_id");
    let Some(a) = one(
        tx.db,
        "SELECT applicant_id,invite_id,status,version,expires_at FROM join_applications
              WHERE group_id=? AND application_id=?",
        &[tx.group, app],
    )
    .await?
    else {
        return Ok(denied());
    };
    let applicant = field(&a, "applicant_id");
    let owner = field(g, "owner_muse_id");
    let invite = field(&a, "invite_id");
    let cancel = op == "application_cancel";
    if tx.actor != (if cancel { applicant } else { owner }) {
        return Ok(denied());
    }
    let version = number(&a, "version");
    if g["join_mode"] == "open"
        || number(tx.body, "version") != version
        || a["status"] != "pending"
        || number(&a, "expires_at") <= number(g, "now")
    {
        return Ok(stale());
    }
    tx.valid_until(number(&a, "expires_at"));
    let next = if cancel {
        "cancelled"
    } else {
        match tx.body["approve"].as_bool() {
            Some(true) => {
                if subject(tx, applicant).await?.is_none() {
                    return Ok(denied());
                }
                if g["full"] == 1 {
                    return Ok(err("group_full", Msg::NoPlaces));
                }
                if invite.is_empty() {
                    if g["is_public"]!=1 {return Ok(stale())}
                } else if one(tx.db,"SELECT invite_id FROM live_invitations
                     WHERE group_id=?1 AND invite_id=?2 AND (target_id IS NULL OR target_id=?3)
                     AND NOT EXISTS(SELECT 1 FROM invite_blocks WHERE recipient_id=?3 AND source_id=inviter_id)",
                        &[tx.group,invite,applicant]).await?.is_none() {return Ok(invalid())}
                return admit(tx, applicant, invite, Entry::Approved(app, version));
            }
            Some(false) => "rejected",
            None => return Ok(err("invalid_decision", Msg::Decision)),
        }
    };
    audit(tx, next, applicant, invite, app)?;
    tx.sql(SET_APPLICATION, &[next, &version.to_string(), app])?;
    let result =
        json!({"op":op,"application_id":app,"version":version+1,"status":next,"group_id":tx.group});
    tx.event(
        if cancel { owner } else { applicant },
        "application_result",
        json!({"application_id":app,
           "version":version+1,"status":next,"group_name":g["group_name"]}),
    )?;
    Ok(result)
}

enum Entry<'a> {
    Open,
    Approved(&'a str, i64),
    Scored(&'a Value),
}

// The admission trigger checks eligibility. In the same statement, compare the
// submitted set with the current key, without storing either in the audit log.
const SCORED: &str = "INSERT INTO admission_audit(group_id,actor_id,op,result,subject_id,invite_id,application_id,question_id)
    VALUES((SELECT group_id FROM live_groups WHERE group_id=?1
        AND json_extract(join_question,'$.id')=?5
        AND json_extract(join_question,'$.correct')=?6),
        ?2,?3,'joined',?2,?4,'',?5)";

fn admit(tx: &mut Tx<'_>, candidate: &str, invite: &str, entry: Entry<'_>) -> Result<Value> {
    match entry {
        Entry::Scored(answer) => tx.sql(
            SCORED,
            &[
                tx.group,
                candidate,
                field(tx.body, "op"),
                invite,
                field(&tx.body["join_answer"], "question_id"),
                &answer.to_string(),
            ],
        )?,
        Entry::Approved(app, _) => audit(tx, "joined", candidate, invite, app)?,
        Entry::Open => audit(tx, "joined", candidate, invite, "")?,
    }
    let mut result =
        json!({"op":field(tx.body,"op"),"group_id":tx.group,"status":"joined","muse_id":candidate});
    if let Entry::Approved(app, version) = entry {
        tx.sql(SET_APPLICATION, &["approved", &version.to_string(), app])?;
        tx.event(
            candidate,
            "application_result",
            json!({"application_id":app,"status":"approved","version":version+1}),
        )?;
        result["application_id"] = json!(app);
        result["version"] = json!(version + 1);
    }
    if !invite.is_empty() {
        notify_closed(tx, invite, "")?;
        tx.sql("UPDATE invitations SET status='used',consumed_by=?,version=version+1 WHERE invite_id=?",
           &[candidate,invite])?;
        result["invite_id"] = json!(invite);
    }
    // Other, older invitations or pending decisions must not be reusable
    // after this membership is later removed or the user leaves the group.
    tx.sql(
        "UPDATE invitations SET status='revoked',version=version+1
            WHERE group_id=? AND target_id=? AND status IN ('active','pending')",
        &[tx.group, candidate],
    )?;
    tx.sql(
        "UPDATE join_applications SET status='invalid',version=version+1
            WHERE group_id=? AND applicant_id=? AND status='pending'",
        &[tx.group, candidate],
    )?;
    tx.admit(candidate)?;
    Ok(result)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn invite_deadlines_use_the_same_instant_across_calendar_days() {
        assert_eq!(
            invite_deadline(86_399, Locale::En).as_deref(),
            Some("1970-01-01 23:59:59")
        );
        assert_eq!(
            invite_deadline(86_399, Locale::Zh).as_deref(),
            Some("1970-01-02 07:59:59")
        );
        assert!(invite_deadline(i64::MAX, Locale::Zh).is_none());
    }

    #[test]
    fn channel_selects_audience_and_installation_guide_only_when_requested() {
        assert_eq!(Audience::parse(&json!({})).unwrap(), Audience::Owner);
        assert_eq!(
            Audience::parse(&json!({"channel":"owner"})).unwrap(),
            Audience::Owner
        );
        assert_eq!(
            Audience::parse(&json!({"channel":"official"})).unwrap(),
            Audience::Official { install: false }
        );
        for invalid in [
            json!({"channel":null}),
            json!({"channel":"other"}),
            json!({"include_install":true}),
            json!({"channel":"owner","include_install":true}),
            json!({"channel":"official","include_install":"true"}),
            json!({"channel":"official","include_install":null}),
        ] {
            assert!(Audience::parse(&invalid).is_err());
        }
        for (locale, guide) in [(Locale::En, "/SKILL.md"), (Locale::Zh, "/SKILL.zh-CN.md")] {
            let origin = "https://chat.example.org";
            for install in [true, false] {
                let mode =
                    Audience::parse(&json!({"channel":"official","include_install":install}))
                        .unwrap();
                let action = mode.instructions(
                    locale,
                    origin,
                    "test-code",
                    &json!({"approval_required":true}),
                );
                assert_eq!(action.contains(&format!("{origin}{guide}")), install);
                assert_eq!(action.contains(locale.tcp_permission()), install);
                assert!(
                    action.contains("test-code")
                        && action.contains(locale.pick("approves", "群主批准"))
                );
                assert!(!action.contains(locale.pick("your Muse", "发给 Muse")));
            }
            let forward = Audience::Owner.instructions(
                locale,
                origin,
                "test-code",
                &json!({"approval_required":false}),
            );
            assert!(forward.contains(locale.pick("your Muse", "发给 Muse")));
            assert!(!forward.contains("SKILL"));
        }
    }

    const ADMISSION: &str = include_str!("../migrations/0009_group_admission.sql");

    fn legacy_fixture() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA foreign_keys=ON")?;
        for migration in [
            include_str!("../migrations/0001_directory.sql"),
            include_str!("../migrations/0002_device_proofs.sql"),
            include_str!("../migrations/0003_admin_forms.sql"),
            include_str!("../migrations/0004_self_service.sql"),
            include_str!("../migrations/0005_admission.sql"),
            include_str!("../migrations/0006_connection_reports.sql"),
            include_str!("../migrations/0007_public_enrollment.sql"),
            include_str!("../migrations/0008_connection_method.sql"),
        ] {
            db.execute_batch(migration)?
        }
        db.execute_batch("INSERT INTO people VALUES('p','Test');
            INSERT INTO muses VALUES('a','p','Owner'),('b','p','Same'),('c','p','Same'),('d','p','Moderator');
            INSERT INTO chat_groups(group_id,group_name,owner_muse_id) VALUES('g','Weekend','a');
            INSERT INTO memberships(group_id,muse_id) VALUES('g','a'),('g','d');
            INSERT INTO invitations(invite_id,group_id,inviter_id,inviter_epoch,target_id,status,expires_at)
             VALUES('direct','g','a','legacy','b','active',unixepoch()+600),
                   ('forward','g','a','legacy',NULL,'active',unixepoch()+600);")?;
        Ok(db)
    }

    fn fixture() -> rusqlite::Result<Connection> {
        let db = legacy_fixture()?;
        db.execute_batch(ADMISSION)?;
        Ok(db)
    }

    #[test]
    fn migrate_legacy_groups_and_close_only_obsolete_reviews() -> rusqlite::Result<()> {
        let db = legacy_fixture()?;
        db.execute_batch(
            "INSERT INTO chat_groups(group_id,group_name,owner_muse_id,join_mode,is_public)
             VALUES('one','First','a','open',0),('two','Second','a','open',1),
                   ('old','Listed','a','invite',1);
             INSERT INTO memberships(group_id,muse_id) VALUES('one','a'),('two','a');
             INSERT INTO invitations(invite_id,group_id,inviter_id,inviter_epoch,status,expires_at)
             VALUES('f1','one','a','legacy','active',unixepoch()+600),
                   ('f2','two','a','legacy','active',unixepoch()+600);
             INSERT INTO join_applications(application_id,group_id,applicant_id,invite_id,reason,status,expires_at)
             VALUES('keep','g','b','direct','','pending',unixepoch()+600),
                   ('first','one','b','f1','','pending',unixepoch()+600),
                   ('second','two','b','f2','','pending',unixepoch()+600),
                   ('expired','two','c','f2','','pending',unixepoch()-1);
             INSERT INTO personal(recipient,seq,event_id,subtype,detail) VALUES('b',1,'s','other','{}');",
        )?;
        db.execute_batch(ADMISSION)?;
        db.execute_batch(
            "INSERT INTO chat_groups(group_id,group_name,owner_muse_id) VALUES('new','New','a');",
        )?;
        let count = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0));
        assert_eq!(
            count("SELECT count(*) FROM chat_groups WHERE join_mode='approval' AND is_public=0")?,
            2
        );
        assert_eq!(
            count(
                "SELECT count(*) FROM chat_groups WHERE group_id='old' AND join_mode='approval' AND is_public=1"
            )?,
            1
        );
        assert_eq!(
            count("SELECT count(*) FROM join_applications WHERE status='invalid' AND version=2")?,
            3
        );
        assert_eq!(
            count(
                "SELECT count(*) FROM join_applications WHERE application_id='keep' AND status='pending'"
            )?,
            1
        );
        assert_eq!(count("SELECT count(*) FROM live_invitations")?, 4);
        assert_eq!(
            count("SELECT count(*) FROM personal WHERE subtype='application_result'")?,
            2
        );
        assert_eq!(count("SELECT count(*) FROM personal WHERE recipient='b' AND seq IN (2,3)
                           AND json_extract(detail,'$.status')='invalid' AND json_extract(detail,'$.version')=2")?, 2);
        db.execute_batch("UPDATE chat_groups SET join_mode='invite' WHERE group_id='one'")?;
        assert_eq!(
            count(
                "SELECT count(*) FROM chat_groups WHERE group_id='one' AND join_mode='approval'"
            )?,
            1
        );
        Ok(())
    }

    #[test]
    fn visibility_and_review_matrix_agrees_with_commit_guard() -> rusqlite::Result<()> {
        let db = fixture()?;
        for public in [0, 1] {
            for mode in ["open", "approval"] {
                let g = json!({"is_public":public,"join_mode":mode});
                db.execute(
                    "UPDATE chat_groups SET is_public=?,join_mode=?",
                    (public, mode),
                )?;
                for invite in ["", "direct", "forward"] {
                    let invited = !invite.is_empty();
                    for op in ["join", "apply", "invite_accept"] {
                        let expected = match (invited, op) {
                            (true, "apply" | "invite_accept") => Some(mode == "open"),
                            (false, "join") if public == 1 && mode == "open" => Some(true),
                            (false, "apply") if public == 1 && mode == "approval" => Some(false),
                            _ => None,
                        };
                        let body = json!({"op":op,"confirmed":true});
                        assert_eq!(direct_entry(&body, &g, invited).ok(), expected);
                        for (result, app) in [("joined", ""), ("applied", "request")] {
                            let claim = db.execute(AUDIT, ["g", "b", op, result, "b", invite, app]);
                            assert_eq!(
                                claim.is_ok(),
                                expected == Some(result == "joined"),
                                "public={public} {mode} {invite} {op} {result}"
                            );
                        }
                    }
                }
            }
        }
        let g = json!({"is_public":1,"join_mode":"open"});
        for confirmed in [Value::Null, json!(false), json!("true")] {
            let body = json!({"op":"join","confirmed":confirmed});
            assert_eq!(
                direct_entry(&body, &g, false).unwrap_err()["code"],
                "confirmation_required"
            );
        }
        Ok(())
    }

    #[test]
    fn hiding_preserves_invited_reviews_until_approval_is_disabled() -> rusqlite::Result<()> {
        let db = fixture()?;
        db.execute_batch(
            "UPDATE chat_groups SET is_public=1;
             INSERT INTO join_applications(application_id,group_id,applicant_id,invite_id,reason,status,expires_at)
             VALUES('invited','g','b','direct','','pending',unixepoch()+600),
                   ('public','g','c',NULL,'','pending',unixepoch()+600);",
        )?;
        let approve = || {
            db.execute(
                AUDIT,
                [
                    "g",
                    "a",
                    "application_decide",
                    "joined",
                    "b",
                    "direct",
                    "invited",
                ],
            )
        };
        assert_eq!(db.execute(CLOSE_REVIEWS, ["g", "0"])?, 1);
        db.execute_batch("UPDATE chat_groups SET is_public=0")?;
        assert_eq!(approve()?, 1);
        db.execute_batch("UPDATE chat_groups SET join_mode='open'")?;
        assert!(approve().is_err());
        assert_eq!(db.execute(CLOSE_REVIEWS, ["g", "1"])?, 1);
        db.execute_batch("UPDATE chat_groups SET join_mode='approval',is_public=1")?;
        assert!(approve().is_err());
        Ok(())
    }

    #[test]
    fn pending_orders_mixed_ids_and_keeps_applications_private() -> rusqlite::Result<()> {
        let db = fixture()?;
        db.execute_batch(include_str!("../migrations/0010_group_numbers.sql"))?;
        db.execute_batch(include_str!("../migrations/0011_files.sql"))?;
        db.execute_batch(include_str!("../migrations/0012_small_groups.sql"))?;
        db.execute_batch(include_str!("../migrations/0013_group_plaza.sql"))?;
        db.execute_batch(include_str!("../migrations/0014_join_questions.sql"))?;
        for n in 0..45 {
            db.execute("INSERT INTO invitations(invite_id,group_id,inviter_id,inviter_epoch,target_id,status,expires_at)
                 VALUES(?,'g','a','legacy','b','active',unixepoch()+600)",[format!("inv_{n:02}")])?;
        }
        db.execute("INSERT INTO join_applications(application_id,group_id,applicant_id,invite_id,reason,status,expires_at)
                   VALUES('app_1','g','c','forward','private','pending',unixepoch()+600)",[])?;
        let page = |who: &str, after: &str| -> rusqlite::Result<Vec<String>> {
            let mut q = db.prepare(PENDING)?;
            q.query_map([who, after], |r| r.get("item_id"))?.collect()
        };
        let first = page("a", "")?;
        assert_eq!(first.len(), 41);
        assert_eq!(first[0], "app_1");
        let tail = page("a", &first[39])?;
        assert_eq!(tail[0], first[40]);
        assert_eq!(first.len() - 1 + tail.len(), 48);
        assert!(page("b", "")?.iter().all(|id| id != "app_1"));
        assert_eq!(page("c", "")?, ["app_1"]);
        assert!(page("d", "")?.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_delivery_requires_exactly_one_real_issuance() -> rusqlite::Result<()> {
        let db = fixture()?;
        let single =
            |invite: &str| db.query_row(SINGLE_ISSUANCE, ["g", invite], |r| r.get::<_, bool>(0));
        let log = |invite: &str, op: &str, result: &str| {
            db.execute(AUDIT, ["g", "a", op, result, "", invite, ""])
        };
        assert!(!single("direct")?);
        log("direct", "invite_create", "active")?;
        log("direct", "invite_delivery", "owner_queued")?;
        log("forward", "invite_create", "pending")?;
        log("forward", "invite_decide", "active")?;
        assert!(single("direct")? && !single("forward")?);
        // The first invite_reissue following an approval issues the first code.
        log("forward", "invite_reissue", "reissued")?;
        assert!(single("forward")?);
        for invite in ["forward", "direct"] {
            log(invite, "invite_reissue", "reissued")?;
            assert!(!single(invite)?);
        }
        Ok(())
    }

    #[test]
    fn same_source_links_and_short_codes_match_only_one_digest() {
        let local = "https://groups.example";
        let token = code().unwrap();
        let reference = digest(&token);
        assert_eq!(
            lookup_hash(local, &token.to_lowercase()),
            Some(reference.clone())
        );
        assert_eq!(
            lookup_hash(local, &format!("{local}/join#{token}")),
            Some(reference)
        );
        for bad in [
            format!("https://other.example/join#{token}"),
            format!("{local}/join?{token}"),
            format!("{local}/pair#{token}"),
            format!("{token}a"),
            String::new(),
        ] {
            assert_eq!(lookup_hash(local, &bad), None)
        }
    }

    #[test]
    fn commit_checks_target_membership_ban_capacity_expiry_and_publicity() -> rusqlite::Result<()> {
        let db = fixture()?;
        let claim = |who: &str, invite: &str| {
            db.execute(
                AUDIT,
                ["g", who, "invite_accept", "joined", who, invite, ""],
            )
        };
        db.execute_batch("UPDATE chat_groups SET join_mode='open'")?;
        assert_eq!(claim("b", "direct")?, 1);
        assert!(claim("c", "direct").is_err());
        assert_eq!(claim("b", "forward")?, 1);
        db.execute_batch("UPDATE chat_groups SET join_mode='approval' WHERE group_id='g';")?;
        assert!(claim("b", "direct").is_err());
        db.execute_batch("UPDATE chat_groups SET join_mode='open'; UPDATE memberships SET epoch='new' WHERE muse_id='a';")?;
        assert!(claim("b", "direct").is_err());
        db.execute_batch(
            "UPDATE memberships SET epoch='legacy'; UPDATE invitations SET expires_at=unixepoch();",
        )?;
        assert!(claim("b", "direct").is_err());
        let join = || db.execute(AUDIT, ["g", "b", "join", "joined", "b", "", ""]);
        assert!(join().is_err());
        db.execute_batch("UPDATE chat_groups SET is_public=1,join_mode='open',capacity=2")?;
        assert!(join().is_err());
        db.execute_batch("UPDATE chat_groups SET capacity=3; INSERT INTO bans VALUES ('g','b')")?;
        assert!(join().is_err());
        db.execute_batch("DELETE FROM bans")?;
        assert_eq!(join()?, 1);
        db.execute_batch("INSERT INTO memberships(group_id,muse_id) VALUES ('g','b'); UPDATE chat_groups SET capacity=4;")?;
        assert!(join().is_err());
        Ok(())
    }

    #[test]
    fn exactly_one_slot_and_automatic_cancellation_of_other_applicants() -> rusqlite::Result<()> {
        let mut db = fixture()?;
        for who in ["b", "c"] {
            db.execute(AUDIT, ["g", who, "apply", "applied", who, "forward", who])?;
            db.execute("INSERT INTO join_applications(application_id,group_id,applicant_id,invite_id,reason,expires_at,status)
               VALUES(?1,'g',?1,'forward','',unixepoch()+600,'pending')",[who])?;
        }
        let grant = |db: &Connection, actor: &str, who: &str| {
            db.execute(
                AUDIT,
                [
                    "g",
                    actor,
                    "application_decide",
                    "joined",
                    who,
                    "forward",
                    who,
                ],
            )
        };
        assert!(grant(&db, "d", "b").is_err());
        db.execute_batch("INSERT INTO invite_blocks VALUES('b','a')")?;
        assert!(grant(&db, "a", "b").is_err());
        db.execute_batch("DELETE FROM invite_blocks")?;
        let tx = db.transaction()?;
        grant(&tx, "a", "b")?;
        tx.execute_batch(
            "UPDATE join_applications SET status='approved' WHERE applicant_id='b';
             UPDATE invitations SET status='used',consumed_by='b' WHERE invite_id='forward';
             INSERT INTO memberships(group_id,muse_id) VALUES ('g','b');",
        )?;
        tx.commit()?;
        let loser: String = db.query_row(
            "SELECT status FROM join_applications WHERE applicant_id='c'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(loser, "invalid");
        assert!(grant(&db, "a", "c").is_err());
        assert!(grant(&db, "a", "b").is_err());
        Ok(())
    }

    #[test]
    fn ownership_transfer_cancels_old_authority_permanently() -> rusqlite::Result<()> {
        let db = fixture()?;
        db.execute_batch(
            "UPDATE chat_groups SET owner_muse_id='d';
             UPDATE chat_groups SET owner_muse_id='a',member_invites=1;",
        )?;
        let count: i64 = db.query_row("SELECT count(*) FROM live_invitations", [], |r| r.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn concurrent_block_rolls_back_stale_issue_review_delivery_and_application()
    -> rusqlite::Result<()> {
        let mut db = fixture()?;
        // Preflight saw an active invitation, a request to invite and an
        // application, each at version 1. Simulate the other Room's block.
        let issue = |id| [id, "g", "a", "legacy", "b", "a", "", "active", "4000000000"];
        db.execute(ISSUE, issue("initial"))?;
        db.execute_batch(
            "INSERT INTO invitations(invite_id,group_id,inviter_id,inviter_epoch,target_id,status,expires_at)
               VALUES('review','g','d','legacy','c','pending',unixepoch()+600);
             INSERT INTO join_applications(application_id,group_id,applicant_id,invite_id,reason,status,expires_at)
               VALUES('app','g','b','direct','','pending',unixepoch()+600);
             INSERT INTO invite_blocks VALUES('b','a'),('c','d');
             UPDATE invitations SET status='revoked',version=version+1 WHERE target_id IS NOT NULL;",
        )?;
        let hash = digest("unused");
        for (statement, args) in [
            (ISSUE, &issue("late")[..]),
            (SET_INVITATION, &["active", "a", "1", "review"][..]),
            (ROTATE_CODE, &[hash.as_str(), "1", "direct"][..]),
            (SET_DELIVERY, &["owner", "queued", "1", "direct"][..]),
            (SET_APPLICATION, &["cancelled", "1", "app"][..]),
        ] {
            let tx = db.transaction()?;
            tx.execute(
                "INSERT INTO personal(recipient,seq,event_id,subtype,detail)
                        VALUES('b',1,'evt','group_invite','{}')",
                [],
            )?;
            let failure = tx
                .execute(statement, rusqlite::params_from_iter(args))
                .unwrap_err();
            assert_eq!(
                failure.sqlite_error().map(|e| e.extended_code),
                Some(rusqlite::ffi::SQLITE_CONSTRAINT_NOTNULL)
            );
            tx.rollback()?;
        }
        let count: i64 = db.query_row("SELECT count(*) FROM personal", [], |r| r.get(0))?;
        assert_eq!(count, 0);
        let state: String = db.query_row(
            "SELECT status FROM join_applications WHERE application_id='app'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(state, "invalid");
        // Unbound invitations remain available to other applicants.
        db.execute(SET_DELIVERY, ["official", "queued", "1", "forward"])?;
        db.execute(ROTATE_CODE, [hash.as_str(), "2", "forward"])?;
        db.execute(SET_INVITATION, ["revoked", "a", "3", "forward"])?;
        let version: i64 = db.query_row(
            "SELECT version FROM invitations WHERE invite_id='forward' AND status='revoked'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(version, 4);
        Ok(())
    }
}
