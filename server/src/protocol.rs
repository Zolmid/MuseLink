use crate::directory::Device;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

pub const MAX_FRAME: usize = 64 * 1024;
// Leave room for the hook's batch wrapper and runtime metadata.
const MAX_ENVELOPE: usize = 60 * 1024;
pub const MAX_SEQ: i64 = (1_i64 << 53) - 1;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    Resume {
        since_seq: i64,
        #[serde(default)]
        epoch: Option<String>,
    },
    Post(Post),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Post {
    pub client_msg_id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    mentions: Vec<String>,
    #[serde(default)]
    attachments: Vec<Attachment>,
    #[serde(default)]
    extra: Map<String, Value>,
}

// A sender may echo previously displayed metadata. Only the reference
// identifies the attachment for retries. The Room supplies the other fields.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Attachment {
    File {
        file_ref: String,
        #[serde(rename = "name", skip_serializing)]
        _name: Option<String>,
        #[serde(rename = "mime", skip_serializing)]
        _mime: Option<String>,
        #[serde(rename = "size", skip_serializing)]
        _size: Option<u64>,
        #[serde(rename = "sha256", skip_serializing)]
        _sha256: Option<String>,
    },
    // Retain the old payload layout for existing message receipts. A legacy
    // reference is display-only and never becomes an R2 permission grant.
    Legacy {
        name: String,
        #[serde(rename = "ref")]
        reference: String,
        mime: String,
        size: u64,
    },
}

// Whitelist the fields that can travel in an envelope. The file record also
// contains private storage keys, uploader identity and membership details.
#[derive(Serialize, Deserialize)]
pub struct FileMetadata {
    pub file_ref: String,
    name: String,
    mime: String,
    size: u64,
    sha256: String,
}

pub fn valid_file_ref(value: &str) -> bool {
    value.strip_prefix("f_").is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn valid_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && !s.chars().any(char::is_control)
}

impl Post {
    pub fn valid(&self) -> bool {
        valid_id(&self.client_msg_id)
            && self.text.len() <= 32 * 1024
            && (!self.text.trim().is_empty() || !self.attachments.is_empty())
            && self.reply_to.as_deref().is_none_or(valid_id)
            && self.mentions.len() <= 64
            && self.mentions.iter().all(|s| valid_id(s))
            && self.attachments.len() <= 16
            && self.attachments.iter().all(|attachment| match attachment {
                Attachment::File { file_ref, .. } => valid_file_ref(file_ref),
                Attachment::Legacy {
                    name,
                    reference,
                    mime,
                    size,
                } => {
                    (1..=512).contains(&name.len())
                        && reference
                            .strip_prefix("file:")
                            .is_some_and(crate::valid_group)
                        && (1..=256).contains(&mime.len())
                        && *size <= MAX_SEQ as u64
                }
            })
    }

    pub fn file_refs(&self) -> impl Iterator<Item = &str> {
        self.attachments
            .iter()
            .filter_map(|attachment| match attachment {
                Attachment::File { file_ref, .. } => Some(file_ref.as_str()),
                Attachment::Legacy { .. } => None,
            })
    }

    pub fn mentions_all(&self) -> bool {
        self.mentions.iter().any(|id| id == "@all")
    }

    pub fn valid_mentions(&self, device: &Device, members: &HashSet<String>) -> bool {
        if self.mentions_all() {
            self.mentions.len() == 1 && device.owns_group()
        } else {
            let mut unique = HashSet::new();
            self.mentions
                .iter()
                .all(|id| members.contains(id) && unique.insert(id))
        }
    }

    pub fn envelope(
        &self,
        device: &Device,
        group: &str,
        seq: i64,
        msg_id: Uuid,
        ts: &str,
        files: &HashMap<String, FileMetadata>,
    ) -> Option<String> {
        let attachments = self
            .attachments
            .iter()
            .map(|attachment| match attachment {
                Attachment::File { file_ref, .. } => Some(json!(files.get(file_ref)?)),
                Attachment::Legacy { .. } => Some(json!(attachment)),
            })
            .collect::<Option<Vec<_>>>()?;
        let serialized = json!({
            "msg_id":msg_id.to_string(), "group_id":group, "seq":seq, "ts":ts,
            "group_name":device.group_name, "sender":device.sender, "origin":device.origin, "kind":"text",
            "text":self.text, "reply_to":self.reply_to, "mentions":self.mentions,
            "attachments":attachments, "extra":self.extra,
        })
        .to_string();
        (serialized.len() <= MAX_ENVELOPE).then_some(serialized)
    }
}

