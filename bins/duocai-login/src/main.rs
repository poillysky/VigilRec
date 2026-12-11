//! 多彩手机号+验证码登录探针。
//!
//! 三条用法：
//!   duocai-login --sms 19205268671                 发验证码（`/login/sms_vcode_create`）
//!   duocai-login --login 19205268671 123456        提交验证码（`/login/mobile`），成功即落盘
//!   duocai-login --probe /login/risk_check --f1 a   任意登录类接口探测
//!
//! 登录 body 与游客登录同一份 protobuf，只是 f1/f2/f3 有值；字段语义靠实测确定，
//! 所以这里把 f1/f2/f3 全部开放成参数，避免多次发短信试错。
use std::time::Duration;
use vigilrec_sources::adapters::duocai_agora::{identity, persist_identity};
use vigilrec_sources::kiwi::{
    identity_from_jwt, login_body, login_mobile, login_probe, sms_vcode_send,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("失败: {e}");
        std::process::exit(1);
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let mut path = String::new();
    let mut f1 = String::new();
    let mut f2 = String::new();
    let mut f3 = String::new();
    let mut save = false;
    let mut timeout = 12u64;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--sms" => {
                path = "/login/sms_vcode_create".into();
                f1 = need(args, i + 1)?;
                i += 1;
            }
            "--login" => {
                path = "/login/mobile".into();
                f1 = need(args, i + 1)?;
                f2 = need(args, i + 2)?;
                i += 2;
            }
            "--probe" => {
                path = need(args, i + 1)?;
                i += 1;
            }
            "--f1" => {
                f1 = need(args, i + 1)?;
                i += 1;
            }
            "--f2" => {
                f2 = need(args, i + 1)?;
                i += 1;
            }
            "--f3" => {
                f3 = need(args, i + 1)?;
                i += 1;
            }
            "--send-code" => {
                let m = need(args, i + 1)?;
                let id = identity().map_err(|e| e.to_string())?;
                let apns = std::env::var("DUOCAI_APNS").unwrap_or_else(|_| id.apns.clone());
                let body = sms_vcode_send(&m, &id.jwt, &apns, Duration::from_secs(timeout))
                    .map_err(|e| e.to_string())?;
                println!("响应 {} 字节", body.len());
                println!("hex: {}", hex(&body[..body.len().min(96)]));
                println!("utf8: {}", String::from_utf8_lossy(&body));
                return Ok(());
            }
            "--login-mobile" => {
                let m = need(args, i + 1)?;
                let code = need(args, i + 2)?;
                let id = identity().map_err(|e| e.to_string())?;
                let apns = std::env::var("DUOCAI_APNS").unwrap_or_else(|_| id.apns.clone());
                let body = login_mobile(&m, &code, &id.jwt, &apns, Duration::from_secs(timeout))
                    .map_err(|e| e.to_string())?;
                println!("响应 {} 字节", body.len());
                println!("hex: {}", hex(&body[..body.len().min(96)]));
                println!("utf8: {}", String::from_utf8_lossy(&body));
                return Ok(());
            }
            "--show-body" => {
                let b = login_body(&f1, &f2, &f3);
                println!("{} 字节\n{}", b.len(), hex(&b));
                return Ok(());
            }
            "--save" => save = true,
            "--timeout" => {
                timeout = need(args, i + 1)?
                    .parse()
                    .map_err(|_| "timeout 必须是整数秒".to_string())?;
                i += 1;
            }
            other => return Err(format!("未知参数 {other}\n{}", usage())),
        }
        i += 1;
    }

    if path.is_empty() {
        return Err(usage());
    }

    println!("path={path} f1={f1} f2={f2} f3={f3}");
    let (body, jwt) = login_probe(&path, &f1, &f2, &f3, Duration::from_secs(timeout))
        .map_err(|e| e.to_string())?;

    println!("响应 {} 字节", body.len());
    let head = &body[..body.len().min(96)];
    println!("hex: {}", hex(head));
    println!(
        "utf8: {}",
        String::from_utf8_lossy(&body[..body.len().min(800)])
    );

    match jwt {
        Some(j) => {
            println!("JWT: {}…（{}B）", &j[..j.len().min(32)], j.len());
            if save {
                let id = identity_from_jwt(&j);
                persist_identity(&id).map_err(|e| e.to_string())?;
                println!("已落盘身份 user_id={}", id.user_id);
            }
        }
        None => println!("响应中无 JWT"),
    }
    Ok(())
}

fn need(args: &[String], i: usize) -> Result<String, String> {
    args.get(i)
        .cloned()
        .ok_or_else(|| format!("缺少参数值\n{}", usage()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn usage() -> String {
    "用法:\n  \
     duocai-login --sms <手机号>\n  \
     duocai-login --login <手机号> <验证码> [--save]\n  \
     duocai-login --probe <path> [--f1 a --f2 b --f3 c] [--save] [--timeout 秒]"
        .to_string()
}
