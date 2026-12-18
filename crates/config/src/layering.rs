//! 配置分层与归属（04§12.4）+ 控制台设置分组 IA（04§12.5）+ 旧字段映射（04§12.6）。
//!
//! 这三块是「口径」而非运行态逻辑：本模块把它们**编码成可测试的常量/函数**，
//! 让实现层（前端 IA、迁移脚本、各 crate 读取方）有唯一机器可读来源，避免文档漂移。
//! 主配置**不含任何旧字段**——旧字段只在此处留档供迁移脚本参考，不进入 `model`。

// ==================== L0-11 配置分层与归属 ====================

/// 配置段所属层（对齐 §12.4 三层归属：平台接入 / 取流协议 / 容器落盘 等）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigLayer {
    /// 域策略：FSW/NSFW 的代理/留存/水位/打码（横切，不属于任何平台）。
    Domain,
    /// 平台接入：只放接入信息。
    Platform,
    /// 出站网络。
    Egress,
    /// 录制策略（通用）。
    RecordPolicy,
    /// 取流协议专属（HLS/FLV/WebRTC）。
    Protocol,
    /// 容器落盘。
    Container,
    /// 后处理。
    Post,
    /// 系统运维。
    Ops,
}

/// 一个配置段的归属描述。
#[derive(Debug, Clone, Copy)]
pub struct SegmentOwnership {
    /// 段路径前缀（如 `platforms_cfg.*`、`recorder.*`、`record.*`）。
    pub prefix: &'static str,
    pub layer: ConfigLayer,
    pub purpose: &'static str,
    /// 读取方 crate/模块。
    pub reader: &'static str,
}

/// §12.4 归属表（机器可读版）。实现方/前端/测试都以此为准。
pub const SEGMENT_OWNERSHIP: &[SegmentOwnership] = &[
    SegmentOwnership {
        prefix: "profiles.*",
        layer: ConfigLayer::Domain,
        purpose: "域策略：每平台代理腿、探测预算、存储根、留存、水位、打码、轮询",
        reader: "capture / post / 各层经 resolve_profile 读取",
    },
    SegmentOwnership {
        prefix: "platforms_cfg.*",
        layer: ConfigLayer::Platform,
        purpose: "凭据、开关、平台私有 extra",
        reader: "对应适配器",
    },
    SegmentOwnership {
        prefix: "proxy.* / net.*",
        layer: ConfigLayer::Egress,
        purpose: "代理分腿、指纹、ECH、限流",
        reader: "net / 适配器",
    },
    SegmentOwnership {
        prefix: "recorder.*",
        layer: ConfigLayer::RecordPolicy,
        purpose: "探测节拍、并发、时长/大小上限、模板、重试上限",
        reader: "capture 调度器",
    },
    SegmentOwnership {
        prefix: "record.*",
        layer: ConfigLayer::Protocol,
        purpose: "HLS 轮询间隔、空轮/失败/分片阈值、写队列",
        reader: "capture::hls",
    },
    SegmentOwnership {
        prefix: "recorder.flv.*",
        layer: ConfigLayer::Protocol,
        purpose: "FLV 读超时、退避上限、读缓冲",
        reader: "capture::flv",
    },
    SegmentOwnership {
        prefix: "agora.*",
        layer: ConfigLayer::Protocol,
        purpose: "平台标识、收流上限、身份文件",
        reader: "agora",
    },
    SegmentOwnership {
        prefix: "output.*",
        layer: ConfigLayer::Container,
        purpose: "staging/archive、容器、归档策略",
        reader: "capture::finalize",
    },
    SegmentOwnership {
        prefix: "post.* / pipeline.*",
        layer: ConfigLayer::Post,
        purpose: "外部脚本、DAG",
        reader: "post",
    },
    SegmentOwnership {
        prefix: "rpc",
        layer: ConfigLayer::Ops,
        purpose: "HTTP/控制台监听地址",
        reader: "app / httpd",
    },
    SegmentOwnership {
        prefix: "monitor",
        layer: ConfigLayer::Ops,
        purpose: "磁盘水位、存活心跳窗口、事件历史上限",
        reader: "app / httpd",
    },
    SegmentOwnership {
        prefix: "alert",
        layer: ConfigLayer::Ops,
        purpose: "告警渠道、最小间隔",
        reader: "notify",
    },
    SegmentOwnership {
        prefix: "log.*",
        layer: ConfigLayer::Ops,
        purpose: "滚动 JSON 日志目录与保留个数",
        reader: "vigilrec_config::obs::init_logging（app::run 调用）",
    },
    SegmentOwnership {
        prefix: "observe.*",
        layer: ConfigLayer::Ops,
        purpose: "指标导出开关、路径、标签基数",
        reader: "observe / httpd",
    },
    SegmentOwnership {
        prefix: "update.*",
        layer: ConfigLayer::Ops,
        purpose: "工具目录、ffmpeg 镜像、自更新清单与开关",
        reader: "media-ffmpeg::release / httpd",
    },
    SegmentOwnership {
        prefix: "plugins.*",
        layer: ConfigLayer::Ops,
        purpose: "平台插件索引地址、自动更新开关与周期（manifest/WASM 热更新）",
        reader: "sources::plugin / app::serve / httpd::plugins_api",
    },
    SegmentOwnership {
        prefix: "rooms",
        layer: ConfigLayer::Platform,
        purpose: "房间列表：平台、地址、启用、所属域",
        reader: "app::engine / httpd",
    },
    SegmentOwnership {
        prefix: "mouflon.*",
        layer: ConfigLayer::Platform,
        purpose: "MOUFLON 密钥同步：worker 地址、令牌、周期",
        reader: "capture::mouflon_sync",
    },
    SegmentOwnership {
        prefix: "kiwi.*",
        layer: ConfigLayer::Platform,
        purpose: "Kiwi 网关（鲍鱼/多彩共用）：9648/9875/8003 地址与端口",
        reader: "sources::kiwi",
    },
    SegmentOwnership {
        prefix: "mtproto.*",
        layer: ConfigLayer::Ops,
        purpose: "Telegram MTProto 直传：api_id/hash、DC、对端、会话与公钥文件",
        reader: "notify::mtproto_upload",
    },
    SegmentOwnership {
        prefix: "relay.*",
        layer: ConfigLayer::Ops,
        purpose: "HTTP-FLV 转推端点开关与监听地址",
        reader: "app::relay / httpd",
    },
    SegmentOwnership {
        prefix: "tiering.*",
        layer: ConfigLayer::Ops,
        purpose: "冷热分层：热区天数与冷区根",
        reader: "capture::tiering",
    },
];

