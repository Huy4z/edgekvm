# EdgeKVM 协作与文档规范（AGENTS.md）

> 本文件写给在 `/home/huy/workspace/edgekvm` 工作区协作的 AI Agent。所有沟通、编码和文档必须遵守以下规则。

## 1. 项目与环境事实

- **项目**：`EdgeKVM` — 跨平台软件 KVM（键鼠输入共享），**一期优先实现并打透 Linux ↔ Linux**，通过 Trait 抽象保留 Windows 后端扩展位。
- **主力语言**：Rust（当前环境 `rustc 1.100.1` / `cargo 1.100.1`）。
- **硬件环境**：两台 Ubuntu 笔记本（原 Windows 主力机已更换为 Ubuntu 26.04），真机环境为纯 Linux ↔ Linux。Windows 后端在 Ubuntu 上仅做交叉编译检查与纯映射单测，真机行为验证留待后续（如 KVM Windows 虚拟机）。
- **当前状态**：项目刚初始化，尚未编写业务代码。

## 2. 沟通与文档红线（严禁触犯）

1. **禁止假排期与“里程碑体”**：不要写“第 1 周…第 6 周可执行里程碑”这类脱离 AI 辅助现实的模板计划。
2. **禁止审批式长文档**：不要甩一大篇塞满技术名词的设计文档让用户“审批”。技术选型和实现细节直接按工程最佳实践推进，只在真正影响产品边界或硬件约束的分叉点向用户确认。
3. **禁止空洞的“面试自检/鼓励话术”**：不需要套话、表扬或“面试官会怎么问”的模板清单。
4. **禁止堆砌未解释的技术名词**：文档和解释里出现的任何概念、协议、系统调用、设计模式或代码组织方式，如果不能用直白语言讲清它的作用和代价，就不要硬塞进来。

## 3. 用户真正需要的内容（核心协作方式）

写代码时按最佳实践直接落地、跑通测试；**在解释和沉淀文档时，只聚焦“这个项目里真正值得学习的东西”**。每次讲解一个模块、机制或改动，优先回答以下 5 个问题：

1. **它是什么、解决什么具体问题？**（不背定义，讲场景）
2. **怎么实现、代码是怎么组织的？**（目录拆分、Trait 边界、数据怎么流、为什么这样分层）
3. **用了什么设计模式或代码规范？**（为什么不写成一坨，这样写省了什么麻烦）
4. **它本身有什么限制？**（OS 权限、内核机制、协议开销、时钟/网络约束等）
5. **和别的模块组合在一起，会发生什么非预期问题？**（并发竞态、阻塞卡死、回环、卡键、弱网丢包等真实坑点与兜底方式）

## 4. 工程落地原则

- **先纯逻辑闭环，再碰 OS 底层**：核心状态机、协议编解码、防卡键守卫必须脱离真实键鼠设备即可通过自动化单元测试。
- **小步验证**：每落地一个模块就给出可运行的验证命令（`cargo test` / demo CLI / 压测脚本），用实测结果说话，不口头宣称“应该没问题”。
- **克制范围**：一期优先打透 **Linux ↔ Linux** 双向键鼠共享（Daemon + CLI、mTLS 指纹鉴权、防卡键/断线恢复、TCP+TLS → QUIC 双通道对比）；二期按需补 Wayland 原生屏幕边缘切换（`xdg-desktop-portal` + `libei`）与 Windows 后端（交叉编译 + KVM VM 验证）；不做 GUI、不做 macOS、不做文件拖拽。

## Agent skills

### Issue tracker

Issues and specs are tracked in GitHub Issues (`Huy4z/edgekvm`) via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five triage labels (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.
