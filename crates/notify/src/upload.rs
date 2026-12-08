//! multipart/form-data 与附件上传（`18§4.2` / `18§6.2`）。
//!
//! ## 为什么自己拼 multipart
//!
//! `vigilrec_net::HttpClient::post` 只接受 `Vec<u8>` body 与 `Vec<(String,String)>`
//! 头。用 `reqwest::multipart` 需要把 `net` 的类型泄漏到调用方，等于绕过
//! 代理分腿与限流（`net` 的整个价值就在这里）。multipart 的线格式很简单
//! （边界 + `Content-Disposition` + CRLF），自己拼四十行就能覆盖
//! Discord 与 Telegram 两家，且**完全可单测**——不需要起 HTTP 服务。
//!
//! ## 两家的字段名不同
//!
//! | 平台 | 文本字段 | 文件字段 | 备注 |
//! |---|---|---|---|
//! | Discord | `payload_json` | `files[0]` | 附件必须在 `payload_json.attachments` 里声明 |
//! | Telegram | 各方法自己的字段 | `photo` / `document` | 文本字段与文件同层 |
//!
//! Discord 的 `attachments` 声明是最容易漏的一步：不写它文件会上传成功但
//! 卡片里不显示，且**不报错**。

use crate::channel::{ChannelError, ChannelKind};

/// 边界前缀（实际边界 = 前缀 + 随机后缀）。
pub const BOUNDARY_PREFIX: &str = "----VigilRecForm";
/// Discord 附件硬上限（10 MiB，`18§4.2`）。
pub const DISCORD_ATTACHMENT_LIMIT: u64 = 10 * 1024 * 1024;
/// Telegram Bot API 单文件上限（2 GiB，`18§6.3`）。
pub const TELEGRAM_BOT_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
/// Discord 封面降质的起始 `-q:v`。
pub const DISCORD_JPEG_Q_START: u32 = 5;
/// Discord 封面降质的结束 `-q:v`（越大越糊、体积越小）。
pub const DISCORD_JPEG_Q_END: u32 = 31;

/// 一个待上传文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// 表单字段名（Discord `files[0]`、Telegram `photo`/`document`）。
    pub field: String,
    /// 上传文件名。
    pub file_name: String,
    /// MIME。
    pub mime: String,
    /// 内容。
    pub bytes: Vec<u8>,
}

impl Attachment {
    /// 新建。
    pub fn new(field: &str, file_name: &str, mime: &str, bytes: Vec<u8>) -> Self {
        Self {
            field: field.to_string(),
            file_name: file_name.to_string(),
            mime: mime.to_string(),
            bytes,
        }
    }

    /// 从磁盘读（MIME 按扩展名猜）。
    pub fn from_path(field: &str, path: &std::path::Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let mime = mime_for(&name);
        Ok(Self::new(field, &name, &mime, bytes))
    }

