# EdgeKVM 协作与工程规范（AGENTS.md）

> 适用于 EdgeKVM 仓库及其所有 worktree。

## 1. 产品与范围边界

- **定位**：局域网内面向个人开发者和小型团队（< 10 台**设备**）的跨平台（Linux / Windows）多**设备**键鼠与纯**文本剪贴板**互联工具。
- **范围边界**：支持 Ubuntu GNOME Wayland（`xdg-desktop-portal` + `libei`）、Linux `evdev` 兜底、Windows 10/11 Win32、以及内嵌于**后台引擎**的零构建极简网页**控制界面**（`ui/`）。不做独立桌面 GUI 壳、不做 macOS、不做文件/图片/富文本传输。

## 2. 沟通红线与讲解方式

1. **禁止假排期与“里程碑体”**：不写“第 1 周…第 6 周”这类脱离 AI 辅助现实的模板排期。
2. **禁止审批式长文档**：技术实现按最佳实践直接落地，只在真正影响产品边界、ADR 决策或硬件约束的分叉点确认。
3. **禁止空洞套话**：不写鼓励话术、“面试官会怎么问”等模板清单。
4. **禁止堆砌未解释的术语**：出现的任何协议、系统调用、设计模式或代码组织方式，必须用直白语言讲清它的作用和代价。

解释模块、机制或改动时，聚焦以下 5 个问题：
1. 它是什么、解决什么具体场景问题？
2. 代码怎么组织、接口接缝在哪里、数据怎么流？
3. 用了什么设计模式/规范，省掉了什么麻烦？
4. 它本身有什么 OS 权限、内核、时钟或网络限制？
5. 与其他模块组合时会出现什么非预期坑点（竞态、阻塞、回环、卡键、弱网）及兜底方案？

## 3. 工作区 7-Crate 分层（编译器强制）

| Crate / 目录 | 职责 | 允许的工作区依赖 |
| :--- | :--- | :--- |
| `crates/kvm-event` | 统一键鼠事件、Linux evdev 键码基准与跨层设备基础值类型（`DeviceId` / `OsKind`，纯逻辑，零 IO） | 无 |
| `crates/kvm-layout` | **屏幕**标识与方向、**本机屏组**刚体几何、**全局排布**、**共享边**、拖拽磁吸与拔插记忆（纯逻辑，零 IO） | `kvm-event` |
| `crates/kvm-core` | **信任设备群**状态机、领域对等消息、正交**鼠标所在屏**/**焦点屏幕**、1 跳移交、防卡键与剪贴板防回环（纯逻辑，零 IO） | `kvm-event`, `kvm-layout` |
| `crates/kvm-proto` | 快/慢双通道与配对通道二进制编解码、线缆 DTO、协议边界 `From`/`TryFrom` 领域转换与流式上限校验（纯逻辑，零 IO） | `kvm-event`, `kvm-layout`, `kvm-core` |
| `crates/kvm-transport` | 逐网卡 UDP 发现、6 位**配对码** ALPN 握手、持久化信任存储、`PeerPool` mTLS 双通道 | `kvm-event`, `kvm-core`, `kvm-proto` |
| `crates/kvm-platform` | 4 个正交平台接口（屏组/共享边捕获/键鼠注入/文本剪贴板）+ Wayland/evdev/Windows 实现（`mock` 仅 `test-utils`） | `kvm-event`, `kvm-layout` |
| `crates/kvm-daemon` | 组合根、事件循环、本机回环控制接口（随机口令 + SSE）、CLI、用户级自启与防火墙模板 | 以上全部 |
| `ui/` | 内嵌进**后台引擎**的零构建极简灰黑工具风 ES 模块静态网页**控制界面** | 通过本机回环 HTTP/SSE 通信 |

- 除 `crates/kvm-platform/src/windows/` 的 5 个 Win32 FFI 模块外，其余全部模块禁止 `unsafe`（6 个非平台 crate 启用 `#![forbid(unsafe_code)]`）。
- 生产代码禁止 `unwrap()`/`expect()`/`panic!()`/`todo!()`/`dbg!()`（由根 `Cargo.toml` `[workspace.lints]` + `clippy.toml` 强制执行）。

## 4. 验收门禁（交付前必跑）

- 汇报完成前必须运行 `./scripts/check.sh` 直到全绿（覆盖 `cargo fmt --check`、Linux & Windows 交叉 `clippy -D warnings`、`cargo test --workspace`、Windows `cargo check`、`cargo deny check` 与 `ui/*.js` 语法检查）。
- 双平台真机桌面验收以 `docs/RELEASE_CHECKLIST.md` 为准，不用口头推测替代实测。

## 5. 按需导航指针

- 写代码或命名术语前：读 `GLOSSARY.md`（唯一术语准绳，禁止使用 `_Avoid_` 同义词）。
- 涉及架构决策或改动模块边界前：读 `DESIGN.md` 与 `docs/adr/0001~0004`（若与 ADR 冲突，先显式指出）。
- 代码审查或判断非工具可检查的工程取舍时：读 `CODING_STANDARDS.md`。
- 涉及 GitHub Issue、规格或标签流转时：读 `docs/agents/issue-tracker.md`、`docs/agents/triage-labels.md`、`docs/agents/domain.md`。