/// 平台适配器**禁止读取**的段（§12.4 硬规则 1）。
/// 违反会导致平台层重新长出节拍逻辑。
pub const PLATFORM_FORBIDDEN_SEGMENTS: &[&str] = &["record.*", "recorder.flv.*", "agora.*"];

// ==================== L0-12 控制台设置分组 IA ====================

/// 一级设置组（§12.5 固定五组，与分层对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsGroup {
    pub name: &'static str,
    /// 该组对应的配置段（glob 形式，前端据此聚合表单）。
    pub segments: &'static [&'static str],
    /// 二级页。
    pub pages: &'static [&'static str],
}

/// §12.5 五组 IA（机器可读版）。
pub const SETTINGS_GROUPS: &[SettingsGroup] = &[
    SettingsGroup {
        name: "平台管理",
        segments: &[
            "profiles.*",
            "platforms_cfg.*",
            "kiwi.*",
            "rooms",
            "proxy.platforms",
            "net.*",
        ],
        pages: &["平台列表", "平台配置", "房间", "代理与指纹", "域 Profile"],
    },
    SettingsGroup {
        name: "取流协议",
        segments: &["recorder.*", "record.*", "recorder.flv.*", "agora.*"],
        pages: &["通用录制策略", "HLS", "FLV", "Agora"],
    },
    SettingsGroup {
        name: "落盘与归档",
        segments: &["output.*"],
        pages: &["staging/archive", "容器", "模板", "归档合并"],
    },
    SettingsGroup {
        name: "后处理管道",
        segments: &["post.*", "pipeline.*"],
        pages: &["脚本", "DAG"],
    },
    SettingsGroup {
        name: "系统与运维",
        segments: &["rpc", "monitor", "alert", "observe.*", "log.*", "update.*"],
        pages: &[
            "端口",
            "磁盘水位",
            "心跳",
            "告警",
            "指标导出",
            "日志",
            "自更新",
        ],
    },
];

// ==================== L0-13 旧配置字段映射 ====================

