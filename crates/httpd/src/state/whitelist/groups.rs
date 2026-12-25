//! 成组配置的白名单：告警整段、网络/代理特殊校验、域 Profile。
//!
//! 这三组都不是「一个字段一个简单赋值」：告警整段替换要按同下标沿用旧凭据，
//! 网络组要校验枚举与地址形态，域 Profile 是嵌套结构（标量 / 子结构 / 平台
//! 覆盖三层）。放在同一文件是因为它们共同点是**需要额外校验或整段处理**，
//! 而简单的标量赋值在 `scalars`。
//!
//! 返回 `Ok(Some(changed))` 表示命中并已写入，`Ok(None)` 表示路径不归本组。

use serde_json::Value;
use vigilrec_config::Config;

use super::{as_bool, as_i64, as_str, as_str_vec, FieldPath, UpdateError};

/// 告警配置整段替换（`POST /api/alert/config`）；未命中返回 `Ok(None)`。
pub(super) fn apply_alert(
    cfg: &mut Config,
    path: &FieldPath,
    field: &str,
    value: &Value,
) -> Result<Option<bool>, UpdateError> {
    // ── 告警配置整段替换（`POST /api/alert/config`） ─────────
    //
    // 渠道 `url`/`extra` 与 `alert.webhook` 都是凭据：`GET /api/config` 回来的是
    // `***`。整体替换按「同下标沿用旧值」处理掩码，避免用户只改 `min_interval`
    // 就把已配好的 token 覆盖成星号；新增渠道（下标越界）不允许填掩码。
    if path.matches(&[("alert", false)]) {
        let raw: vigilrec_config::AlertConfig =
            serde_json::from_value(value.clone()).map_err(|e| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("告警配置格式错误：{e}"),
            })?;
        if raw.min_interval < 0 {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: "去重窗口不得为负".into(),
            });
        }
        let old = cfg.alert.clone();
        let mut next = vigilrec_config::AlertConfig {
            webhook: if vigilrec_config::mask::is_masked(&raw.webhook) {
                old.webhook.clone()
            } else {
                raw.webhook
            },
            min_interval: raw.min_interval,
            notify_on: raw.notify_on,
            channels: Vec::with_capacity(raw.channels.len()),
        };
        for (i, ch) in raw.channels.into_iter().enumerate() {
            if ch.kind.trim().is_empty() || vigilrec_notify::ChannelKind::parse(&ch.kind).is_none()
            {
                return Err(UpdateError::BadValue {
                    field: field.to_string(),
                    msg: format!("未知渠道类型 `{}`", ch.kind),
                });
            }
            let prev = old.channels.get(i);
            next.channels.push(vigilrec_config::AlertChannel {
                kind: ch.kind,
                url: if vigilrec_config::mask::is_masked(&ch.url) {
                    prev.map(|p| p.url.clone()).unwrap_or_default()
                } else {
                    ch.url
                },
                extra: if vigilrec_config::mask::is_masked(&ch.extra) {
                    prev.map(|p| p.extra.clone()).unwrap_or_default()
                } else {
                    ch.extra
                },
            });
        }
        let changed = next != old;
        cfg.alert = next;
        return Ok(Some(changed));
    }
    Ok(None)
}

