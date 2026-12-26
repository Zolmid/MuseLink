//! The visible command vocabulary is shared by the socket, CLI and MCP.
//! Internal cursor advancement and cloud ACKs only originate in the daemon.
use anyhow::{Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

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
                | Self::ConnectLink
        )
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub op: Op,
    /// For every write, generate a new UUID and reuse it only for an exact retry.
    pub operation_id: Option<String>,
    /// Operation fields, e.g. group_id, version or epoch from groups, target_muse_id,
    /// or a pending item's ID and version. Never supply credentials or a sender here.
    #[serde(default)]
    pub args: BTreeMap<String, Value>,
}

impl Command {
    pub fn into_wire(self) -> Result<Value> {
        ensure!(
            !self.args.contains_key("op") && !self.args.contains_key("operation_id"),
            "op and operation_id must be top-level fields"
        );
        let mut wire = serde_json::to_value(self.args)?;
        wire["op"] = serde_json::to_value(self.op)?;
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
        assert!(serde_json::from_value::<Command>(json!({"op":"event_ack"})).is_err());
        Ok(())
    }
}