    /// 字节数。
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// 是否为空文件。
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// 按扩展名猜 MIME。
///
/// 只覆盖本项目真会发的几类（视频/图片/字幕）；未知一律
/// `application/octet-stream`——猜错 MIME 会让 Telegram 拒绝该文件，
/// 而 octet-stream 它接受。
pub fn mime_for(name: &str) -> String {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "flv" => "video/x-flv",
        "ts" => "video/mp2t",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "srt" => "application/x-subrip",
        "vtt" => "text/vtt",
        "json" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// 生成边界。
///
/// 用「时间戳 + 计数器」而不是随机数：不需要引入 `rand`，且
/// 同一进程内绝不重复（边界重复会让接收方把两个字段拼成一个）。
pub fn make_boundary(now_ms: i64, seq: u64) -> String {
    format!("{BOUNDARY_PREFIX}{now_ms:x}{seq:04x}")
}

/// multipart 构造器。
#[derive(Debug, Clone)]
pub struct FormBuilder {
    boundary: String,
    body: Vec<u8>,
    closed: bool,
}

impl FormBuilder {
    /// 新建（带边界）。
    pub fn new(boundary: &str) -> Self {
        Self {
            boundary: boundary.to_string(),
            body: Vec::new(),
            closed: false,
        }
    }

    /// 边界。
    pub fn boundary(&self) -> &str {
        &self.boundary
    }

    /// 加一个文本字段。
    pub fn text(&mut self, name: &str, value: &str) -> &mut Self {
        self.write_dash();
        self.body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                escape_quotes(name)
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// 加一个文件字段。
    ///
    /// 文件名里的引号与换行必须转义：`"` 会提前结束参数，换行会伪造出新头。
    pub fn file(&mut self, att: &Attachment) -> &mut Self {
        self.write_dash();
        self.body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n",
                escape_quotes(&att.field),
                escape_quotes(&att.file_name)
            )
            .as_bytes(),
        );
        self.body
            .extend_from_slice(format!("Content-Type: {}\r\n\r\n", att.mime).as_bytes());
        self.body.extend_from_slice(&att.bytes);
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// 收尾并取 body。
    pub fn finish(&mut self) -> Vec<u8> {
        if !self.closed {
            self.body
                .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
            self.closed = true;
        }
        std::mem::take(&mut self.body)
    }

    /// `Content-Type` 头值。
    pub fn content_type(&self) -> String {
        format!("multipart/form-data; boundary={}", self.boundary)
    }

    fn write_dash(&mut self) {
        self.body
            .extend_from_slice(format!("--{}\r\n", self.boundary).as_bytes());
    }
}

/// 转义 `Content-Disposition` 参数值。
fn escape_quotes(raw: &str) -> String {
    raw.replace('"', "%22").replace(['\r', '\n'], " ")
}

/// 附件是否超出某平台上限。
pub fn exceeds_limit(kind: ChannelKind, len: u64) -> bool {
    match kind {
        ChannelKind::Discord => len > DISCORD_ATTACHMENT_LIMIT,
        ChannelKind::Telegram => len > TELEGRAM_BOT_LIMIT,
        _ => false,
    }
}

/// 附件超限时的错误。
pub fn too_large(kind: ChannelKind, len: u64) -> ChannelError {
    let limit = match kind {
        ChannelKind::Discord => DISCORD_ATTACHMENT_LIMIT,
        ChannelKind::Telegram => TELEGRAM_BOT_LIMIT,
        _ => u64::MAX,
    };
    ChannelError::Rejected {
        kind: kind.as_str(),
        detail: format!(
            "附件 {} 超过 {} 的上限 {} 字节",
            human_bytes(len),
            kind.as_str(),
            human_bytes(limit)
        ),
    }
}

/// 人类可读字节数。
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n}B")
    } else {
        format!("{v:.1}{}", UNITS[i])
    }
}

