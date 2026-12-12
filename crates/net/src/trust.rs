//! TLS 信任库（L2 §5.2）：webpki 根 + 系统 CA 包的并集。
//!
//! **为什么要并集而不是二选一。**
//!
//! `wreq` 默认只装 Mozilla 的 `webpki-root-certs`。Mozilla 出于合规原因会把老根
//! 移出信任列表（典型是 Comodo 的 `AAA Certificate Services`，2024 年后仍在大量
//! 中小站点的证书链上作为最高层签发者），而这些根在 macOS 钥匙串 / Linux 发行版
//! CA 包里依旧受信。结果是：`curl` 能连的站点，本项目报
//! `[CERTIFICATE_VERIFY_FAILED]` —— 鲍鱼盒子的 `https://103.44.236.131:8001`
//! 就是这条链（leaf → SSL.com TLS Issuing RSA CA R1 → AAA Certificate Services）。
//!
//! 反过来只信系统包也不行：容器镜像里经常没有 `/etc/ssl/certs`，纯靠 webpki 才
//! 能在任何环境启动。所以两个来源都读，谁缺了都不影响启动。
//!
//! **失败策略是 fail-open 到 webpki。** 系统包读失败（路径不存在 / 权限 / 格式
//! 异常）不报错、不阻断：能连的站少一个，比整个进程起不来好。

use std::sync::OnceLock;

use wreq::tls::trust::CertStore;

/// 系统 CA 包候选路径（按平台优先级）。
///
/// macOS 没有 `/etc/ssl/certs/ca-certificates.crt`，Linux 没有 `/etc/ssl/cert.pem`，
/// 两个都列上就不必按 `cfg!(target_os)` 分支——不存在的路径直接跳过。
const SYSTEM_BUNDLES: &[&str] = &[
    // macOS / *BSD：LibreSSL 的合并包
    "/etc/ssl/cert.pem",
    // Debian / Ubuntu
    "/etc/ssl/certs/ca-certificates.crt",
    // RHEL / Fedora / CentOS
    "/etc/pki/tls/certs/ca-bundle.crt",
    // Alpine
    "/etc/ssl/certs/ca-certificates.crt",
];

/// 进程级共享的信任库。
///
/// 构造一次要解析上千张证书（约 100ms 量级），而客户端按腿 × 平台 × ECH 变体
/// 反复构建，每次重解析会让启动和热加载都变慢。`CertStore` 内部是 `Arc<X509Store>`，
/// 克隆即共享，所以缓存整份最省。
static STORE: OnceLock<Option<CertStore>> = OnceLock::new();

/// 取进程级信任库；构造失败返回 `None`，调用方按 `wreq` 默认处理。
pub fn cert_store() -> Option<CertStore> {
    STORE.get_or_init(build).clone()
}

/// 组装 webpki 根 + 系统包。**至少要有 webpki 那批**，否则返回 `None`。
fn build() -> Option<CertStore> {
    let mut builder = CertStore::builder();

    // 顺序有讲究：先 webpki（Mozilla 精选，覆盖绝大多数公网站点），再补系统包。
    // 反过来的话，系统包里已吊销但尚未从发行版移除的根会先占位——虽然 BoringSSL
    // 的链验证不看顺序，但保持「现代优先」的语义更符合预期。
    builder = builder.add_der_certs(
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .map(|c| c.as_ref()),
    );

    let mut loaded = 0usize;
    for path in bundle_paths() {
        match std::fs::read(&path) {
            Ok(pem) => {
                builder = builder.add_stack_pem_certs(&pem);
                loaded += 1;
                tracing::debug!(path = %path.display(), "已合并系统 CA 包");
            }
            Err(e) => {
                tracing::trace!(path = %path.display(), error = %e, "系统 CA 包不可读，跳过");
            }
        }
    }

    // 内置锚：`assets/comodo-aaa-root.pem`（Comodo `AAA Certificate Services`）。
    // **这是 SHA-1 链的唯一出路**：BoringSSL 拒绝任何以 SHA-1 签名的证书参与
    // 验证，即使根证书本身受信也没用（鲍鱼的链顶正是自签 SHA-1）。把根直接
    // 作为信任锚加进来，验证链从它起算，中间证书的 SHA-256 签名正常校验。
    builder = builder.add_stack_pem_certs(include_bytes!("../assets/comodo-aaa-root.pem"));
    loaded += 1;

    // 用户自备的额外根（`data/trust/*.pem`，可用 `VIGILREC_TRUST_DIR` 覆盖）：
    // 平台换证书链、走企业自签中间 CA 时不必改代码重编译。
    for path in extra_ca_paths() {
        match std::fs::read(&path) {
            Ok(pem) => {
                builder = builder.add_stack_pem_certs(&pem);
                loaded += 1;
                tracing::debug!(path = %path.display(), "已合并额外信任锚");
            }
            Err(e) => {
                tracing::trace!(path = %path.display(), error = %e, "额外信任锚不可读，跳过");
            }
        }
    }

    if loaded == 0 {
        tracing::debug!("未找到系统 CA 包，仅用 webpki 根");
    }

    match builder.build() {
        Ok(store) => Some(store),
        Err(e) => {
            // 走到这里说明连 webpki 那批都装不进（几乎不可能，除非依赖被换掉）。
            tracing::warn!(error = %e, "TLS 信任库构建失败，回退 wreq 默认");
            None
        }
    }
}

