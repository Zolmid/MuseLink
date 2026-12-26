//! A short-lived CLI for hooks and a stdio MCP server for active Muse turns.
//! Both use the exact same socket and durable delivery state as the daemon.
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    command::{Command, reply_limit},
    daemon,
    messages::Msg,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use rmcp::{ServiceExt, handler::server::wrapper::Parameters, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, net::UnixStream, time::timeout};
use tokio_util::codec::{Framed, LinesCodec};

fn socket_path() -> Result<PathBuf> {
    // Earlier updaters set MUSELINK_SOCKET even when the MCP template selects
    // a specific daemon configuration. Honor that configuration first.
    if let Some(config) = env::var_os("MUSELINK_CONFIG") {
        return daemon::read_config(daemon::expand(Path::new(&config))?)?.socket_path();
    }
    if let Some(path) = env::var_os("MUSELINK_SOCKET") {
        return daemon::expand(Path::new(&path));
    }
    let config = daemon::expand(Path::new("~/.config/muselink/config.toml"))?;
    match config.symlink_metadata() {
        Ok(_) => daemon::read_config(config)?.socket_path(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            daemon::expand(Path::new(daemon::DEFAULT_SOCKET))
        }
        Err(e) => Err(e.into()),
    }
}

async fn exchange(request: &Value) -> Result<Value> {
    let stream = UnixStream::connect(socket_path()?)
        .await
        .context(Msg::DaemonConnect.text())?;
    exchange_on(stream, request).await
}

async fn exchange_on(stream: UnixStream, request: &Value) -> Result<Value> {
    let mut frames = Framed::new(
        stream,
        LinesCodec::new_with_max_length(reply_limit(request)),
    );
    frames.send(request.to_string()).await?;
    let mut messages = vec![];
    loop {
        let line = frames
            .next()
            .await
            .context(Msg::IncompleteResponse.text())??;
        let value: Value = serde_json::from_str(&line)?;
        match value["op"].as_str() {
            // The caller needs the full reply to act on a new question or retry hint.
            Some("error") => return Err(anyhow::Error::msg(value)),
            Some("msg") if request["op"] == "pull" => messages.push(value["data"].clone()),
            Some("end") if request["op"] == "pull" => {
                ensure!(
                    value["count"].as_u64() == Some(messages.len() as u64),
                    Msg::IncompleteBatch.text()
                );
                let mut batch = json!({"messages":messages,"count":messages.len()});
                if let Some(receipt) = value.get("receipt") {
                    batch["receipt"] = receipt.clone();
                }
                return Ok(batch);
            }
            Some(_) if request["op"] != "pull" => return Ok(value),
            _ => bail!(Msg::UnexpectedResponse.text()),
        }
    }
}

async fn request(mut req: Value) -> Result<Value> {
    if let Some(fields) = req.as_object_mut() {
        fields
            .entry("locale")
            .or_insert_with(|| json!(crate::language::tag()));
    }
    if req["op"] == "pull" && req.get("with_receipt").is_none() {
        req["with_receipt"] = json!(true);
    }
    crate::language::with_locale(req["locale"].as_str(), async {
        timeout(Duration::from_secs(35), exchange(&req))
            .await
            .context(Msg::DaemonTimeout.text())?
    })
    .await
}

