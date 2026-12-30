# Gemini Code Assist Rust & UI 审查指南

对照 `AGENTS.md`、`CODING_STANDARDS.md`、`GLOSSARY.md`、`Cargo.toml`（`[workspace.lints]`）与 `deny.toml` 审查变更。

## 阻断级审查标准

1. **7-Crate 分层边界**：`kvm-event`、`kvm-layout`、`kvm-proto`、`kvm-core` 不得引入任何 IO、网络或 OS 依赖；测试替身（`mock`、`discovery_mock`）不得无条件编入生产二进制。
2. **安全与零 Panic 纪律**：生产代码禁止 `unwrap()`、`expect()`、`panic!()`、`todo!()`、`dbg!()`；除 `crates/kvm-platform/src/windows/` 的 5 个 FFI 模块外禁止 `unsafe`（新增/修改 Win32 `unsafe` 须附 `// SAFETY:`）。
3. **核心安全与防卡键不变量**：
   - 未鉴权 UDP 发现不得写入已验证 `TrustStore`；配对与业务 ALPN 保持隔离；
   - 本机 `ControlServer` 保持纯回环 + 随机口令 + Host/Origin/Referer + CSP 防点击劫持 + 并发/超时限制，日志与 `Debug` 不泄漏口令；
   - 所有退出/断线/抢占/逃生热键路径必须按来源全量释放 `KeyGuard`；
   - `ui/*.js` 禁止 `innerHTML`/`eval` 等 XSS 注入面。
4. **门禁全绿**：必须通过 `./scripts/check.sh`（`fmt`、Linux + Windows `clippy -D warnings`、`cargo test --workspace`、Windows `check`、`cargo deny check`、`node --input-type=module --check`）。
