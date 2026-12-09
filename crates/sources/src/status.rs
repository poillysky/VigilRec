//! 直播状态判定（C3）：把各平台五花八门的原始信号归一成 [`LiveStatus`]。
//!
//! 为什么放共享层：stripchat 的 `public/private/p2p/groupshow`、抖音的 `status==2`、
//! fc2 的 `is_publish`、bigo 的 `alive==1` 表达的是同一件事，但每个适配器都各写了
//! 一遍「真→Public、假→Offline」和「未知串兜底」。归一规则一旦分散，就会漂移成
//! 某家把网络错误当离线、另一家把未知串当在播（04§2.1「任何无法判定都不是
//! Offline」）。
//!
//! 适配器只负责把平台原始事实填进 [`StatusMap`] / [`Signals`]，判定顺序由这里统一
//! 决定——顺序本身是规范，不是实现细节。

use crate::types::{LiveStatus, ProbeFlags};

/// 原始状态串 → 语义态的映射表（大小写不敏感，未命中走 `fallback`）。
///
/// 平台状态串（`virtualprivate`、`p2pvoice` 之类）不是 [`LiveStatus::parse`] 认的
/// 规范串，所以每家自带一张表；共享的是「查表 + 兜底」这套机制，避免各写一遍
/// `match` 且兜底值不一致。
#[derive(Debug, Clone)]
pub struct StatusMap {
    table: Vec<(String, LiveStatus)>,
    fallback: LiveStatus,
}

impl StatusMap {
    /// `entries` 按小写匹配；`fallback` 是未命中时的兜底。
    ///
    /// 兜底值不该是 `Public`：认不出的串当成「在播」会让编排层立刻开录并失败，
    /// 而当成 `Offline` 只是多轮询一次。
    pub fn new(entries: &[(&str, LiveStatus)], fallback: LiveStatus) -> Self {
        Self {
            table: entries
                .iter()
                .map(|(raw, status)| (raw.to_ascii_lowercase(), *status))
                .collect(),
            fallback,
        }
    }

    /// 归一一条原始状态串（自动去空白、忽略大小写）。
    pub fn map(&self, raw: &str) -> LiveStatus {
        let key = raw.trim().to_ascii_lowercase();
        self.table
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, status)| *status)
            .unwrap_or(self.fallback)
    }
}

/// 布尔在线标志 → 语义态。
///
/// `true` 只代表「平台说在播」，不代表可播——有没有拉流地址由 `resolve` 判。
pub fn from_live(live: bool) -> LiveStatus {
    if live {
        LiveStatus::Public
    } else {
        LiveStatus::Offline
    }
}

/// 适配器填的原始事实，交给 [`Self::resolve`] 统一判序。
///
/// 只收「会改变最终结论」的标志：封禁、地区受限。删号（`not_found`）故意不收——
/// 它是终态，必须由平台精确错误体 + 连续确认决定，不能靠一个可能抽风的布尔字段。
#[derive(Debug, Clone, Copy)]
pub struct Signals {
    /// 平台状态串/在线标志归一出来的基础态。
    pub status: LiveStatus,
    /// 被主播拉黑/封禁。
    pub blocked: bool,
    /// 地区限制 / IP 封禁 / 风控。
    pub restricted: bool,
}

impl Signals {
    /// 以某个基础态起步，再按需叠加封禁/受限标志。
    pub fn new(status: LiveStatus) -> Self {
        Self {
            status,
            blocked: false,
            restricted: false,
        }
    }

    /// 由适配器填的原始事实标志构造——**唯一**把 `ProbeFlags` 翻译成判序输入的
    /// 入口。适配器只填标志，不自己决定封禁/受限；这样判定顺序与兜底只有一份。
    pub fn from_flags(status: LiveStatus, flags: ProbeFlags) -> Self {
        Self {
            status,
            blocked: flags.contains(ProbeFlags::BLOCKED),
            restricted: flags.contains(ProbeFlags::RESTRICTED),
        }
    }