/// 网络 / 代理 / RPC 里需要额外校验的字段；未命中返回 `Ok(None)`。
pub(super) fn apply_special_fields(
    cfg: &mut Config,
    path: &FieldPath,
    field: &str,
    value: &Value,
) -> Result<Option<bool>, UpdateError> {
    // ── 少数需要额外校验的字段 ─────────────────────────────
    if path.matches(&[("proxy", false), ("platforms", false)]) {
        let want = as_str_vec(field, value)?;
        let old = cfg.proxy.platforms.clone();
        cfg.proxy.platforms = want;
        return Ok(Some(old != cfg.proxy.platforms));
    }
    if path.matches(&[("net", false), ("ech_hosts", false)]) {
        let want = as_str_vec(field, value)?;
        let old = cfg.net.ech_hosts.clone();
        cfg.net.ech_hosts = want;
        return Ok(Some(old != cfg.net.ech_hosts));
    }
    // 备份代理列表。空串元素在 `ProxyLegs::apply` 里会被跳过，但这里先剔掉：
    // 前端「加一行」按钮留的空行不该占一个备份位，否则 `proxy/status` 的
    // `backups` 计数会骗人（显示 2 条实际只有 1 条可用）。
    if path.matches(&[("net", false), ("proxy_backups", false)]) {
        let mut want: Vec<String> = as_str_vec(field, value)?
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let old = cfg.net.proxy_backups.clone();
        // 掩码回写还原：GET 已把备份代理的 userinfo 掩成 `***@`，用户增删/保存时
        // 若不还原就会把真实 `user:pass` 覆写成三个星号（与 `net.proxies.*` 同口径）。
        // 优先按「去掉 userinfo 后的 URL」匹配旧项（用户可能删行/重排），
        // 匹配不到再按同下标兜底；仍无法还原时拒绝写入，绝不落字面 `***`。
        for (idx, item) in want.iter_mut().enumerate() {
            if !vigilrec_config::mask::has_masked_userinfo(item) {
                continue;
            }
            let stripped = vigilrec_config::security::strip_userinfo(item);
            let matched = old
                .iter()
                .find(|o| vigilrec_config::security::strip_userinfo(o) == stripped)
                .or_else(|| old.get(idx));
            let restored =
                matched.and_then(|o| vigilrec_config::mask::restore_masked_proxy_userinfo(item, o));
            match restored {
                Some(v) => *item = v,
                None => {
                    return Err(UpdateError::BadValue {
                        field: field.to_string(),
                        msg: "备份代理含掩码凭据但找不到原配置，请重新填写完整代理 URL".into(),
                    });
                }
            }
        }
        cfg.net.proxy_backups = want;
        return Ok(Some(old != cfg.net.proxy_backups));
    }
    // 兜底策略：`direct`（代理全灭直连）/ `fail`（报错）。枚举，所以不用 simple!。
    //
    // 为什么不是 `simple!`：写进别的值会被 `validate` 拒，但那条错误不带
    // `field`，前端只能弹「配置非法」看不出是哪一项。在这里拦能给准 detail。
    if path.matches(&[("net", false), ("proxy_fallback", false)]) {
        let want = as_str(field, value)?.trim().to_string();
        if !matches!(want.as_str(), "direct" | "fail") {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: "只允许 direct / fail".into(),
            });
        }
        let old = std::mem::replace(&mut cfg.net.proxy_fallback, want);
        return Ok(Some(old != cfg.net.proxy_fallback));
    }
    // 分腿独立认证 `net.proxy_auth.<leg>.<username|password>`。
    //
    // 与 URL 内嵌 `socks5://user:pass@host:port` 并存，两者都给时以独立字段
    // 为准（`crates/config/src/model.rs` 的 `ProxyCredential` 注释）。密码含
    // `@` / `:` / `/` 时必须走这里——URL 里这些字符要百分号编码，手填极易错。
    //
    // 掩码回写必须忽略：`/api/config` 把已存的密码吐成 `***`，用户没改就保存
    // 会把它写回来，那等于把真实密码替换成三个星号。
    if let Some((leg, slot)) = path.matches_proxy_auth() {
        let want = as_str(field, value)?.to_string();
        if vigilrec_config::mask::is_masked(&want) {
            return Ok(Some(false));
        }
        let cred = match leg.as_str() {
            "api" => &mut cfg.net.proxy_auth.api,
            "cdn" => &mut cfg.net.proxy_auth.cdn,
            "browse" => &mut cfg.net.proxy_auth.browse,
            "upload" => &mut cfg.net.proxy_auth.upload,
            _ => unreachable!("matches_proxy_auth 只认四腿"),
        };
        let target = if slot == "username" {
            &mut cred.username
        } else {
            &mut cred.password
        };
        let old = std::mem::replace(target, want);
        return Ok(Some(old != *target));
    }
    if path.matches(&[("net", false), ("browser_profile", false)]) {
        let want = as_str(field, value)?.to_string();
        if !matches!(want.as_str(), "chrome" | "safari" | "firefox") {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: "只允许 chrome / safari / firefox".into(),
            });
        }
        let old = std::mem::replace(&mut cfg.net.browser_profile, want);
        return Ok(Some(old != cfg.net.browser_profile));
    }
    if path.matches(&[("rpc", false), ("bind", false)]) {
        let want = as_str(field, value)?.trim().to_string();
        if want.is_empty() {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: "监听地址不得为空".into(),
            });
        }
        let old = std::mem::replace(&mut cfg.rpc.bind, want);
        return Ok(Some(old != cfg.rpc.bind));
    }
    Ok(None)
}