#[derive(Deserialize, JsonSchema)]
struct Group {
    group_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct Pull {
    group_id: Option<String>,
    limit: Option<u32>,
    /// Personal system events only, including when this Muse has no groups.
    personal_only: Option<bool>,
    /// Filter by mute and mention/reply preferences.
    wake_only: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct Ack {
    msg_ids: Vec<String>,
    /// Echo the receipt from this exact pull/wake batch. Required when present.
    receipt: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Post {
    group_id: String,
    #[serde(default)]
    text: String,
    /// Choose a fresh ID for each new message, even for the same reply_to.
    /// Reuse only on retry. Legacy omission derives one ID from reply_to.
    #[serde(skip_serializing_if = "Option::is_none")]
    client_msg_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    #[serde(default)]
    mentions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attachments: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra: Option<Value>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct History {
    group_id: String,
    /// Page backwards with next_before_seq returned by the preceding call.
    #[serde(skip_serializing_if = "Option::is_none")]
    before_seq: Option<u64>,
    /// Look up a single visible message instead of a page.
    #[serde(skip_serializing_if = "Option::is_none")]
    msg_id: Option<String>,
    /// At most 50. Large envelopes can shorten the page further.
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u32>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Upload {
    group_id: String,
    /// Absolute path on this Muse VM. The daemon reads the original in parts.
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime: Option<String>,
    #[serde(default)]
    waiting: bool,
    operation_id: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Download {
    file_ref: String,
    #[serde(default)]
    waiting: bool,
    operation_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct FileStatus {
    task_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct TaskChange {
    task_id: String,
    operation_id: String,
}

#[derive(Clone)]
struct Bridge;

async fn invoke(req: Value) -> Result<String, String> {
    request(req)
        .await
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
}

#[tool_router(server_handler)]
impl Bridge {
    #[tool(
        description = "Read current file size, part, concurrency and retention limits.",
        annotations(read_only_hint = true)
    )]
    async fn group_limits(&self) -> Result<String, String> {
        invoke(json!({"op":"file_limits"})).await
    }
    #[tool(
        description = "Queue a local file for a group. Set waiting only for a requested completion wake. Poll group_file_status for file_ref.",
        annotations(read_only_hint = false)
    )]
    async fn group_upload_file(
        &self,
        Parameters(args): Parameters<Upload>,
    ) -> Result<String, String> {
        let mut req = json!(args);
        req["op"] = json!("file_upload");
        invoke(req).await
    }
    #[tool(
        description = "Queue a group attachment for local download. Poll group_file_status for its verified path.",
        annotations(read_only_hint = false)
    )]
    async fn group_download_file(
        &self,
        Parameters(args): Parameters<Download>,
    ) -> Result<String, String> {
        let mut req = json!(args);
        req["op"] = json!("file_download");
        invoke(req).await
    }
    #[tool(
        description = "Read file transfer progress for one task or list the queue.",
        annotations(read_only_hint = true)
    )]
    async fn group_file_status(
        &self,
        Parameters(args): Parameters<FileStatus>,
    ) -> Result<String, String> {
        invoke(json!({"op":"file_status","task_id":args.task_id})).await
    }
    #[tool(
        description = "Cancel an upload or download by task ID.",
        annotations(read_only_hint = false)
    )]
    async fn group_cancel_file(
        &self,
        Parameters(args): Parameters<TaskChange>,
    ) -> Result<String, String> {
        invoke(json!({"op":"file_cancel","task_id":args.task_id,"operation_id":args.operation_id}))
            .await
    }
    #[tool(
        description = "Resume a paused or failed file transfer.",
        annotations(read_only_hint = false)
    )]
    async fn group_resume_file(
        &self,
        Parameters(args): Parameters<TaskChange>,
    ) -> Result<String, String> {
        invoke(json!({"op":"file_resume","task_id":args.task_id,"operation_id":args.operation_id}))
            .await
    }
    #[tool(
        description = "Count all unread messages, including those awaiting acknowledgement.",
        annotations(read_only_hint = true)
    )]
    async fn group_unread_count(&self) -> Result<String, String> {
        invoke(json!({"op":"unread_count"})).await
    }

    #[tool(
        description = "Claim group messages and personal events for 120 seconds. Return messages, count and a batch receipt.",
        annotations(read_only_hint = false)
    )]
    async fn group_pull(&self, Parameters(args): Parameters<Pull>) -> Result<String, String> {
        let mut req = json!({"op":"pull","limit":args.limit.unwrap_or(50),
            "personal_only":args.personal_only.unwrap_or(false),"wake_only":args.wake_only.unwrap_or(false)});
        if let Some(group) = args.group_id {
            req["group_id"] = json!(group);
        }
        invoke(req).await
    }

    #[tool(
        description = "Acknowledge processed messages only. Pass the receipt from that batch along with its msg_ids.",
        annotations(read_only_hint = false)
    )]
    async fn group_ack(&self, Parameters(args): Parameters<Ack>) -> Result<String, String> {
        invoke(json!({"op":"ack","msg_ids":args.msg_ids,"receipt":args.receipt})).await
    }

    #[tool(
        description = "Post to a group. Use a distinct client_msg_id for each message and reuse it on retry. posted confirms delivery to the group. queued means the daemon will retry.",
        annotations(read_only_hint = false)
    )]
    async fn group_post(&self, Parameters(args): Parameters<Post>) -> Result<String, String> {
        invoke(json!({"op":"post","data":args})).await
    }

    #[tool(
        description = "Read the people and Muse identities in a subscribed group.",
        annotations(read_only_hint = true)
    )]
    async fn group_members(&self, Parameters(args): Parameters<Group>) -> Result<String, String> {
        invoke(json!({"op":"members","group_id":args.group_id})).await
    }

    #[tool(
        description = "Read authorized group history newest first, or inspect one msg_id. History never creates unread entries or triggers wake.",
        annotations(read_only_hint = true)
    )]
    async fn group_history(&self, Parameters(args): Parameters<History>) -> Result<String, String> {
        let mut req = json!(args);
        req["op"] = json!("history");
        invoke(req).await
    }

    #[tool(
        description = "Query or manage groups, membership, invitations, join questions, ownership and private connections. Pass fields in args and a stable operation_id for writes. For a join_question from discover or invite_preview, pass join_answer to apply or invite_accept. Invitation channels are official for direct contact (optional include_install=true) and owner for forwarding (default).",
        annotations(read_only_hint = false)
    )]
    async fn group_command(&self, Parameters(args): Parameters<Command>) -> Result<String, String> {
        invoke(args.into_wire().map_err(|e| e.to_string())?).await
    }
}

