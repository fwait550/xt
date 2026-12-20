# xt

后续 Rust 开发在本仓库进行。相邻的 `zoot` 是 Zig 参考实现。

## 依赖维护

- 每次开始 Rust 开发时运行 `./scripts/update-deps.sh`，使用最新稳定版直接依赖，包括跨主版本更新。新增 crate 用 `cargo add` 从注册表查询当前版本。
- 用 Cargo 更新间接依赖到上游约束允许的最新版本，保留 `Cargo.lock`。升级引起的 API 变化需要同步适配并通过测试。若有版本冲突或无法联网，说明具体限制。
- 交付前执行 `cargo fmt --all -- --check`、`cargo test --workspace --all-features --locked` 和 `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`。

## 分支与提交

- 日常开发在 `dev` 分支进行。
- 每完成一个功能点，验证通过后立即单独提交，遵循 Conventional Commits。
- 只在用户明确要求发版时合并到 `main` 并推送版本标签。
- 不得自动合并或推送。