/// 域 Profile（`07§4.1`）字段；未命中返回 `Ok(None)`。
pub(super) fn apply_profiles(
    cfg: &mut Config,
    path: &FieldPath,
    field: &str,
    value: &Value,
) -> Result<Option<bool>, UpdateError> {
    // ── 域 Profile（07§4.1） ────────────────────────────────
    //
    // 白名单逐字段列出而不是整段替换：profiles 里混着代理 URL 与 NSFW 策略，
    // 整段 PUT 会让一次「改轮询间隔」把别人的凭据覆盖掉。
    if path.segments.len() >= 3 && path.segments[0].0 == "profiles" && path.segments[1].1.is_none()
    {
        let id = path.segments[1].0.as_str();
        let cfg_profile = cfg
            .profiles
            .get_mut(id)
            .ok_or_else(|| UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("域 Profile `{id}` 不存在"),
            })?;

        // profiles.<id>.<标量>：域类型 / 基础轮询 / DAG 模板 / 存储根
        if path.segments.len() == 3 && path.segments[2].1.is_none() {
            match path.segments[2].0.as_str() {
                "kind" => {
                    let want = as_str(field, value)?;
                    let kind = match want {
                        "fsw" => vigilrec_config::DomainKind::Fsw,
                        "nsfw" => vigilrec_config::DomainKind::Nsfw,
                        _ => {
                            return Err(UpdateError::BadValue {
                                field: field.to_string(),
                                msg: "域类型只允许 fsw / nsfw".into(),
                            })
                        }
                    };
                    let old = std::mem::replace(&mut cfg_profile.kind, kind);
                    return Ok(Some(old != kind));
                }
                "poll_base_sec" => {
                    let want = as_i64(field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field: field.to_string(),
                            msg: "轮询间隔不得为负".into(),
                        });
                    }
                    let old = std::mem::replace(&mut cfg_profile.poll_base_sec, want);
                    return Ok(Some(old != want));
                }
                "pipeline_ref" => {
                    let want = as_str(field, value)?.to_string();
                    let old = std::mem::replace(&mut cfg_profile.pipeline_ref, want);
                    return Ok(Some(old != cfg_profile.pipeline_ref));
                }
                "storage_root" => {
                    let want = as_str(field, value)?.trim().to_string();
                    let old = std::mem::replace(&mut cfg_profile.storage_root, want);
                    return Ok(Some(old != cfg_profile.storage_root));
                }
                _ => {}
            }
        }

        // profiles.<id>.<子结构>.<字段>
        if path.segments.len() == 4 && path.segments[2].1.is_none() && path.segments[3].1.is_none()
        {
            let group = path.segments[2].0.as_str();
            let key = path.segments[3].0.as_str();
            match group {
                "probe_budget" => {
                    let want = as_i64(field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field: field.to_string(),
                            msg: "探测预算不得为负".into(),
                        });
                    }
                    let slot = match key {
                        "max_inflight" => &mut cfg_profile.probe_budget.max_inflight,
                        "min_interval_ms" => &mut cfg_profile.probe_budget.min_interval_ms,
                        _ => return Err(UpdateError::NotWritable(field.to_string())),
                    };
                    let old = std::mem::replace(slot, want);
                    return Ok(Some(old != want));
                }
                "disk_watermark" => {
                    let want = as_i64(field, value)?;
                    let slot = match key {
                        "warn_pct" => &mut cfg_profile.disk_watermark.warn_pct,
                        "stop_pct" => &mut cfg_profile.disk_watermark.stop_pct,
                        "reserve_bytes" => &mut cfg_profile.disk_watermark.reserve_bytes,
                        _ => return Err(UpdateError::NotWritable(field.to_string())),
                    };
                    if want < 0 || (key != "reserve_bytes" && want > 100) {
                        return Err(UpdateError::BadValue {
                            field: field.to_string(),
                            msg: "水位百分比必须在 0..100，预留字节不得为负".into(),
                        });
                    }
                    let old = std::mem::replace(slot, want);
                    return Ok(Some(old != want));
                }
                "retention" => {
                    let slot = match key {
                        "delete_suspect_first" => {
                            let want = as_bool(field, value)?;
                            let old = std::mem::replace(
                                &mut cfg_profile.retention.delete_suspect_first,
                                want,
                            );
                            return Ok(Some(old != want));
                        }
                        "max_retain_days" => &mut cfg_profile.retention.max_retain_days,
                        "max_total_gb" => &mut cfg_profile.retention.max_total_gb,
                        "max_items" => &mut cfg_profile.retention.max_items,
                        _ => return Err(UpdateError::NotWritable(field.to_string())),
                    };
                    let want = as_i64(field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field: field.to_string(),
                            msg: "留存阈值不得为负".into(),
                        });
                    }
                    let old = std::mem::replace(slot, want);
                    return Ok(Some(old != want));
                }
                "nsfw_guard" => match key {
                    "blur_radius" => {
                        let want = as_i64(field, value)?;
                        if !(0..=200).contains(&want) {
                            return Err(UpdateError::BadValue {
                                field: field.to_string(),
                                msg: "打码半径必须在 0..200".into(),
                            });
                        }
                        let old = std::mem::replace(&mut cfg_profile.nsfw_guard.blur_radius, want);
                        return Ok(Some(old != want));
                    }
                    "blur_thumbnails" | "skip_sensitive_frames" | "require_confirm" => {
                        let want = Some(as_bool(field, value)?);
                        let slot = match key {
                            "blur_thumbnails" => &mut cfg_profile.nsfw_guard.blur_thumbnails,
                            "skip_sensitive_frames" => {
                                &mut cfg_profile.nsfw_guard.skip_sensitive_frames
                            }
                            _ => &mut cfg_profile.nsfw_guard.require_confirm,
                        };
                        let old = std::mem::replace(slot, want);
                        return Ok(Some(old != want));
                    }
                    _ => return Err(UpdateError::NotWritable(field.to_string())),
                },
                _ => return Err(UpdateError::NotWritable(field.to_string())),
            }
        }

        // profiles.<id>.platform_proxies.<平台>.<腿>：P0-2 域级代理的写入口
        if path.segments.len() == 5
            && path.segments[2].0 == "platform_proxies"
            && path.segments[3].1.is_none()
            && path.segments[4].1.is_none()
        {
            let plat = path.segments[3].0.clone();
            let leg = path.segments[4].0.clone();
            if !matches!(leg.as_str(), "api" | "cdn" | "browse" | "upload") {
                return Err(UpdateError::NotWritable(field.to_string()));
            }
            let raw = as_str(field, value)?.trim().to_string();
            let old_value = cfg_profile
                .platform_proxies
                .get(&plat)
                .map(|g| match leg.as_str() {
                    "api" => g.api.clone(),
                    "cdn" => g.cdn.clone(),
                    "browse" => g.browse.clone(),
                    _ => g.upload.clone(),
                })
                .unwrap_or_default();
            // 掩码回写：保留旧 userinfo，只应用新 host/path。
            let want = vigilrec_config::mask::restore_masked_proxy_userinfo(&raw, &old_value)
                .unwrap_or(raw);
            if !want.is_empty() {
                let host = vigilrec_config::security::strip_userinfo(&want);
                if !host.contains("://") || host.split_once("://").is_none_or(|(_, h)| h.is_empty())
                {
                    return Err(UpdateError::BadValue {
                        field: field.to_string(),
                        msg: "代理地址必须是 `scheme://host[:port]`，留空表示直连".into(),
                    });
                }
            }
            let group = cfg_profile.platform_proxies.entry(plat).or_default();
            let slot = match leg.as_str() {
                "api" => &mut group.api,
                "cdn" => &mut group.cdn,
                "browse" => &mut group.browse,
                _ => &mut group.upload,
            };
            let old = std::mem::replace(slot, want);
            return Ok(Some(old != *slot));
        }

        // profiles.<id>.platform_overrides.<平台>.poll_base_sec：平台独立配置
        //
        // 与 platform_proxies 分开两段而不是合并成「按平台名分派」：两者的值是
        // 不同类型（String vs i64），合并后每个分支都要先判类型再解引用，
        // 出错时错误信息会变成「这个平台的这个字段不可写」，看不出是哪一类。
        if path.segments.len() == 5
            && path.segments[2].0 == "platform_overrides"
            && path.segments[3].1.is_none()
            && path.segments[4].1.is_none()
        {
            let key = path.segments[4].0.as_str();
            let plat = path.segments[3].0.clone();
            match key {
                "poll_base_sec" | "probe_max_inflight" | "probe_min_interval_ms" => {
                    let want = as_i64(field, value)?;
                    if want < 0 {
                        return Err(UpdateError::BadValue {
                            field: field.to_string(),
                            msg: "不得为负（0=跟随通用配置）".into(),
                        });
                    }
                    let ov = cfg_profile.platform_overrides.entry(plat).or_default();
                    let old = match key {
                        "poll_base_sec" => std::mem::replace(&mut ov.poll_base_sec, want),
                        "probe_max_inflight" => std::mem::replace(&mut ov.probe_max_inflight, want),
                        _ => std::mem::replace(&mut ov.probe_min_interval_ms, want),
                    };
                    return Ok(Some(old != want));
                }
                "storage_root" => {
                    let want = as_str(field, value)?.trim().to_string();
                    let ov = cfg_profile.platform_overrides.entry(plat).or_default();
                    let old = std::mem::replace(&mut ov.storage_root, want);
                    return Ok(Some(old != ov.storage_root));
                }
                // 站点类型是枚举：空串 = 清掉覆盖（跟随通用），`fsw`/`nsfw` = 平台独立。
                // 不用 serde 反序列化是因为这里只接受两个小写字面量，手写 match
                // 能把错误消息写成中文的「只接受 fsw / nsfw」，而不是 serde 的英文报错。
                "kind" => {
                    let raw = as_str(field, value)?.trim().to_ascii_lowercase();
                    let want = match raw.as_str() {
                        "" => None,
                        "fsw" => Some(vigilrec_config::DomainKind::Fsw),
                        "nsfw" => Some(vigilrec_config::DomainKind::Nsfw),
                        _ => {
                            return Err(UpdateError::BadValue {
                                field: field.to_string(),
                                msg: "只接受 fsw / nsfw（留空=跟随通用配置）".into(),
                            })
                        }
                    };
                    let ov = cfg_profile.platform_overrides.entry(plat).or_default();
                    let old = ov.kind;
                    ov.kind = want;
                    return Ok(Some(old != ov.kind));
                }
                _ => return Err(UpdateError::NotWritable(field.to_string())),
            }
        }

        return Err(UpdateError::NotWritable(field.to_string()));
    }
    Ok(None)
}
