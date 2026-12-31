use super::{AccountSnapshot, CookieAccountInfo, CookieCheckOutcome, LoginOutcome};
use crate::adapter::AdapterCtx;
use crate::adapters::baoyu::{Baoyu, TokenState};
use crate::adapters::duocai;
use crate::error::SourceError;

/// 查询登录态；不支持查询的平台返回能力位 + 默认空态，不触发网络。
pub async fn account_state(
    ctx: &AdapterCtx,
    platform: &str,
) -> Result<AccountSnapshot, SourceError> {
    let caps = crate::capability::account_caps(platform);
    let mut snap = AccountSnapshot {
        state_supported: caps.state,
        login_supported: caps.login,
        guest_supported: caps.guest,
        credential_login: caps.credential,
        kind: "none".into(),
        label: String::new(),
        ..Default::default()
    };
    if !caps.state {
        return Ok(snap);
    }
    match platform {
        "baoyu" | "duocai" => {
            let st = if platform == "baoyu" {
                Baoyu::token_state(ctx).await?
            } else {
                duocai::DuoCai::token_state(ctx).await?
            };
            apply_token_state(&mut snap, &st);
            if platform == "duocai" {
                snap.mobile = duocai::DuoCai::account_mobile();
            }
            if platform == "baoyu" {
                if snap.kind == "member" || snap.kind == "guest" {
                    if let Some(p) = Baoyu::account_profile(ctx, st.active).await {
                        snap.member_expire_at = p.expire_at;
                        snap.member_days = p.vip_days;
                        snap.is_vip = p.is_vip;
                        snap.view_times = p.view_times;
                    }
                }
                if snap.kind == "guest" {
                    snap.detail =
                        format!("换号 {} 次", crate::adapters::baoyu::today_reswitch_count());
                }
            }
        }
        "pandatv" => {
            let st = crate::adapters::pandatv::login_state(ctx).await;
            snap.net_fail = st.net_fail;
            snap.is_login = st.is_login && !st.net_fail;
            if st.net_fail {
                snap.kind = "unknown".into();
                snap.label = "检查失败".into();
            } else if !st.is_login {
                snap.kind = "none".into();
                snap.label = "未登录".into();
            } else {
                snap.kind = "user".into();
                snap.label = if st.is_adult {
                    "已登录 · 19+".into()
                } else {
                    "已登录 · 未 19+ 认证".into()
                };
            }
        }
        "soop" => {
            let st = crate::adapters::soop::login_state(ctx).await;
            snap.net_fail = st.net_fail;
            snap.is_login = st.is_login && !st.net_fail;
            if st.net_fail {
                snap.kind = "unknown".into();
                snap.label = "检查失败".into();
            } else if !st.is_login {
                snap.kind = "none".into();
                snap.label = "未登录".into();
            } else {
                snap.kind = "user".into();
                snap.label = "已登录".into();
                snap.detail = if !st.nick.is_empty() {
                    st.nick
                } else {
                    st.login_id
                };
            }
        }
        _ => {}
    }
    Ok(snap)
}

fn apply_token_state(snap: &mut AccountSnapshot, st: &TokenState) {
    match st.active {
        "member" => {
            snap.is_login = true;
            snap.kind = "member".into();
            snap.label = "账号已登录".into();
        }
        "guest" => {
            snap.is_login = true;
            snap.kind = "guest".into();
            snap.label = "游客模式".into();
        }
        _ => {
            snap.is_login = false;
            snap.kind = "none".into();
            snap.label = "未登录".into();
        }
    }
}

pub async fn account_login(ctx: &AdapterCtx, platform: &str) -> Result<LoginOutcome, SourceError> {
    match platform {
        "baoyu" => {
            let ok = Baoyu::login_now(ctx).await?;
            Ok(LoginOutcome {
                ok,
                message: if ok {
                    "账号登录成功，token 已缓存复用".into()
                } else {
                    "登录未成功".into()
                },
            })
        }
        "duocai" => Err(SourceError::Unsupported(
            "多彩账号登录需要手机号与验证码（POST /api/platforms/duocai/sms 发码，再 POST /api/platforms/duocai/login {mobile,code}）".into(),
        )),
        "pandatv" => Ok(match crate::adapters::pandatv::force_login(ctx).await {
            Ok(_) => match crate::adapters::pandatv::login_state(ctx).await {
                s if s.net_fail => LoginOutcome {
                    ok: true,
                    message: "登录成功（登录态核对失败，稍后自动重试）".into(),
                },
                s if s.is_adult => LoginOutcome {
                    ok: true,
                    message: "登录成功，已通过 19+ 认证".into(),
                },
                _ => LoginOutcome {
                    ok: true,
                    message: "登录成功，但账号未通过 19+ 认证，成人房不可见".into(),
                },
            },
            Err(e) => LoginOutcome {
                ok: false,
                message: e.to_string(),
            },
        }),
        "soop" => Ok(match crate::adapters::soop::force_login(ctx).await {
            Ok(s) => {
                let who = if s.nick.is_empty() {
                    s.login_id.clone()
                } else {
                    s.nick.clone()
                };
                LoginOutcome {
                    ok: true,
                    message: if s.net_fail {
                        "登录成功（登录态核对失败，稍后自动重试）".into()
                    } else if who.is_empty() {
                        "登录成功".into()
                    } else {
                        format!("登录成功：{who}")
                    },
                }
            }
            Err(e) => LoginOutcome {
                ok: false,
                message: e.to_string(),
            },
        }),
        _ => Err(SourceError::Unsupported(format!(
            "平台 {platform} 不支持账号登录"
        ))),
    }
}

