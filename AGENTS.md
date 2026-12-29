# xh 开发约定

## 工作树和发布

- 开始前用 `git worktree list` 和 `git status -sb` 核对目录、分支及已有改动。`.worktree/` 位于主工作树根目录。
- 主工作树保留在 `main`。日常开发使用 `.worktree/dev` 的 `dev` 分支。在目标工作树中阅读、编辑、构建和测试，给子代理指明同一目录。
- 其他开发分支使用 `.worktree/<分支名>`。复用已有工作树，新分支从 `dev` 创建，完成后先集成回 `dev`。不要在开发工作树里再嵌套 `.worktree`，也不要覆盖他人的改动。
- 只有用户明确要求发布时才将验证通过的 `dev` 合入 `main`。按 [发布步骤](README.md#发布版本) 核对 `Cargo.toml` 和 `Cargo.lock` 中的 xh 版本，确认远端 `main` 指向发布提交后，在该提交上创建并推送匹配的 `v<版本>` 标签。日常任务不触发发布。

## fx 主代理和子代理

- 在开发工作树根目录运行 `fx --profile xh-lead`。主代理使用 `group/gpt-6.3-astra`。创建子代理时显式选择 `xh-worker`（`group/deepseek-flash`），避免省略角色后继承主模型。
- 主代理先读相关代码、调用方和现有测试，说明计划，定义可验证的验收条件。把实现和配套测试分给子代理，交代工作树、文件范围、预期行为和验证方法。可并行分派互不相交的修改，同一处改动由一个子代理负责。
- 子代理只处理所分配的范围，按现有风格实现并测试。发现范围冲突或阻塞就报告主代理。交付时列出改动文件、执行的检查、结果和未验证项。分支操作、提交及发布交由主代理按用户授权处理。
- 主代理亲自审查完整差异和新增文件，对照需求检查调用方、边界条件、错误处理、兼容性和测试覆盖，消除无关改动与重复逻辑。独立运行相关检查，发现问题后修正或退回子代理，重新审查并复测。最终向用户说明实际结果和剩余风险。

## 验证

- 继续 Harness 调优时先读 [评测与实验记录](eval/README.md)，沿用其中的基线和验收口径。记录实验条件、结果、局限和下一步，便于跨会话复查。
- Rust 代码位于 `crates/xh`。修改后在工作树根目录运行 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --locked -- -D warnings` 和 `cargo test --workspace --all-targets --locked`。
- 涉及 CLI、终端交互、模型或工具调用时，运行 `cargo build --release --locked`，再按 [验证清单](README.md#验证) 运行对应的 `python3 -B tests/<用例>.py target/release/xh`。发布前对照 `.github/workflows/release.yml` 完成全量检查。
- 本机开发时，主代理每次完成可供用户测试的构建后都要把新版本安装到本机 `xh`。本机有 `.xh/build-local.sh` 时，用 `bash .xh/build-local.sh` 完成 Release 构建和安装。通过 `app` 保留可回退的上一版，核对安装产物和 `xh --version`。后台有已连接的客户端或运行中的任务时保留服务，告知用户如何切换。子代理、CI 和发布构建不操作本机安装。
- 仅改文档或配置时，检查差异、路径、命令和实际加载结果。无法执行的检查要说明原因。
