# Vendored wreq 0.16.5 — 私有补丁

本目录是 `wreq` 0.16.5 的 vendored 副本（来源 crates.io 原包，未改上游逻辑），
带一处**私有补丁**，供 VigilRec 的 ECH 腿使用。

## 补丁内容：`TlsOptions::ech_config_list`

上游 `wreq` 的 `TlsOptions` 只有 `enable_ech_grease`（发 GREASE 占位，**不是真 ECH**），
无法注入真实 `ECHConfigList`。本补丁在 BoringSSL 握手前调用
`SSL_set1_ech_config_list`：

| 文件 | 改动 |
|---|---|
| `src/tls.rs` | `TlsOptions` 新增 `pub ech_config_list: Option<Vec<u8>>`；`TlsOptionsBuilder::ech_config_list()`；`Default` 置 `None` |
| `src/tls/conn.rs` | `HandshakeSettings` 新增同名字段；`setup_ssl` 与 `setup_ssl2` 在握手前 `set_ech_config_list(list)`；`from_options` 透传 |

**顺序要求**：`set_ech_config_list` 必须在 emulation 的 TLS 组应用**之后**执行——
ECH 只替换外层 SNI，内层 ClientHello 仍须是完整 Chrome 指纹（否则 ECH 腿与直连腿指纹分叉，
本身就是 bot 信号）。

## 为什么 vendor 而不是 fork

`wreq-util` 的 `Profile` 类型来自它自己依赖的 `wreq`。若用 fork 而不 `[patch]`，
依赖图里会同时出现 registry 版与本地版两份 `wreq`，模拟档类型对不上。

`Cargo.toml` 根处：

```toml
[patch.crates-io]
wreq = { path = "vendor/wreq" }
```

## 升级流程

1. 解包新版 wreq 到 `vendor/wreq`（替换，勿叠加）。
2. 按上表重新移植补丁（`src/tls.rs` 3 处、`src/tls/conn.rs` 4 处）。
3. `cargo check --workspace`，确认 `wreq_util::emulate::Profile` 与本 vendored 版本
   的 `Emulation` 类型仍匹配。
4. 跑 `cargo test -p vigilrec-net` 的 ECH 单测（含 `TlsOptions` 字段存在性守护）。
5. 上游若合并等效功能（issue/PR），删除本目录与 `[patch]` 段。

## 已知差异

vendored 副本是 0.16.5，与 `refs/StripchatRecorder/vendor/wreq`（0.16.4）**不是同一版本**；
补丁语义一致（同样 4+3 处注入点），但 0.16.5 额外带 `cookies-psl` feature 与 cookie
Public-Suffix 处理。本项目不使用 `cookies-psl`，无行为差异。
