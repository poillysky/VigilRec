# VigilRec 项目规则

## 硬约束
- 称呼我「老大」。速度优先：改完直接给结论，不截图、不额外可视化。
- 依赖 / 下载一律走国内镜像。
- 本仓库是唯一实现目标：**纯 Rust 单二进制 `vigilrecd`**，不保留 Go。
- `refs/` 第三方项目只读参考，不进构建、不抄代码；`refs/girlcams`（旧 Go）除 agora 外不看。
- 唯一配置文件：仓库根 `config.yml`，字段与语义以 [docs/02-数据模型与配置契约.md](docs/02-数据模型与配置契约.md) 为准；新增/改名/改语义必须先改文档，并同步解析、校验、迁移与测试。
- 默认零转码、零 remux；禁浏览器 / CDP / Chromium / WebView / cgo。
- 前端禁原生表单控件，统一自绘：`SelDropdown`、`SwToggle`、`ui.confirmModal()`、`ui.toast()`、`PlatformConfigModal`。
- 凭据只放本地 `config.yml` / `data/`，禁止进日志、事件、文档、git。
- 文档与实现冲突时，先改文档再改代码。

## 工作方式
- **禁止调用 `new_context` 开新窗口**（除非用户明确要求）；不整读大文件，一律 `Grep -n` 定位 + `Read` 带 `offset/limit` 读行段（每次 ≤200 行）；状态与结论写进 `project_memory.md` 或台账，不靠上下文记忆。
- 任务拆成可独立验收的小项，逐个实现；每项先说明范围与验收标准，完成后自检再进下一项。
- 汇报简短：结论 + 证据（文件/行号）+ 下一步，不贴大段代码。
- 启动程序必须脱离会话：`setsid nohup ... > logs/xxx.log 2>&1 &`，拿 PID；禁止前台占命令框、禁止随终端退出。
- 启动后带日志定时巡检（如每 30s 看日志 + `/healthz`、`/readyz`）；异常立即定位，不假设「没输出就是正常」。
- **开发阶段前后端都不出 release**：后端固定 `cargo build -p vigilrecd`（debug 增量）后跑 `./target/debug/vigilrecd`；前端固定用 Next dev（5173）热更新，不跑 `next build`、不重编二进制。只有明确要求交付/性能验证时才 `--release`。
- 前端栈固定为 **Next.js（App Router）+ React + Tailwind v4**，`output: 'export'` 静态导出到 `web/out`，由 `crates/httpd` 的 rust-embed 内嵌。iOS PWA 壳层（`--app-height` 定高壳、body 不滚、导航栏为壳内 flex 子元素而非 `position:fixed`）是硬性架构，禁止改回 `fixed bottom-0`。

## 参考实现（最高优先级）
1. 每处实现都对照 `refs/` 第三方项目（M3U8Quicker / N_m3u8DL-CLI / StreaMonitor / StripchatRecorder / XhRec / bigo-live-recorder / bililive-go / screc / streamget）与文档，adapter 参数、签名、接口、档位、加密逐字节对齐。
2. 不臆断，结论须回到参考源码求证。
3. 按最标准完整方案实现，不写占位糊弄。
4. 严格按台账顺序逐步实现（`docs/归档/2026-12-06/实施进度/设计对齐记录.md`），自检通过并回填后才进下一条。
5. 发现文档有错可直接改文档（以最正确实现为准），改完再改代码，并在汇报中点明。

## 文档入口
先看 [docs/README.md](docs/README.md)。标准文档 00–06 按序读；历史在 `docs/归档/`，只溯源不维护。

| # | 文档 | 内容 |
|---|---|---|
| 00 | `docs/00-工程红线与事实基线.md` | 红线 R1–R10、规模基线、一致性债 |
| 01 | `docs/01-架构分层与跨层契约.md` | L1–L5 + Infra、依赖矩阵、契约类型 |
| 02 | `docs/02-数据模型与配置契约.md` | config 分段、redb 表、HTTP 路由与鉴权 |
| 03 | `docs/03-录制切片与归档规范.md` | staging/archive 契约、切片、合并、命名 |
| 04 | `docs/04-平台适配与直播状态判定规范.md` | 平台枚举、统一管道、字段矩阵、缺口 |
| 05 | `docs/05-构建测试与运维.md` | cargo、门禁、运行与排障 |
| 06 | `docs/06-框架基座与平台扩展规范.md` | 基座不变量、扩展点、B1–B7 任务 |

## NAS 部署环境
- 连接：`poilly@192.168.2.38:22`，优先用本机密钥 `~/.ssh/id_ed25519_nas`。
- 密码 / sudo 密码只存本地忽略文件 `data/secrets/nas.md`（不入 git，禁止写进本文档或日志）。
- 部署目录：`/vol1/1000/Docker/vigilrec`；容器名 `vigilrec`；日志 `logs/vigilrec.log`；健康接口 `127.0.0.1:8080/healthz`、`/readyz`。
- 巡检流程见 [.trae/skills/vigilrec-nas-triage/SKILL.md](.trae/skills/vigilrec-nas-triage/SKILL.md)。

## Rust 编译与测试
- 默认轻量：`cargo check -p <crate>`（跨包 `--workspace --all-targets`）；未过 check 不 build、不跑全量。局部只跑 `cargo test -p <crate> <filter>`。
- 全量仅在：改 `Cargo.toml`/`Cargo.lock`、改 `build.rs`/宏、跨 crate 公共 API 变更、缓存损坏、提交前。
- 完成前按序：`cargo fmt --all -- --check` → `cargo clippy --workspace --all-targets -- -D warnings` → `cargo test --workspace`，任一失败即停。
- 禁止：无异常时 `cargo clean`、调试用 `--release`、用 `#[allow]` 掩盖真实警告、改公共接口只测单 crate。
