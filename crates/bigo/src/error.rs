//! BIGO 协议层错误。
//!
//! 只描述「字节流或连接状态不合法」，不掺业务失败：`code != 200` 是合法响应，
//! 由调用方按业务码决定重试/收尾（对齐参考实现 `unmarshal` 返回 nil error）。
//!
//! 所有变体保持 `Clone + PartialEq`：Hub 在后台任务与查询调用之间传递错误，
//! 单测也直接比较错误值；I/O 错误因此收敛为字符串而不是 `io::Error`。

/// 私有协议解码错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BigoError {
    /// 请求/响应在字段中途截断。
    #[error("BIGO 协议数据截断")]
    UnexpectedEof,
    /// 集合长度超过上限或大于剩余字节，拒绝分配。
    #[error("BIGO 协议集合长度非法")]
    InvalidCollection,
    /// 所有已知字段读完后仍有剩余字节：协议已变更，不能静默忽略。
    #[error("BIGO 协议响应尾部存在未知字节")]
    TrailingBytes,
    /// 帧头长度与真实长度不一致，或帧短于 10 字节帧头。
    #[error("BIGO Linkd 帧长度非法")]
    InvalidFrame,
    /// 帧长度超过 4 MiB 上限。
    #[error("BIGO Linkd 帧超过 4 MiB 上限")]
    FrameTooLarge,
    /// 尚未建立已认证连接，或连接已经关闭。
    #[error("BIGO Linkd 连接未建立或已关闭")]
    NoConnection,
    /// BIGO 以业务码拒绝了请求。
    #[error("BIGO 拒绝了 Linkd 请求：result={0}")]
    ProtocolRejected(i32),
    /// prepare-login 返回 10：源 IP 被限制。
    #[error("BIGO 拒绝了 Linkd 请求：源 IP 被限制")]
    IpRestricted,
    /// 对端关闭连接（读到 EOF）。
    #[error("BIGO Linkd 连接已关闭")]
    Eof,
    /// Linkd 地址不是合法的 host:port。
    #[error("BIGO Linkd 地址非法")]
    InvalidAddress,
    /// Session 缺少真实账号身份或可用地址。
    #[error("BIGO 消息身份不完整")]
    InvalidSession,
    /// 同一连接上的待处理查询超过 64 条。
    #[error("BIGO 待处理查询过多")]
    TooManyPendingQueries,
    /// string map 的 count 为负或超过 4096。
    #[error("BIGO string map 长度非法")]
    InvalidMapSize,
    /// 响应 URI / status 与预期不符。
    #[error("BIGO 响应帧不符合预期：uri={0}")]
    UnexpectedFrame(i32),
    /// prepare-login 返回的 uid 与当前账号不一致。
    #[error("BIGO prepare-login 返回了其它账号的 uid")]
    UidMismatch,
    /// 未提供可用于关联响应的 matcher。
    #[error("BIGO 查询缺少响应关联条件")]
    UncorrelatedQuery,
    /// RSA / RC4 等密码学步骤失败（不记录任何密钥材料）。
    #[error("BIGO 密码学步骤失败：{0}")]
    Crypto(String),
    /// 底层 I/O 失败（仅保留描述，保持错误可比较）。
    #[error("BIGO Linkd I/O 失败：{0}")]
    Io(String),
    /// 操作超时。
    #[error("BIGO Linkd 操作超时")]
    Timeout,
    /// 调用方显式取消。
    #[error("BIGO Linkd 操作已取消")]
    Cancelled,
    /// 所有 Linkd 地址都连接失败。
    #[error("BIGO Linkd 地址全部失败：{0}")]
    Connect(String),
    /// 数据格式本身不合法（协议字段之外的校验失败）。
    #[error("BIGO 协议数据格式非法")]
    MalformedData,
    /// Native TCP 媒体包长度/帧头非法。
    #[error("BIGO 原生媒体包格式非法")]
    InvalidMediaPacket,
    /// Native 登录响应属于其它 viewer/sid。
    #[error("BIGO 原生媒体登录返回了其它房间或观众")]
    NativeLoginMismatch,
    /// Native 视频登录被拒绝。
    #[error("BIGO 原生视频登录被拒绝")]
    NativeVideoLoginRejected,
    /// 不支持的视频 codec。
    #[error("不支持的 BIGO 视频 codec：{0}")]
    UnsupportedVideoCodec(u8),
    /// 不支持的音频 codec。
    #[error("不支持的 BIGO 音频 codec：{0}")]
    UnsupportedAudioCodec(u8),
    /// AAC ADTS 帧头非法。
    #[error("BIGO 原生音频不是合法 AAC ADTS")]
    InvalidAacFrame,
    /// 复合视频源（combined sources）不在 P1-3 支持范围。
    #[error("BIGO 复合视频源暂不支持")]
    CombinedVideoUnsupported,
    /// 视频分片无法重组。
    #[error("BIGO 视频分片重组失败：{0}")]
    VideoReassembly(String),
    /// 首个音频 PTS 与首个视频关键帧 PTS 相差过大。
    #[error("BIGO 原生音视频启动不同步：音频超前 {0} ms")]
    AudioVideoOutOfSync(i32),
    /// Native 媒体会话建立/运行失败。
    #[error("BIGO 原生媒体会话失败：{0}")]
    MediaSession(String),
}
