---
name: build-default-release
description: 项目构建与出包规则：未经用户明确指令，禁止启动构建或出包程序；收到明确构建指令后，默认只编译/产出 release 构建产物（GitHub Actions 手动构建默认 run_tests=false）。
---
# 项目构建与出包规则

- **未经明确指令禁止启动构建/出包**：在没有收到用户**明确**的构建或出包指令前，**绝对禁止**启动本地构建/出包程序（如 `scripts/build-macos.sh`、`cargo build --release`、`cargo tauri build`、`build.bat` 等）或触发 GitHub Actions 构建/发版工作流（`.github/workflows/build.yml`、`release.yml`）。
  - 完成代码开发、问题修复或遇到构建失败时，均须先向用户汇报状态，严格等待用户明确下达构建指令后再执行，不得擅自启动或重试构建。
- **默认只出 release**：在未收到“跑全量测试 / 运行单测”等特别指令前，构建与出包默认只走 `release` 路径，跳过耗时较长的 Rust debug 测试编译（`cargo test`）。
- **GitHub Actions 手动出包**：仅在用户明确要求构建或发版时触发；触发 `.github/workflows/build.yml` 时默认 `run_tests=false`；仅当用户明确要求先跑测试验证，或走 `.github/workflows/release.yml` 正式发版时，才运行全套单元测试。
- **支持选端**：按用户明确指令选择 `windows`、`macos` 或 `both`，Windows 默认同时产出 Inno Setup 安装包（`.exe`）与绿色便携版（`.zip`），macOS 默认同时产出 `.app.zip` 与 `.dmg`。