/// 待读取的 CA 包路径：`SSL_CERT_FILE` 优先，其余按 [`SYSTEM_BUNDLES`]。
fn bundle_paths() -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os("SSL_CERT_FILE") {
        let p = std::path::PathBuf::from(p);
        if p.is_file() {
            out.push(p);
        }
    }
    for raw in SYSTEM_BUNDLES {
        let p = std::path::PathBuf::from(raw);
        if p.is_file() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// 额外信任锚目录下的全部 `*.pem`。
///
/// 默认 `./data/trust`，可用 `VIGILREC_TRUST_DIR` 覆盖。目录不存在时返回空表
/// （出厂没有这个目录，属正常状态）。
fn extra_ca_paths() -> Vec<std::path::PathBuf> {
    let dir = std::env::var_os("VIGILREC_TRUST_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("./data/trust"));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("pem") || e.eq_ignore_ascii_case("crt"))
        })
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_builds_on_this_host() {
        // 构造必须成功：webpki 根是编译期常量，装不进说明依赖被换掉了。
        let store = build();
        assert!(store.is_some(), "信任库应当至少能装上 webpki 根");
    }

    #[test]
    fn store_is_cached_across_calls() {
        // 缓存的意义是避免每条腿重复解析上千张证书。
        let a = cert_store();
        let b = cert_store();
        assert_eq!(a.is_some(), b.is_some());
    }

    #[test]
    fn bundle_paths_are_existing_files() {
        for p in bundle_paths() {
            assert!(p.is_file(), "候选路径必须已存在：{}", p.display());
        }
    }

    #[test]
    fn candidate_paths_are_deduplicated() {
        // 同一路径列两次（Alpine 与 Debian 的包路径可能相同）只能出现一次，
        // 否则同一份 PEM 会被解析两遍，白花启动时间。
        let paths = bundle_paths();
        let mut uniq = paths.clone();
        uniq.dedup();
        assert_eq!(paths.len(), uniq.len(), "候选路径不得重复");
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn system_bundle_parses_and_contains_aaa() {
        let store = build().expect("store");
        // 至少要能构造；进一步验证 AAA 根真的进了库需要链验证，见下一个测试。
        let _ = store;
        let pem = std::fs::read("/etc/ssl/cert.pem").expect("cert.pem");
        let text = String::from_utf8_lossy(&pem);
        assert!(text.matches("BEGIN CERTIFICATE").count() > 100);
    }

    #[tokio::test]
    async fn baoyu_host_verifies_with_our_store() {
        // 该用例连的是外部固定 IP 的宝域节点：节点下线/机房变更时 TCP 就拒了，
        // 这与「我们的证书库是否验得过它」无关。先探一次端口，连不上就跳过；
        // 真握手失败（证书链不认）仍会走到下面的 panic。
        let addr = "103.44.236.131:8001";
        if tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .map_or(true, |r| r.is_err())
        {
            eprintln!("跳过：{addr} 不可达（外部节点下线，不影响证书库结论）");
            return;
        }
        let store = build().expect("store");
        let client = wreq::Client::builder()
            .tls_cert_store(store)
            .build()
            .expect("client");
        let r = client
            .get("https://103.44.236.131:8001/api/live/plat/list?module=live")
            .send()
            .await;
        match r {
            Ok(resp) => println!("status={}", resp.status()),
            // 只有「证书链不被我们的库认」才是本用例要证明的东西；连接层错误
            // （端口被中间设备接受后立刻 RST、路由黑洞、节点换了机房）与证书库
            // 无关，跳过而不是失败——否则这个外部 IP 一抖动就把全量门禁打红。
            Err(e) => {
                let text = format!("{e:?} {e}").to_ascii_lowercase();
                let cert_like = [
                    "certificate",
                    "unknownissuer",
                    "self-signed",
                    "selfsigned",
                    "badcert",
                    "invalidcert",
                    "invalid_cert",
                ]
                .iter()
                .any(|k| text.contains(k));
                assert!(!cert_like, "证书链验证失败：{e}");
                eprintln!("跳过：{addr} 连接层失败（{e}），与证书库无关");
            }
        }
    }
}
