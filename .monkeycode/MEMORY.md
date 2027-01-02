# 用户指令记忆

## 环境与协作

[回复语言 / 推送分支]
- Date: 2026-09-26
- Context: 用户要求后续用中文回复；推送分支规则
- Instructions:
  - 思考过程和回复都用中文
  - 本地 `/workspace` 的 origin 是 GitHub `toarujs/gitlab-rs`，当前工作分支 `260914-feat-ci-long-polling`（已授权 commit/push）；远程 `/dockerbuild/gitlab-rs` 的 origin 是 Gitee，两边不要互相 `git pull`
  - `certs/` 含站点私钥，禁止 `git add`；`.monkeycode-tmp-files/` 已 gitignore，私钥不进仓库

[生产/金丝雀布局]
- Date: 2026-09-09
- Context: Discovered by Agent while diagnosing bak.toarujs.com dashboard projects load failure
- Category: Operations & Deployment
- Instructions:
  - SSH `root@bak.toarujs.com:22`，密钥 `/workspace/.monkeycode-tmp-files/c91aed91-bak-toarujs-key-1.pem`，加 `-o IdentitiesOnly=yes`
  - 源码目录 `/dockerbuild/gitlab-rs`；金丝雀启动目录 `/dockerbuild/gitlab-rs-cs`，容器 `gitlab-rs-cs`，compose `/dockerbuild/gitlab-rs-cs/docker-compose.yaml`；对外 HTTPS `:9071`（SafeLine）；HTTP `9070->80`；SSH `9078->22`
  - 生产目录 `/compose/gitlab`，容器 `gitlab`；HTTPS `:9061`；HTTP `9060->80`；SSH `9068->22`
  - 金丝雀镜像 `toarujs/gitlab_rs_test:<ver>-novpushN`；生产镜像 `toarujs/gitlab-rs:<CE版本>`；9061 与 9071 禁止共用同一 compose 标签互相跟随
  - 热更新只 `docker compose up -d --no-deps --force-recreate web`，不动 db/redis/runner；生产重建 web 后必须重建 `ci-tls` + `docker restart gitlab-runner`（web IP 变化）
  - 验收用内网 `http://127.0.0.1:9070`（金丝雀）/`9060`（生产），外网 9061/9071 经 SafeLine 会 403

[版本发布不变量与当前快照]
- Date: 2026-12-25
- Context: User instruction while iterating canary-only deploys
- Category: Operations & Deployment
- Instructions:
  - 始终满足 `Hub ≤ 生产(9061) ≤ 金丝雀(9071)`；推 Hub 前确认不超过生产
  - 2026-12-29 快照：Hub `latest`=生产 `19.6.3-novpush20`=`1366268d8c69`；金丝雀 `19.7.0-novpush23`=`ad92f5d3b69f`（repack；首建 `19.7.0-novpush23-firstbuild`=`1428da47af76`；回退 `19.7.0-novpush22`=`be85e797a302`）
  - 构建 tools 段依赖本地 tag `toarujs/gitlab_rs_test:19.3.10-novpush12`（当前别名指向 `be85e797a302`，勿删）
  - 19.7.0 中 `repository_single_vue_app` 移到 `beta/` 且 `default_enabled:true`；`features` 表为空时 flag 生效，金丝雀因有 1 行持久化记录 flag=false（测试时用 `Feature`/DB 开关验证双路径）
  - 数据库/Redis 基线：PG 17.12（`max_connections=100`），Redis 7.4.11（`maxmemory 0`/`noeviction`，AOF 开启）；跨版本升级前先 `pg_dump -U gitlab -Fc gitlabhq_production`
  - 2026-12-30 仓库对齐：`README.md`、`Dockerfile.ce`/`-server`/`-oneclick`、`Dockerfile.workhorse` 均以 CE 19.7.0 为基线；`docker/fonts/` 入库；移除无引用的 `docker/gitlab-rails-overrides-server/`（旧副本，可从 git 历史恢复）

## 构建与部署

