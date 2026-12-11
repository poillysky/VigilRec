//! 配置变更后的热重载：通知渠道、代理三腿、域磁盘水位。

use super::state::AppState;

/// 配置变更后热重载通知渠道（`18§5.2` / N-10）。
///
/// 只在 `alert` 段真的变了才重建渠道：每次 `PUT /api/config` 都重建会让
/// 去重表被搬运一遍（虽然逻辑上无损），且会打断正在进行中的扇出。
/// 返回值是 `(旧渠道数, 新渠道数)`，`None` 表示没动。
pub(crate) fn reload_notify(st: &AppState) -> Option<(usize, usize)> {
    let cfg = st.config.store().load_full();
    let (before, after) = st.notify.reload(&cfg.alert);
    if before == after && !st.notify.current().has_sink() {
        return None;
    }
    Some((before, after))
}

/// 按当前配置重建代理三腿（PX-2）。
///
/// **只重建代理相关部分**：profile 档、ECH、限流器都不动——重建限流器会把
/// 全局并发信号量归零，等于让所有在途请求的配额凭空消失。
pub fn reload_proxy(st: &AppState) -> Result<vigilrec_net::ReloadReport, String> {
    let cfg = st.config.store().load_full();
    let legs = vigilrec_net::ProxyLegs::from(&cfg.net.proxies);
    let auth = vigilrec_net::auth_from_config(&cfg.net.proxy_auth);
    // `net.limits.*` 与三腿共用同一个热加载入口：改了每 host 速率或全局
    // 并发上限，必须立刻生效。只在这里做而不在启动时单独处理，是因为
    // 启动路径本来就会 `from_net_config` 建一遍，两条路径各写一遍必然漂移。
    st.legs
        .limiter()
        .reload(vigilrec_net::LimitConfig::from_net(&cfg.net.limits));
    st.legs
        .apply(
            &legs,
            &auth,
            vigilrec_net::ProxyFallback::parse(&cfg.net.proxy_fallback),
            &cfg.net.proxy_backups,
        )
        .map_err(|e| e.to_string())
}

/// 配置变更后同步域磁盘生命周期（12§9.1）。
///
/// 不重建整个 `LifecycleSet` 而是增量 [`vigilrec_capture::LifecycleSet::sync_from_config`]：
/// 域根没变时保留清扫进度，否则每改一个无关开关都会把清扫周期打回「立刻到点」，
/// 触发一轮全量清扫。
pub(crate) fn reload_lifecycle(st: &AppState) {
    let cfg = st.config.store().load_full();
    st.lifecycle.lock().sync_from_config(&cfg);
}
