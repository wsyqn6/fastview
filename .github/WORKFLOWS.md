# GitHub Actions 使用指南

## 📋 概述

本项目只维护 **Windows** 一条发布线，配置了两个 workflow：

1. **CI (`ci.yml`)** —— 格式、clippy 与测试
2. **Release (`release.yml`)** —— 推送 `v*` tag 时构建并创建 Release

> 不构建 Linux / macOS：WIC、系统缩略图、单实例、文件关联、DWM 材质均为 Windows 专属，非 Windows 目标当前无法编译。详见 `AGENTS.md` 的「平台策略」。

---

## 🔄 CI Workflow

### 触发条件

- push 到 `main` 或 `explore/gpui`（只改 `**.md` / `docs/**` 时不触发）
- Pull Request 到 `main`
- 手动 `workflow_dispatch`

同一分支的新提交会取消排队中的旧运行（`concurrency`），不会两个 job 抢同一份缓存。

### 执行任务

`check`（`windows-latest`，约 5 分钟）：

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --bin fastview
```

release 构建只在 tag 时做一次，CI 不再重复构建 `--release`。

本地复现 CI 失败：

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test --bin fastview
```

---

## 🚀 Release Workflow

### 触发条件

推送以 `v` 开头的 tag：

```bash
git tag -a v0.4.0 -m "FastView v0.4.0"
git push origin v0.4.0
```

### 执行流程

构建与发布在同一个 job 内完成（不经过 artifact 中转），约 6~7 分钟：

1. 用 tag 名（去掉前缀 `v`）覆写 `Cargo.toml` 的 `version`，并写入 `FASTVIEW_VERSION` / 四段数字版本
2. `cargo build --release`
3. 用 Inno Setup 编译 `installer\FastView.iss`，产出 `FastView-Setup-<version>-x64.exe`（per-user 安装器；runner 缺少 Inno 6.5+ 或官方简体中文翻译时自动补装 6.7.4）
4. 打包 `fastview-windows-x86_64.zip`（仅含 `fastview.exe`）
5. 生成 `SHA256SUMS.txt`
6. 运行 `winget\generate.ps1` 生成 4 个 winget 清单并上传为 `winget-manifests` artifact
7. 创建 GitHub Release（安装器、便携 zip、校验和），并自动生成发布说明
8. 若仓库配置了 `WINGET_TOKEN`（带 `public_repo` 的 PAT），用 wingetcreate 自动向 `microsoft/winget-pkgs` 提交 PR；未配置则跳过

### winget 首次提交

首次发布 winget 包需手动提交一次（之后可由 `WINGET_TOKEN` 自动更新）：

```powershell
# 安装 wingetcreate 后，用 release 产物生成清单
pwsh winget/generate.ps1 -Version 0.7.0 -InstallerPath target/release/FastView-Setup-0.7.0-x64.exe
wingetcreate submit target/winget
```

包标识为 `wsyqn6.FastView`，清单目录 `manifests/w/wsyqn6/FastView/<version>/`。

---

## 📝 发布新版本步骤

1. 更新 `CHANGELOG.md`，把 `[Unreleased]` 内容归入新版本并写明日期
2. 更新 `Cargo.toml` 的 `version`（与 tag 一致，release 时会被 tag 覆写）
3. 本地验证后提交，并把 `main` fast-forward 到开发线：

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --bin fastview

git add -A
git commit -m "chore: 准备 0.4.0 发布"
git checkout main
git merge --ff-only explore/gpui
git push origin main
```

4. 等 `main` 上的 CI 通过后再打 tag：

```bash
git tag -a v0.4.0 -m "FastView v0.4.0"
git push origin v0.4.0
```

5. 在 Actions 中确认 Release workflow 完成，检查 Releases 页面的产物与说明

---

## 🐛 故障排查

### CI 失败

按 `check` 的 step 顺序在本地复现：`fmt --check` 不过就 `cargo fmt`；clippy 带 `-D warnings`，警告即错误；测试只跑 `--bin fastview`。

### Release 失败

- **权限不足**：`create-release` 需要 `permissions: contents: write`（已配置）
- **tag 格式错误**：必须以 `v` 开头（如 `v0.4.0`）
- **版本号注入**：release 用 tag 覆写 `Cargo.toml`，本地提交的版本号仅用于开发期

### 构建缓存

已配置 `Swatinem/rust-cache@v2`，缓存 Cargo registry、构建产物与 `target`；缓存失效时首次构建约 5~10 分钟。

---

## 🔗 相关资源

- [GitHub Actions 文档](https://docs.github.com/en/actions)
- [dtolnay/rust-toolchain](https://github.com/dtolnay/rust-toolchain)
- [Swatinem/rust-cache](https://github.com/Swatinem/rust-cache)
- [softprops/action-gh-release](https://github.com/softprops/action-gh-release)
