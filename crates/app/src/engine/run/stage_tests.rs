//! 四个阶段的契约测试：不启 HTTP、不写真实 redb。

// 测试里的 `unwrap` 都是「断言前置条件成立」，失败即测试失败，属预期用法。
#![allow(clippy::unwrap_used)]
//!
//! 覆盖口径对齐优化目录表 A-03：**正常 / 断流 / 磁盘满 / 合并失败**。
//! 只测阶段自己的判定函数——真正的端到端链路仍在 `engine/tests.rs` 与
//! 各 crate 的集成测试里，避免这里变成又一份「重集成」测试。

use super::super::*;
use super::staging_container_for;

use vigilrec_sources::{
    Container, DashPlan, DirectPlan, FlvPlan, GuestKind, HlsKeys, HlsPlan, NativeGuestPlan,
    NativePlan, ProxyLeg, RtmpPlan, StreamPlan, VariantPolicy, WebRtcPlan,
};

fn hls() -> StreamPlan {
    StreamPlan::Hls(HlsPlan {
        single_connection: false,
        url: "http://x/a.m3u8".into(),
        alternates: Vec::new(),
        headers: vec![],
        proxy: ProxyLeg::Cdn,
        keys: HlsKeys::PLAIN,
        variant: VariantPolicy::First,
    })
}

// ------------------------------------------------------------ 正常路径

/// 取流阶段的产物容器：7 个 `StreamPlan` 变体一个不漏。
#[test]
fn staging_container_covers_every_plan_variant() {
    let cases: Vec<(StreamPlan, &str)> = vec![
        (hls(), "mp4"),
        (
            StreamPlan::Dash(DashPlan {
                url: "http://x/a.mpd".into(),
                headers: vec![],
                proxy: ProxyLeg::Api,
                variant: VariantPolicy::First,
            }),
            "mp4",
        ),
        (
            StreamPlan::Direct(DirectPlan {
                url: "http://x/a.mp4".into(),
                headers: vec![],
                proxy: ProxyLeg::Direct,
                container: Container::Mp4,
            }),
            "mp4",
        ),
        (
            StreamPlan::Direct(DirectPlan {
                url: "http://x/a.ts".into(),
                headers: vec![],
                proxy: ProxyLeg::Direct,
                container: Container::Ts,
            }),
            "ts",
        ),
        (
            StreamPlan::Flv(FlvPlan {
                url: "http://x/a.flv".into(),
                headers: vec![],
                proxy: ProxyLeg::Browse,
            }),
            "flv",
        ),
        (
            StreamPlan::Rtmp(RtmpPlan {
                url: "rtmp://x/live".into(),
                headers: vec![],
                proxy: ProxyLeg::Api,
            }),
            "ts",
        ),
        (
            StreamPlan::Native(NativePlan {
                channel: vigilrec_bigo::PJoinChannelRes::default(),
                owner_uid: 0,
                proxy: ProxyLeg::Api,
            }),
            "ts",
        ),
        (
            StreamPlan::NativeGuest(NativeGuestPlan {
                channel: vigilrec_bigo::PJoinChannelRes::default(),
                owner_uid: 0,
                kind: GuestKind::Audio,
                proxy: ProxyLeg::Api,
            }),
            "ts",
        ),
        (
            StreamPlan::WebRtc(WebRtcPlan {
                app_id: "a".into(),
                channel: "c".into(),
                token: "t".into(),
                uid: 1,
                uid_str: "1".into(),
                string_uid: false,
                proxy: ProxyLeg::Api,
            }),
            "mp4",
        ),
    ];
    for (plan, want) in cases {
        assert_eq!(
            staging_container_for(&plan),
            want,
            "{} 的 staging 容器口径不对",
            plan.protocol()
        );
    }
}

/// 开合并 → 首片就带 `-P01`；关合并 → 单片模板不带 `-P`。
#[test]
fn staging_stem_follows_merge_mode() {
    let d = tempfile::tempdir().unwrap();
    let layout = vigilrec_state::Layout::new(
        &vigilrec_config::OutputConfig::default(),
        "mp4",
        d.path().to_str().unwrap(),
    );
    let merged = layout.session_with("demo", "host", 1_700_000_000_000, Some(1), "mp4");
    assert!(
        merged
            .media
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap()
            .ends_with("-P01"),
        "开合并且首片必须带 -P01：{}",
        merged.media.display()
    );
    let single = layout.session_single_with("demo", "host", 1_700_000_000_000, 7, "mp4");
    assert!(
        !single
            .media
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap()
            .contains("-P"),
        "关合并不该出现 -P 后缀：{}",
        single.media.display()
    );
}

// ------------------------------------------------------------ 断流

/// 断流收尾的归类由「产生点给类别」决定：会话层不再持有「码 → 类别」的字符串表，
/// 这里验证 `decide` 对各 [MediaEnd] 的动作口径（分类本身由类型保证）。
#[test]
fn broken_stream_codes_are_classified_not_alerted() {
    use super::super::lifecycle::{decide, Action};

    // 平台也离线 → 正常收尾；瞬时错误 → 退避且不写面板。
    assert_eq!(decide(MediaEnd::StreamEnded, Some(false)), Action::Offline);
    assert_eq!(decide(MediaEnd::Transient, None), Action::Retry);
    // 空频道有独立离线分支，不重复走「无媒体」复探。
    assert_eq!(decide(MediaEnd::NoPublisher, None), Action::EmptyChannel);
    // 平台仍说在播 + 媒体层没流 → 按「在线但取不到流」计数。
    assert_eq!(
        decide(MediaEnd::StreamEnded, Some(true)),
        Action::LiveNoMedia
    );
}