/// Discord 的 `payload_json`（含 `attachments` 声明）。
///
/// `attachment_id` 与 [`Attachment::field`] 里的 `files[N]` 序号必须对应；
/// 本函数固定用 0（一次只发一张封面）。
pub fn discord_payload_with_attachment(
    payload: &serde_json::Value,
    file_name: &str,
) -> serde_json::Value {
    let mut out = payload.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "attachments".to_string(),
            serde_json::json!([{ "id": "0", "filename": file_name }]),
        );
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn body_text(b: &[u8]) -> String {
        String::from_utf8_lossy(b).to_string()
    }

    #[test]
    fn text_field_is_well_formed() {
        let mut f = FormBuilder::new("BOUND");
        f.text("payload_json", r#"{"a":1}"#);
        let body = f.finish();
        let text = body_text(&body);
        assert!(text.starts_with("--BOUND\r\n"), "{text}");
        assert!(text.contains("Content-Disposition: form-data; name=\"payload_json\""));
        assert!(text.contains("\r\n\r\n{\"a\":1}\r\n"));
        assert!(text.ends_with("--BOUND--\r\n"), "{text}");
    }

    #[test]
    fn file_field_carries_filename_and_mime() {
        let mut f = FormBuilder::new("BOUND");
        let att = Attachment::new("files[0]", "cover.jpg", "image/jpeg", vec![1, 2, 3]);
        f.file(&att);
        let body = f.finish();
        let text = body_text(&body);
        assert!(text.contains("name=\"files[0]\"; filename=\"cover.jpg\""));
        assert!(text.contains("Content-Type: image/jpeg"));
        assert!(body.windows(3).any(|w| w == [1, 2, 3]));
    }

    #[test]
    fn mixed_fields_keep_order() {
        let mut f = FormBuilder::new("B");
        f.text("chat_id", "-100")
            .file(&Attachment::new("photo", "a.png", "image/png", vec![9]));
        let text = body_text(&f.finish());
        let id_pos = text.find("chat_id").unwrap();
        let photo_pos = text.find("photo").unwrap();
        assert!(id_pos < photo_pos, "字段顺序应保持插入序");
    }

    #[test]
    fn finish_is_idempotent() {
        let mut f = FormBuilder::new("B");
        f.text("k", "v");
        let a = f.finish();
        let b = f.finish();
        assert!(!a.is_empty());
        assert!(b.is_empty(), "二次 finish 不该重复追加尾部");
    }

    #[test]
    fn quotes_and_newlines_are_escaped() {
        let mut f = FormBuilder::new("B");
        let att = Attachment::new("f", "a\"b\r\nInjected: x", "text/plain", Vec::new());
        f.file(&att);
        let text = body_text(&f.finish());
        assert!(!text.contains("a\"b"), "引号未转义：{text}");
        assert!(text.contains("a%22b"), "{text}");
        assert!(!text.contains("Injected: x\r\n"), "换行未转义：{text}");
    }

    #[test]
    fn content_type_matches_boundary() {
        let f = FormBuilder::new("XYZ");
        assert_eq!(f.content_type(), "multipart/form-data; boundary=XYZ");
    }

    #[test]
    fn boundaries_are_unique_per_call() {
        let a = make_boundary(1_700_000_000_000, 1);
        let b = make_boundary(1_700_000_000_000, 2);
        assert_ne!(a, b);
        assert!(a.starts_with(BOUNDARY_PREFIX));
    }

    #[test]
    fn mime_guess_covers_project_formats() {
        assert_eq!(mime_for("a.mp4"), "video/mp4");
        assert_eq!(mime_for("a.JPG"), "image/jpeg");
        assert_eq!(mime_for("a.srt"), "application/x-subrip");
        assert_eq!(mime_for("a.unknown"), "application/octet-stream");
        assert_eq!(mime_for("noext"), "application/octet-stream");
    }

    #[test]
    fn attachment_limits_match_platforms() {
        assert!(exceeds_limit(
            ChannelKind::Discord,
            DISCORD_ATTACHMENT_LIMIT + 1
        ));
        assert!(!exceeds_limit(
            ChannelKind::Discord,
            DISCORD_ATTACHMENT_LIMIT
        ));
        assert!(exceeds_limit(ChannelKind::Telegram, TELEGRAM_BOT_LIMIT + 1));
        assert!(!exceeds_limit(ChannelKind::Telegram, TELEGRAM_BOT_LIMIT));
        // 其它渠道不限制附件。
        assert!(!exceeds_limit(ChannelKind::Bark, u64::MAX));
    }

    #[test]
    fn too_large_message_names_both_sizes() {
        let e = too_large(ChannelKind::Discord, 12 * 1024 * 1024);
        assert_eq!(e.code(), "notify.rejected");
        let s = e.to_string();
        assert!(s.contains("12.0MB"), "{s}");
        assert!(s.contains("10.0MB"), "{s}");
        assert!(!e.is_retryable(), "超限不该重试");
    }

    #[test]
    fn human_bytes_is_readable() {
        assert_eq!(human_bytes(512), "512B");
        assert_eq!(human_bytes(2048), "2.0KB");
        assert_eq!(human_bytes(10 * 1024 * 1024), "10.0MB");
    }

    #[test]
    fn discord_payload_declares_attachment() {
        let base = serde_json::json!({"content": "hi"});
        let out = discord_payload_with_attachment(&base, "cover.jpg");
        assert_eq!(out["content"], "hi");
        assert_eq!(out["attachments"][0]["id"], "0");
        assert_eq!(out["attachments"][0]["filename"], "cover.jpg");
        // 原对象不被改动。
        assert!(base.get("attachments").is_none());
    }

    #[test]
    fn from_path_reads_file_and_guesses_mime() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cover.jpg");
        std::fs::write(&p, b"jpegdata").unwrap();
        let att = Attachment::from_path("files[0]", &p).unwrap();
        assert_eq!(att.file_name, "cover.jpg");
        assert_eq!(att.mime, "image/jpeg");
        assert_eq!(att.len(), 8);
        assert!(!att.is_empty());
    }

    #[test]
    fn constants_match_doc() {
        assert_eq!(DISCORD_ATTACHMENT_LIMIT, 10 * 1024 * 1024);
        assert_eq!(TELEGRAM_BOT_LIMIT, 2 * 1024 * 1024 * 1024);
        assert_eq!(DISCORD_JPEG_Q_START, 5);
        assert_eq!(DISCORD_JPEG_Q_END, 31);
    }
}
