# voice-ime 测试与构建规范

> 本文件是 tester-1 执行构建/验证任务的权威参考。
> 上一个版本：`collab/build-guide.md`（已整合进本文档）

---

## 一、构建流程

### 构建原则

**不要频繁出包。** 构建耗时约 47s，必须由 Orchestrator 明确指令后才出包。

> **默认只出 release（2026-12-08 规则）**：无论本地或 GitHub Actions（`.github/workflows/build.yml`），在没有特别指令时**默认只编/出 `release` 产物**（`run_tests=false`，跳过耗时较长的 debug 单测编译）；仅在用户明确要求跑单测验证，或通过 `.github/workflows/release.yml` 正式发版时才运行完整单元测试。

| 场景        | 操作                    |
| --------- | --------------------- |
| 单个代码改动完成  | `cargo check`，**不出包** |
| 多个任务全部完成  | 合并一次 release 构建       |
| 需要端测/视觉验收 | 才出 release 包          |

### Release 构建流程（3 步，严格按顺序）

#### Step 1 — 退出运行中进程

```bash
powershell -Command "Get-Process feiyin-ime,feiyin-ime-nor,voice-ime-ui,feiyin-ime-ui,crash-reporter,feiyin-asr-gateway -ErrorAction SilentlyContinue | Stop-Process -Force"
```

> 名单含 `feiyin-ime-nor`：BUILD-017 实测发现该 8-9 遗留构建会持单实例 mutex，导致新包启动报
> `Application already running, exiting`（名单外进程，原命令漏杀）。若有其它命名变体同样持有 mutex，一并补入。

#### Step 2 — 前端 + Tauri UI

```bash
# 前端构建（~600ms）
cd /d/Workspace/CodeLab/voice-ime/ui && npm run build

# Tauri UI release（含 custom-protocol 内嵌前端）
cd /d/Workspace/CodeLab/voice-ime
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
```

#### Step 3 — 主程序

```bash
cd /d/Workspace/CodeLab/voice-ime
cargo build --release
```

### 产物位置【强制规则】

| 产物   | 最终路径                              |
| ---- | --------------------------------- |
| 主程序  | `target/release/feiyin-ime.exe`    |
| 配置界面 | `target/release/feiyin-ime-ui.exe` |

> ⚠️ Tauri UI 构建产物实际可能落在 `src-tauri/target/release/`，需手动复制到 `target/release/`。

### Step 4 — 同步到 Publish/【强制，出包必须执行，不可跳过】

**bash / WSL：**

```bash
cp target/release/feiyin-ime.exe Publish/
cp target/release/feiyin-ime-ui.exe Publish/
cp target/release/crash-reporter.exe Publish/
cp target/release/feiyin-asr-gateway.exe Publish/
# 🔴 规则 toml 必须一并同步（见下方「toml 三副本」强制项）
cp scene-rules.toml Publish/ && cp scene-rules.toml target/release/
cp itn-rules.toml   Publish/ && cp itn-rules.toml   target/release/
ls -la Publish/*.exe Publish/*.toml target/release/*.toml
```

#### 🔴 toml 三副本同步【2026-08-09 BUILD-015 补入，此前本步骤只同步 exe，是缺陷】

`scene-rules.toml` / `itn-rules.toml` 各有**三副本**：仓库根 `./`、`Publish/`、`target/release/`。
**根目录是唯一权威源**（受 git 管辖），另两处是运行时副本。

依据 `[TOML-STALE-001]`：`target/release` 下陈旧的外置 toml 会**静默覆盖新的内置默认** ——
即用户实际跑的规则不是代码里的规则，且**无任何报错**。

**验证命令（三处 hash 必须相同）**：
```bash
sha256sum ./scene-rules.toml Publish/scene-rules.toml target/release/scene-rules.toml
sha256sum ./itn-rules.toml   Publish/itn-rules.toml   target/release/itn-rules.toml
```

⚠️ **最容易漏的场景**：toml 由**另一端（macOS）改动后经 merge 进来**。此时本端源码没动、
`cargo build` 一切正常，但运行时副本仍是合并前的旧版。
**2026-08-09 BUILD-015 实际发生过**：`scene-rules.toml` 于 `f96c817`（macOS Phase 4 场景感知，08-05）
变更，经 merge `7e76465`（08-08）进入本端，而 `Publish/` 与 `target/release/` 两副本仍停留在 **08-03 版**
（41714B vs 新版 45591B，差 3877B 实质内容）。该窗口内恰好没有出包，故未流到 Gavin 手上，
但**若本次不检查就会随包发出**。

> **不要同步的文件**：`Publish/` 同时是 Gavin 的运行目录，`config.toml`、`wordbook.sqlite`、
> `debug.log`、`version_check.json` 属**用户运行时数据**，一律不得从 `target/release/` 覆盖过去。

**PowerShell：**

```powershell
Copy-Item -Path "target\release\feiyin-ime.exe" -Destination "Publish\" -Force
Copy-Item -Path "target\release\feiyin-ime-ui.exe" -Destination "Publish\" -Force
Copy-Item -Path "target\release\crash-reporter.exe" -Destination "Publish\" -Force
Copy-Item -Path "target\release\feiyin-asr-gateway.exe" -Destination "Publish\" -Force
Get-ChildItem -Path "Publish\*.exe" | Select-Object Name, LastWriteTime, Length
```

确认三个文件时间戳均为本次构建时间，Publish/ 为发布暂存目录，必须与 target/release/ 保持同步。出包任务必须执行此步骤，不可跳过。

> 🔴 **本步是动作，不是核验** —— 本步做完只证明「`cp` 发了」，不证明「内容对了」。
> 结果级核验见 `一·五、出包核验清单`（第八项 `sha256sum` 三副本比对）。

#### VC++ 运行库 app-local（DEC-085 / RELEASE-VCRT-APPLOCAL-399，2026-09-24 补入）

`Publish/` 与安装包必须自带 VC++ 2015-2022 x64 运行库（**不是** Windows 自带；干净系统缺则 exe 启动失败）。
最小清单（由 `Publish/` 下全部 exe/dll 的 `dumpbin /dependents` 汇总得出）：

