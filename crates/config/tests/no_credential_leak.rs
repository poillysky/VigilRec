//! L0-14 凭据不落日志 / 不进 Debug 明文的守护测试。
//!
//! 对齐 01§8 红线「凭据只放本地 config.yml / data/，禁止进日志、事件、文档、git」。
//! 这里从两个角度守护：
//!   1. `Config::masked()` 脱敏后，任何序列化/调试输出都不含凭据明文；
//!   2. 对凭据字段直接 `format!("{:?}")` 也不应泄露（若未来给字段加了明文 Debug，本测试会失败报警）。

use vigilrec_config::Config;

/// 构造一份含敏感凭据的配置。
fn config_with_secrets() -> Config {
    let yaml = r#"
proxy:
  url: "http://user:SUPERSECRETPROXYPASS@proxy.example:8080"
  platforms: ["stripchat", "chaturbate"]
platforms_cfg:
  stripchat:
    enabled: true
    username: "MYUSER"
    password: "PLAINTEXTPASSWORD123"
    cookie: "SESSION_TOKEN_ABCDEF"
    extra:
      token: "EXTRA_TOKEN_ZZZ"
agora:
  app_id: "APPID_123456"
  token: "AGORA_SECRET_TOKEN"
mouflon:
  auth_token: "MOUFLON_AUTH_SECRET"
alert:
  webhook: "https://hooks.example/WH_SECRET_999"
"#;
    vigilrec_config::from_str(yaml).expect("解析测试配置")
}

#[test]
fn masked_config_serialization_has_no_plaintext_secrets() {
    let cfg = config_with_secrets().masked();
    let yaml = serde_yaml::to_string(&cfg).expect("序列化 masked");

    // 这些明文绝不能出现在脱敏后的序列化结果里
    for secret in [
        "PLAINTEXTPASSWORD123",
        "SESSION_TOKEN_ABCDEF",
        "EXTRA_TOKEN_ZZZ",
        "AGORA_SECRET_TOKEN",
        "MOUFLON_AUTH_SECRET",
        "WH_SECRET_999",
        "SUPERSECRETPROXYPASS",
    ] {
        assert!(
            !yaml.contains(secret),
            "脱敏序列化泄露凭据明文: {secret}\n---\n{yaml}"
        );
    }
}

#[test]
fn masked_config_debug_has_no_plaintext_secrets() {
    let cfg = config_with_secrets().masked();
    let dbg = format!("{cfg:?}");
    for secret in [
        "PLAINTEXTPASSWORD123",
        "SESSION_TOKEN_ABCDEF",
        "AGORA_SECRET_TOKEN",
        "MOUFLON_AUTH_SECRET",
        "SUPERSECRETPROXYPASS",
    ] {
        assert!(!dbg.contains(secret), "Debug 输出泄露凭据明文: {secret}");
    }
}

#[test]
fn platform_password_field_itself_is_masked_on_clone() {
    // 直接验证 platform 的 password 字段在 masked 后不是原文
    let cfg = config_with_secrets().masked();
    let sc = cfg
        .platforms_cfg
        .get("stripchat")
        .expect("stripchat 段存在");
    assert_ne!(sc.password.as_str(), "PLAINTEXTPASSWORD123");
    assert_ne!(sc.cookie.as_str(), "SESSION_TOKEN_ABCDEF");
}

// ============ L0-6 / L0-14：日志文本层脱敏 ============

use std::io::Write;
use std::sync::{Arc, Mutex};

use vigilrec_config::obs::RedactingWriter;
use vigilrec_config::security::{redact_line, redact_userinfo, redact_value};

/// 测试用共享缓冲区：writer 写进去，测试从外面读出来断言。
#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Shared {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().expect("lock").clone()).expect("utf8")
    }
}

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn redact_line_hides_console_key_value() {
    let line = r#"INFO password=PLAINTEXTPASSWORD123 cookie=SESSION_TOKEN_ABCDEF room=x"#;
    let out = redact_line(line);
    assert!(!out.contains("PLAINTEXTPASSWORD123"), "{out}");
    assert!(!out.contains("SESSION_TOKEN_ABCDEF"), "{out}");
    assert!(out.contains("password=***"), "{out}");
    assert!(out.contains("cookie=***"), "{out}");
    assert!(out.contains("room=x"), "非敏感字段不能误伤: {out}");
}