pub async fn account_guest(ctx: &AdapterCtx, platform: &str) -> Result<LoginOutcome, SourceError> {
    match platform {
        "baoyu" => {
            let ok = Baoyu::guest_login_now(ctx).await?;
            Ok(LoginOutcome {
                ok,
                message: if ok {
                    "游客登录成功，token 已缓存（30 分钟）".into()
                } else {
                    "游客登录未成功".into()
                },
            })
        }
        "duocai" => {
            let ok = duocai::DuoCai::guest_login_now(ctx).await?;
            Ok(LoginOutcome {
                ok,
                message: if ok {
                    "游客登录成功，身份已持久化".into()
                } else {
                    "游客登录未成功".into()
                },
            })
        }
        _ => Err(SourceError::Unsupported(format!(
            "平台 {platform} 不支持游客登录"
        ))),
    }
}

/// 手动换新机：生成全新随机设备号并切换游客身份（目前仅多彩支持）。
pub async fn account_new_device(
    ctx: &AdapterCtx,
    platform: &str,
) -> Result<LoginOutcome, SourceError> {
    match platform {
        "duocai" => {
            let id = duocai::DuoCai::rotate_device_now(ctx).await?;
            Ok(LoginOutcome {
                ok: true,
                message: format!("已切换新机（新设备 uid={}）", id.user_id),
            })
        }
        _ => Err(SourceError::Unsupported(format!(
            "平台 {platform} 不支持换新机"
        ))),
    }
}

/// 逐条校验多账号 Cookie 并检测余额（目前 stripchat 支持）。
pub async fn account_cookie_check(
    ctx: &AdapterCtx,
    platform: &str,
) -> Result<CookieCheckOutcome, SourceError> {
    match platform {
        "stripchat" => {
            let accounts = crate::adapters::stripchat::check_cookies(ctx).await?;
            let total = accounts.len();
            let valid = accounts.iter().filter(|a| a.valid).count();
            let message = if total == 0 {
                "未配置 Cookie".to_string()
            } else {
                format!("校验完成：有效 {valid} / 共 {total}")
            };
            Ok(CookieCheckOutcome {
                ok: valid > 0,
                message,
                accounts: accounts
                    .into_iter()
                    .map(|a| CookieAccountInfo {
                        index: a.index,
                        user_id: a.user_id,
                        username: a.username,
                        coins: a.coins,
                        valid: a.valid,
                        error: a.error,
                    })
                    .collect(),
            })
        }
        _ => Err(SourceError::Unsupported(format!(
            "平台 {platform} 不支持 Cookie 检测"
        ))),
    }
}

/// 发登录短信验证码（目前仅多彩账号验证码登录使用）。
pub async fn account_sms_code(
    ctx: &AdapterCtx,
    platform: &str,
    mobile: &str,
) -> Result<LoginOutcome, SourceError> {
    match platform {
        "duocai" => {
            duocai::DuoCai::send_sms_code(ctx, mobile.to_string()).await?;
            Ok(LoginOutcome {
                ok: true,
                message: format!("验证码已发送：{mobile}"),
            })
        }
        _ => Err(SourceError::Unsupported(format!(
            "平台 {platform} 不支持短信验证码登录"
        ))),
    }
}

/// 账号验证码登录（目前仅多彩）。
pub async fn account_login_code(
    ctx: &AdapterCtx,
    platform: &str,
    mobile: &str,
    code: &str,
) -> Result<LoginOutcome, SourceError> {
    match platform {
        "duocai" => {
            let id = duocai::DuoCai::login_account_now(ctx, mobile.to_string(), code.to_string())
                .await?;
            Ok(LoginOutcome {
                ok: true,
                message: format!("账号登录成功：uid={}", id.user_id),
            })
        }
        _ => Err(SourceError::Unsupported(format!(
            "平台 {platform} 不支持短信验证码登录"
        ))),
    }
}
