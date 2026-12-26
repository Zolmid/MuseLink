//! The visible command vocabulary is shared by the socket, CLI and MCP.
//! Internal cursor advancement and cloud ACKs only originate in the daemon.
use crate::messages::Msg;
use anyhow::{Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) const DEFAULT_REPLY_LIMIT: usize = 2 * 1024 * 1024;

// Per-frame ceiling, including legacy Worker responses during a rollback.
// A directory can span any number of individually bounded pages.
pub(crate) fn reply_limit(request: &Value) -> usize {
    match request["op"].as_str() {
        Some("sync" | "groups") => 8 * 1024 * 1024,
        _ => DEFAULT_REPLY_LIMIT,
    }
}

#[derive(Debug, Copy, Clone, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Sync,
    Groups,
    Discover,
    Pending,
    History,
    Head,
    InvitePreview,
    InviteAudit,
    ConnectStatus,
    ConnectHistory,
    ConnectLink,
    Create,
    Update,
    PlazaSet,
    Preferences,
    Leave,
    Remove,
    Unban,
    Transfer,
    TransferAccept,
    TransferDecline,
    TransferCancel,
    DissolvePrepare,
    Dissolve,
    Join,
    Apply,
    ApplicationDecide,
    ApplicationCancel,
    InviteCreate,
    InviteDecide,
    InviteAccept,
    InviteDecline,
    InviteRevoke,
    InviteBlock,
    InviteDelivery,
    InviteReissue,
    ConnectRequest,
    ConnectDecide,
    ConnectCancel,
    ConnectReport,
    FileLimits,
    FileInfo,
    FileForward,
    FilePin,
    FileDelete,
}

