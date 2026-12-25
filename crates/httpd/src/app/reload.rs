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
/// **只重建代理相关部分**：profile 档、ECH 池由 [`reload_ech`] 单独处理（两者
/// 的构建依据都不在 `net.proxies` 里），限流器走下面的 `limiter().reload()`——
/// 重建限流器会把全局并发信号量归零，等于让所有在途请求的配额凭空消失。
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
    let report = st
        .legs
        .apply(
            &legs,
            &auth,
            vigilrec_net::ProxyFallback::parse(&cfg.net.proxy_fallback),
            &cfg.net.proxy_backups,
        )
        .map_err(|e| e.to_string())?;
    sync_notify_client(st);
    Ok(report)
}

/// 腿部客户端被重建后，同步通知中枢用的客户端（否则通知永远走旧连接/旧代理）。
fn sync_notify_client(st: &AppState) {
    let client =
        vigilrec_notify::Client::new(st.legs.client(vigilrec_net::ProxyLeg::Api)
            as std::sync::Arc<dyn vigilrec_net::HttpClient>);
    st.notify.set_client(client);
    let cfg = st.config.store().load_full();
    st.notify.reload(&cfg.alert);
}

/// `net.ech_hosts` / `net.browser_profile` 热重载（语义见 docs/02 §1.2.1）。
///
/// 下一次探测/取流即用新池：句柄换新快照，并把 **Api 腿**客户端重建成挂新池的
/// 那份；CDN 腿与 browse 腿不动（前者由竞速兜底每次现取池，后者刻意不挂）。
/// 在途录制/探测持有的是旧客户端与旧快照，不被打断——与 refs「settings 变更
/// 重建客户端」同语义。
///
/// 名单与指纹档都没变时**什么都不做**：每个 `PUT /api/config` 都重建池，等于
/// 每次保存都让 ECH 边缘重抽一次签（还会白丢 Api 腿的连接池）。
///
/// 返回 `true` = 池确实被换过。
pub fn reload_ech(st: &AppState) -> bool {
    let cfg = st.config.store().load_full();
    let profile = vigilrec_net::ClientProfile::browser(&cfg.net.browser_profile);
    let Some(pool) = st.ech.reload(&cfg.net, profile) else {
        return false;
    };
    let api_rebuilt = st.legs.replace_ech_pool(pool);
    tracing::info!(api_rebuilt, "ECH 池已按新配置重建");
    sync_notify_client(st);
    true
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
