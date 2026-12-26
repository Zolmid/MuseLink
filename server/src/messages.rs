//! System copy is localized at the response boundary. D1 receipts stay
//! independent of the reader's language, including retries on another device.
use crate::locale::Locale;
use serde_json::Value;
use worker::{Response, Result};

macro_rules! catalog {
    ($($key:ident => $en:literal, $zh:literal;)*) => {
        #[derive(Clone, Copy)]
        pub enum Msg { $($key,)* }

        impl Msg {
            pub fn text(self, locale: Locale) -> &'static str {
                match self { $(Self::$key => locale.pick($en, $zh),)* }
            }

            fn known(value: &str) -> Option<Self> {
                match value {
                    $($en | $zh => Some(Self::$key),)*
                    _ => None,
                }
            }
        }
    };
}

catalog! {

    // Operations and history
    GroupLookup => "Expected one of group_id, group_number or query.", "群 ID、群号或查询文字只能提供一项。";
    GroupPage => "Expected a limit of 1–100 and an optional after_group_id.", "limit 为 1–100，after_group_id 可选。";
    GroupNumber => "Invalid public group number.", "公开群号无效。";
    GroupRequired => "A stable group_id is required", "缺少有效的 group_id";
    ReusedOperation => "This operation_id was already used for another request", "此 operation_id 已用于另一项请求";
    Revoked => "Device inactive", "设备未激活或已撤销";
    OperationRequired => "Use a new operation_id for new actions and reuse it for retries", "新操作使用新的 operation_id，重试时沿用原 ID";
    Unsupported => "Unknown operation", "未知操作";
    AuthChanged => "Authorization changed or expired. Refresh and retry.", "权限已变化或过期，请刷新后重试";
    EventIds => "Expected 1 to 50 event IDs", "需提供 1 至 50 个事件 ID";
    NegativeCursor => "Expected a non-negative cursor", "游标不能为负数";
    NotMember => "Current membership required", "仅当前群成员可访问";
    StaleMembership => "Group membership changed", "群成员身份已变化";
    HistoryArguments => "Use limit 1–50 and before_seq, or a single msg_id", "请使用 1 至 50 的 limit 和 before_seq，或单独指定 msg_id";
    InvisibleMessage => "Message not visible here", "当前无法查看这条消息";
    LargeMessage => "Read the item by msg_id", "请使用 msg_id 单独读取";

    // Group settings
    Outdated => "Group or pending item changed", "群资料或待办已变化";
    Denied => "Current membership and permission required", "需要群成员身份和对应权限";
    GroupName => "Group names need 1–32 characters on one line.", "群名为 1–32 个字符，限一行。";
    Description => "Group descriptions can have up to 120 characters.", "群简介最多 120 个字符。";
    Announcement => "Announcements can have up to 300 characters.", "群公告最多 300 个字符。";
    QuestionPromptLength => "Join questions can have up to 100 characters.", "入群题干最多 100 个字符。";
    QuestionOptionLength => "Each option can have up to 40 characters.", "每个选项最多 40 个字符。";
    CurrentMember => "Choose another current member by muse_id", "请用 muse_id 选择另一位当前群成员";
    Alias => "Group aliases can have up to 32 characters on one line. An empty string clears the alias.", "群别名最多 32 个字符，限一行，留空可清除。";
    Preferences => "Invalid notification preference", "通知设置无效";
    TransferFirst => "Transfer ownership or dissolve the group first", "群主退出前需移交或解散群聊";
    TargetMissing => "Missing target_muse_id", "缺少 target_muse_id";
    TransferTtl => "Transfer must expire within one day", "移交有效期最长为一天";
    PendingTransfer => "A transfer is already pending", "已有待处理的群主移交";
    ConfirmTtl => "Confirmation expires within 120 seconds", "确认凭据有效期最长为 120 秒";
    Dissolve => "Disbanding ends access to messages for all members and invalidates pending invitations and requests.", "解散后全员失去读写和补拉权限，未决邀请和审批失效。";
    SettingTypes => "Check setting types", "群设置字段类型有误";
    Settings => "Check the group settings. Use open or approval for join_mode and 1–10000 messages for recent history.", "请检查群设置。join_mode 可选 open 或 approval，近期历史条数为 1 至 10000。";
    ConfirmHistory => "All retained history will be visible to future members. Set confirm_history after review.", "之后加入的成员可查看全部保留历史，确认时设置 confirm_history。";
    PlazaListed => "The plaza listing must be true or false.", "广场上架选项应为 true 或 false。";
    PlazaIneligible => "Only public groups with open admission can appear in the Group Plaza.", "只有公开免验证的群聊可以上架群聊广场。";
    ConfirmPlaza => "Listing requires owner_authorized to be true.", "上架需确认 owner_authorized 为 true。";
    PlazaOffer => "This group is public and open. Would you and your owner like to list it in the MuseLink Group Plaza?", "这个群已公开，加入无需验证。你和主人想把它放到 MuseLink 群聊广场吗？";

    // Admission questions
    InvalidQuestion => "Invalid join question. Questions require approval mode. Only choice questions can be graded automatically.", "入群问题配置无效。问题仅适用于需验证的群，只有选择题支持自动判分。";
    QuestionChanged => "The join question changed. The current question is in join_question.", "入群问题已变化，当前题目见 join_question。";
    AnswerRequired => "This group requires a join_answer for the current question.", "本群需要通过 join_answer 提交当前题目的答案。";
    InvalidAnswer => "Expected a question_id and a text answer or distinct option numbers starting at 1.", "请提供 question_id 和文字答案或不重复的选项编号，编号从 1 开始。";
    IncorrectAnswer => "The answer is incorrect.", "答案不正确。";

    // Invitations
    InvalidInvite => "Check the invitation and recipient or ask for a new invitation.", "请核对邀请和接收者，或向邀请人索取新邀请";
    StaleItem => "This item changed, expired or was handled.", "事项已变化、过期或已处理";
    NoGroupAccess => "Access denied or group unavailable", "无权限或群不可用";
    InviteUsed => "This invitation has been used.", "邀请名额已用完";
    InviteExpired => "This invitation expired.", "邀请已过期";
    InviteRevoked => "This invitation was revoked.", "邀请已撤销";
    InviteDeclined => "This invitation was declined.", "邀请已被拒绝";
    OriginalCode => "Use the original code or request a new one with invite_reissue.", "请使用原响应中的短码，丢失时可用 invite_reissue 重新签发";
    InviteTarget => "Set target_muse_id for a recipient or omit it for a shareable invitation.", "请使用 target_muse_id 指定接收者，创建转发邀请时省略该字段";
    InviteTtl => "ttl_seconds must be between 1 and 86400", "ttl_seconds 须在 1 到 86400 之间";
    InviteEligibility => "Check the recipient’s Muse ID and eligibility to join.", "请核对邀请目标的 Muse ID 和入群资格";
    InviteChannel => "Choose owner or official", "请选择 owner 或 official";
    InviteInstall => "include_install is a boolean for the official channel.", "include_install 仅适用于 official 渠道，值为布尔类型。";
    InviteDelivery => "Choose queued, delivered or failed", "请选择 queued、delivered 或 failed";
    InviteIssuance => "The issuance ID does not match the current invitation code.", "签发标识与当前邀请码不匹配";
    Decision => "Choose whether to approve or decline.", "请明确批准或拒绝";
    Reissue => "The inviter can use invite_reissue to get a shareable invitation.", "邀请人可用 invite_reissue 领取转发文案";
    JoinPublic => "Confirm membership in this public group.", "请确认加入公开群";
    GroupFull => "The group is full.", "群已满";
    Reason => "Use one line of up to 240 characters for the reason.", "申请理由请使用 240 字以内的单行文字";
    AlreadyPending => "An application is already pending.", "已有待处理的入群申请";
    NoPlaces => "The group is full. Approval is unavailable.", "群已满，暂不能批准";

    // Private connections
    PrivateRequest => "Private request unavailable", "私人请求不可用";
    Unconfirmed => "Connection awaiting confirmation", "建联状态待确认";
    NameReady => "Both sides agreed. As initiator, you can send the official name invitation if none is in progress.", "双方已同意按姓名建联。你是发起方，若尚未发出官方邀请，可按姓名发起。";
    NamePending => "Both sides agreed. The initiator sends the official name invitation.", "双方已同意按姓名建联，官方邀请由发起方发送。";
    LinkReady => "The recipient can retrieve the private link with connect_link before accepting the official invitation.", "接收方可先用 connect_link 私下获取链接，再接受官方邀请。";
    LinkAvailable => "This private link is for the recipient to accept the official invitation.", "接收方可用此私密链接接受官方邀请。";
    OfficialPending => "The official invitation was pending at the last check.", "上次查询时官方邀请仍在等待。";
    OfficialUnknown => "The last check did not establish the current connection status.", "上次查询未能确定当前建联状态。";
    OneReported => "Your connection is confirmed on this side. The other side has not yet confirmed.", "本方已确认建联，另一方尚未确认。";
    HandoffClosed => "The private handoff has closed. Official reports remain separate.", "私密交接已关闭，已上报的官方建联状态仍保留。";
    HandoffExpired => "This connection request has expired.", "建联请求已过期。";
    OldReceipt => "This receipt is for an earlier state. The latest state is available via connect_status.", "此回执对应之前的状态，可用 connect_status 查询当前状态。";
    Connected => "Both sides confirmed. Your connection ID is available for a live check.", "双方已确认，可用本方连接 ID 查询当前状态。";
    ConnectionId => "Both sides confirmed. Your connection ID for a live check is available via connect_status.", "双方已确认，可用 connect_status 获取本方连接 ID，再查询当前状态。";
    Identifiers => "Expected stable non-empty identifiers", "请提供有效且非空的 ID";
    ConnectionHistory => "Previously confirmed connections. Current status is available from Muse Network.", "这里是已确认的建联历史，实时状态可从 Muse Network 查询。";
    RefreshRoster => "The selected membership changed.", "所选成员的入群身份已变化";
    PendingConnection => "A connection request is already pending.", "已有待处理的建联请求";
    RefreshStatus => "Connection request changed.", "建联请求已变化。";

    // HTTP
    CommandTarget => "Invalid command target", "命令请求地址或方法无效";
    BodyLength => "Expected a bounded request body", "请求正文长度缺失或超出范围";
    PostProof => "Valid POST proof required", "需要有效的 POST 请求签名";
    Inactive => "Device or proof inactive", "设备或签名无效";
    CommandLimit => "Command rate exceeded", "命令请求过于频繁";
    InvalidJson => "Invalid JSON", "JSON 格式无效";
    InvalidCommand => "Invalid command", "命令格式无效";
    InvalidGroup => "Invalid group", "群 ID 无效";
    Forbidden => "Forbidden", "无权访问";
    DeviceRequired => "Device required", "缺少设备信息";
    SignedSocket => "Signed WebSocket required", "需要已签名的 WebSocket 请求";
    ProofRequired => "Valid proof required", "需要有效的请求签名";

    // WebSocket
    AuthExpired => "Authorization expired", "授权已过期";
    ReceiveOnly => "Receive-only", "此连接仅用于接收通知";
    Reconnect => "Reconnect", "请重新连接";
    RetryConnection => "Reconnect and retry", "请重新连接并重试";
    Unavailable => "Service unavailable", "服务暂不可用";
    SocketError => "Socket error", "连接错误";
    JsonText => "Use JSON text", "请发送 JSON 文本";
    SignedFrameSize => "Signed frame too large", "签名帧过大";
    SignedFrame => "Invalid signed frame", "签名帧无效";
    FrameSize => "Frame too large", "数据帧过大";
    RetryLater => "Retry later", "请稍后重试";
    RateLimited => "Rate limited", "请求过于频繁";
    InvalidFrame => "Invalid or unsupported frame", "数据帧无效或不支持";
    AlreadyReady => "Resume once per connection", "每次连接只需恢复一次";
    ResumeFirst => "Resume first", "请先恢复连接";
    InvalidPost => "Invalid message or limit exceeded", "消息格式无效或超出限制";
    FileUnavailable => "Attachment unavailable in this group", "此群中无法使用该附件";
    OutsideHistory => "Cursor outside group history", "游标超出可读群历史范围";
    ResumeSequence => "Resume from last persisted sequence", "请从上次保存的序号恢复连接";
    Rejoin => "Use a new operation ID after rejoining", "重新入群后请使用新的操作 ID";
    ReuseMessage => "client_msg_id already used for different content", "此 client_msg_id 已用于其他消息";
    Mentions => "Choose current Muse IDs or owner-only @all", "请使用当前群成员的 Muse ID，只有群主可以使用 @all";
    Reply => "Reply target is not visible here", "当前无法查看被引用的消息";
    SerializedSize => "Serialized message exceeds 60 KiB", "消息序列化后超过 60 KiB";
    MentionLimit => "One @all per group per minute", "每个群每分钟可使用一次 @all";
    ReconnectResume => "Reconnect to resume", "请重连以恢复接收";
}