[远程编译与打包流程]
- Date: 2026-12-29
- Context: Discovered by Agent while repacking canary 19.7.0 novpush23
- Category: Build Methods / Operations & Deployment
- Instructions:
  - 源码构建树 `/dockerbuild/gr-tags`（`git fetch github 260914-feat-ci-long-polling && git checkout -f FETCH_HEAD`）；共享编译缓存 `CARGO_TARGET_DIR=/dockerbuild/gitlab-rs/target`；`/root/.cargo/bin/cargo build --release -j 16`
  - **必须显式传** `GITLAB_RS_GIT_SHA=<40位commit>`，否则二进制嵌入旧 HEAD；构建后核对 `/version` 或启动日志 `Build git SHA:`
  - 构建上下文 `/dockerbuild/gitlab-rs/ov-ce1970/`（Dockerfile + fonts + entrypoint + overrides + `gitlab-workhorse-rs`）；`docker build -t toarujs/gitlab_rs_test:<tag> .`；输出 `br count: N`（19.7.0 为 2774）
  - 19.7.0 novpush23 repack 二进制 md5 `2014296c802974bb720139bacb56278c`（47003400B，`GITLAB_RS_GIT_SHA=5c87820...`）
  - 构建时容器访问 Ubuntu 源被拒，`Dockerfile` 用 `TOOLS_IMAGE`（默认 `toarujs/gitlab_rs_test:19.3.10-novpush12`）`cp -L` 取 `libwebp.so.7`/`libsharpyuv.so.0`/`brotli`/`libbrotli*`；如该 tag 丢失，先 `docker tag toarujs/gitlab_rs_test:19.7.0-novpush22 toarujs/gitlab_rs_test:19.3.10-novpush12`
  - **overlay COPY 缺口教训**：每个新增/改动 Rails 覆盖层文件必须在 `Dockerfile.ce`/`-server`/`-oneclick` 与 ov 构建 Dockerfile 显式 COPY；曾因缺 `_signup`/`_repository_app` 导致镜像内仍是官方原版
  - CE 独立构建（不依赖 `gitlab/gitlab-ce`）：`docker/Dockerfile.ce-standalone` 从 `ubuntu:24.04` 安装 apt 依赖后下载 `packages.gitlab.com` 的 `gitlab-ce_19.7.0-ce.0_amd64.deb`，复用 `docker/ce-assets/`（官方 `/assets` 与 `locale.gen`）执行 setup；已验证与金丝雀 novpush23 关键文件哈希一致、`br count: 2774`、登录页 200；远程实测 `docker build -f Dockerfile.ce-standalone` 可行，需构建机可访问 Ubuntu 源与 packages.gitlab.com
  - 回退统一：compose 钉旧 tag 后 `up -d --no-deps --force-recreate web`；生产还要重建 `ci-tls`、重启 runner
  - 构建目录备份命名 `docker-compose.yaml.bak-pre-<tag>-<ts>`；库备份 `/dockerbuild/gitlab-rs/backups/pre-<ver>-<ts>.dump`