/// 起录 0 分片：非取消必须走错误通道退避，取消则正常收尾。
#[test]
fn zero_fragment_run_map_to_retry_error() {
    // 普通平台按真故障（`no_media_live` + Fatal）收口。
    let fatal = MediaEnd::Fatal;
    // 正常：有分片 → 不是错误。
    assert!(
        super::playlist_zero_fragment_code("no_media_live", fatal, 3, 1024, false, None).is_none()
    );
    // 取消：用户主动停，不算失败。
    assert!(super::playlist_zero_fragment_code(
        "no_media_live",
        fatal,
        0,
        0,
        true,
        Some("cancelled")
    )
    .is_none());
    // 断流 + 0 分片：错误码来自阶段 Hook（普通平台 no_media_live，fc2 见下一条）。
    assert_eq!(
        super::playlist_zero_fragment_code(
            "no_media_live",
            fatal,
            0,
            0,
            false,
            Some("playlist_errors")
        ),
        Some("no_media_live".to_string())
    );
    assert_eq!(
        super::playlist_zero_fragment_code(
            "fc2.dead_token",
            MediaEnd::Transient,
            0,
            0,
            false,
            Some("playlist_errors")
        ),
        Some("fc2.dead_token".to_string())
    );
    // 已经录到过字节（哪怕分片数为 0）不算「一帧未录」，不走退避。
    assert!(
        super::playlist_zero_fragment_code("no_media_live", fatal, 0, 1, false, None).is_none()
    );
}

/// 平台规则只活在 Hook 实现里：主链拿到的就是（错误码, 结束类别）/闸门毫秒数。
#[test]
fn platform_rules_live_in_hooks_not_in_run_chain() {
    let hooks = super::super::hooks::DefaultStageHooks;
    assert_eq!(
        hooks.zero_fragment_end("twitch"),
        ("no_media_live", MediaEnd::Fatal),
        "普通平台起录 0 分片按真故障收口"
    );
    assert_eq!(
        hooks.zero_fragment_end("fc2"),
        ("fc2.dead_token", MediaEnd::Transient),
        "FC2 死 token 是自愈型瞬时错误"
    );
    assert_eq!(
        hooks.start_gate_ms("twitch", 1_000),
        1_000,
        "普通平台沿用配置值"
    );
    assert!(
        hooks.start_gate_ms("fc2", 1_000)
            >= vigilrec_sources::adapters::fc2_ws_keepalive::FC2_MIN_START_GAP_MS,
        "fc2 的启动闸门必须被抬高"
    );
}

// ------------------------------------------------------------ 磁盘满

/// staging 根到低水位 → 拦新录制、取消在录；archive 低水位 → 只拦新录制。
#[test]
fn disk_low_gates_start_but_not_live_sessions() {
    let rooms = RoomState::default();
    let staging = PathBuf::from("/tmp/staging-root");
    assert!(!rooms.disk_low_at(&staging));

    rooms.set_disk_low(BTreeSet::from([staging.clone()]), false);
    assert!(rooms.disk_low_at(&staging), "staging 根满了必须能查到");
    assert!(!rooms.disk_low_archive());

    // archive 是全局单根：只由调度侧停新会话，不能作为「取消在录」依据。
    rooms.set_disk_low(BTreeSet::new(), true);
    assert!(rooms.disk_low_archive());
    assert!(
        !rooms.disk_low_at(&staging),
        "archive 低水位不该表现为 staging 根低水位（否则会误杀在录会话）"
    );
}

// ------------------------------------------------------------ 合并失败

fn part(no: u32, started_ms: i64, dur: f64, rollover: bool) -> vigilrec_capture::PartFile {
    vigilrec_capture::PartFile {
        part_no: no,
        media: PathBuf::from(format!("/tmp/p{no}.mp4")),
        index: PathBuf::from(format!("/tmp/p{no}.idx")),
        session_id: u64::from(no),
        started_ms,
        duration_sec: dur,
        bytes: 1024,
        ended_ms: Some(started_ms + (dur * 1000.0) as i64),
        rollover,
        jitter: false,
        declared_frags: 0,
        missing_frags: 0,
        timeline_start_ms: None,
    }
}

/// 正常连续片按 N 片一组；遇到 rollover 必须切组（不能拼，拼了必失败）。
#[test]
fn merge_groups_break_on_rollover() {
    let parts = vec![
        part(1, 0, 10.0, false),
        part(2, 10_000, 10.0, false),
        part(3, 20_000, 10.0, true),
        part(4, 30_000, 10.0, false),
    ];
    let groups =
        vigilrec_capture::group_parts(&parts, vigilrec_capture::GroupMode::Parts(2), 5.0, false);
    assert_eq!(groups.len(), 3, "rollover 片必须前后各切一刀");
    assert_eq!((groups[0].start, groups[0].end), (0, 2));
    assert_eq!((groups[1].start, groups[1].end), (2, 3));
    assert_eq!((groups[2].start, groups[2].end), (3, 4));

    // 断流留下的时钟空洞（gap 超阈值）同样切组，不硬拼。
    let gap_parts = vec![part(1, 0, 10.0, false), part(2, 999_000, 10.0, false)];
    let gap_groups = vigilrec_capture::group_parts(
        &gap_parts,
        vigilrec_capture::GroupMode::Parts(8),
        5.0,
        false,
    );
    assert_eq!(gap_groups.len(), 2, "断流造成的空洞必须切组");
}