| DLL | 来源（VS Redist，vswhere 动态定位，版本号不写死） |
| --- | --- |
| `msvcp140.dll` / `msvcp140_1.dll` / `vcruntime140.dll` / `vcruntime140_1.dll` | `…\VC\Redist\MSVC\<最新数字版本>\x64\Microsoft.VC143.CRT\` |
| `vcomp140.dll` | `…\x64\Microsoft.VC143.OpenMP\` |

- 🔴 `api-ms-win-crt-*`（UCRT）属 Win10/11 系统组件，**不随包**；禁止从 `C:\Windows\System32` 取（不可再分发）。
- **同步动作**：`scripts/init-publish.ps1` 的 Step 2 自动从 Redist 拷贝（可用 `-RuntimeOnly` 单独跑）；
  它同时写 `Publish/` 与 `target/release/`（后者是 `.iss` 的 `Source` 目录）。找不到源或缺任一文件 ⇒ 脚本报错退出。
- **核验**：见 `一·五` 第九项（五个文件齐全 + sha256 与 Redist 源一致）。
- `installer/voice-ime.iss` 与 `Publish/voice-ime.iss` 的 `[Files]` 已含这五个 + `ctranslate2.dll`。

### 预期构建时间 & 产物大小

> 🔴 **2026-08-09 BUILD-015 实测修正**：下表原值（~22MB / ~31MB / 合计 ~47s）是 **DEC-021 体积优化
> （拆分 crash-reporter + ASR 可选化）之前**的旧基准，已连续多次与实测不符，误导 Worker 把正常产物
> 判为「异常缩水」。现改为实测值。

| 步骤               | 耗时（实测）    | 产物              | 大小（实测）       |
| ---------------- | --------- | --------------- | ------------ |
| npm build        | ~600ms    | `ui/dist/`      | ~181 KB      |
| Tauri UI release | **~2m00s** | `feiyin-ime-ui.exe`  | **~10.0 MB** |
| 主程序 release      | **~2m25s** | `feiyin-ime.exe`     | **~11.9 MB** |
| （同批产出）           | —         | `crash-reporter.exe` | **~24.9 MB** |
| **合计**           | **~4m30s** | 三 exe            | **~46.8 MB** |

**判定口径**：与**上一次出包**的大小逐一对照，同量级即正常；不要拿本表当硬阈值。
2026-08-09 实测 `feiyin-ime.exe` 较 08-04 基线 **+17KB**（030/031 增量），
`feiyin-ime-ui.exe` 与 `crash-reporter.exe` 大小**与基线完全相同**（本批零前端、零 crash 模块改动，属正常）。

### ⚠️ 已知注意事项

| 问题                            | 说明                                   |
| ----------------------------- | ------------------------------------ |
| `cargo tauri build` 报错        | Tauri v1 与 tauri-cli v2 不兼容，**禁止使用** |
| `拒绝访问 (os error 5)`           | 进程占用文件锁，先执行 Step 1 再重试               |
| Tauri UI 空白页 / localhost 拒绝连接 | 缺少 custom-protocol feature           |

---

## 一·五、出包核验清单【九项，出包任务必须逐项报 PASS/FAIL】

> **由来**：本清单此前只活在历次 `handoffs.md` 的 `BUILD-xxx` 条目里，正文无成文判据 ——
> 换人出包不知道要核哪几项，或核了但项目不一致，事后也无从对账。
> 2026-09-17 `BUILD-VERIFY-219` 从 `handoffs-archive.md` 逐条取证还原 + 新增第八项后落成本节。
> 取证过程与清单演变全记录见该单的 result.md（含「七项」名号与实际条数长期不符、
> 第八项历史上曾被核过又在 BUILD-159 被丢弃的实证）。

### 🔴 与「构建步骤」的区别（本节的立身之本）

| | 构建步骤（§一 Release 构建流程） | 出包核验（本节） |
| --- | --- | --- |
| 回答的问题 | 我**做了**什么动作 | 我**验证了**结果对不对 |
| 例 | Step 4 `cp` 同步 `Publish/` + 两 toml | `sha256sum` 三副本比对，确认内容真的落对了 |
| 缺失后果 | 产物没更新 | 产物更新了但可能是坏的/旧的/不是本批的，**且无人知道** |

🔴 **动作顶替不了核验**。Step 4 执行了 `cp`，只证明「我发了这条命令」；
第八项执行 `sha256sum`，才证明「文件内容确实是本批应有的内容」。
`[TOML-ALL-NUL-001]` 就是把「动作做了、结果错了」演成真实事故的例子。

### 逐项判据

**① 主程序时间戳 = 本次构建时间**

| | |
| --- | --- |
| 判据 | `target/release/feiyin-ime.exe` 的 mtime 落在本次构建时间窗内，且不早于本批最后一次代码改动 |
| 命令 | `ls -la target/release/feiyin-ime.exe`（必要时 `stat -c '%y'`） |
| 期望 | mtime = 本次构建；本批含 UI 改动时 `feiyin-ime-ui.exe` 一并在窗内 |
| 失败意味着 | 出的是旧 exe，测试/端测全部对着旧产物 —— `[BUILD-002]` `[BUILD-003]` |
| 陷阱 | mtime 被 `cp` 刷新而内容未变 → `[BUILD-FIX-SYNC-001]`，须配合②的 sha 一起看 |

**② 两副本 exe sha256 相等，且本批改动过的产物异于上一包**

| | |
| --- | --- |
| 判据 | `target/release/` 与 `Publish/` 同名 exe 的 sha256 逐一相等；**本批有改动**的产物 sha ≠ 上一包同产物 |
| 命令 | `sha256sum target/release/feiyin-ime.exe Publish/feiyin-ime.exe`（ui / crash-reporter 同理） |
| 期望 | 两副本相等；有改动的必变。**本批未改动的产物允许 sha 与上包相同**，但必须在报告里注明「本批未改动，sha 与上包相同属预期」 |
| 失败意味着 | 两副本不等 → Step 4 `cp` 漏执行/漏文件（`[BUILD-PUBLISH-001]`）；有改动却不异于上包 → 改动没进包，是**假出包** |
| 判别力来源 | 「异于上一包」这一半才是关键 —— 只核两副本相等时，漏构建会让两副本一起是旧的且自洽 |

**③ ProductVersion 正确**

| | |
| --- | --- |
| 判据 | 产物版本资源 == `Cargo.toml` 的 `version`，三产物（主程序 / UI / crash-reporter）一致 |
| 命令 | `powershell -Command "(Get-Item .\target\release\feiyin-ime.exe).VersionInfo.ProductVersion"` |
| 期望 | 与本批 `Cargo.toml` 一致；版本号本批**未被改动**（改动须 Gavin 明确指示，出处写进 result.md） |
| 失败意味着 | 版本漂移 —— `[VERSION-DRIFT-001]`（文字记录不可信，必须实际读文件） |
| 注意 | 版本升号单（如 `VER-BUMP-217`）与出包同批时，本项是**必须变红再变绿**的唯一例外 |

**④ 冒烟启动：Responding + 无 panic + 测后清理**

| | |
| --- | --- |
| 判据 | 主程序能启动并存活；`Responding=True`；无新 `crash.json`；日志无 panic；测后进程已清理 |
| 命令 | 启动 `./target/release/feiyin-ime.exe` → `powershell -Command "Get-Process feiyin-ime | Select-Object Id,Responding"` → 查 `%APPDATA%/voice-ime/` 有无新 crash.json → `Stop-Process` |
| 期望 | `Responding=True`、无 crash.json、无 panic 行、测后零残留 |
| 失败意味着 | 启动即崩 / UI 空白 —— `[SMOKE-VANISH-001]` `[TEST-001]`（**进程存活不等于稳定性证据**） |
| 前置 | 🔴 冒烟前必须先按 Step 1 清进程，否则命中单实例 mutex 报 `Application already running, exiting`，会被误判成崩溃 |
| 陷阱 | 残留进程会抢全局热键，导致后续所有热键测试假失败 —— `[SENDINPUT-001]` |

**⑤ `config.toml` sha256 不变（用户运行时数据不得被覆盖）**

| | |
| --- | --- |
| 判据 | 构建前、构建后、冒烟后，`Publish/config.toml` 的 sha256 三次一致 |
| 命令 | `sha256sum Publish/config.toml`（三个时点各一次） |
| 期望 | 三次一致。`Publish/` 同时是 Gavin 的运行目录，`config.toml` / `wordbook.sqlite` / `debug.log` 一律不得从 `target/release/` 覆盖过去 |
| 失败意味着 | 用户配置被静默覆盖，不可逆丢失；与 `[TOML-STALE-001]` 同族 |
| 注意 | 冒烟启动后 `version_check.json` 会被**程序自身**合法写入，不算覆盖，不要误报 |

**⑥ warnings 数与基线持平**

| | |
| --- | --- |
| 判据 | 本次 release 构建的 warning 数与上一包基线逐位持平（主程序与 crash-reporter 分开记） |
| 命令 | 从构建输出统计，或 `cargo build --release 2>&1 \| grep -c "^warning"` |
| 期望 | 与基线相同（当前基线示例：`feiyin-ime` 111 / `crash-reporter` 5；测试档 102） |
| 失败意味着 | 有未审查的改动混入（含 `cargo fmt` 连带、依赖变更、他人未提交改动）—— `[FMT-COLLATERAL-001]` |
| 注意 | warning 数只在**同一命令、同一 feature 组合**下可比，不要跨 `--all-targets` 与 bare 构建对比 |

**⑦ 本批改动的二进制字面量判别探针（正反对照）**

| | |
| --- | --- |
| 判据 | 对本批**新增/删除的字符串字面量**在 exe 二进制里做双向 grep：正向（新串）≥1 命中、反向（旧串）0 命中 |
| 命令 | `grep -c "新串" target/release/feiyin-ime.exe` ／ `grep -c "旧串" target/release/feiyin-ime.exe` |
| 期望 | 正向 ≥1；反向 = 0；报告里贴原始计数 |
| 失败意味着 | 正向 0 → 改动根本没进包（结合②的 sha 一起判）；反向 >0 → 旧逻辑残留 |
| 🔴 降级条款 | 本批为**纯几何/纯逻辑、零新增字符串**时（如 `OVERLAY-141` 纯半径几何），二进制探针**不可构造** → 改报「三证」：源码引用 grep 计数 + 构建时间戳 + sha 异于上一包，并**显式标注「探针不可构造」**。**不许静默省略本项**（先例：BUILD-145 如实报不可构造 / BUILD-017 如实报「本批探不到」） |
| 注意 | Tauri 前端字符串被压缩，`grep` 常 0 命中 —— 此时改用 `ui/dist` 产出的 **JS 文件名字符**探针（如 `index-XXXX.js` 是否内嵌进 `feiyin-ime-ui.exe`），先例：BUILD-016/019/020 |

**⑧ 随包数据文件内容级校验（`scene-rules.toml` / `itn-rules.toml` 三副本 sha256 全等）【2026-09-17 新增】**

| | |
| --- | --- |
| 判据 | `scene-rules.toml`、`itn-rules.toml` 各自的**三副本**（仓库根 / `Publish/` / `target/release/`）sha256 两两全等 |
| 命令 | `sha256sum ./scene-rules.toml Publish/scene-rules.toml target/release/scene-rules.toml` ／ `sha256sum ./itn-rules.toml Publish/itn-rules.toml target/release/itn-rules.toml` |
| 期望 | 每条命令三行 hash 全等（仓库根是唯一权威源、受 git 管辖；另两处是运行时副本） |
| 🔴 为什么必须 hash 而非大小 | `[TOML-ALL-NUL-001]`：2026-09-08 出包时两份规则词表**整文件变成全 NUL**，exe 照常启动、功能静默失效，而**坏文件与好文件大小完全相等** —— 只比大小 100% 检不出来 |
| 🔴 与 Step 4 的关系 | §一 Step 4 里的「toml 三副本同步」**是动作**（`cp`）；本项**是核验**（hash 比对）。两者不可互相顶替，见本节开头对照表 |
| 🔴 为什么现在必须成文 | `BUILD-159`（2026-09-07）起 toml 三副本被显式列入「跳过」清单，此后 `BUILD-165/173/177/186` 只见 `cp` 动作、不见 hash 核验 —— **动作还在、核验丢了**，正是本节要堵的洞 |
| 失败意味着 | 用户实际跑的不是代码里的规则（`[TOML-STALE-001]`：陈旧外置 toml 静默覆盖内置默认，**无任何报错**）；或文件已损坏（`[TOML-ALL-NUL-001]`） |
| 高危场景 | toml 由**另一端（macOS）改动后经 merge 进来**：本端源码没动、`cargo build` 一切正常，但运行时两副本还是合并前的旧版（2026-08-09 BUILD-015 实际发生过，差 3877B 实质内容） |

**⑨ VC++ 运行库 app-local 齐全，且 sha256 与 VS Redist 源一致【2026-09-24 RELEASE-VCRT-APPLOCAL-399 新增】**

| | |
| --- | --- |
| 判据 | `Publish/`（及 `target/release/`）下最小运行库 `msvcp140.dll` / `msvcp140_1.dll` / `vcruntime140.dll` / `vcruntime140_1.dll` / `vcomp140.dll` 五个文件**存在**，且 `Publish/` 副本的 sha256 与 VS Redist 源逐一相等 |
| 命令 | `sha256sum Publish/msvcp140.dll Publish/msvcp140_1.dll Publish/vcruntime140.dll Publish/vcruntime140_1.dll Publish/vcomp140.dll`，再与 `…\VC\Redist\MSVC\<最新版>\x64\Microsoft.VC143.CRT\` / `…OpenMP\` 下同名文件逐一比对；来源行见 §一 Step 4 的新增小节 |
| 期望 | 五个文件齐全；Publish / target/release / Redist 源三处 sha 全等 |
| 失败意味着 | 干净系统缺 VC++ 2015-2022 运行库 ⇒ **exe 启动失败**（本次立项原因）；或 Redist 更新后包内仍是旧副本（`[PROVIDER-SILENT-FALLBACK-001]` 同族的静默降级） |
| 依据 | **DEC-085**；`installer/voice-ime.iss` 与 `Publish/voice-ime.iss` 的 `[Files]` 必须含这五个 + `ctranslate2.dll`。生成/同步动作在 `scripts/init-publish.ps1` Step 2（`-RuntimeOnly` 可单独跑） |

### 报告格式【出包任务 result.md 末尾必须原样带出】

```
出包核验（九项，逐项 PASS/FAIL，无实测输出 = 未核验）

