# 发布与 NAS 部署流程

> 固定顺序：**本地门禁 → 同步 GitHub（含 tag）→ 等 GitHub Actions 构建发布镜像 → NAS 拉取镜像并重启验证 → 写文档/收尾**。
> 版本号以 git tag `vX.Y.Z` 为准；镜像由 `.github/workflows/docker-publish.yml` 在 tag push 时自动构建并推送 `poillysky/vigilrec:X.Y.Z` 与 `:latest`（linux/amd64）。

---

## 1. 发布前本地门禁

在仓库根目录 `/Volumes/vol1T/project/VigilRec` 执行，任一失败不进入下一步：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cd web && npm run check    # eslint + tsc
```

再确认凭据不入库：

```bash
git status --short   # data/、config.yml、logs/ 等应被 .gitignore 忽略；不要 add 任何密钥文件
```

---

## 2. 同步 GitHub（并升版本 tag）

1. 确认当前版本：`git tag --sort=-version:refname | head -1`。
2. 提交本轮改动：`git add -A && git commit -m "release: <概要>（X.Y.Z）"`。
3. 打入新 tag（版本号 +1）并推送：

```bash
git tag vX.Y.Z
git push origin main
git push origin vX.Y.Z
```

> tag push 会触发 GitHub Actions 的 `Docker Image` 工作流；`main` 推送不触发镜像构建。

---

## 3. 等待镜像构建完成

1. 查看工作流：仓库 Actions 页面 `Docker Image`，或查询：

```bash
TOKEN=$(printf 'protocol=https\nhost=github.com\n\n' | git credential fill | sed -n 's/^password=//p')
curl -s -H "Authorization: Bearer $TOKEN" \
  "https://api.github.com/repos/poillysky/VigilRec/actions/workflows/docker-publish.yml/runs?per_page=3"
curl -s -H "Authorization: Bearer $TOKEN" \
  "https://api.github.com/repos/poillysky/VigilRec/actions/runs/<run_id>"
```

2. 必须等到 `status=completed` 且 `conclusion=success`，镜像才已推到 Docker Hub。
   - 构建耗时正常约 10–12 分钟。
   - 若长期 `queued`（无 runner 分配），先查 GitHub 状态：`curl -s https://www.githubstatus.com/api/v2/components.json`，`Actions` 为 `degraded_performance` 时只能等待恢复；不要错过恢复后自动开始构建。
3. 可选：用 `docker manifest inspect poillysky/vigilrec:X.Y.Z`（或 NAS 上 `docker manifest inspect`）确认镜像标签存在。

---

## 4. NAS 同步部署

### 4.1 连接与目录

- SSH：`poilly@192.168.2.38:22`，优先用本机密钥 `~/.ssh/id_ed25519_nas`。
- 密码 / sudo 密码只存本地忽略文件 `data/secrets/nas.md`，**禁止写入本仓库文档、日志或 git**；需要 sudo 时可 `echo '<密码>' | sudo -S <命令>`。
- 部署目录：`/vol1/1000/Docker/vigilrec`；compose 服务名/容器名：`vigilrec`。
- 挂载关系见该目录 `docker-compose.yml`（`config.yml`、`data`、`logs`、`media` 挂载；归档挂 `/vol2/1000/Sync/直播录屏`）。
- 端口映射：容器内 `8080` 对外 `8080`；健康接口 `http://127.0.0.1:8080/healthz`、`/readyz`。

### 4.2 升级镜像并重启

```bash
ssh -i ~/.ssh/id_ed25519_nas poilly@192.168.2.38 '
set -e
cd /vol1/1000/Docker/vigilrec
cp -n docker-compose.yml docker-compose.yml.bak.<旧版本>
sed -i "s#poillysky/vigilrec:<旧版本>#poillysky/vigilrec:<新版本>#" docker-compose.yml
grep image docker-compose.yml
echo "<sudo密码>" | sudo -S docker compose pull
echo "<sudo密码>" | sudo -S docker compose up -d
'
```

> 容器配置了 `stop_grace_period: 60s`，重启会等待当前录制收尾与遗留会话归档，耗时十几秒正常；不要强杀。

### 4.3 发布后巡检（必做）

```bash
ssh -i ~/.ssh/id_ed25519_nas poilly@192.168.2.38 '
cd /vol1/1000/Docker/vigilrec
echo "<sudo密码>" | sudo -S docker ps --filter name=vigilrec --format "{{.Names}} {{.Image}} {{.Status}}"
curl -fsS -m 5 http://127.0.0.1:8080/healthz; echo
curl -fsS -m 5 http://127.0.0.1:8080/readyz; echo
echo "<sudo密码>" | sudo -S docker logs --tail 30 vigilrec 2>&1 | tail -20
'
```

验收标准：

- 容器镜像为新版本，状态 `Up ... (healthy)`。
- `/healthz` 返回 `status:ok`；`/readyz` 四项探针（config/disk/db/ffmpeg）`ok=true`。
- 日志无 `错误`/`ERROR`；重启时允许正常的录制收尾与关闭预算警告。
- 多彩首次启动会生成/迁移本机设备号文件 `data/secrets/duocai_device_uuid.txt`（独立实例设备号，不需要从本机复制身份文件）。

### 4.4 回滚

```bash
cd /vol1/1000/Docker/vigilrec
cp docker-compose.yml.bak.<旧版本> docker-compose.yml    # 或 sed 改回旧 tag
echo "<sudo密码>" | sudo -S docker compose up -d
```

镜像标签历史版本仍在 Docker Hub，直接切换 compose 的 image tag 即可回滚。

---

## 5. 收尾

1. 若本轮产生新流程/契约变更，更新 `docs/` 对应文档并提交、推送 GitHub（普通 commit 不触发镜像构建）。
2. 巡检本地开发守护进程如仍在运行，确认与新发布版本代码一致（必要时重启）。
3. 清理本地临时文件；确认 `git status` 干净、凭据未进入 git。
