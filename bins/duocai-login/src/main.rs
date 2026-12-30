//! 多彩登录命令行工具：设备池（3 组设备对）+ 游客登录 + 手机验证码账号登录。
//!
//! 用法：
//!   duocai-login --guest [--device 0..2] [--save]      游客登录（设备池选设备）
//!   duocai-login --sms <手机号> [--device N]            发验证码（sms_vcode_create）
//!   duocai-login --login <手机号> <验证码> [--device N] 账号验证码登录并落盘
//!   duocai-login --show-pool                            打印设备池（只显示 uuid 前缀）
//!   duocai-login --probe <path> --f1 a --f2 b --f3 c    任意登录类接口探测
//!   duocai-login --show-body                            打印登录 body 十六进制
//!
//! 账号登录必须与发码使用同一设备对：`--device N` 会先在 N 号设备上做一次游客登录
//! 并落盘身份，再用该身份的 jwt/apns/biz_token 打 `/login/sms_vcode_create` 与
//! `/login/mobile`。
use std::time::Duration;

use vigilrec_sources::adapters::duocai_agora::{
    identity, login_account, persist_identity, send_sms_code,
};
use vigilrec_sources::kiwi::{
    device_at, duocai_guest_login, duocai_guest_login_for, duocai_guest_login_with_uuid,
    identity_from_jwt, login_body, login_probe, DEVICE_POOL,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("失败: {e}");
        std::process::exit(1);
    }
}

fn pick_device(
    index: Option<usize>,
) -> Result<Option<vigilrec_sources::kiwi::DuocaiDevice>, String> {
    match index {
        None => Ok(None),
        Some(n) => device_at(n)
            .map(Some)
            .ok_or_else(|| format!("--device 超出设备池范围（0..{}）", DEVICE_POOL.len())),
    }
}

/// 指定设备时先在该设备上游客登录并落盘，保证后续发码/登录用同一设备对。
fn seed_device_identity(index: Option<usize>, timeout: Duration) -> Result<(), String> {
    let Some(dev) = pick_device(index)? else {
        return Ok(());
    };
    let id = duocai_guest_login_for(dev, timeout).map_err(|e| e.to_string())?;
    println!(
        "设备 #{} 游客身份就绪: user_id={} biz_token_len={}",
        index.unwrap_or(0),
        id.user_id,
        id.biz_token.len()
    );
    persist_identity(&id).map_err(|e| e.to_string())
}

fn run(args: &[String]) -> Result<(), String> {
    let mut path = String::new();
    let mut f1 = String::new();
    let mut f2 = String::new();
    let mut f3 = String::new();
    let mut save = false;
    let mut timeout = 12u64;
    let mut device: Option<usize> = None;
    let mut guest = false;
    let mut guest_uuid: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--guest" => guest = true,
            "--guest-uuid" => {
                guest_uuid = Some(need(args, i + 1)?);
                i += 1;
            }
            "--sms" | "--send-code" => {
                let m = need(args, i + 1)?;
                seed_device_identity(device, Duration::from_secs(timeout))?;
                print_account_identity()?;
                send_sms_code(&m).map_err(|e| e.to_string())?;
                println!("验证码已发送：{m}");
                return Ok(());
            }
            "--login" | "--login-mobile" | "--login-code" => {
                let m = need(args, i + 1)?;
                let code = need(args, i + 2)?;
                seed_device_identity(device, Duration::from_secs(timeout))?;
                print_account_identity()?;
                let id = login_account(&m, &code).map_err(|e| e.to_string())?;
                println!(
                    "account_login ok: user_id={} jwt_len={} biz_token_len={} kind={} apns_len={}",
                    id.user_id,
                    id.jwt.len(),
                    id.biz_token.len(),
                    id.kind,
                    id.apns.len()
                );
                if save {
                    println!("身份已自动落盘（账号身份 kind=member）");
                }
                return Ok(());
            }
            "--apns" => {
                let uuid = need(args, i + 1)?;
                let apns =
                    vigilrec_sources::kiwi::duocai_apns_for(&uuid).map_err(|e| e.to_string())?;
                println!("{uuid} -> {apns}");
                return Ok(());
            }
            "--show-pool" => {
                for (idx, dev) in DEVICE_POOL.iter().enumerate() {
                    println!(
                        "#{idx}: uuid={}… apns_len={}",
                        &dev.uuid[..8],
                        dev.apns.len()
                    );
                }
                return Ok(());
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
            "--show-body" => {
                let b = login_body(&f1, &f2, &f3);
                println!("{} 字节\n{}", b.len(), hex(&b));
                return Ok(());
            }
            "--save" => save = true,
            "--device" => {
                let n = need(args, i + 1)?
                    .parse::<usize>()
                    .map_err(|_| "--device 必须是整数序号".to_string())?;
                device = Some(n);
                i += 1;
            }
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

    if guest_uuid.is_some() || guest {
        let (id, note) = if let Some(uuid) = guest_uuid {
            let id = duocai_guest_login_with_uuid(&uuid, Duration::from_secs(timeout))
                .map_err(|e| e.to_string())?;
            (id, format!("uuid={uuid}"))
        } else {
            let dev = pick_device(device)?;
            let id = match dev {
                Some(d) => duocai_guest_login_for(d, Duration::from_secs(timeout))
                    .map_err(|e| e.to_string())?,
                None => {
                    duocai_guest_login(Duration::from_secs(timeout)).map_err(|e| e.to_string())?
                }
            };
            let note = if id.device_uuid.is_empty() {
                "pool".to_string()
            } else {
                format!("uuid={}", id.device_uuid)
            };
            (id, note)
        };
        println!(
            "guest_login ok ({note}): user_id={} jwt_len={} apns_len={} apns={} biz_token_len={}",
            id.user_id,
            id.jwt.len(),
            id.apns.len(),
            id.apns,
            id.biz_token.len()
        );
        if save {
            persist_identity(&id).map_err(|e| e.to_string())?;
            println!("已落盘身份 user_id={} kind={}", id.user_id, id.kind);
        }
        return Ok(());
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

fn print_account_identity() -> Result<(), String> {
    let id = identity().map_err(|e| e.to_string())?;
    println!(
        "当前身份: user_id={} kind={} apns_len={} jwt_len={} biz_token_len={}",
        id.user_id,
        id.kind,
        id.apns.len(),
        id.jwt.len(),
        id.biz_token.len()
    );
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
     duocai-login --guest [--device 0..2] [--save] [--timeout 秒]\n  \
     duocai-login --guest-uuid <deviceUUID> [--save] [--timeout 秒]\n  \
     duocai-login --apns <deviceUUID>\n  \
     duocai-login --sms <手机号> [--device 0..2]\n  \
     duocai-login --login <手机号> <验证码> [--device 0..2]\n  \
     duocai-login --show-pool\n  \
     duocai-login --probe <path> [--f1 a --f2 b --f3 c] [--save] [--timeout 秒]"
        .to_string()
}