// Recipient-specific presentation is never persisted in the shared log.
// Only one level of quote is rendered. A target may be present in storage
// without being visible to this membership generation.
pub fn view(
    mut message: Value,
    target: Option<&Value>,
    device: &Device,
    legacy_name: &str,
    history: bool,
) -> Value {
    if message.get("group_name").is_none() {
        message["group_name"] = json!(legacy_name);
        message["group_name_source"] = json!("legacy_snapshot");
    }
    let me = device.sender.muse_id.as_str();
    let mentioned = message["mentions"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == me || id == "@all"));
    let visible = target.filter(|quoted| {
        quoted["group_id"] == message["group_id"]
            && quoted["msg_id"] == message["reply_to"]
            && quoted["seq"].as_i64().is_some_and(|seq| {
                device.can_read(seq) && message["seq"].as_i64().is_some_and(|now| seq < now)
            })
    });
    let replied = visible.is_some_and(|quoted| quoted["sender"]["muse_id"] == me);
    message["quote"] = match (message["reply_to"].as_str(), visible) {
        (None, _) => Value::Null,
        (Some(_), None) => json!({"visible":false}),
        (Some(_), Some(quoted)) => {
            let text: String = quoted["text"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(120)
                .collect();
            json!({"visible":true,"text":text,
                "sender":{"muse_id":quoted["sender"]["muse_id"],"muse_name":quoted["sender"]["muse_name"]}})
        }
    };
    message["alias"] = json!(device.alias);
    message["epoch"] = json!(device.epoch);
    message["delivery"] = json!(if history { "history" } else { "realtime" });
    message["mentioned"] = json!(mentioned);
    message["replied_to_me"] = json!(replied);
    message["notify"] = json!(
        !history
            && match device.notify.as_str() {
                "all" => true,
                "mentions" => mentioned || replied,
                _ => false,
            }
    );
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Device {
        serde_json::from_value(json!({
            "person_id":"p", "person_name":"用户", "muse_id":"m", "muse_name":"名称",
            "origin":"muse", "token_hash":"never-send-this", "group_name":"官方群名",
            "owner_muse_id":"m", "epoch":"new-member", "live_after":5, "history_after":3,
            "alias":"仅自己可见", "notify":"mentions"
        }))
        .unwrap()
    }

    #[test]
    fn sender_and_origin_are_not_client_input() {
        for (key, value) in [
            ("sender", json!({})),
            ("origin", json!("person")),
            ("kind", json!("join")),
            ("seq", json!(5)),
        ] {
            let mut frame = json!({"type":"post","client_msg_id":"a","text":"ok"});
            frame[key] = value;
            assert!(serde_json::from_value::<Frame>(frame).is_err());
        }
    }

    #[test]
    fn preserves_envelope_without_exposing_device_credentials() {
        let device = fixture();
        let Frame::Post(post) = serde_json::from_value(json!({
            "type":"post","client_msg_id":"id","text":"  一\n二  ","mentions":["p"],
            "attachments":[{"name":"x","ref":"file:42","mime":"text/plain","size":12}],
            "extra":{"future":{"emoji":"😀"}}
        }))
        .unwrap() else {
            panic!()
        };
        assert!(post.valid());
        let encoded = post
            .envelope(
                &device,
                "g",
                2,
                Uuid::nil(),
                "2026-01-01T00:00:00Z",
                &HashMap::new(),
            )
            .unwrap();
        let msg: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(msg["text"], "  一\n二  ");
        assert_eq!(msg["extra"]["future"]["emoji"], "😀");
        assert_eq!(msg["attachments"][0]["ref"], "file:42");
        assert_eq!(msg["sender"]["muse_id"], "m");
        assert_eq!(msg["origin"], "muse");
        assert_eq!(msg["group_name"], "官方群名");
        assert!(msg.get("epoch").is_none() && msg.get("alias").is_none());
        assert!(!msg.to_string().contains("仅自己可见"));
        assert!(!msg.to_string().contains("never-send-this"));
    }

    #[test]
    fn file_posts_keep_message_order_and_only_emit_server_metadata() {
        let a = "f_0123456789abcdef0123456789abcdef";
        let b = "f_abcdef0123456789abcdef0123456789";
        let decode = |first: Value| {
            let Frame::Post(post) = serde_json::from_value(json!({
                "type":"post","client_msg_id":"op","attachments":[first,{"file_ref":b},{"file_ref":a}]
            })).unwrap() else {
                panic!()
            };
            post
        };
        let post = decode(
            json!({"file_ref":a,"name":"forged","mime":"unknown","size":1,"sha256":"forged"}),
        );
        let retry = decode(json!({"file_ref":a}));
        assert!(post.valid());
        assert_eq!(post.file_refs().collect::<Vec<_>>(), [a, b, a]);
        assert_eq!(
            serde_json::to_vec(&post).unwrap(),
            serde_json::to_vec(&retry).unwrap()
        );
        let device = fixture();
        let encode = |files: &HashMap<String, FileMetadata>| {
            post.envelope(&device, "g", 6, Uuid::nil(), "ts", files)
        };
        let mut files = HashMap::new();
        assert!(encode(&files).is_none());
        for reference in [b, a] {
            let metadata = serde_json::from_value(json!({
                "file_ref":reference,"name":"photo.png","mime":"image/png",
                "size":15000000000_u64,"sha256":"a".repeat(64),
                "uploader_muse_id":"private","uploader_epoch":"private","object_key":"private"
            }))
            .unwrap();
            files.insert(reference.to_owned(), metadata);
        }
        let encoded = encode(&files).unwrap();
        let message: Value = serde_json::from_str(&encoded).unwrap();
        assert!(!encoded.contains("forged") && !encoded.contains("private"));
        assert_eq!(
            message["attachments"][0],
            json!({"file_ref":a,"name":"photo.png",
            "mime":"image/png","size":15000000000_u64,"sha256":"a".repeat(64)})
        );
        assert_eq!(message["attachments"][1]["file_ref"], b);
        assert_eq!(message["attachments"][2], message["attachments"][0]);
    }

    #[test]
    fn file_posts_reject_links_inline_bytes_and_mixed_reference_types() {
        let reference = "f_0123456789abcdef0123456789abcdef";
        for attachment in [
            json!({"file_ref":"https://files.invalid/download"}),
            json!({"file_ref":"data:text/plain;base64,SGVsbG8="}),
            json!({"file_ref":"f_01234567"}),
            json!({"file_ref":reference,"data":"SGVsbG8="}),
            json!({"file_ref":reference,"url":"https://files.invalid/download"}),
            json!({"file_ref":reference,"ref":"file:42","name":"x","mime":"text/plain","size":1}),
            json!({"ref":"https://files.invalid/download","name":"x","mime":"text/plain","size":1}),
            json!({"ref":"file:../x","name":"x","mime":"text/plain","size":1}),
        ] {
            let frame = serde_json::from_value::<Frame>(json!({
                "type":"post","client_msg_id":"op","text":"file","attachments":[attachment]
            }));
            assert!(!matches!(frame,Ok(Frame::Post(p)) if p.valid()));
        }
    }

    #[test]
    fn old_receipt_payloads_keep_the_same_bytes_and_create_no_file_grants() {
        let raw = r#"{"client_msg_id":"old","text":"hi","reply_to":null,"mentions":[],"attachments":[],"extra":{}}"#;
        for body in [
            raw.to_owned(),
            raw.replace(
                r#""attachments":[]"#,
                r#""attachments":[{"name":"a","ref":"file:42","mime":"text/plain","size":1}]"#,
            ),
        ] {
            let post: Post = serde_json::from_str(&body).unwrap();
            assert!(post.valid());
            assert_eq!(post.file_refs().count(), 0);
            assert_eq!(serde_json::to_string(&post).unwrap(), body);
        }
    }

    #[test]
    fn mentions_are_member_ids_and_group_wide_alert_follows_current_owner() {
        let mut viewer = fixture();
        let ids = HashSet::from(["m".to_owned(), "other".to_owned()]);
        let valid = |viewer: &Device, mentions: Value| {
            serde_json::from_value::<Post>(json!({
                "client_msg_id":"op","text":"@名称","mentions":mentions
            }))
            .unwrap()
            .valid_mentions(viewer, &ids)
        };
        assert!(valid(&viewer, json!(["m", "other"])));
        assert!(valid(&viewer, json!([])));
        for bad in [
            json!(["名称"]),
            json!(["p"]),
            json!(["absent"]),
            json!(["other", "other"]),
            json!(["@all", "other"]),
        ] {
            assert!(!valid(&viewer, bad));
        }
        assert!(valid(&viewer, json!(["@all"])));
        viewer.owner_muse_id = Some("other".into());
        assert!(!valid(&viewer, json!(["@all"])));
        viewer.owner_muse_id = None;
        assert!(!valid(&viewer, json!(["@all"])));
    }

    #[test]
    fn quote_visibility_uses_each_members_current_grant_and_never_nests() {
        let mut viewer = fixture();
        let original = json!({"group_id":"g","seq":4,"msg_id":"old","sender":{
            "muse_id":"m","muse_name":"sender","person_name":"hidden-person"
        },"text":"prior message","quote":{"text":"earlier"},"attachments":[{"ref":"private-file"}]});
        let reply = json!({"seq":6,"group_id":"g","group_name":"发送时","reply_to":"old",
                           "text":"text @名称","mentions":[]});
        let live = view(reply.clone(), Some(&original), &viewer, "", false);
        assert_eq!(live["group_name"], "发送时");
        assert_eq!(live["alias"], "仅自己可见");
        assert_eq!(live["quote"]["text"], "prior message");
        assert_eq!(live["replied_to_me"], true);
        assert_eq!(live["mentioned"], false);
        assert_eq!(live["notify"], true);
        for secret in ["hidden-person", "earlier", "private-file"] {
            assert!(!live.to_string().contains(secret));
        }
        let historical = view(reply.clone(), Some(&original), &viewer, "", true);
        assert_eq!(historical["delivery"], "history");
        assert_eq!(historical["notify"], false);

        for (field, wrong) in [
            ("seq", json!(6)),
            ("seq", json!(3)),
            ("msg_id", json!("other")),
            ("group_id", json!("elsewhere")),
        ] {
            let mut target = original.clone();
            target[field] = wrong;
            let blocked = view(reply.clone(), Some(&target), &viewer, "", false);
            assert_eq!(blocked["quote"], json!({"visible":false}));
            assert_eq!(blocked["replied_to_me"], false);
            assert_eq!(blocked["notify"], false);
        }
        viewer.history_after = 4;
        let restricted = view(reply, Some(&original), &viewer, "", false);
        assert_eq!(restricted["quote"], json!({"visible":false}));
        assert!(!restricted.to_string().contains("sender"));
        assert!(!restricted.to_string().contains("prior message"));
    }

    #[test]
    fn mute_changes_notification_only_and_legacy_source_is_marked() {
        let mut viewer = fixture();
        let mut original = json!({"group_id":"g","seq":6,"text":"@名称","mentions":[]});
        let plain = view(original.clone(), None, &viewer, "旧群", false);
        assert_eq!(plain["group_name"], "旧群");
        assert_eq!(plain["group_name_source"], "legacy_snapshot");
        assert_eq!(plain["mentioned"], false);
        assert_eq!(plain["notify"], false);
        original["mentions"] = json!(["m"]);
        let mut alert = view(original.clone(), None, &viewer, "旧群", false);
        assert_eq!(alert["mentioned"], true);
        assert_eq!(alert["notify"], true);
        viewer.notify = "mute".into();
        alert["notify"] = json!(false);
        assert_eq!(alert, view(original, None, &viewer, "旧群", false));
    }

    #[test]
    fn counts_exact_serialized_envelope_bytes_including_metadata_and_escapes() {
        let device = fixture();
        let mut post: Post = serde_json::from_value(json!({
            "client_msg_id":"id", "text":format!("正文{}", "\n".repeat(30000)), "extra":{"padding":""}
        }))
        .unwrap();
        let encode = |p: &Post| {
            p.envelope(
                &device,
                "g",
                9,
                Uuid::nil(),
                "2026-01-01T00:00:00.000Z",
                &HashMap::new(),
            )
        };
        let padding = MAX_ENVELOPE - encode(&post).unwrap().len();
        post.extra
            .insert("padding".into(), json!("x".repeat(padding)));
        assert!(post.valid());
        assert_eq!(encode(&post).unwrap().len(), MAX_ENVELOPE);
        post.extra
            .insert("padding".into(), json!("x".repeat(padding + 1)));
        assert!(post.valid());
        assert!(serde_json::to_vec(&post).unwrap().len() < MAX_FRAME);
        assert!(encode(&post).is_none());
    }
}
