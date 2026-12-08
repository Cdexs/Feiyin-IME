---
name: build-default-release
description: 项目构建默认规则：在没有特别指令时，默认只编译/产出 release 构建产物（跳过耗时的 debug 单元测试编译）。触发 GitHub Actions 手动构建时默认 run_tests=false。
---
# 项目默认构建规则（仅出 release）

- **默认只出 release**：在未收到“跑全量测试 / 运行单测”等特别指令前，构建与出包默认只走 `release` 路径，跳过耗时较长的 Rust debug 测试编译（`cargo test`）。
- **GitHub Actions 手动出包**：触发 `.github/workflows/build.yml` 时，默认 `run_tests=false`；仅当用户明确要求先跑测试验证，或走 `.github/workflows/release.yml` 正式发版时，才运行全套单元测试。
- **支持选端**：按用户指令选择 `windows`、`macos` 或 `both`，Windows 默认同时产出 Inno Setup 安装包（`.exe`）与绿色便携版（`.zip`）。
