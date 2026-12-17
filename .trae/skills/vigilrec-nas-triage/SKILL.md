---
name: vigilrec-nas-triage
description: 连接 NAS 实机排查 VigilRec 录制告警与错误，分析根因并做优雅降级修复。用于 NAS 运行时异常、日志排查、录制中断、bug 修复与上线验证；不用于纯功能开发。
---

# VigilRec NAS 实机排障

目标：连上 NAS 看真实运行状态 → 从录制告警/错误里定位根因 → 修代码/配置，让异常优雅降级，**程序不出现硬报错、崩溃或刷屏，不把可恢复异常做成致命错误**。

## 1. 连接 NAS（只连接，不猜测）

- 主机：`poilly@192.168.2.38:22`，优先用本机密钥 `~/.ssh/id_ed25519_nas`。
- **凭据红线**：密码、sudo 密码、Cookie、token 只从运行时环境或用户处获取，禁止写入 skill、文档、日志、git；命令输出敏感字段必须脱敏。
- 若需要 `sudo`，密码仅经 stdin 传递（如 `printf '%s\n' "$NAS_SUDO_PASS" | sudo -S ...`，`NAS_SUDO_PASS` 由运行时提供）；不要把密码打进命令历史/汇报。

基础连接与目录：

```sh
ssh -i ~/.ssh/id_ed25519_nas -o ConnectTimeout=10 poilly@192.168.2.38 '
  date
  docker ps --filter name=vigilrec --format "{{.Names}} {{.Image}} {{.Status}}"
  ls -lh /vol1/1000/Docker/vigilrec/logs/
'
```

NAS 部署位置（compose 所在目录）：

- 根目录：`/vol1/1000/Docker/vigilrec`
- 配置：`/vol1/1000/Docker/vigilrec/config.yml`（单文件挂载进容器 `/app/config.yml`）
- 日志：`/vol1/1000/Docker/vigilrec/logs/vigilrec.log`
- staging：`/vol1/1000/Docker/vigilrec/media/staging`
- archive：挂载自 `/vol2/1000/Sync/直播录屏` → 容器 `/app/archive`
- 容器名：`vigilrec`，镜像 `poillysky/vigilrec:<版本>`

## 2. 实机巡检顺序（每轮都做）

1. **容器与探针**
   ```sh
   ssh -i ~/.ssh/id_ed25519_nas poilly@192.168.2.38 '
     curl -sS -m 5 http://127.0.0.1:8080/healthz; echo
     curl -sS -m 5 http://127.0.0.1:8080/readyz; echo
   '
   ```
   再核对 Docker 健康状态：`docker ps` 的 `healthy/unhealthy`。若应用 `healthz/readyz` 正常但容器 `unhealthy`，先查 `HEALTHCHECK` 与配置的 `rpc.bind` 是否一致。
2. **看当前是否在录 + 文件在不在长**
   ```sh
   ssh -i ~/.ssh/id_ed25519_nas poilly@192.168.2.38 '
     find /vol1/1000/Docker/vigilrec/media/staging -maxdepth 4 -type f \
       -printf "%TH:%TM %s %p\n" 2>/dev/null | sort | tail -10
   '
   ```
   staging 文件时间停在过去 = 房间已停录/异常；仍增长 = 有活跃录制，**不要随意重启容器**。
3. **拉日志做聚合分析**（不要肉眼翻 600KB）
   ```sh
   scp -i ~/.ssh/id_ed25519_nas poilly@192.168.2.38:/vol1/1000/Docker/vigilrec/logs/vigilrec.log /tmp/nas_vigilrec.log
   ```
   用 Python 解析 JSON 行，按 `level/target/fields.message` 统计 WARN/ERROR，先看最近时间窗（如最近 1 小时或本次部署之后），再对照全天趋势。
4. **对照真实配置与房间**（只打印 platform/url/enabled/name，不打印凭据）
   ```sh
   ssh -i ~/.ssh/id_ed25519_nas poilly@192.168.2.38 'python3 - <<'"'"'PY'"'"'
   import yaml
   d=yaml.safe_load(open("/vol1/1000/Docker/vigilrec/config.yml"))
   print("rooms", d.get("rooms"))
   print("platforms", [k for k,v in (d.get("platforms_cfg") or {}).items() if isinstance(v,dict) and v.get("enabled")])
   PY'
   ```
   注意房间 URL 单独看即可；`pandatv`、`douyin` 等允许裸数字/裸 ID，容易与其它平台的 URL 解析器串台。
5. **看完整日志上下文**：把告警前后 30~120 秒的所有行按时间线串起来，确认它到底是上游断流、网络超时、鉴权失效、本地 bug、容器配置问题，还是正常收尾。

## 3. 录制告警/错误的根因分析框架

按链路自下而上定位，禁止只按日志文案猜：

