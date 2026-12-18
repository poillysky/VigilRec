//! 平台字段白名单：`platforms_cfg.<平台 id>.<字段>`。
//!
//! 平台段的所有写入都先确保条目存在（[`platform_mut`]）：`config.yml` 出厂是
//! `platforms_cfg: {}`，用户第一次在界面上开某个平台时，这里若直接 `get_mut`
//! 会报「未知平台」，等于所有平台都不可配置——而平台在能力矩阵里是存在的，
//! 只是配置里还没实例化。矩阵没登记的平台仍拒绝，否则前端能凭一次 PUT 往
//! 配置里塞任意 key。
//!
//! 返回 `Ok(Some(changed))` 表示命中并已写入，`Ok(None)` 表示路径不归本组。

use serde_json::Value;
use vigilrec_config::Config;

use super::{as_bool, as_str, FieldPath, UpdateError};

/// 取（必要时创建）某个平台的配置条目。
///
/// **只有能力矩阵登记过的平台才允许创建**——矩阵是平台集合的唯一权威，
/// 放开任意 key 等于让前端凭一次 PUT 往配置里塞 `mouflon_keys` 之类的内部开关。
fn platform_mut<'a>(
    cfg: &'a mut Config,
    id: &str,
    field: &str,
) -> Result<&'a mut vigilrec_config::PlatformConfig, UpdateError> {
    if !cfg.platforms_cfg.contains_key(id) {
        if vigilrec_sources::capability::find(id).is_none()
            && !vigilrec_sources::plugin::global_known(id)
        {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("未知平台 `{id}`"),
            });
        }
        cfg.platforms_cfg
            .insert(id.to_string(), vigilrec_config::PlatformConfig::default());
    }
    cfg.platforms_cfg
        .get_mut(id)
        .ok_or_else(|| UpdateError::BadValue {
            field: field.to_string(),
            msg: format!("未知平台 `{id}`"),
        })
}

/// 平台字段写入；未命中返回 `Ok(None)`。
pub(super) fn apply_platform_fields(
    cfg: &mut Config,
    path: &FieldPath,
    field: &str,
    value: &Value,
) -> Result<Option<bool>, UpdateError> {
    if let Some(key) = path.matches_platform("enabled") {
        let want = as_bool(field, value)?;
        let p = platform_mut(cfg, &key, field)?;
        let old = p.enabled;
        p.enabled = want;
        return Ok(Some(old != want));
    }
    if let Some(key) = path.matches_platform("use_proxy") {
        let want = as_bool(field, value)?;
        let p = platform_mut(cfg, &key, field)?;
        let old = p.use_proxy;
        p.use_proxy = want;
        return Ok(Some(old != want));
    }
    if let Some(key) = path.matches_platform("preferred_codec") {
        let want = as_str(field, value)?.to_string();
        let p = platform_mut(cfg, &key, field)?;
        let old = std::mem::replace(&mut p.preferred_codec, want);
        return Ok(Some(old != p.preferred_codec));
    }
    // 聚合平台子平台代理覆盖：`platforms_cfg.<id>.sub_proxies`。
    //
    // 它不是能力矩阵里的普通字段（值是 `{子平台号: true/false}` 而不是字符串，
    // 前端由「子平台代理」二级弹窗整体提交），所以必须单独做类型化解析；
    // 否则会掉进下面的 `extra` 分支，被当成未声明 key 拒绝，表现为「弹窗怎么都
    // 保存不了」。
    if let Some(key) = path.matches_platform("sub_proxies") {
        let map: std::collections::BTreeMap<String, bool> = serde_json::from_value(value.clone())
            .map_err(|e| UpdateError::BadValue {
            field: field.to_string(),
            msg: format!("子平台代理需要 `{{\"子平台号\": true/false}}` 形式：{e}"),
        })?;
        // 键是鲍鱼子平台编号（纯数字）。收紧形态，避免这个口子被用来往配置里
        // 塞任意 key。
        if let Some(bad) = map
            .keys()
            .find(|k| k.is_empty() || !k.chars().all(|c| c.is_ascii_digit()))
        {
            return Err(UpdateError::BadValue {
                field: field.to_string(),
                msg: format!("非法子平台编号 `{bad}`"),
            });
        }
        let p = platform_mut(cfg, &key, field)?;
        let old = std::mem::replace(&mut p.sub_proxies, map);
        return Ok(Some(old != p.sub_proxies));
    }

    // 平台字符串字段（含凭据）：`username`/`password`/`cookie`/`language`。
    //
    // 这几项在能力矩阵里是**普通文本字段**（`PlatformField::text`），前端按
    // 同一套控件渲染，所以后端也必须允许写入——否则「填了账号密码点保存」
    // 会得到 403，用户只能去手改 `config.yml`，而红线 4 要求配置只有一个
    // 入口。凭据能写进来不等于能读回去：`GET /api/config` 永远走 `masked()`。
    //
    // 掩码回写必须拦：前端拿到的是 `***`（旧版服务端可能为 `ab***yz`），原样提交回来会把真实凭据覆盖成
    // 星号（与整份替换同一个事故，只是范围小一点）。
    for slot in ["username", "password", "cookie", "language"] {
        if let Some(key) = path.matches_platform(slot) {
            let want = as_str(field, value)?.to_string();
            // 掩码回写在这里是**静默无操作**，与路由层的 `skipped: masked`
            // 同义：前端拿到的就是整段 `***`，提交回来不该被当成新值。
            // 判据用 `is_masked` 而不是 `== MASK_TOKEN`，因为密码框预填的
            // 是带首尾的形态。
            if vigilrec_config::mask::is_masked(&want) {
                return Ok(Some(false));
            }
            // 平台 Cookie 的部分掩码（含 `⋯`）回写同样是**静默无操作**：
            // 前端展示的就是中间打码后的串，原样提交回来不能把真值覆盖成掩码。
            if slot == "cookie" && vigilrec_config::mask::is_partial_mask(&want) {
                return Ok(Some(false));
            }
            let p = platform_mut(cfg, &key, field)?;
            let target = match slot {
                "username" => &mut p.username,
                "password" => &mut p.password,
                "cookie" => &mut p.cookie,
                _ => &mut p.language,
            };
            let old = std::mem::replace(target, want);
            return Ok(Some(old != *target));
        }
    }

    // 能力矩阵声明的其余平台字段（`douyin.quality`、`agora.app_id`…）落 `extra`。
    //
    // 落点是 `extra` 而不是给 `PlatformConfig` 加字段：矩阵是开放集合，每加
    // 一个平台就往结构体里塞一个字段会让配置结构随平台数量膨胀，且旧
    // `config.yml` 无法表达。`extra` 本来就是「平台私有参数」的容器，
    // 适配器按 key 取值（如 stripchat 的 `preferred_resolution`）。
    //
    // 只允许写矩阵**声明过**的 key：`extra` 会被适配器当作可信参数读，
    // 放开任意 key 等于让前端能改 `mouflon_keys` 这类内部开关。
    if let Some((id, key)) = path.split_platform_field() {
        let declared = vigilrec_sources::capability::find(&id)
            .is_some_and(|cap| cap.fields.iter().any(|f| f.key == key));
        if declared {
            let want = as_str(field, value)?.to_string();
            if vigilrec_config::mask::is_masked(&want) {
                return Ok(Some(false));
            }
            let p = platform_mut(cfg, &id, field)?;
            let old = p.extra.insert(key, want.clone());
            return Ok(Some(old.as_deref() != Some(want.as_str())));
        }
    }

    Ok(None)
}