| # | 项 | 结果 | 实测输出（命令 + 原始值） |
| --- | --- | --- | --- |
| ① | 主程序时间戳 | PASS/FAIL | |
| ② | 两副本 sha256 + 异于上一包 | PASS/FAIL | |
| ③ | ProductVersion | PASS/FAIL | |
| ④ | 冒烟启动 + 清理 | PASS/FAIL | |
| ⑤ | config.toml sha256 不变 | PASS/FAIL | |
| ⑥ | warnings 与基线持平 | PASS/FAIL | |
| ⑦ | 二进制判别探针（正反） | PASS/FAIL/N-A(不可构造) | |
| ⑧ | 规则 toml 三副本 hash 全等 | PASS/FAIL | |
| ⑨ | VC++ 运行库 app-local 齐全 + sha 与 Redist 源一致 | PASS/FAIL | |
```

**判 PASS 的门槛**：该项有**实测命令与原始输出**。只写「PASS」不贴输出 = 未核验，
按 `[TESTER-FABRICATED-REPORT-001]` 处理（验收方须逐项独立取证）。

### 历史沿革（取证自 `handoffs-archive.md`，供对账用）

| 时期 | 报告名号 | 实际条目 |
| --- | --- | --- |
| 2026-08-16~08-18（BUILD-016/017/019/020/022，v0.8.x） | 「七项核验」 | ①六 exe 时间戳 ②三 exe 两副本 sha ③**两 toml 三副本 hash** ④ProductVersion ⑤UI 前端嵌入探针（JS 文件名 / i18n 文案）⑥大小对照 ⑦冒烟 |
| 2026-09-07（BUILD-145/151） | 「七项核验」 | 实际列到 **①~⑧ 八条**：③=**toml 三副本**、⑥=大小对照 —— **名号与实际条数不符** |
| 2026-09-07（BUILD-154/156） | 「四项核验」 | ①时间戳 ②两副本 sha 异于上一包 ③ProductVersion ④冒烟；**显式「跳过：toml 三副本 / 判别探针 / 大小对照」** |
| 2026-09-07（BUILD-159） | 「五项核验」 | 上四项 + ⑤`Publish==target/release` sha 完全一致（顺带修历史不一致） |
| 2026-09-07（BUILD-165） | 「六项核验」 | ①~④ + ⑤`config.toml` 不变 + ⑥warnings |
| 2026-09-07~09-08（BUILD-168/171/173/177/186） | 「七项核验」 | 现行七项：①时间戳 ②sha 异于上一包 ③ProductVersion ④冒烟 ⑤`config.toml` ⑥warnings ⑦判别探针 |
| 2026-09-08（BUILD-193） | 「七项核验」 | 🔴 **tester-1 模型故障，由主控代做，未逐项枚举**（仅记录产物 / 两副本 / 版本 / `config.toml`）—— **唯一一次核验项不完整的出包** |

**如实记录的三个偏差**：

1. **「七项」名号长期与实际条数不符**（BUILD-145/151 实际 8 条；BUILD-098 报「七项」但正文只列 4 类内容）。本节起以**本节项数为准**；2026-09-24 RELEASE-VCRT-APPLOCAL-399 新增第九项后，报告一律称「**九项核验**」。
2. **toml 三副本 hash 在 v0.8.x 恒为第③项，2026-09-07 BUILD-159 起被丢弃**，直到 `[TOML-ALL-NUL-001]`（09-08）出事才发现没人核 —— 本次以**第八项**补回。
3. **大小对照（v0.8.x 第⑥项）已从清单移除**：BUILD-020 已确认「大小不作唯一判据」（ui 同大小但 sha 变），判别职责现由②的 sha 异动承担。

---

## 二、测试框架总览（三层框架）

| 层级             | 框架                       | 命令                             | 适用场景                   |
| -------------- | ------------------------ | ------------------------------ | ---------------------- |
| **前端单元**       | Vitest + Testing Library | `cd ui && npm run test`        | React 组件逻辑、状态、Mock API |
| **WebView UI** | Playwright + CDP         | `pytest test_webview_ui.py`    | Tauri UI DOM/CSS/交互    |
| **Win32 E2E**  | pywinauto + pytest       | `pytest tests/test_cases/*.py` | 托盘/热键/Overlay/全流程      |

### Rust 单元测试

| 层级      | 框架         | 命令                                                               |
| ------- | ---------- | ---------------------------------------------------------------- |
| Rust 单元 | cargo test | `cargo test` / `cargo test --manifest-path src-tauri/Cargo.toml` |

### 场景匹配表

| 修改类型        | Step 1       | Step 2   | Step 3  | Step 4                   | 说明      |
| ----------- | ------------ | -------- | ------- | ------------------------ | ------- |
| 只改 React/UI | ❌ SKIP       | ✅ Vitest | ❌ SKIP  | ✅ Playwright             | 前端双测    |
| 只改 Rust 后端  | ✅ cargo test | ❌ SKIP   | ❌ SKIP  | ✅ pywinauto              | 后端+E2E  |
| 改前后端        | ✅ cargo test | ✅ Vitest | ❌ SKIP  | ✅ pytest 全量              | 全覆盖     |
| 改配置/文档      | ❌ SKIP       | ❌ SKIP   | ✅ smoke | ✅ pytest                 | 快速验证    |
| 改 Tauri 配置  | ❌ SKIP       | ❌ SKIP   | ❌ SKIP  | ✅ Playwright + pywinauto | UI + 进程 |

### 各框架能力边界

**Vitest（前端单元）**

- ✅ React 组件渲染、状态逻辑、Mock Tauri invoke
- ❌ 无法测试真实 WebView2 DOM / CSS 实际渲染

**Playwright + CDP（WebView UI）**

- ✅ 连接真实 WebView2、DOM 元素定位、CSS 验证、Tab/Toggle 交互
- ❌ 需要 feiyin-ime.exe 运行、无法测试托盘/热键

**pywinauto + pytest（Win32 E2E）**

- ✅ 托盘交互、Overlay 窗口、全局热键（SendInput）、进程生命周期
- ❌ 无法深入 WebView2 DOM

---

## 二·五、TEST-SYNC 任务规范【tester-1 必读】

TEST-SYNC 任务在代码任务派发的同时下达，与 coder 并行执行。

### TEST-SYNC = 评估 + **编写测试用例**（不只出分析报告）

| 步骤 | 操作 | 说明 |
|------|------|------|
| 1 | 分析改动范围 | 读 task.md，了解代码改动内容 |
| 2 | 评估可测性 | 哪些逻辑可自动化，哪些只能目视 |
| 3 | **编写测试用例** | 在测试文件中直接写好，不只写分析报告 |
| 4 | 说明覆盖结论 | 已写用例 + 不可自动化项的目视验收建议 |

### 编写测试用例的范围

| 类型 | 测试文件位置 | 说明 |
|------|------------|------|
| Rust 逻辑函数 | `src/main.rs`（`#[cfg(test)]` 块内） | 只改测试区，不动生产代码 |
| 前端组件 | `ui/src/*.test.tsx` | Vitest 单测 |
| E2E / 系统行为 | `tests/test_cases/*.py` | pytest 用例 |

**⛔ 禁止**：TEST-SYNC 阶段执行任何测试命令（cargo test / pytest / npm test）

### 完成标准
- result.md 中列出：已编写的测试用例清单 + 不可自动化项的目视验收建议
- 不要只写"无法自动化"，能写的测试必须写好

---

## 三、测试执行流程

### Python 环境【强制】

**必须使用 Python 3.11**（Python 3.14 不兼容 pyautogui）。

```bash
py -3.11 --version    # 应输出 Python 3.11.9
```

### 依赖安装

```bash
# pytest + GUI 自动化
py -3.11 -m pip install pytest pyautogui pywinauto pytest-timeout

# Playwright（首次使用需安装浏览器）
py -3.11 -m pip install playwright
playwright install chromium
```

### 测试执行 Step

| Step    | 命令                                                                       | 耗时   | 用途                            | 何时执行                                           |
| ------- | ------------------------------------------------------------------------ | ---- | ----------------------------- | ---------------------------------------------- |
| Step 1  | `cargo test`                                                             | ~10s | Rust 单元测试                     | 改了 `src/` 或 `src-tauri/src/` Rust 代码           |
| Step 2  | `cd ui && npm run test`                                                  | ~2s  | Vitest 前端单元                   | 改了 `ui/src/` React 组件（.tsx/.ts）                |
| Step 3  | `py -3.11 -m pytest tests/test_cases/ -m smoke -v`                       | ~15s | pytest 冒烟（需构建产物）              | release 构建后快速验证进程启动/退出                         |
| Step 4a | `py -3.11 -m pytest tests/test_cases/test_webview_ui.py -v --timeout=60` | ~15s | Playwright WebView UI         | 改了 CSS/布局/Tauri 配置/前端交互（需 feiyin-ime-ui.exe 运行） |
| Step 4b | `py -3.11 -m pytest tests/test_cases/ -m "not webview" -v`               | ~60s | pywinauto Win32 E2E           | 改了热键/托盘/Overlay/文字注入/进程管理                      |
| Step 4c | `py -3.11 -m pytest tests/test_cases/ -v`                                | ~90s | pytest 全量（含 Playwright + E2E） | 大版本发布/回归测试/前后端都改了                              |

### 🔴 E2E-GATE-103 门禁判据【强制，2026-09-05 加入】

> **教训**（logs/20260905.md）：BUILD-085/093 报「64P/1F」「65P/0F」漂亮数字背后，
> full_pipeline 四条用例因环境缺 toml **收集期 ERROR** 三周无人发现——收集期 ERROR
> 被当成「没跑」而非「门禁失效」；且 BUILD-093（`-m "not hardware"` 7 deselected）
> 与 BUILD-098（全量 6 deselected）选集不同、数字不可比却无人察觉。
> **只加文字规则等于没解决，必须落成机器判据。**

**判据（机器拦截，不只是文字）**：

```
ERROR>0 或 FAIL>0  ⇒ 门禁不通过（退出码非零）
ERROR=0 且 FAIL=0  ⇒ 门禁通过
```

**执行方式（二选一，均会打 GATE 横幅 + 强制退出码）**：

```bash
# 方式 A：门禁包装脚本（推荐，自动打印选集 + 各计数 + 机器判据）
py -3.11 tests/e2e_gate.py                       # 全量 E2E
py -3.11 tests/e2e_gate.py -m "not hardware"     # 指定选集

# 方式 B：直接 pytest（conftest 的 pytest_terminal_summary 横幅 + errors>0 兜底）
PYTHONIOENCODING=utf-8 py -3.11 -m pytest tests/test_cases/ -v
```

**要点**：

1. **ERROR 显式红**：收集期 `ModuleNotFoundError` 等被 GATE 横幅打印为 `errors: N`，
   门禁判定「不通过」，退出码非零。**不允许**把 ERROR 静默计入 skip/deselect。
2. **选集显式化**：GATE 横幅打印 `-m 表达式 + collected + deselected + 各计数`，
   两次运行的数字不可比时当场可见（防 093 vs 098 事件复现）。
3. **机器判据落地**：`tests/e2e_gate.py` 解析 pytest 摘要 + 退出码双重判定；
   `tests/conftest.py` 的 `pytest_sessionfinish` 在 errors>0 时强制退出码非零兜底。
4. 验证方法：故意制造一个收集期 ERROR（如临时放一个 import 不存在模块的测试文件），
   跑门禁必须 exit 1；删掉后必须 exit 0。**每次改门禁后必须做一次这个正反验证。**

### ⚠️ 强制规则：任何代码修改后必须先构建对应产物

> **原则**：任何代码修改（前端 CSS/React 或后端 Rust）后执行自动化测试前，**必须先构建对应产物**。否则测试连接的是旧产物，修改不会生效。
> 构建后必须验证产物时间戳为当前构建时间（`ls -la target/release/*.exe`）。

### ⚠️ 强制规则：tauri.conf.json 修改必须完整构建

> **教训来源**：2026-04-22 WINDOW-TITLEBAR 系列任务暴露，coder-2 只做 npm build（前端），不做 cargo build --release（Tauri 后端），导致 tauri.conf.json 配置修改未打包进 exe，tester-1 测试的是旧产物。

**tauri.conf.json 改动后的完整构建步骤**：

```bash
# 1. 清理旧进程
taskkill /F /IM feiyin-ime-ui.exe /T

# 2. 前端构建（~600ms）
cd ui && npm run build

# 3. Tauri UI 构建（必须带 --features custom-protocol）
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol

# 4. 同步产物（强制）
cp src-tauri/target/release/feiyin-ime-ui.exe target/release/feiyin-ime-ui.exe

# 5. 确认产物时间戳（强制）
ls -la target/release/feiyin-ime-ui.exe
# 输出时间必须为当前时间，否则测试仍命中旧产物
```

**Orchestrator 责任**：
- tauri.conf.json 改动后，必须派发 BUILD 任务给 tester-1
- 不能只让 coder 做 npm build，必须完整构建链

| 修改类型 | 必须构建的产物 | 构建命令 |
|----------|---------------|----------|
| **tauri.conf.json 窗口配置** | `feiyin-ime-ui.exe` | **完整链**：npm build + cargo build（custom-protocol）+ 同步产物 + 确认时间戳 |
| 前端 CSS 修改 | `feiyin-ime-ui.exe` | `npm run build` + `cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol` |
| 前端 React 修改 | `feiyin-ime-ui.exe` | `npm run build` + `cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol` |
| 后端 Rust 修改 | `feiyin-ime.exe` | `cargo build --release` |
| 前后端同时修改 | `feiyin-ime.exe` + `feiyin-ime-ui.exe` | 完整执行 Step 1/2/3（见「一、构建流程」） |

### Playwright + CDP 执行前置条件

> Playwright 测试连接的是 `feiyin-ime-ui.exe` 的 WebView2 实例，执行前必须确保产物包含最新 CSS/React 修改。

```bash
# 0. 【必须先构建】确保 feiyin-ime-ui.exe 包含最新前端修改
powershell -Command "Get-Process feiyin-ime,feiyin-ime-nor,voice-ime-ui,feiyin-ime-ui,crash-reporter,feiyin-asr-gateway -ErrorAction SilentlyContinue | Stop-Process -Force"
cd /d/Workspace/CodeLab/voice-ime/ui && npm run build
cargo build --release --manifest-path src-tauri/Cargo.toml --features custom-protocol
cp src-tauri/target/release/feiyin-ime-ui.exe target/release/  # 同步产物
ls -la target/release/feiyin-ime-ui.exe  # 验证时间戳为当前

# 1. 确保 feiyin-ime-ui.exe 运行且 CDP 端口 9222 暴露
#    方法 A: 启动主程序时设置环境变量
WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=9222"
./target/release/feiyin-ime.exe

#    方法 B: 直接启动配置窗口（测试脚本会自动拉起）
./target/release/feiyin-ime-ui.exe

# 2. 验证 CDP 端口就绪
curl http://localhost:9222/json/version  # 应返回版本信息

# 3. 执行 Playwright 测试
py -3.11 -m pytest tests/test_cases/test_webview_ui.py -v --timeout=60
```

### 常用测试命令

```bash
# 单文件测试
py -3.11 -m pytest tests/test_cases/test_hotkey.py -v

# Playwright 专项
py -3.11 -m pytest tests/test_cases/test_webview_ui.py -v --timeout=60

# 冒烟测试
py -3.11 -m pytest tests/test_cases/ -m smoke -v

# 跳过 WebView 测试（CDP 未就绪时）
py -3.11 -m pytest tests/test_cases/ -m "not webview" -v

# 跳过硬件测试（无需麦克风）
py -3.11 -m pytest tests/test_cases/ -m "not hardware" -v

# 全量测试
py -3.11 -m pytest tests/test_cases/ -v
```

### 测试标记（Markers）

| 标记         | 说明                     |
| ---------- | ---------------------- |
| `smoke`    | 冒烟测试（构建后快速验证）          |
| `hardware` | 需要硬件设备（麦克风）            |
| `gui`      | 需要 GUI 窗口              |
| `webview`  | Playwright WebView2 测试 |
| `cdp`      | 需要远程调试端口               |
| `tauri_v2` | Tauri v2 升级验证          |
| `e2e`      | 端到端全流程测试               |

---

## 四、pytest/pywinauto 技术栈

### 技术栈

- **pytest**: 测试框架核心
- **pytest-timeout**: 测试超时控制
- **pyautogui**: 键盘/鼠标模拟
- **pywinauto**: Win32 窗口操作
- **python-dotenv**: 环境变量管理

### 目录结构

```
tests/
├── conftest.py               # pytest 配置和 fixtures
├── test_cases/               # 具体测试用例
│   ├── test_hotkey.py        # 热键响应（SendInput）
│   ├── test_tray.py          # 系统托盘
│   ├── test_crash.py         # 崩溃处理
│   ├── test_injection.py     # 文字注入
│   ├── test_platform.py      # 跨平台抽象层
│   └── test_webview_ui.py    # Playwright WebView2
└── utils/                    # 测试工具
```

### 状态检测机制

基于 Win32 API 检测 overlay 窗口尺寸（尺寸与 src/main.rs 常量同源解析，
见 `tests/utils/state_detector.py` `STATE_SIZES`）：

| 状态         | 窗口尺寸    |
| ---------- | ------- |
| Recording  | 240x36  |
| Processing | 240x36  |
| FocusLost  | 320x140 |
| Hidden     | 无窗口     |

🔴 **E2E-GATE-103 已确认的能力边界（2026-09-05 决定性实验）**：
**Recording 与 Processing 尺寸相同（均 240x36），纯尺寸检测**无法**区分二者**——
`detect_overlay_state()` 按 STATE_SIZES dict 序先命中 recording，**PROCESSING 状态
对检测器不可见**。因此：
- 全流程测试（test_full_pipeline_e2e.py）**不得断言 PROCESSING**，改为断言可观测的
  完成态（overlay 回到 HIDDEN = 识别+注入完成）。归因证据：-debug 日志实证产品
  Recording→Processing→注入→Hidden 全链路正常，此前失败是 harness 缺陷非产品缺陷。
- 需区分 Recording/Processing 的用例需 OCR/内容探针，超出纯尺寸检测能力。

### 注意事项

- 测试前确保 feiyin-ime.exe 未在运行
- 测试期间不要手动操作键盘/鼠标
- GUI 测试需构建完成 release 产物后再运行
- 测试完成后确保无残留进程

---

## 五、Vitest 前端单元测试

### 配置

- **配置文件**: `ui/vite.config.ts`（`test` 配置块）
- **Setup 文件**: `ui/src/test/setup.ts`（mock Tauri invoke + jest-dom）
- **环境**: happy-dom（轻量级 DOM 模拟）

### 运行命令

```bash
cd ui
npm run test         # 单次运行
npm run test:watch   # 监听模式
npm run test:ui      # UI 模式
```

### Tauri API Mock

```typescript
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(async (cmd: string) => {
    // 返回 mock 配置
  }),
}));
```

### 示例测试

```typescript
import { render, screen } from "@testing-library/react";
import AboutPage from "../pages/About";

describe("AboutPage", () => {
  it("renders page title", () => {
    render(<AboutPage config={mockConfig} updateConfig={vi.fn()} />);
    expect(screen.getByText("飞音语音输入")).toBeInTheDocument();
  });
});
```

---

## 六、Playwright WebView UI 测试

### 前置条件

```bash
py -3.11 -m pip install playwright
playwright install chromium
```

### CDP 连接原理

WebView2 启动时通过 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS="--remote-debugging-port=9222"` 暴露 CDP 端口，Playwright 连接后操控 DOM。

### 运行命令

```bash
py -3.11 -m pytest tests/test_cases/test_webview_ui.py -v --timeout=60
```

### 已知问题

- **Fixture 作用域**：`cdp_browser` 必须与 `voice_ime_with_cdp` 同为 `scope="module"`
- **页面加载等待**：必须 `wait_for_load_state("load")` + React hydration 等待
- **URL 匹配**：支持 Tauri v2 URL（`https://tauri.localhost/`）

---

## 七、tester-1 执行汇报模板

```markdown
测试执行报告：

| Step | 框架 | 执行情况 | 结果 | 说明 |
|------|------|---------|------|------|
| Step 1 | cargo test | ❌ SKIP | N/A | 本次仅改前端 |
| Step 2 | Vitest | ✅ 执行 | 8 PASS | React 组件逻辑 |
| Step 3 | pytest smoke | ❌ SKIP | N/A | 无需快速验证 |
| Step 4 | Playwright | ✅ 执行 | 6 PASS | UI 交互 |

覆盖范围：<说明本次覆盖的测试范围>
缺口：<无/列出缺口>
```

### 构建汇报模板

```
构建报告：
- Step 1: 清理旧进程 ✅
- Step 2: npm build (~600ms) + Tauri UI (~20s, X warnings)
- Step 3: 主程序 (~27s, X warnings)
- Step 4: cp src-tauri/target/release/feiyin-ime-ui.exe target/release/ ✅
- 产物时间戳验证: src-tauri/target/release/feiyin-ime-ui.exe == target/release/feiyin-ime-ui.exe ✅
- 产物验证: feiyin-ime.exe <时间>/<大小> + feiyin-ime-ui.exe <时间>/<大小>
- 冒烟测试: X/X PASS
```

---

## 八、测试质量规范【强制，2026-04-24 Gavin 确立】

> 来源：v0.5.2 验收失败复盘 — 测试全通过但功能全挂的根本原因分析。
> **以下规范适用于所有 tester-1 编写和执行的测试。**

### 规范 1：禁止用静态文件扫描代替功能测试

❌ **禁止**：`read_to_string(file).contains("某函数名")` 类型的断言

这种断言只验证"代码里写了什么字符串"，无法发现运行时 Bug（SQL 不匹配、状态未更新、UI 未响应）。

✅ **要求**：每个功能点必须有至少一个真正执行该功能的测试：
- Rust DB 函数：必须调用函数并断言返回值 / 数据库实际状态
- React 组件：必须渲染组件、触发交互、断言 DOM 变化

### 规范 2：前端必须有 Vitest 单元测试

项目已具备 Vitest + React Testing Library + `invoke` mock 基础设施（`ui/src/test/setup.ts`）。

✅ **要求**：每个有业务逻辑的 React 页面组件（如 Wordbook、Llm）必须有对应的 `.test.tsx` 文件，覆盖：
- 主流程（成功路径）：调用正确命令 + 正确参数
- 失败路径：invoke 抛出时，错误弹窗显示预期文字
- 状态更新：操作成功后 DOM 反映最新状态

### 规范 3：Rust 层必须有真实 DB 操作的单元测试

✅ **要求**：涉及 SQLite 操作的模块（`src/wordbook/db.rs` 等）必须在 `#[cfg(test)]` 块中用 `rusqlite::Connection::open_in_memory()` 写真实单元测试：
- 插入 → 按 id 删除 → 验证记录已消失
- 删除不存在的 id → 验证返回 0 rows affected
- 多条记录时，删除其中一条不影响其他

### 规范 4：静态分析断言绑定行为约定，不绑定实现字符串

❌ **禁止**：
- 断言具体函数名字符串（如 `"delete_wordbook_entry"`）——需求变更时产生误报
- 断言 CSS 像素值（如 `"width: 16px"`）——需求变更时产生误报
- 断言内部变量名（如 `"rawValue"`）

✅ **允许**：
- 断言命令名 pattern（如 `"delete_wordbook_entry"` + `_by_id` 的 or 条件）
- 断言行为语义（如 `"WHERE id ="` 而非具体变量名）
- CSS 断言应覆盖多个合法值范围（如 `<=16px` 而非 `==16px`）

### 规范 5：构建验证必须包含 target/release/ 路径检查

❌ **之前的失误**：tester 验证了 `src-tauri/target/release/feiyin-ime-ui.exe` 时间戳，但漏掉了把新 exe 复制到 `target/release/`，导致 Gavin 运行的是旧 binary。

✅ **强制要求**：每次 BUILD 任务完成时必须验证：
```bash
# Step 4 必须执行（cp 到 target/release/）
cp src-tauri/target/release/feiyin-ime-ui.exe target/release/feiyin-ime-ui.exe

# 强制验证：两处时间戳必须一致
ls -la src-tauri/target/release/feiyin-ime-ui.exe
ls -la target/release/feiyin-ime-ui.exe
# 时间戳不一致 = cp 未执行，必须重做
```

### 规范 6：关键功能必须有端到端验证

删除、添加等修改数据的操作，必须有完整的端到端测试流程：

✅ **最低要求**（Vitest 层）：
- 添加词条 → 在列表中出现（验证数据写入）
- 点击删除 → 列表中消失（验证数据删除 + UI 同步）

✅ **完整要求**（Playwright CDP 层，涉及真实 UI 的场景）：
- 打开 UI → 添加词条 → 刷新/重载 → 词条仍存在（验证持久化）
- 打开 UI → 点击删除 → 确认 → 词条消失（验证 Tauri IPC 层）

---

## 十一、PROMPT-LAB · 系统提示词实验室（提示词调优专用）

**文件**：`src/llm/prompt_lab.rs`（`#[cfg(test)]` 常驻模块，不进生产二进制）
**适用**：任何涉及**系统提示词或提示词模块**的调优、A/B、回归取证。
**由来**：Gavin 2026-09-10 提议 —— 当日排查列表问题时主控重复手写临时探针四遍，
且**前两次结论都因单次采样被推翻**。

### 🔴 第一原则：LLM 单次输出不能定论

`temperature` 非 0 时同一配置会跑出相反结果（2026-09-10 实测同配置两次相反）。
本模块**不提供单次接口**，所有在线用例内建 N 轮采样 + 「输出种数」稳定性指标。
**命中率差距 < 2/N 时不得下结论**，加大轮数重跑。

### 四个用例

| 用例 | 花钱 | 用途 |
| --- | --- | --- |
| `lab_dump_prompt` | ❌ | 渲染真实 prompt：总体量 + **逐段体量** + token 估算。定位「哪段在膨胀」「某条规则进没进 prompt」 |
| `lab_cache_prefix` | ❌ | 前缀缓存分析：多场景两两公共前缀。改装配顺序 / 往靠前层塞变化内容时看代价（PROMPT-OPT-202 依据） |
| `lab_sample` | 🔴 是 | 跑完整样本集，出命中率与稳定性。**提示词改动前后各跑一次做基线对照** |
| `lab_ab` | 🔴 是 | 两种基座提示词 A/B。**DEC-059 要求的实证形式** |

```bash
cargo test --bin feiyin-ime lab_dump_prompt  -- --ignored --nocapture
cargo test --bin feiyin-ime lab_cache_prefix -- --ignored --nocapture
LAB_ROUNDS=5 cargo test --bin feiyin-ime lab_sample -- --ignored --nocapture
```

### 参数（环境变量，不用改代码）

`LAB_ROUNDS`(5) / `LAB_EXE`(notepad.exe) / `LAB_TEMP`(生产值) / `LAB_SAMPLE`(全部) /
`LAB_TRANSLATE`(0) / `LAB_FULL`(打印 prompt 全文) / `LAB_BASE_B_FILE`(A/B 的 B 组基座文件)。

### 内置样本集（每条对应一个真实踩过的坑）

`enum_explicit`（显式标记→必须成列表，Gavin 报障原型）/ `narration`（流水叙述→必须保持段落，
防过度列表化反向回归）/ `short_nouns`（短名词并列→走 INLINE）/ `redundancy`（重复→应压缩）/
`brake`（🔴 压缩刹车：自我更正只留最终值，但「只/别动/30 秒」一个不许丢）。

🔴 **调优时固定跑整套**，只看单条容易顾此失彼 —— 把列表修好却把叙述也列表化，同样是回归。

### 🔴 安全红线

从生产 `config.toml` 读 api_key，**不打印、不写入任何文件**
（`[SECRET-IN-REPO-001]`：2026-08-14 曾因 dump 配置把 key 写进仓库并遭盗刷）。

### 与常规回归的边界

四个用例全部 `#[ignore]`，`cargo test` 不会跑到（实测常规回归 ignored 由 9 → 13，
passed 数不变）。**在线用例花钱，未经明确授权不得跑。**

## 🔴 debug-audio 清理规则（2026-09-25 误删事故）

BUILD-420 冒烟清理用通配 `rm -f target/release/debug-audio/session-*.wav`，把 Gavin 端测录音 `session-20260925-131753.wav`（39.7s，唯一一份，无备份）一并删除，导致 424 PoC 无法用该录音复盘。

- `debug-audio/` 下**只允许删除本人本次冒烟生成的文件**：冒烟前后各 `ls` 一次，按差集**逐个点名**删除；**禁止任何通配删除**。
- `session-*` / `preroll-*` 中不是本次冒烟生成的，一律不动（那是 Gavin 端测取证数据）。
- result.md「临时文件已清理」一栏必须列出被删文件**全名**。
