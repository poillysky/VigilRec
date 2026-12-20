//! Engine 单元测试（从 `engine.rs` 原样迁出）。

use super::helpers::*;
use super::*;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod classify_direct_status_tests {
    use super::classify_direct_status;
    use crate::engine::MediaEnd;

    #[test]
    fn auth_statuses_map_to_auth_expired() {
        for s in [401u16, 403] {
            let end = classify_direct_status(s).unwrap();
            assert_eq!(end.code, "AUTH_EXPIRED", "HTTP {s} 应判为鉴权失效");
            assert_eq!(end.kind, MediaEnd::AuthExpired, "HTTP {s} 类别应为鉴权失效");
        }
    }

    #[test]
    fn gone_statuses_map_to_upstream() {
        for s in [404u16, 410] {
            let end = classify_direct_status(s).unwrap();
            assert_eq!(end.code, "upstream", "HTTP {s} 应判为资源不存在");
            assert_eq!(end.kind, MediaEnd::Transient, "资源不存在属瞬时错误");
        }
    }

    #[test]
    fn other_4xx_is_permanent_download_failed() {
        let end = classify_direct_status(400).unwrap();
        assert_eq!(end.code, "download_failed");
        assert_eq!(end.kind, MediaEnd::Fatal);
    }

    #[test]
    fn retryable_and_success_statuses_return_none() {
        for s in [200u16, 204, 206, 429, 500, 502, 503] {
            assert!(
                classify_direct_status(s).is_none(),
                "HTTP {s} 不应分类，交给下载器重试"
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod display_error_code_tests {
    use super::Engine;

    /// 验收口径（docs/04 §2.3）：实现专属错误码只能在声明该能力的平台上外露。
    #[test]
    fn agora_codes_never_leak_to_platforms_without_webrtc() {
        for platform in ["douyin", "stripchat", "fc2", "generic", "bigo"] {
            assert_eq!(
                Engine::display_error_code_for(Some(platform), "agora.no_frame"),
                "session_failed",
                "{platform} 没有 Agora，不该显示 agora.*"
            );
        }
        for platform in ["agora", "baoyu"] {
            assert_eq!(
                Engine::display_error_code_for(Some(platform), "agora.no_frame"),
                "agora.no_frame",
                "{platform} 支持 WebRTC，原样保留实现码"
            );
        }
        // 房间已删/未知平台：宁可收敛，也不把不认识的能力码抛给用户。
        assert_eq!(
            Engine::display_error_code_for(None, "agora.ap_unreachable"),
            "session_failed"
        );
    }

    #[test]
    fn native_codes_only_show_on_native_platforms() {
        assert_eq!(
            Engine::display_error_code_for(Some("bigo"), "native_dead"),
            "native_dead"
        );
        for platform in ["douyin", "stripchat", "agora"] {
            assert_eq!(
                Engine::display_error_code_for(Some(platform), "native_write"),
                "session_failed",
                "{platform} 没有原生收流，不该显示 native_*"
            );
        }
    }

    #[test]
    fn generic_codes_pass_through_untouched() {
        assert_eq!(
            Engine::display_error_code_for(Some("douyin"), "probe_failed"),
            "probe_failed"
        );
        assert_eq!(
            Engine::display_error_code_for(Some("stripchat"), "upstream"),
            "upstream"
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod layer_and_retryable_tests {
    use super::*;
    use vigilrec_contract::Layer;

    /// 验收口径：适配器/协议/落盘/后处理四类故障必须能定位到层。
    ///
    /// 层与可重试标记现在由**产生点**随 `StreamEnd` 给出，这里断言的就是
    /// 产生点写下的值（不再有「码 → 层」的反查表）。
    #[test]
    fn four_failure_classes_map_to_expected_layers() {
        for end in [
            StreamEnd::sources(MediaEnd::Fatal, "probe_failed", "探测失败"),
            StreamEnd::sources(MediaEnd::Transient, "network", "网络抖动"),
            StreamEnd::sources(MediaEnd::StreamEnded, "offline", "已下播"),
            StreamEnd::sources(MediaEnd::Fatal, "unsupported", "协议不支持"),
        ] {
            assert_eq!(end.layer, Layer::L1Sources, "{}", end.code);
        }
        for end in [
            StreamEnd::protocol(MediaEnd::Fatal, "download_failed", "直链失败"),
            StreamEnd::protocol(MediaEnd::Transient, "NET_TIMEOUT", "超时"),
            StreamEnd::protocol(MediaEnd::Fatal, "SEG_INVALID", "分片非法"),
            StreamEnd::protocol(MediaEnd::Transient, "CDN_DOWN", "CDN 不可用"),
        ] {
            assert_eq!(end.layer, Layer::L2Protocol, "{}", end.code);
        }
        for end in [
            StreamEnd::storage(MediaEnd::Fatal, "store_failed", "建会话失败"),
            StreamEnd::storage(MediaEnd::Fatal, "io_failed", "写盘失败"),
            StreamEnd::storage(MediaEnd::Fatal, "disk_low", "磁盘低水位"),
        ] {
            assert_eq!(end.layer, Layer::L3aStorage, "{}", end.code);
        }
        assert_eq!(
            StreamEnd::post(MediaEnd::Fatal, "post_failed", "后处理失败").layer,
            Layer::L4Post
        );
    }

    #[test]
    fn archive_and_control_layers_are_distinguished() {
        for end in [
            StreamEnd::archive(MediaEnd::Fatal, "artifact_missing", "产物缺失"),
            StreamEnd::archive(MediaEnd::Fatal, "artifact_rejected", "产物不合格"),
            StreamEnd::archive(MediaEnd::Fatal, "unplayable", "不可播放"),
            StreamEnd::archive(MediaEnd::Fatal, "merge_failed", "合并失败"),
        ] {
            assert_eq!(end.layer, Layer::L3bArchive, "{}", end.code);
        }
        for end in [
            StreamEnd::control(MediaEnd::Fatal, "room_missing", "房间不存在"),
            StreamEnd::control(MediaEnd::Fatal, "unknown_platform", "平台未知"),
        ] {
            assert_eq!(end.layer, Layer::L5Control, "{}", end.code);
        }
    }

    #[test]
    fn retryability_matches_error_semantics() {
        assert!(StreamEnd::protocol(MediaEnd::Transient, "NET_TIMEOUT", "超时").retryable);
        assert!(
            !StreamEnd::protocol(MediaEnd::Fatal, "NET_FORBIDDEN", "封禁")
                .with_retryable(false)
                .retryable
        );
        assert!(
            !StreamEnd::archive(MediaEnd::Fatal, "artifact_rejected", "不合格")
                .with_retryable(false)
                .retryable
        );
        assert!(StreamEnd::archive(MediaEnd::Fatal, "merge_failed", "合并失败").retryable);
        assert!(StreamEnd::post(MediaEnd::Fatal, "post_failed", "后处理失败").retryable);
    }

    /// 未知码不能 panic，归 Infra 并保留可读标识。
    #[test]
    fn unknown_code_falls_back_to_infra() {
        let end = StreamEnd::infra(MediaEnd::Fatal, "something-new", "未知故障");
        assert_eq!(end.layer, Layer::Infra);
        assert_eq!(end.metric_code, "unclassified");
        assert!(!end.retryable);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod collect_run_parts_tests {
    use super::{collect_run_parts, strip_part_suffix};

    #[test]
    fn strip_part_suffix_removes_trailing_part_no() {
        assert_eq!(
            strip_part_suffix("alice_20260101_120000-P01"),
            "alice_20260101_120000"
        );
        assert_eq!(
            strip_part_suffix("alice_20260101_120000-P12"),
            "alice_20260101_120000"
        );
        // 无后缀原样返回。
        assert_eq!(
            strip_part_suffix("alice_20260101_120000"),
            "alice_20260101_120000"
        );
        // 非纯数字后缀不剥。
        assert_eq!(strip_part_suffix("alice-Pxy"), "alice-Pxy");
    }

    #[test]
    fn collect_run_parts_recovers_all_parts_when_part0_is_p01() {
        // 切分后 part0 被改名为 `-P01`：collect_run_parts 仍要能反推基名、
        // 收齐 `-P01/-P02/-P03` 三个分片（不重复、不乱序、不丢 part）。
        let dir = std::env::temp_dir().join(format!(
            "vigilrec_collect_run_parts_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base = "alice_20260101_120000";
        for n in 1..=3 {
            std::fs::write(dir.join(format!("{base}-P{n:02}.mp4")), b"x").unwrap();
        }
        let part0 = dir.join(format!("{base}-P01.mp4"));
        let got = collect_run_parts(&part0);
        let names: Vec<String> = got
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                format!("{base}-P01.mp4"),
                format!("{base}-P02.mp4"),
                format!("{base}-P03.mp4"),
            ],
            "应有序且不重复：{names:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod live_state_hub_tests {
    use parking_lot::Mutex;

    use super::Engine;
    use vigilrec_capture::{RoomCache, StateHub};

    #[test]
    fn live_state_publish_bumps_generation_on_new_stream() {
        let cache = &Mutex::new(RoomCache::new());
        let hub = &Mutex::new(StateHub::new());

        assert!(Engine::publish_live_state(
            cache, hub, "r1", false, 1_000, None
        ));
        assert_eq!(hub.lock().snapshot()["r1"].generation, 1);
        assert!(!hub.lock().snapshot()["r1"].online);

        assert!(Engine::publish_live_state(
            cache,
            hub,
            "r1",
            true,
            2_000,
            Some(42)
        ));
        let live = hub.lock().snapshot()["r1"].clone();
        assert!(live.online);
        assert_eq!(live.generation, 2, "离线转开播必须换场递增世代");
        assert_eq!(live.viewers, Some(42));

        // 同一场内的探测不换世代，且订阅者能收到权威快照。
        assert!(Engine::publish_live_state(
            cache, hub, "r1", true, 3_000, None
        ));
        let (sub, first) = hub.lock().subscribe_all();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1.generation, 2);
        assert_eq!(hub.lock().drain(sub).len(), 0);
    }
}

#[cfg(test)]
mod direct_fallback_tests {
    use super::should_fall_back_to_single_connection;

    #[test]
    fn range_unavailable_falls_back() {
        assert!(should_fall_back_to_single_connection(
            "服务器不支持分块下载（无 206/Content-Range）"
        ));
        assert!(should_fall_back_to_single_connection(
            "服务器忽略了 Range 请求，无法分块下载"
        ));
    }

    #[test]
    fn real_errors_do_not_fall_back() {
        for e in [
            "服务器返回 403",
            "分块响应与原文件不一致，请重新下载",
            "拼接失败: 磁盘已满",
            "下载已取消",
        ] {
            assert!(!should_fall_back_to_single_connection(e), "不应回退: {e}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod agora_audio_mode_tests {
    use super::agora_audio_mode;
    use vigilrec_agora::AudioMode;
    use vigilrec_config::from_str;

    #[test]
    fn production_path_defaults_to_copy_without_config() {
        // 生产路径：config 未写 agora.audio_mode（默认空串）→ Copy 零转码。
        let cfg = from_str("agora: {}\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
        let cfg = from_str("agora:\n  audio_mode: ''\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
        let cfg = from_str("agora:\n  audio_mode: 'garbage'\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
    }

    #[test]
    fn production_path_transcodes_only_when_aac_configured() {
        let cfg = from_str("agora:\n  audio_mode: 'aac'\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Aac);
        let cfg = from_str("agora:\n  audio_mode: 'copy'\n").unwrap();
        assert_eq!(agora_audio_mode(&cfg), AudioMode::Copy);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod domain_leg_tests {
    use super::*;
    use vigilrec_config::{from_str, ProfileLeg, ResolvedProfile};

    fn profile_of(yaml: &str, id: &str) -> ResolvedProfile {
        from_str(yaml).unwrap().resolve_profile(Some(id))
    }

    #[test]
    fn domain_override_takes_domain_leg() {
        let p = profile_of(
            "net:\n  proxies: {cdn: 'socks5://global-cdn:1080'}\n\
             profiles:\n  nsfw-adult:\n    kind: nsfw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://adult:1080'\n",
            "nsfw-adult",
        );
        assert_eq!(
            choose_leg(&p, "stripchat", ProfileLeg::Cdn),
            LegChoice::Domain("socks5://adult:1080".into())
        );
        // 同平台未覆盖的腿仍走全局。
        assert_eq!(
            choose_leg(&p, "stripchat", ProfileLeg::Api),
            LegChoice::Global
        );
        // 未覆盖的平台整体走全局。
        assert_eq!(choose_leg(&p, "douyin", ProfileLeg::Cdn), LegChoice::Global);
    }

    #[test]
    fn two_domains_get_different_legs() {
        // P0-2 的核心验收：两个域对同一平台、同一腿必须解析出不同出口。
        let a = profile_of(
            "profiles:\n  nsfw-adult:\n    kind: nsfw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://adult:1080'\n",
            "nsfw-adult",
        );
        let b = profile_of(
            "profiles:\n  fsw-main:\n    kind: fsw\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://fsw:1080'\n",
            "fsw-main",
        );
        assert_ne!(
            choose_leg(&a, "stripchat", ProfileLeg::Cdn),
            choose_leg(&b, "stripchat", ProfileLeg::Cdn)
        );
    }

    #[test]
    fn override_to_same_url_still_uses_domain_client() {
        // 显式把平台腿覆盖成与全局相同的 URL：语义是「钉死在本域」，
        // 将来全局腿热更新时不该跟着变 → 仍走域级客户端。
        let p = profile_of(
            "net:\n  proxies: {cdn: 'socks5://same:1080'}\n\
             profiles:\n  a:\n    platform_proxies:\n      stripchat:\n        cdn: 'socks5://same:1080'\n",
            "a",
        );
        assert_eq!(
            choose_leg(&p, "stripchat", ProfileLeg::Cdn),
            LegChoice::Domain("socks5://same:1080".into())
        );
    }

    #[test]
    fn plan_leg_reads_every_variant() {
        use vigilrec_sources::{
            Container, DashPlan, DirectPlan, FlvPlan, HlsPlan, StreamPlan, VariantPolicy,
            WebRtcPlan,
        };
        let hls = StreamPlan::Hls(HlsPlan {
            single_connection: false,
            url: "http://x/a.m3u8".into(),
            alternates: Vec::new(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Cdn,
            keys: vigilrec_sources::HlsKeys::PLAIN,
            variant: VariantPolicy::First,
        });
        assert_eq!(plan_leg(&hls), Some(ProfileLeg::Cdn));

        let dash = StreamPlan::Dash(DashPlan {
            url: "http://x/a.mpd".into(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Api,
            variant: VariantPolicy::First,
        });
        assert_eq!(plan_leg(&dash), Some(ProfileLeg::Api));

        let flv = StreamPlan::Flv(FlvPlan {
            url: "http://x/a.flv".into(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Browse,
        });
        assert_eq!(plan_leg(&flv), Some(ProfileLeg::Browse));

        // `Direct` 不是第四腿：返回 None，调用方走显式直连客户端。
        let direct = StreamPlan::Direct(DirectPlan {
            url: "http://x/a.mp4".into(),
            headers: vec![],
            proxy: vigilrec_sources::ProxyLeg::Direct,
            container: Container::Mp4,
        });
        assert_eq!(plan_leg(&direct), None);

        let rtc = StreamPlan::WebRtc(WebRtcPlan {
            app_id: "a".into(),
            channel: "c".into(),
            token: "t".into(),
            uid: 1,
            uid_str: "1".into(),
            string_uid: false,
            proxy: vigilrec_sources::ProxyLeg::Api,
        });
        assert_eq!(plan_leg(&rtc), Some(ProfileLeg::Api));

        // 分轨与单流共用 api 腿。
        let guest = StreamPlan::NativeGuest(vigilrec_sources::NativeGuestPlan {
            channel: vigilrec_bigo::PJoinChannelRes::default(),
            owner_uid: 0,
            kind: vigilrec_sources::GuestKind::Hybrid,
            proxy: vigilrec_sources::ProxyLeg::Api,
        });
        assert_eq!(plan_leg(&guest), Some(ProfileLeg::Api));
    }

    #[test]
    fn leg_mapping_is_total() {
        assert_eq!(proxy_leg_of(ProfileLeg::Api), ProxyLeg::Api);
        assert_eq!(proxy_leg_of(ProfileLeg::Cdn), ProxyLeg::Cdn);
        assert_eq!(proxy_leg_of(ProfileLeg::Browse), ProxyLeg::Browse);
        assert_eq!(
            profile_leg_of(vigilrec_sources::ProxyLeg::Direct),
            None,
            "Direct 映射成「不走代理」而不是第四条腿"
        );
        for leg in [
            vigilrec_sources::ProxyLeg::Api,
            vigilrec_sources::ProxyLeg::Cdn,
            vigilrec_sources::ProxyLeg::Browse,
        ] {
            assert!(profile_leg_of(leg).is_some());
        }
    }
}

#[cfg(test)]
mod finalize_merge_tests {
    use super::finalize_merge_enabled;

    #[test]
    fn every_protocol_takes_finalize_merge_path() {
        for protocol in ["hls", "dash", "flv", "rtmp", "webrtc", "direct", "HLS", ""] {
            assert!(
                finalize_merge_enabled(protocol),
                "{protocol} 必须走统一分组合并归档，落盘层不做协议分支"
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod archive_cleanup_tests {
    use std::path::PathBuf;

    use super::cleanup_staging_after_archive;
    use vigilrec_config::OutputConfig;
    use vigilrec_state::{Layout, SessionPaths};

    fn fixture(root: &std::path::Path) -> (Layout, SessionPaths) {
        let staging = root.join("staging");
        let dir = staging.join("demo").join("host").join("20260101");
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("host_20260101_120000.mp4");
        let index = dir.join("host_20260101_120000.idx");
        std::fs::write(&media, b"media").unwrap();
        std::fs::write(&index, b"index").unwrap();
        let layout = Layout::new(&OutputConfig::default(), "mp4", root.to_str().unwrap())
            .with_roots(staging.to_str().unwrap(), "");
        let paths = SessionPaths {
            dir: dir.clone(),
            media,
            index,
        };
        (layout, paths)
    }

    fn temp_root(name: &str) -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        (d, root)
    }

    #[test]
    fn cleanup_removes_source_and_empty_dirs_when_keep_source_false() {
        let (_guard, root) = temp_root("purge");
        let (layout, paths) = fixture(&root);
        let media = paths.media.clone();
        let index = paths.index.clone();
        let dir = paths.dir.clone();

        cleanup_staging_after_archive(&layout, &paths, false, std::slice::from_ref(&media));

        assert!(!media.exists(), "源文件必须清掉");
        assert!(!index.exists(), "残留 .idx 必须清掉");
        assert!(!dir.exists(), "会话空目录必须收掉");
        assert!(
            !dir.parent().unwrap().exists(),
            "host 级空目录也要自底向上收掉"
        );
        assert!(layout.staging().exists(), "staging 根必须保留");
    }

    #[test]
    fn cleanup_keeps_source_and_dirs_when_keep_source_true() {
        let (_guard, root) = temp_root("keep");
        let (layout, paths) = fixture(&root);
        let media = paths.media.clone();
        let index = paths.index.clone();
        let dir = paths.dir.clone();

        cleanup_staging_after_archive(&layout, &paths, true, std::slice::from_ref(&media));

        assert!(media.exists(), "keep_source=true 时源文件必须保留");
        assert!(index.exists(), "keep_source=true 时索引必须保留");
        assert!(dir.exists(), "keep_source=true 时目录必须保留");
    }
}

#[cfg(test)]
mod quota_tests {
    use super::quota_allows;
    use std::collections::BTreeMap;

    fn per(items: &[(&'static str, usize)]) -> BTreeMap<&'static str, usize> {
        items.iter().copied().collect()
    }

    #[test]
    fn new_platform_can_start_within_share() {
        let map = per(&[("a", 2), ("b", 2)]);
        assert_eq!(quota_allows(8, 3, &map, "c"), (true, 3));
    }

    #[test]
    fn platform_below_share_can_grow() {
        let map = per(&[("a", 3), ("b", 2)]);
        assert_eq!(quota_allows(8, 4, &map, "a"), (true, 4));
    }

    #[test]
    fn platform_over_share_cannot_borrow_while_other_has_unmet_share() {
        // a=4 已到份额 4，不能再进。
        let map = per(&[("a", 4), ("b", 1)]);
        assert_eq!(quota_allows(8, 4, &map, "a"), (false, 4));
    }

    #[test]
    fn single_platform_can_use_all_idle_slots() {
        let map = per(&[("a", 5)]);
        assert_eq!(quota_allows(8, 8, &map, "a"), (true, 8));
    }

    #[test]
    fn idle_global_capacity_does_not_override_platform_share_for_newcomer() {
        // b 是新平台，份额 4，起一个没问题。
        let map = per(&[("a", 7)]);
        assert_eq!(quota_allows(8, 4, &map, "b"), (true, 4));
    }

    #[test]
    fn global_cap_still_wins() {
        let map = per(&[("a", 1), ("b", 1)]);
        assert_eq!(quota_allows(2, 1, &map, "a"), (false, 1));
    }

    #[test]
    fn one_plus_nineteen_matches_room_counts() {
        // 全局 20；A 1 间、B 19 间 → B 份额 19，可继续进。
        let map = per(&[("A", 1), ("B", 18)]);
        assert_eq!(quota_allows(20, 19, &map, "B"), (true, 19));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod platform_quota_tests {
    use super::platform_quota;
    use vigilrec_config::{Config, RoomConfig};

    fn room(platform: &str, i: usize) -> RoomConfig {
        RoomConfig {
            platform: platform.to_string(),
            url: format!("https://example.com/{i}"),
            name: format!("r{i}"),
            enabled: Some(true),
            important: false,
            profile: None,
        }
    }

    #[test]
    fn quota_follows_enabled_room_counts() {
        let mut cfg = Config {
            rooms: vec![room("A", 0)],
            ..Default::default()
        };
        cfg.rooms.extend((1..20).map(|i| room("B", i)));

        // 20 并发、A 1 间、B 19 间：A 只占 1，B 可占 19，合计正好 20。
        assert_eq!(platform_quota(&cfg, "A", 20), 1);
        assert_eq!(platform_quota(&cfg, "B", 20), 19);
        assert_eq!(platform_quota(&cfg, "C", 20), 1, "未知平台最低 1 路");

        // A 的房间禁用后份额回收给 B。
        cfg.rooms[0].enabled = Some(false);
        assert_eq!(platform_quota(&cfg, "B", 20), 20);
    }
}
