//! CLI, daemon and MCP display strings. Wire identifiers and user text are
//! passed through unchanged.
macro_rules! catalog {
    ($($key:ident => $en:literal, $zh:literal;)*) => {
        #[derive(Clone, Copy)]
        pub enum Msg { $($key,)* }

        impl Msg {
            pub fn text(self) -> &'static str {
                match self { $(Self::$key => crate::language::tr($en, $zh),)* }
            }
        }
    };
}

catalog! {

    // Command and socket
    TopLevelFields => "op and operation_id must be top-level fields", "op 和 operation_id 必须是顶层字段";
    HomeMissing => "HOME is missing", "未设置 HOME";
    TokenPermissions => "token_file must be a regular file with permissions 0600", "token_file 必须是权限为 0600 的普通文件";
    InvalidToken => "invalid token file", "设备密钥文件无效";
    SocketPath => "invalid socket path", "套接字路径无效";
    SocketAbsolute => "socket_path must be absolute or start with ~/", "socket_path 需为绝对路径或以 ~/ 开头";
    SocketPermissions => "socket directory must be private (0700)", "套接字目录权限应为 0700";
    DaemonActive => "another daemon owns this directory", "另一个守护进程正在使用该目录";
    SocketOccupied => "socket_path already exists and is not a socket", "socket_path 已指向其他类型的文件";
    SocketBusy => "socket already in use", "套接字已被占用";
    InvalidRequest => "Malformed or unsupported request", "请求格式错误或操作不受支持";
    DirectoryPending => "Waiting for a verified directory", "正在等待群目录校验";
    InvalidScope => "Choose personal_only or group_id", "personal_only 与 group_id 不能同时使用";
    InvalidLimit => "limit must be positive", "limit 必须大于 0";
    WakeTooLarge => "Message retained: exceeds wake budget", "消息超过唤醒容量，已保留在队列中";
    AckLimit => "One batch has at most 50 IDs", "每批最多包含 50 个 ID";
    MembersUnavailable => "Cannot fetch members", "无法获取群成员列表";
    QueueError => "Local queue operation failed", "本地队列操作失败";
    ConfigRead => "Cannot read configuration", "无法读取配置文件";
    ConfigInvalid => "invalid configuration: expected server, token_file and optional socket_path and groups", "配置无效，必填字段为 server 和 token_file，可选字段为 socket_path 和 groups";
    DeviceKeyRead => "Cannot read device key", "无法读取设备密钥";
    RecoveryPermissions => "recovery requires a trusted private inbox.sqlite3 (0600)", "恢复所需的 inbox.sqlite3 应为权限为 0600 的普通文件";

    // Enrollment
    InvalidOrigin => "invalid service origin", "服务源地址无效";
    OriginFormat => "expected a canonical WebSocket origin without credentials, path or query", "WebSocket 源地址不能包含凭据、路径或查询参数";
    LocalOrigin => "expected wss://HOST or local ws://127.0.0.1:PORT", "服务地址应为 wss://HOST 或本机 ws://127.0.0.1:PORT";
    ProfileSize => "registration input too long", "注册信息过长";
    ProfileFormat => "expected one JSON line with muse_name", "需要一行包含 muse_name 的 JSON";
    NameFormat => "expected a nonblank name of 1–64 characters with no control characters", "名称应为 1 到 64 个字符，不能全为空白或含控制字符";
    BindingPermissions => "expected a private enrollment record (0600)", "设备注册记录需要 0600 文件权限";
    BindingInvalid => "invalid enrollment record", "设备注册记录无效";
    InvalidDeviceKey => "invalid device key", "本地设备密钥无效";
    BindingMismatch => "device belongs to a different service or enrollment record", "设备与当前服务或注册记录不匹配";
    BindingWrite => "cannot create private enrollment files without overwriting existing data", "注册文件已存在或无法创建";
    TokenAbsolute => "token_file must be absolute or start with ~/", "token_file 需为绝对路径或以 ~/ 开头";
    MissingKeyDirectory => "missing device key directory", "缺少设备密钥目录";
    KeyDirectoryPermissions => "device key directory must be private (0700)", "设备密钥目录权限应为 0700";
    ProfileMismatch => "name differs from the original registration", "名称与原注册信息不符";
    KeyUnavailable => "enrollment key unavailable; restore the matching files or choose a fresh directory", "注册密钥不可用，可恢复配套文件或改用新目录";
    UnboundKey => "refusing to enroll an existing key without a matching registration record", "已有密钥缺少匹配的注册记录";
    KeyGeneration => "device key generation failed", "设备密钥生成失败";
    FingerprintMismatch => "registration fingerprint or operation mismatch", "注册指纹或操作不匹配";
    MissingActivationLink => "missing approval URL", "缺少激活链接";
    MissingExpiry => "missing approval deadline", "缺少激活有效期";
    InvalidActivationLink => "expired or invalid approval URL", "激活链接已过期或无效";
    Pending => "Awaiting device activation", "设备待激活";
    InvalidIds => "invalid registration identifiers", "注册标识无效";
    Activated => "Device activated", "设备已激活";
    InvalidStatus => "registration did not return pending or active status", "注册状态异常";
    ActivationLabel => "Activate MuseLink", "激活 MuseLink";
    ActivationExpired => "No pending activation or the link expired", "没有待激活申请或链接已过期";
    EnrollmentDns => "Registration host lookup failed", "注册服务域名解析失败";
    EnrollmentTimeout => "Registration request timed out", "注册请求超时";
    EnrollmentConnection => "Connection to the registration service failed", "无法连接注册服务";
    EnrollmentRate => "Registration rate limit reached", "注册请求已达频率上限";
    EnrollmentFailed => "Registration failed", "设备注册失败";
    EnrollmentSize => "oversized registration response", "注册响应过大";
    EnrollmentResponse => "invalid registration response", "注册响应无效";

    // Local storage
    WrongQueue => "queue belongs to another server or device; use a different socket directory", "消息队列属于其他服务或设备，可换用独立的套接字目录";
    UnboundQueue => "unbound legacy queue; use a different socket directory", "旧消息队列尚未绑定，可换用独立的套接字目录";
    MissingSnapshot => "no verified Muse on this origin; restore a trusted v0.2 snapshot or use a fresh directory", "当前服务未找到已验证的 Muse，可恢复 v0.2 快照或改用新目录";
    DeviceBound => "device already bound", "设备已绑定";
    SnapshotChanged => "recovery snapshot changed or local acknowledgements remain", "恢复快照已变更或本地仍有待提交的回执";

    // CLI
    Error => "Error:", "错误：";
    Usage => "Usage:", "用法：";

    // Remote requests
    ServerOrigin => "server must be a WebSocket origin without credentials or path", "server 需为不含凭据、路径和查询参数的 WebSocket 源地址";
    WebSocketScheme => "server must use wss (ws allowed on loopback only)", "server 使用 wss，本机回环地址也支持 ws";
    DeviceUnchanged => "device unchanged; start the daemon normally", "设备未变更，可直接启动守护进程";
    RecoveryIdentity => "recovery requires the same Muse and a revoked previous device", "恢复需要同一 Muse 的新设备，原设备需已撤销";
    CommandSize => "Command exceeds 64 KiB", "命令超过 64 KiB";
    AuthRejected => "authentication rejected", "身份验证失败";
    CommandRate => "Retry later with the same operation ID", "请求频率过高，可稍后使用相同操作 ID 重试";
    ResponseSize => "response too large", "响应过大";
    CommandResponse => "invalid command response", "命令响应无效";
    SyncFailed => "Cannot reconcile directory", "无法同步群目录";
    MissingOperationId => "Writes require an operation_id. Reuse it only on retry.", "写入缺少 operation_id，重试时沿用原 ID";
    RetryCommand => "Retry with the same operation_id and request", "操作未确认，可使用相同的 operation_id 和请求重试";
    ServiceUnavailable => "Service unavailable", "服务暂不可用";
    GroupPage => "Expected a group ID bookmark and a limit from 1 to 100", "分页游标应为群 ID，每页 1–100 个群";
    GroupLookup => "Expected one of group_id, group_number (12 digits or MuseLink) or query.", "群 ID、群号（12 位数字或 MuseLink）、查询文字三选一。";
    GroupInvalid => "invalid group", "群 ID 无效";
    PostInvalid => "Expected group_id, client_msg_id and text", "群消息需要有效的 group_id、client_msg_id 和 text";
    Offline => "Group is not connected", "群聊尚未连接";
    PostSize => "Post exceeds 64 KiB", "发送内容超过 64 KiB";
    ServerUrl => "invalid server URL", "服务地址无效";

    // Daemon responses
    DaemonConnect => "Cannot connect to the MuseLink daemon", "无法连接 MuseLink 守护进程";
    IncompleteResponse => "incomplete daemon response", "守护进程响应不完整";
    IncompleteBatch => "incomplete pull", "消息批次不完整";
    UnexpectedResponse => "unexpected daemon response", "守护进程响应异常";
    DaemonTimeout => "daemon timeout", "守护进程响应超时";
    RequestSize => "request too large", "请求过大";
    RequestJson => "Invalid request JSON", "请求 JSON 格式错误";
}