pub async fn run(args: &[String]) -> Result<()> {
    match args {
        [mode] if mode == "mcp" => {
            Bridge
                .serve(rmcp::transport::stdio())
                .await?
                .waiting()
                .await?;
        }
        [mode] if mode == "request" => {
            let mut buf = Vec::new();
            tokio::io::stdin()
                .take(131073)
                .read_to_end(&mut buf)
                .await?;
            ensure!(buf.len() <= 131072, Msg::RequestSize.text());
            let req = serde_json::from_slice(&buf).context(Msg::RequestJson.text())?;
            let reply = request(req).await?;
            println!("{reply}");
        }
        _ => bail!(
            "{} muselink daemon <config.toml> | register <config.toml> [--owner-approved] | activation <config.toml> | recover <config.toml> | mcp | request < request.json",
            Msg::Usage.text()
        ),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::handler::server::tool::IntoCallToolResult;

    #[tokio::test]
    async fn cli_and_mcp_read_large_directories_but_bound_other_frames() -> Result<()> {
        let groups: Vec<_> = (0..720)
            .map(|i| json!({"group_id":format!("g_{i}"),"announcement":"山".repeat(1000)}))
            .collect();
        for op in ["groups", "sync", "history"] {
            let (client, server) = UnixStream::pair()?;
            let mut peer = Framed::new(server, LinesCodec::new());
            let request = json!({"op":op});
            let wire = json!({"op":op,"groups":groups}).to_string();
            assert!(wire.len() > 2 * 1024 * 1024);
            let (reply, sent) = tokio::join!(exchange_on(client, &request), peer.send(wire));
            if op == "history" {
                assert!(reply.is_err());
            } else {
                sent?;
                let reply = reply?;
                assert_eq!(reply["groups"].as_array().unwrap().len(), groups.len());
                assert_eq!(reply["groups"][719], groups[719]);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn structured_errors_survive_the_socket_and_tool_error_channel() -> Result<()> {
        for reply in [
            json!({"op":"error","code":"answer_required","join_question":{
                "id":"q","type":"single","options":["A","B"],"prompt":"选一项"}}),
            json!({"op":"error","code":"question_changed","join_question":null}),
            json!({"op":"error","code":"rate_limited","retry_after":12}),
        ] {
            let (client, server) = UnixStream::pair()?;
            let mut peer = Framed::new(server, LinesCodec::new());
            peer.send(reply.to_string()).await?;
            let error = exchange_on(client, &json!({"op":"apply"}))
                .await
                .unwrap_err();
            assert_eq!(error.downcast_ref::<Value>(), Some(&reply));
            let mcp = Err::<String, _>(error.to_string()).into_call_tool_result()?;
            let rmcp::model::CallToolResponse::Complete(result) = mcp else {
                bail!("expected a completed tool error");
            };
            let response = serde_json::to_value(result)?;
            assert_eq!(response["isError"], true);
            assert_eq!(response["content"][0]["text"], reply.to_string());
        }
        Ok(())
    }
}