/// 旧字段处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyAction {
    /// 丢弃（新项目无对应）。
    Drop,
    /// 改名映射到新字段。
    Rename(&'static str),
    /// 归一化（固定值）。
    Normalize(&'static str),
}

/// §12.6 旧字段映射表（机器可读版，供迁移脚本 consume）。
/// **这些字段不出现在本项目 config.yml**，仅备查。
pub const LEGACY_FIELD_MAP: &[(&str, LegacyAction, &str)] = &[
    (
        "recorder.bin_path",
        LegacyAction::Drop,
        "无引擎子进程；录制在进程内",
    ),
    (
        "recorder.max_empty_segments",
        LegacyAction::Rename("record.empty_round_limit"),
        "连续空轮上限",
    ),
    (
        "recorder.max_reconnects",
        LegacyAction::Rename("record.pending_limit"),
        "连续失败重建阈值",
    ),
    (
        "monitor.heartbeat_interval",
        LegacyAction::Drop,
        "进程内 actor，无需外部心跳",
    ),
    (
        "monitor.auto_restart",
        LegacyAction::Drop,
        "进程不自重启，由系统守护",
    ),
    (
        "monitor.auto_restart_max",
        LegacyAction::Drop,
        "进程不自重启，由系统守护",
    ),
    ("agora.sdk", LegacyAction::Drop, "原生 WebRTC 不用 SDK 目录"),
    ("agora.chrome_path", LegacyAction::Drop, "不使用浏览器方案"),
    ("agora.web_uid", LegacyAction::Drop, "不使用浏览器方案"),
    (
        "agora.rec_engine",
        LegacyAction::Drop,
        "恒为原生 WebRTC，无引擎选择",
    ),
    (
        "output.container",
        LegacyAction::Normalize("mp4"),
        "恒 mp4，不设开关",
    ),
];

/// 查旧字段的处理方式（供迁移脚本）。
pub fn legacy_action(field: &str) -> Option<(LegacyAction, &'static str)> {
    LEGACY_FIELD_MAP
        .iter()
        .find(|(f, _, _)| *f == field)
        .map(|(_, a, note)| (*a, *note))
}

/// 旧字段里「丢弃」与「改名」两类，逐条构造最小 YAML 喂给 [`Config`]，
/// 返回**仍被接受**的旧键（空 vec = 全部被拒，符合 §12.6）。
///
/// 之前这里是 `let _ = Config::default(); true` 的空壳——注释写着「用于测试
/// 守护意图」，实际什么也没守护：`model.rs` 里十个旧字段一直躺在那里，
/// 这个函数照样返回 true。现在改成真跑一遍反序列化，`deny_unknown_fields`
/// 会让每个旧键都变成 `unknown field` 错误。
///
/// `output.container` 不在检查范围：它在 §12.6 是「归一化」而不是「丢弃」，
/// 新模型**保留**该键（值恒为 mp4），不是兼容字段。
/// 04§12.4/§12.5 三张治理表的机器可读快照，供 `GET /api/settings/ia` 直接下发。
///
/// 手写 JSON 而不给表类型加 `Serialize`：`SegmentOwnership.prefix` 等是 `&'static str`，
/// 派生会把这些内部字段名暴露成 API 契约，将来改结构名就变成 breaking change。
pub fn ia_snapshot() -> serde_json::Value {
    use serde_json::json;
    json!({
        "groups": SETTINGS_GROUPS.iter().map(|g| json!({
            "name": g.name,
            "segments": g.segments,
            "pages": g.pages,
        })).collect::<Vec<_>>(),
        "ownership": SEGMENT_OWNERSHIP.iter().map(|o| json!({
            "prefix": o.prefix,
            "layer": format!("{:?}", o.layer),
            "purpose": o.purpose,
            "reader": o.reader,
        })).collect::<Vec<_>>(),
        "legacy": LEGACY_FIELD_MAP.iter().map(|(key, action, note)| json!({
            "key": key,
            "action": match action {
                LegacyAction::Drop => "drop",
                LegacyAction::Rename(to) => to,
                LegacyAction::Normalize(to) => to,
            },
            "note": note,
        })).collect::<Vec<_>>(),
    })
}

pub fn legacy_keys_accepted_by_model() -> Vec<&'static str> {
    LEGACY_FIELD_MAP
        .iter()
        .filter(|(_, action, _)| !matches!(action, LegacyAction::Normalize(_)))
        .filter(|(field, _, _)| {
            let Some((section, key)) = field.split_once('.') else {
                return true;
            };
            // 用最宽松的值形态：字符串。类型不符也会报错，但那属于「字段存在
            // 但类型不对」，同样说明这个旧键还能被写进主配置。
            let yaml = format!("{section}:\n  {key}: \"x\"\n");
            crate::from_str(&yaml).is_ok()
        })
        .map(|(field, _, _)| *field)
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::Config;

    #[test]
    fn ownership_covers_all_layers() {
        // 每个 ConfigLayer 至少出现一次
        use std::collections::HashSet;
        let layers: HashSet<_> = SEGMENT_OWNERSHIP.iter().map(|s| s.layer).collect();
        for l in [
            ConfigLayer::Domain,
            ConfigLayer::Platform,
            ConfigLayer::Egress,
            ConfigLayer::RecordPolicy,
            ConfigLayer::Protocol,
            ConfigLayer::Container,
            ConfigLayer::Post,
            ConfigLayer::Ops,
        ] {
            assert!(layers.contains(&l), "分层 {l:?} 未被任何段覆盖");
        }
    }

    /// `SEGMENT_OWNERSHIP` 必须覆盖 `Config` 的每一个顶层段。
    ///
    /// 这张表是前端 IA、迁移脚本、各层读取方的唯一机器可读来源；漏一段的
    /// 后果是「新加配置段没人认领」——归属说不清，最后就变成谁都能读，
    /// 平台适配器读录制参数那类越界又会长回来。段名从 `Config::default()`
    /// 序列化结果里取，不手抄清单，避免表更新了、清单没更新。
    #[test]
    fn ownership_covers_every_top_level_section() {
        let yaml = serde_yaml::to_string(&Config::default()).expect("Config 应可序列化");
        let top: Vec<String> = yaml
            .lines()
            .filter(|l| !l.starts_with(' ') && !l.starts_with('#'))
            .filter_map(|l| l.split(':').next().map(|k| k.trim().to_string()))
            .filter(|k| !k.is_empty())
            .collect();
        assert!(!top.is_empty(), "顶层段解析失败");

        let owned: Vec<&str> = SEGMENT_OWNERSHIP
            .iter()
            .flat_map(|s| s.prefix.split('/'))
            .map(|p| p.trim().trim_end_matches(".*"))
            .collect();
        let missing: Vec<&str> = top
            .iter()
            .map(String::as_str)
            .filter(|k| !owned.contains(k))
            .collect();
        assert!(missing.is_empty(), "以下顶层段没有归属：{missing:?}");
    }

    /// §12.6 里「丢弃 / 改名」的旧键，一个都不能还被 `Config` 接受。
    ///
    /// 这条替代了原先 `main_config_excludes_legacy()` 的空壳断言——
    /// 那个函数永远返回 true，十个旧字段躺在 `model.rs` 里也照样"通过"。
    #[test]
    fn legacy_keys_rejected_by_model() {
        let accepted = legacy_keys_accepted_by_model();
        assert!(
            accepted.is_empty(),
            "旧键仍能被主配置接受（应只在迁移脚本里处理）：{accepted:?}"
        );
    }

    #[test]
    fn settings_has_five_groups() {
        assert_eq!(SETTINGS_GROUPS.len(), 5, "§12.5 固定五组");
        let names: Vec<_> = SETTINGS_GROUPS.iter().map(|g| g.name).collect();
        assert_eq!(
            names,
            vec![
                "平台管理",
                "取流协议",
                "落盘与归档",
                "后处理管道",
                "系统与运维"
            ]
        );
    }

    #[test]
    fn legacy_rename_map_correct() {
        assert_eq!(
            legacy_action("recorder.max_empty_segments"),
            Some((
                LegacyAction::Rename("record.empty_round_limit"),
                "连续空轮上限"
            ))
        );
        assert_eq!(
            legacy_action("recorder.max_reconnects"),
            Some((
                LegacyAction::Rename("record.pending_limit"),
                "连续失败重建阈值"
            ))
        );
        assert_eq!(
            legacy_action("output.container"),
            Some((LegacyAction::Normalize("mp4"), "恒 mp4，不设开关"))
        );
        assert!(matches!(
            legacy_action("agora.sdk"),
            Some((LegacyAction::Drop, _))
        ));
        assert_eq!(legacy_action("not.a.field"), None);
    }

    #[test]
    fn profiles_owned_by_domain_layer() {
        let p = SEGMENT_OWNERSHIP
            .iter()
            .find(|s| s.prefix == "profiles.*")
            .expect("profiles.* 必须登记归属");
        assert_eq!(p.layer, ConfigLayer::Domain);
        // 域策略是横切关注点，绝不能落进平台接入层（否则 M×N 爆炸，07§4.3）
        assert_ne!(p.layer, ConfigLayer::Platform);
        // 设置 IA 里必须能编辑到，否则热切换无从下手
        assert!(SETTINGS_GROUPS
            .iter()
            .any(|g| g.segments.contains(&"profiles.*")));
    }

    #[test]
    fn platform_forbidden_segments_listed() {
        assert!(PLATFORM_FORBIDDEN_SEGMENTS.contains(&"record.*"));
        assert!(PLATFORM_FORBIDDEN_SEGMENTS.contains(&"agora.*"));
    }
}