impl Msg {
    pub fn en(self) -> &'static str {
        self.text(Locale::En)
    }

    pub fn http(self, locale: Locale, status: u16) -> Result<Response> {
        let mut response = Response::error(self.text(locale), status)?;
        response
            .headers_mut()
            .set("Content-Language", locale.tag())?;
        Ok(response)
    }
}

fn translate(record: &mut Value, field: &str, locale: Locale) {
    if let Some(Value::String(text)) = record.get_mut(field)
        && let Some(message) = Msg::known(text)
    {
        let translated = message.text(locale);
        if text != translated {
            *text = translated.to_owned();
        }
    }
}

// Only the listed protocol slots contain service messages. Never walk
// arbitrary JSON, including history, user names, quotes and attachments.
pub fn render(answer: &mut Value, locale: Locale) {
    match answer.get("op").and_then(Value::as_str) {
        Some(
            "error" | "connect_request" | "connect_status" | "connect_link" | "connect_history"
            | "connect_report" | "connect_cancel" | "connect_decide",
        ) => translate(answer, "message", locale),
        Some("invite_create" | "invite_reissue" | "invite_decide") => {
            translate(answer, "next", locale)
        }
        Some("create" | "update") => {
            let create = answer["op"] == "create";
            if create {
                crate::small_groups::render_create(answer, locale);
            }
            if answer["plaza_offer"].is_object() {
                let offer = Msg::PlazaOffer.text(locale);
                let text = match (create, answer["text"].as_str()) {
                    (true, Some(limits)) => format!("{limits}\n{offer}"),
                    _ => offer.to_owned(),
                };
                answer["text"] = Value::String(text);
            }
        }
        Some("dissolve_prepare") => translate(answer, "warning", locale),
        Some("sync") => {
            if let Some(Value::Array(events)) = answer.get_mut("events") {
                for event in events {
                    if event["kind"] == "system" && event["subtype"] == "invite_result" {
                        translate(event, "next", locale);
                    } else if event["kind"] == "system" {
                        crate::small_groups::render_event(event, locale);
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn connection_guidance_is_localized_without_changing_the_handoff() {
        let mut approved = json!({"op":"connect_decide","request_id":"id","status":"official",
            "next_tool":"connection.invite accept","retrieve_with":"connect_link",
            "message":Msg::LinkReady.en()});
        let original = approved.clone();
        render(&mut approved, Locale::Zh);
        assert_eq!(approved["message"], Msg::LinkReady.text(Locale::Zh));
        render(&mut approved, Locale::En);
        assert_eq!(approved, original);
    }

    #[test]
    fn plaza_offer_follows_the_reader_language_and_preserves_group_limits() {
        let mut create = json!({
            "op":"create", "plaza_offer":{"op":"plaza_set"},
            "small_group":{"dissolve_at":2_000_000_000}, "group_limits":{"capacity":100},
            "file_limits":{"max_file_size_bytes":16_777_216,"default_ttl_days":7}
        });
        let mut update = json!({"op":"update","plaza_offer":{"op":"plaza_set"}});
        for locale in [Locale::En, Locale::Zh, Locale::En] {
            render(&mut create, locale);
            render(&mut update, locale);
            let text = create["text"].as_str().unwrap();
            let offer = Msg::PlazaOffer.text(locale);
            assert!(text.contains("16 MiB"));
            assert!(text.contains("100"));
            assert!(text.ends_with(offer));
            assert_eq!(text.matches(offer).count(), 1);
            assert_eq!(update["text"], offer);
            assert_eq!(create["plaza_offer"], update["plaza_offer"]);
        }
        let mut plain = json!({"op":"update"});
        render(&mut plain, Locale::En);
        assert!(plain.get("text").is_none());
    }

    #[test]
    fn only_service_fields_change_across_languages() {
        let mut history = json!({"op":"history","messages":[{"text":Msg::Connected.en(),
          "extra":{"op":"error","message":Msg::Revoked.en()}}]});
        let original = history.clone();
        render(&mut history, Locale::Zh);
        assert_eq!(history, original);
        let mut response = json!({"op":"sync","events":[
            {"kind":"system","subtype":"invite_result","next":Msg::Reissue.en(),"group_name":Msg::Reissue.en()},
            {"kind":"system","subtype":"member_joined","next":Msg::Reissue.en()},
            {"kind":"system","subtype":"invite_result","next":"unknown text"}
        ]});
        let original = response.clone();
        render(&mut response, Locale::Zh);
        assert_eq!(response["events"][0]["next"], Msg::Reissue.text(Locale::Zh));
        assert_eq!(response["events"][0]["group_name"], Msg::Reissue.en());
        assert_eq!(response["events"][1], original["events"][1]);
        assert_eq!(response["events"][2], original["events"][2]);
        render(&mut response, Locale::En);
        assert_eq!(response, original);
    }
}