#[test]
fn redact_line_hides_json_quoted_key_value() {
    // 文件 layer 是 JSON：键名与值都被引号包着，且值后面是引号不是空白。
    let line =
        r#"{"fields":{"password":"PLAINTEXTPASSWORD123","token":"AGORA_SECRET_TOKEN","room":"x"}}"#;
    let out = redact_line(line);
    assert!(!out.contains("PLAINTEXTPASSWORD123"), "{out}");
    assert!(!out.contains("AGORA_SECRET_TOKEN"), "{out}");
    assert!(out.contains(r#""password":"***""#), "{out}");
    assert!(out.contains(r#""room":"x""#), "非敏感字段不能误伤: {out}");
}

#[test]
fn redact_line_hides_secrets_nested_inside_json_string_values() {
    // 日志里的 error/url 字段值本身可能是带 query 的 URL；顶层键不敏感，
    // 但值里的 control_token / token 必须脱敏（否则 FC2 JWT 会落盘）。
    let line = r#"{"fields":{"error":"WS 握手失败: https://us-west-1-media-worker.live.fc2.com/control/channels/1?control_token=JWT_SECRET_ABC&x=1","url":"https://h/p.m3u8?token=URL_SECRET_XYZ&a=1"}}"#;
    let out = redact_line(line);
    assert!(!out.contains("JWT_SECRET_ABC"), "{out}");
    assert!(!out.contains("URL_SECRET_XYZ"), "{out}");
    assert!(out.contains("control_token=***"), "{out}");
    assert!(out.contains("token=***"), "{out}");
    assert!(
        out.contains("x=1") && out.contains("a=1"),
        "非敏感参数不能误伤: {out}"
    );
}

#[test]
fn redact_line_hides_url_query_secrets_in_console_values() {
    let line = "INFO connect error=请求失败: https://h/c?token=CONSOLE_SECRET_123&room=x";
    let out = redact_line(line);
    assert!(!out.contains("CONSOLE_SECRET_123"), "{out}");
    assert!(out.contains("token=***"), "{out}");
    assert!(out.contains("room=x"), "非敏感参数不能误伤: {out}");
}

#[test]
fn redact_userinfo_hides_proxy_credentials_in_plain_text() {
    let line = "connect http://user:SUPERSECRETPROXYPASS@proxy.example:8080 failed";
    let out = redact_userinfo(line);
    assert!(!out.contains("SUPERSECRETPROXYPASS"), "{out}");
    assert!(!out.contains("user:"), "{out}");
    assert!(out.contains("***@proxy.example:8080"), "{out}");
}

#[test]
fn redact_value_hides_whole_value_for_sensitive_field_name() {
    // message 字段里塞了 `password=…`，字段名判不出来，但整段打码兜住。
    let out = redact_value("password", "password=PLAINTEXTPASSWORD123");
    assert_eq!(out, "***");
    assert_eq!(
        redact_value("url", "http://127.0.0.1:8080"),
        "http://127.0.0.1:8080"
    );
}

#[test]
fn log_writer_scrubs_every_line_before_forwarding() {
    let sink = Shared::new();
    {
        let mut writer = RedactingWriter::new(sink.clone());
        // 模拟 tracing 一次事件分多次 write；只有凑够 \n 才放行。
        writer
            .write_all(b"INFO password=PLAINTEXTPASSWORD123 url=http://u:SUPERSECRETPROXYPASS@proxy.example:8080\n")
            .expect("write");
        writer
            .write_all(
                br#"{"fields":{"token":"AGORA_SECRET_TOKEN","room":"x"}}
"#,
            )
            .expect("write");
        writer.flush().expect("flush");
    }

    let out = sink.text();
    for secret in [
        "PLAINTEXTPASSWORD123",
        "SUPERSECRETPROXYPASS",
        "AGORA_SECRET_TOKEN",
    ] {
        assert!(
            !out.contains(secret),
            "日志 writer 泄露凭据 {secret}\n{out}"
        );
    }
    assert!(out.contains("password=***"), "{out}");
    assert!(out.contains("***@proxy.example:8080"), "{out}");
    assert!(out.contains(r#""token":"***""#), "{out}");
    assert!(out.contains(r#""room":"x""#), "非敏感字段被误伤: {out}");
}
