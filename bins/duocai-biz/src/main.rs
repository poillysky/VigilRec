//! 多彩业务接口调试器 —— 对应 Python 侧 `pure_biz.py`。
//!
//! 复用纯 Rust 的 kiwi 链路（8003 引导 → 9648 `/go/ws/chat` → `login/init`），
//! 但 **path / body / 入口节点** 全部由命令行给定，用来逆向下一个新接口。
//!
//! ```text
//! # 默认：节点池动态节点 + kiwi_go(0x1a8)
//! cargo run -p duocai-biz -- --path /room/list --body-hex 0800120604010474756931
//!
//! # 指定 route 与入口
//! cargo run -p duocai-biz -- --path /room/list --body-text '' --route kiwi_cdn \
//!     --host 36.158.250.17 --port 7955
//! ```
//!
//! 输出内层业务字节的 hex 与 UTF-8（lossy）两种视图。

use std::process::ExitCode;
use std::time::Duration;

use vigilrec_sources::adapters::duocai_agora;
use vigilrec_sources::kiwi::{raw_biz_call, ROUTE_ID_KIWI_CDN, ROUTE_ID_KIWI_GO};

const USAGE: &str = "\
duocai-biz —— 多彩业务接口调试

  --path <PATH>        业务 path，如 /room/list（必填）
  --body-text <TEXT>   body 按 UTF-8 文本
  --body-hex <HEX>     body 按十六进制（与 --body-text 二选一）
  --route <NAME>       kiwi_go | kiwi_cdn | 0x1a8 这类数字（默认 kiwi_go）
  --route-id <ID>      直接给服务路由 id
  --method <N>         WS 请求 method：1=GET 2=POST 3=PUT（默认 3）
  --host <IP>          强制入口 IP（默认走节点池动态节点）
  --port <PORT>        强制入口端口（配合 --host，默认 9648）
  --timeout <SECS>     超时秒数（默认 12）";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("失败: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut path = String::new();
    let mut body_text: Option<String> = None;
    let mut body_hex: Option<String> = None;
    let mut route: Option<String> = None;
    let mut route_id: Option<u32> = None;
    let mut method: i32 = 3;
    let mut host: Option<String> = None;
    let mut port: u16 = 9648;
    let mut timeout = Duration::from_secs(12);

    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} 缺少取值"));
        match flag.as_str() {
            "--path" => path = value()?,
            "--body-text" => body_text = Some(value()?),
            "--body-hex" => body_hex = Some(value()?),
            "--route" => route = Some(value()?),
            "--method" => {
                method = value()?
                    .parse::<i32>()
                    .map_err(|e| format!("--method 非法: {e}"))?;
            }
            "--route-id" => {
                route_id = Some(parse_u32(&value()?)?);
            }
            "--host" => host = Some(value()?),
            "--port" => {
                port = value()?
                    .parse::<u16>()
                    .map_err(|e| format!("--port 非法: {e}"))?;
            }
            "--timeout" => {
                let secs = value()?
                    .parse::<u64>()
                    .map_err(|e| format!("--timeout 非法: {e}"))?;
                timeout = Duration::from_secs(secs);
            }
            other => return Err(format!("未知参数 {other}\n\n{USAGE}")),
        }
    }

    if path.trim().is_empty() {
        return Err(format!("缺少 --path\n\n{USAGE}"));
    }
    let body = match (body_text, body_hex) {
        (Some(_), Some(_)) => return Err("--body-text 与 --body-hex 只能给一个".to_string()),
        (Some(t), None) => t.into_bytes(),
        (None, Some(h)) => hex_decode(&h)?,
        (None, None) => Vec::new(),
    };
    if let Some(r) = &route {
        route_id = Some(match r.as_str() {
            "kiwi_go" | "go" => ROUTE_ID_KIWI_GO,
            "kiwi_cdn" | "cdn" => ROUTE_ID_KIWI_CDN,
            other => parse_u32(other)?,
        });
    }
    let addr = match host {
        Some(h) => Some((h, port)),
        None => None,
    };

    let identity = duocai_agora::identity()
        .map_err(|e| format!("读取多彩身份失败（先点一次「游客登录」）: {e}"))?;
    // 持久 JWT 可能已失效（服务端 403）：与清单链路一致，失败就重登一次再试。
    let out = match raw_biz_call(
        &identity,
        &path,
        &body,
        route_id,
        addr.clone(),
        method,
        timeout,
    ) {
        Ok(v) => v,
        Err(first) => {
            eprintln!("首次调用失败（{first}），重登后重试…");
            let fresh = duocai_agora::relogin().map_err(|e| format!("多彩重登失败: {e}"))?;
            raw_biz_call(&fresh, &path, &body, route_id, addr, method, timeout)
                .map_err(|e| format!("重登后仍失败: {e}"))?
        }
    };

    println!("path: {path}");
    println!("bytes: {}", out.len());
    println!("hex: {}", hex_encode(&out));
    println!("utf8: {}", String::from_utf8_lossy(&out));
    Ok(())
}

fn parse_u32(s: &str) -> Result<u32, String> {
    let t = s.trim();
    let parsed = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => t.parse::<u32>(),
    };
    parsed.map_err(|e| format!("路由 id 非法 {s}: {e}"))
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if clean.len() % 2 != 0 {
        return Err("--body-hex 长度必须是偶数".to_string());
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    let bytes = clean.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let pair = std::str::from_utf8(&bytes[i..i + 2])
            .map_err(|e| format!("--body-hex 非 ASCII: {e}"))?;
        out.push(u8::from_str_radix(pair, 16).map_err(|e| format!("--body-hex 非法: {e}"))?);
    }
    Ok(out)
}

fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}