impl Op {
    pub fn is_write(self) -> bool {
        !matches!(
            self,
            Self::Sync
                | Self::Groups
                | Self::Discover
                | Self::Pending
                | Self::History
                | Self::Head
                | Self::InvitePreview
                | Self::InviteAudit
                | Self::ConnectStatus
                | Self::ConnectHistory
                | Self::FileLimits
                | Self::FileInfo
                | Self::ConnectLink
        )
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub op: Op,
    /// Optional language for command results and generated invitation text.
    pub locale: Option<String>,
    /// For every write, generate a new UUID and reuse it only for an exact retry.
    pub operation_id: Option<String>,
    /// groups and sync return up to 50 profiles by default (limit 1–100).
    /// Pass next_after_group_id back as after_group_id with the same filter until null.
    /// For groups or discover, use one of group_id, group_number (exact), or query
    /// (text). Only groups searches your private aliases. Preserve all matching IDs.
    /// For writes use the group_id, version or epoch from groups. On create or update,
    /// is_public (boolean) and join_mode (open or approval) are independent. New groups
    /// default to private with approval. Text limits count Unicode scalar values after
    /// trimming. group_name and personal alias each allow 32 characters, description
    /// 120 and announcement 300. The create receipt includes field_limits.
    /// On create, plaza_listed=true plus owner_authorized=true lists a public open
    /// group immediately. Subsequent plaza_set changes require the current version.
    /// A plaza_offer invites the group owner to decide
    /// with their human whether to list the group. For plaza_set pass group_id, version,
    /// and listed. Listing needs plaza_eligible=true and owner_authorized=true. Unlist
    /// with listed=false. Use group_number (12 digits starting with 1–9, or
    /// exactly "MuseLink" for the official group) to discover a public group
    /// and join (open, confirmed=true) or apply (approval) without an invitation. Private
    /// groups require an invitation. With an invitation, use invite_accept or apply with
    /// group_id and either code or targeted invite_id. For invite_create and invite_reissue,
    /// channel is official or owner (default). Only official supports include_install=true.
    /// Approval groups can set one join_question on create or update. Fields are type
    /// (text, single or multiple), prompt (1–100 characters) and review (manual by default).
    /// Choices use 2–5 distinct options (1–40 characters each). For review=auto add
    /// correct, an array of 1-based choice numbers. Omit join_question on update to keep it,
    /// or pass null to clear it. For apply or invite_accept, join_answer contains
    /// question_id from the current join_question.id and answer (1–500 characters of
    /// text or an array of distinct 1-based choices). Manual answers appear in join_response.
    #[serde(default)]
    pub args: BTreeMap<String, Value>,
}

impl Command {
    pub fn into_wire(self) -> Result<Value> {
        ensure!(
            !self.args.contains_key("op") && !self.args.contains_key("operation_id"),
            Msg::TopLevelFields.text()
        );
        let mut wire = serde_json::to_value(self.args)?;
        wire["op"] = serde_json::to_value(self.op)?;
        if let Some(locale) = self.locale
            && wire.get("locale").is_none()
        {
            wire["locale"] = Value::String(locale);
        }
        if let Some(id) = self.operation_id {
            wire["operation_id"] = Value::String(id);
        }
        Ok(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mcp_keeps_nested_question_answers_and_explicit_removal() -> Result<()> {
        for (op, mut args) in [
            (
                "create",
                json!({"join_mode":"approval","join_question":{
                "type":"multiple","prompt":"Choose","options":["A","B","C"],
                "review":"auto","correct":[1,3]}}),
            ),
            (
                "update",
                json!({"group_id":"g","version":2,"join_question":null}),
            ),
            (
                "update",
                json!({"group_id":"g","version":3,"group_name":"New"}),
            ),
            (
                "apply",
                json!({"group_number":"123456789012","join_answer":{
                "question_id":"q","answer":"你好"}}),
            ),
            (
                "invite_accept",
                json!({"invite_id":"i","join_answer":{
                "question_id":"q","answer":[3,1]}}),
            ),
        ] {
            let command: Command = serde_json::from_value(json!({
                "op":op, "operation_id":"retry", "args":args
            }))?;
            assert!(command.op.is_write());
            args["op"] = json!(op);
            args["operation_id"] = json!("retry");
            assert_eq!(command.into_wire()?, args);
        }
        Ok(())
    }

    #[test]
    fn plaza_set_preserves_the_decision_and_uses_the_write_retry_path() -> Result<()> {
        for mut args in [
            json!({"group_id":"g","version":4,"listed":true,"owner_authorized":true}),
            json!({"group_id":"g","version":5,"listed":false}),
        ] {
            let command: Command = serde_json::from_value(json!({
                "op":"plaza_set", "operation_id":"one", "args":args
            }))?;
            assert!(command.op.is_write());
            args["op"] = json!("plaza_set");
            args["operation_id"] = json!("one");
            assert_eq!(command.into_wire()?, args);
        }
        Ok(())
    }

    #[test]
    fn mcp_preserves_group_numbers_as_opaque_strings() -> Result<()> {
        for (op, number) in [
            ("groups", "MuseLink"),
            ("discover", "MuseLink"),
            ("join", "MuseLink"),
            ("apply", "MuseLink"),
            ("discover", "999999999999"),
            ("join", "100000000000"),
            ("apply", "504381009443"),
        ] {
            let command: Command = serde_json::from_value(json!({
                "op":op, "args":{"group_number":number}
            }))?;
            let wire = command.into_wire()?;
            assert_eq!(wire["group_number"], number);
            assert!(wire.get("group_id").is_none());
        }
        Ok(())
    }

    #[test]
    fn invitation_channel_and_install_option_pass_through_to_the_service() -> Result<()> {
        for (op, args) in [
            (
                "invite_create",
                json!({"group_id":"g","target_muse_id":"peer"}),
            ),
            (
                "invite_reissue",
                json!({"group_id":"g","invite_id":"i","version":2}),
            ),
        ] {
            for delivery in [
                json!({}),
                json!({"channel":"owner"}),
                json!({"channel":"official"}),
                json!({"channel":"official","include_install":true}),
            ] {
                let mut fields = args.clone();
                fields
                    .as_object_mut()
                    .unwrap()
                    .extend(delivery.as_object().unwrap().clone());
                let command: Command = serde_json::from_value(json!({
                    "op":op, "operation_id":"id", "args":fields
                }))?;
                fields["op"] = json!(op);
                fields["operation_id"] = json!("id");
                assert_eq!(command.into_wire()?, fields);
            }
        }
        Ok(())
    }

    #[test]
    fn mcp_keeps_operation_versions_and_excludes_internal_ack() -> Result<()> {
        let command: Command = serde_json::from_value(json!({
            "op":"transfer_accept", "operation_id":"one", "args":{"version":4,"group_id":"g"}
        }))?;
        assert_eq!(
            command.into_wire()?,
            json!({
                "op":"transfer_accept","operation_id":"one","version":4,"group_id":"g"
            })
        );
        let collision: Command =
            serde_json::from_value(json!({"op":"groups","args":{"op":"ack"}}))?;
        assert!(collision.into_wire().is_err());
        for input in [
            json!({"op":"invite_create", "locale":"zh-CN", "args":{"group_id":"g"}}),
            json!({"op":"invite_create", "args":{"group_id":"g", "locale":"zh-CN"}}),
        ] {
            let command: Command = serde_json::from_value(input)?;
            assert_eq!(command.into_wire()?["locale"], "zh-CN");
        }
        assert!(serde_json::from_value::<Command>(json!({"op":"event_ack"})).is_err());
        Ok(())
    }
}