[版本升级要点（19.3.6 → 19.7.0）]
- Date: 2026-12-29
- Context: Discovered by Agent while absorbing upstream CE releases on canary
- Category: Operations & Deployment / Troubleshooting & Debugging
- Instructions:
  - 强制升级路径示例：19.3.10 → 19.5.10 → 19.6.3（直升被拦）；升前备份 Postgres，等 omnibus `db:migrate` 完成再验收；失败钉旧 tag 回退
  - 19.7.0 要点：字体字节同 19.6.4 但 font-face 哈希名变了（sans `6a4fea6d...`、sans-italic `bf9d6431...`、mono `c4651f97...`、mono-italic `06634eae...`），精简 latin 字体以新名 COPY
  - 19.7.0 `locale/zh_CN/gitlab.po` 以官方为底追加 41 条 `GitlabRs|` 自定义条目（200 KiB 文案改译 10 MiB）
  - 19.7.0 `avatarable.rb`/`_choose_avatar_button`/`profiles/show`/`_tree_content`/`_blob` 均以官方版为底重加 10MiB/挂载/版本面板；`gitlab_rs_cve_guards.rb` Exif 守卫保留官方 `exec_remove_exif!` 控制流（含 `gitlab_exif_strip` 路径），只加固 argv 为 `exiftool -api Struct=0 ... -- <path>`
  - 字体/静态预压：brotli q11 `-P 6` 生成 `.br`（19.7.0 br=2774），Workhorse 响应 `content-encoding: br`
  - 19.7.0 功能并存做法：`_repository_app.html.haml` 覆盖注入 `compress_history_mount`；`public/gitlab-rs-compress-history.js` 观察目标兼容 `js-repository-blob-header-app || js-repository-app`；白名单 UI 以官方 `_signup` 为底追加 allowlist 表单
  - 官方 CVE 守卫 md5：金丝雀 19.7.0 `5b905e9840d902630b2ed6674b566c8f`，生产 19.6.3 `3cd6143f27055afe28bc279222fc50c0`（版本差异，属预期）

## 功能与验证

[加速/会话/鉴权关键契约]
- Date: 2026-10-16
- Context: Discovered by Agent while hardening Rust hotpath acceleration
- Category: Troubleshooting & Debugging
- Instructions:
  - 热路径连接复用：`src/hotpath/pg.rs` 进程级 PG 池（上限 16，`is_closed()` 剔除坏连接）；`src/gitaly/mod.rs` 按 address 缓存 tonic Channel；`src/redis/mod.rs::RedisClient::shared` ConnectionManager 复用
  - 会话鉴权：Rack `SessionId#private_id = "2::"+SHA256(public_id)`，Redis 键 `session:gitlab:2::<64hex>`（`src/hotpath/session.rs` 保留 legacy 兜底）
  - 加速域：`/api/v4/projects`（匿名/PAT）、`:id`（匿名 20 字段，登录回源）、tree/commits/branches/tags/files raw/archive/commit-show/job trace/`/api/v4/user`；响应必须与 `X-Gitlab-Rs-Skip-Accel` 一致（`scripts/verify-accel-parity.sh`，`BASE`/`TOKEN`/`PROJECT_ID`/`JOB_ID`）
  - `src/main.rs` 加速路由必须给未注册 HTTP 方法加 `.fallback(proxy::proxy_handler)`，否则 405 而非回源（曾出生产问题）
  - job trace 加速仅 API `GET/HEAD /api/v4/projects/:id/jobs/:id/trace`（`byte_offset`/`byte_limit` 1..512000）；Web `/-/jobs/:id/raw` 上游本就全量；`verify_workhorse_api!` 端点直接 401/403 属预期
  - senddata：`send_artifacts_entry` base64 需先去空白（`Base64.encode64` 带换行）；注入器返回任意状态码透传（缺条目 404）
  - WebSocket `/-/cable`：`src/proxy/mod.rs` 用 tungstenite 真 upgrade（cable_socket 优先，UnixStream/TCP），注入 `x-forwarded-proto: https`；ActionCable 404 根因是缺该头；curl 需 `--http1.1`
  - 版本指纹：`build.rs` 读 `GITLAB_RS_GIT_SHA`（其次本地 HEAD）；`/version`/`/health` 与启动日志带 `git_sha`；公开 `/api/v4/version` 固定诱饵 `9.5.0`
  - 生产 CID 僵尸根因已修：`src/main.rs` 设 `PR_SET_CHILD_SUBREAPER` + `child-reaper` 线程 `waitpid(-1, WNOHANG)`；核验 `/proc/1/task/*/comm`
  - `entrypoint-server.sh` 在写入 `gitlab.rb` 后追加 `gitlab_rails["internal_api_url"] = "http://127.0.0.1:80"`，避免 Gitaly hook 连回死 workhorse socket