- **容器/环境**：健康检查端口、单文件 bind-mount、磁盘水位、代理出口、DNS/超时。
- **入口/调度**：房间平台与 URL 是否匹配、重复任务/幽灵守护、平台熔断、退避与并发配额。
- **平台适配器**：探测结果是否误判（unknown/offline/not_found/auth_required）、缓存与 token 刷新、列表/详情字段。
- **取流协议**：HLS 清单/分片 403、FLV 停滞、RTMP 重连、Agora 静默/重进房、BIGO native TCP 重连。
- **落盘/归档**：分片写入、切分、合并、最终归档失败是否保留源片。
- **前端/API**：只是展示错误快照还是后端真的失败。

判定表（先分类，再动手）：

| 现象 | 先查 | 常见根因 |
|---|---|---|
| 容器 unhealthy 但接口正常 | `rpc.bind`、Dockerfile HEALTHCHECK、compose override | 端口写死、配置改端口未同步 |
| 持续刷某个平台的 keepalive/守护日志 | 该守护是否做了平台校验 | URL 解析器过于宽松，裸数字跨平台串台 |
| 配置保存反复 WARN | 是否单文件挂载 | `rename(tmp→config.yml)` EBUSY |
| 录制中大量 FLV 停滞/重连 | staging 文件、平台是否已下播 | 流真的结束 vs 网络抖动；确认重试上限/退避是否合理 |
| HLS 清单/分片 403/过期 | 平台 token/session/守护 WS | 守护断连、token 短命、鉴权失效 |
| Agora 无帧/静默/rejoin | 首帧超时、RTCP/PLI、云代理、信令 | 网络抖动 vs 频道无发布者；区分正常下播与真故障 |
| 平台连续探测失败/熔断 | 响应码/错误体 | 429/5xx 风控、Cookie 失效、单房间故障连坐平台 |
| 归档合并失败/时间轴退化 | 各 part 台账、ffprobe、源片是否保留 | 缺片、异常分片、合并参数；绝不能丢源素材 |

## 4. 修复原则（核心）

- **先改文档，再改代码**：涉及字段/状态/错误码/默认行为时，先同步 `docs/02`/`docs/04`/`docs/05` 与台账，再实现并补测试。
- **根因修复**：不要只降日志级别掩盖问题；能定位到平台串台、状态机、路径、并发、配置契约就修根本。确实属于预期噪声时才降级日志（如每 30s 的预热刷新改 debug）。
- **优雅处理异常**：
  - 可恢复异常不要变成硬报错：超时/限流/上游 5xx/解析失败应落 `unknown`/`rate_limited`/`retryable` 状态或退避重试，保留上次运行态，不把房间永久判死。
  - 可降级就降级：网络/代理/守护失败走 fallback；无法原子 rename 的挂载点直接安全就地写；平台私有协议失败回退网页源；不可用能力显式返回最终状态而不是 panic。
  - 进程内禁止对运行期输入 `unwrap()/expect()/panic!`；错误统一走 `SourceError`/`StreamEnd`/`LayerError` 等稳定分类，产生点给出 retryable / recovery。
  - 失败不能拖垮全局：单房间故障不连坐平台熔断；重连/退避有上限或指数退避；停止/取消/清理必须可收敛，不留幽灵任务。
  - 告警分级要合理：持续刷屏的 WARN 要么修根因，要么合并/限频/降级；ERROR 只留给需要人工介入或终态错误。
  - 绝不静默吞掉数据错误：媒体/归档失败必须保留 staging 源片并记录可诊断日志，不做不可恢复的删除。
- **验证闭环**：
  1. 新增/覆盖失败路径单测（平台守卫、挂载点写入、降级、取消/重连）。
  2. `cargo fmt --all -- --check` → `cargo clippy --workspace --all-targets -- -D warnings` → `cargo test --workspace`；前端改动跑 `cd web && npm run check`。
  3. 涉及部署行为时更新 `Dockerfile`/compose 并确认改动只在下次重建后生效；不要为了验证直接重启正在录制的容器。
- **上线 NAS**：
  - 先看 staging 是否在写；正在录制时未经用户同意不重启容器。
  - 备份 `docker-compose.yml` → 改 tag/健康检查 → `docker compose pull && docker compose up -d` → 验证 `healthz`、`readyz`、容器 `healthy`、日志无新增 WARN/ERROR 风暴。
  - 汇报：现象 → 根因证据（文件/行号/日志）→ 修复 → 验证结果 → 是否已部署。

## 5. 本仓库已知高发点（可直接核对）

- `crates/sources/src/adapters/fc2_ws_keepalive.rs`：FC2 长连接守护只能由 `ctx.platform == "fc2"` 获取；裸数字 URL（如 douyin 房间号）不得误触发。
- `crates/config/src/lib.rs`：`config.yml` 单文件 bind-mount 无法 `rename`，按 `st_dev` 判断挂载点后就地写；保存告警不应刷屏。
- `Dockerfile`：`HEALTHCHECK` 应跟随 `rpc.bind` 端口，不可只写死默认 `18080`。
- `crates/capture-core/src/flv_driver.rs`、`crates/app/src/engine/run/*`：区分流正常结束与 CDN 抖动；重连/退避/判死阈值必须与平台和配置一致。
- 告警/状态契约以 `docs/04-平台适配与直播状态判定规范.md` 为唯一真相，容器部署以 `docs/05-构建测试与运维.md` 为准。