    /// 归一成最终 `LiveStatus`。判定顺序（强 → 弱）：
    /// `blocked` → `Blocked`；`restricted` → `Restricted`；否则用 `status`。
    ///
    /// 封禁/受限优先于在播：地区受限时平台可能仍显示在线，但那一路流我们拉不到，
    /// 报 `Public` 只会让编排层每轮开录失败。
    pub fn resolve(self) -> LiveStatus {
        if self.blocked {
            LiveStatus::Blocked
        } else if self.restricted {
            LiveStatus::Restricted
        } else {
            self.status
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stripchat_map() -> StatusMap {
        StatusMap::new(
            &[
                ("public", LiveStatus::Public),
                ("private", LiveStatus::Private),
                ("virtualprivate", LiveStatus::Private),
                ("p2p", LiveStatus::P2P),
                ("p2pvoice", LiveStatus::P2P),
                ("groupshow", LiveStatus::GroupShow),
                ("off", LiveStatus::Offline),
                ("idle", LiveStatus::Offline),
            ],
            LiveStatus::Offline,
        )
    }

    #[test]
    fn map_is_case_insensitive_and_trims() {
        let m = stripchat_map();
        assert_eq!(m.map("virtualPrivate"), LiveStatus::Private);
        assert_eq!(m.map("  P2PVoice "), LiveStatus::P2P);
        assert_eq!(m.map("GroupShow"), LiveStatus::GroupShow);
    }

    #[test]
    fn map_falls_back_for_unknown() {
        let m = stripchat_map();
        assert_eq!(m.map(""), LiveStatus::Offline);
        assert_eq!(m.map("something_new"), LiveStatus::Offline);
    }

    #[test]
    fn from_live_only_public_when_true() {
        assert_eq!(from_live(true), LiveStatus::Public);
        assert_eq!(from_live(false), LiveStatus::Offline);
    }

    #[test]
    fn signals_blocked_wins_over_everything() {
        let s = Signals {
            status: LiveStatus::Public,
            blocked: true,
            restricted: true,
        };
        assert_eq!(s.resolve(), LiveStatus::Blocked);
    }

    #[test]
    fn signals_restricted_wins_over_live() {
        let mut s = Signals::new(LiveStatus::Public);
        s.restricted = true;
        assert_eq!(s.resolve(), LiveStatus::Restricted);
    }

    #[test]
    fn signals_passthrough_when_no_flags() {
        assert_eq!(
            Signals::new(LiveStatus::GroupShow).resolve(),
            LiveStatus::GroupShow
        );
        assert_eq!(
            Signals::new(LiveStatus::Offline).resolve(),
            LiveStatus::Offline
        );
    }

    /// T2 守卫：适配器只填 `ProbeFlags`，判定顺序由 `from_flags` 统一决定。
    #[test]
    fn from_flags_applies_blocked_and_restricted() {
        use crate::types::ProbeFlags;
        let blocked = ProbeFlags::BLOCKED;
        let restricted = ProbeFlags::RESTRICTED;
        assert_eq!(
            Signals::from_flags(LiveStatus::Public, blocked).resolve(),
            LiveStatus::Blocked
        );
        assert_eq!(
            Signals::from_flags(LiveStatus::Public, restricted).resolve(),
            LiveStatus::Restricted
        );
        // 两者同时置位时封禁优先（与 `Signals::resolve` 判序一致）。
        let mut both = ProbeFlags::NONE;
        both.insert(blocked);
        both.insert(restricted);
        assert_eq!(
            Signals::from_flags(LiveStatus::Public, both).resolve(),
            LiveStatus::Blocked
        );
        assert_eq!(
            Signals::from_flags(LiveStatus::GroupShow, ProbeFlags::NONE).resolve(),
            LiveStatus::GroupShow
        );
    }
}