[覆盖层功能与验证要点]
- Date: 2026-12-29
- Context: Discovered by Agent while verifying 19.7.0 feature coexistence
- Category: Operations & Deployment / Troubleshooting & Debugging
- Instructions:
  - 压缩历史：Grape `POST /api/v4/projects/:id/repository/compress_history` + session 中间件 `/-/gitlab-rs/projects/:id/compress_history`（CSRF）；`mode=gc`（Maintainer+ housekeeping eager，重复 409）、`mode=squash`（Owner + `confirm_phrase=path_with_namespace`，gitaly `commit-tree` 无父提交 + `write_ref`，幂等 201 noop）；改后需重启 Puma；前端 JS MutationObserver 防 Vue 覆盖
  - 邀请/白名单：`gitlab_rs_invite_links.rb` 存 Redis 设置（`allowlist_enabled`/`allowlist_domains`，保存时归一化域名、去 `@`/scheme/path）；`email_reject_reason` 返回 `domain_not_allowed`；UI 在 admin general `#js-signup-settings`；admin users/new 邀请入口 `js-gitlab-rs-invite-open`；发信失败 502
  - 版本面板：profile `/-/user_settings/profile` 含 `gitlab-rs-version`；白名单字段断言 `gitlab_rs_invite_allowlist_enabled/_domains`；管理员 real-version endpoint（`gitlab_rs_version_panel.rb`）
  - 白名单端到端模型验证可跑 `gitlab-rails runner`：`GitlabRs::InviteLinks.settings`/`save_settings_from_params!`/`email_reject_reason`，测完恢复原设置
  - 页面渲染验证用容器内 Rails 集成会话：`ActionDispatch::Integration::Session` + `Warden.test_mode!` + `s.login_as(root)`，**每次请求前 `s.reset!`**；项目 153 `root/func-keep-1798163269` 为验证靶标（保留勿删），job 51 作 parity 靶标
  - 19.7.0 断言基线：flag ON 项目页含 `id="js-repository-app"`/`js-gitlab-rs-compress-history` 且无旧 `js-file-browser`；blob 含 `js-repository-blob-header-app`+挂载；flag OFF 含 `id="js-file-browser"`；`#tree-holder` 在 19.7.0 恒存在不可作判据
  - 临时 PAT：`personal_access_tokens.create!(name:..., scopes:['api'], expires_at: 7.days.from_now)`（`1.hour.from_now` 会被判过期）；吊销 `PersonalAccessToken.where(name:...).each(&:revoke!)`（列名 `revoked`）；token 不得写入仓库/回复
  - 辅助脚本随 recreate 丢失需重新 `docker cp`：`/tmp/full_verify.rb`（29 断言）、`/tmp/verify-accel-parity.sh`、`/tmp/q.sh`
  - 已知遗留（未处理）：仓库仍跟踪 `docker/gitlab-workhorse-rs-compiled`（28M，历史遗留）；`cargo clippy --release --lib` 约 210 条风格 warning 无 error；PG autovacuum `never_vac` 约 1963 表；`/var/opt/gitlab/backups` 仅旧 tar，定时备份需另规划

[数据库/Redis 与部署观察]
- Date: 2026-12-29
- Context: Discovered by Agent while auditing canary 19.7.0 health and repo leftovers
- Category: Operations & Deployment / Troubleshooting & Debugging
- Instructions:
  - 金丝雀 19.7.0 novpush23 repack 验收通过：`cargo test --release --lib` 384 passed、29 项页面断言 PASS、parity `ALL_OK`、9 服务 run、日志 0 ERROR、healthy、`/health`/`/users/sign_in` 200、brotli、`/-/mobile.css` 200
  - 性能对比（容器内集成会话，预热+10 次）：novpush23 项目页 avg 210ms/p50 205ms，novpush22 avg 228ms/p50 226ms；blob 196 vs 197ms，页面体积 74KB/65KB 基本一致
  - 大文件风险点：仓库 `docker/gitlab-workhorse-rs-compiled` 28M 已跟踪但 `.gitignore` 只忽略 `docker/gitlab-workhorse-rs`；overrides-server 已清理避免继续分叉
