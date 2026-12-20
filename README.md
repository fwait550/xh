# xh (X Harness)

在同一台机器上，多个终端可以一起操作一个会话。任一终端都能提交和取消任务，其他终端会实时看到队列、输出和执行结果。所有终端断开后，后台继续处理已接收的任务。

当前版本使用本地模拟器，分段回显输入。无需 API 密钥。它还没有接入真实模型、工具、MCP 或子代理，也不会执行输入中的命令。

## 在两个终端试用

在项目根目录使用 Rust 1.100 或更新的稳定版构建。编译内置 SQLite 还需要 C 编译器。当前已在 Linux x86_64 上验证。

```sh
cargo build --release --locked
```

1. 在终端 A 创建会话。第一次启动会自动运行本地服务。

   ```sh
   ./target/release/xh new --title shared-demo
   ```

2. 同一用户在终端 B 进入项目根目录，打开会话列表。输入标题或会话 ID 的一部分即可筛选。用方向键选中 `shared-demo`，按 Enter。按 Ctrl+U 清空筛选，按 Esc 退出列表。

   ```sh
   ./target/release/xh resume
   ```

3. 在 A 输入 `/status` 并按 Enter，可以看到 `2 connected`。按 Esc 或继续输入即可收起。B 看不到这个本地命令。先在 B 输入草稿，暂时不要发送。回到 A 输入一段文字并按 Enter。两边都能看到 `Running` 和逐步出现的回复，B 的草稿仍在本地。
4. 在任何一端按 Ctrl+D 断开。另一个终端仍可操作会话。再次执行 `resume` 即可查看结果。

| 操作 | 效果 |
| --- | --- |
| Enter | 提交当前输入。已有任务在运行时，新任务按服务接收顺序排队 |
| Ctrl+C 或 `/cancel` | 取消本终端当前看到的运行任务。其他终端会同步看到 `cancelled` |
| Ctrl+D 或 `/detach` | 退出当前终端，丢弃本地未发送的草稿 |
| Ctrl+U | 清空本地草稿 |
| 方向键 ↑ ↓、Page Up、Page Down 或滚轮 | 在当前终端滚动记录 |

## 从脚本使用会话

在项目根目录的同一个 shell 中运行以下命令。`new --detach` 输出会话 ID，`ask` 默认等到任务结束。加上 `--detach` 可以在任务入队后立即返回。

```sh
xh_bin=./target/release/xh
session=$("$xh_bin" new --detach --title script-demo)
"$xh_bin" ask --session "$session" --request-id first 'hello'
"$xh_bin" history "$session" --json
"$xh_bin" sessions
```

在同一会话内重试时，沿用相同的 `--request-id` 和原文。服务会返回已有任务，同一 ID 对应不同原文时会拒绝请求。不同终端分别发送的相同文本默认是两个独立任务。

- `"$xh_bin" attach "$session"` 直接进入指定会话。加 `--json` 后，命令只订阅事件，每行输出一条 JSON 消息。按 Ctrl+C 可停止这个订阅。
- `"$xh_bin" attach "$session" --json --after 3` 从序号 3 之后补发事件。服务保留每个会话最近 512 条事件。如果序号超出可用范围，客户端会收到新快照。`ready` 表示已经追上订阅时的进度。
- `"$xh_bin" cancel "$session" --turn first` 按 ID 取消运行中或排队的任务。再次取消已经结束的任务会返回原来的结果。
- `"$xh_bin" history "$session" --before first --json` 读取指定任务之前的记录。历史按每页最多 64 条返回，页内从早到晚排序。用上一页的第一条任务 ID 继续向前查询。

每个会话同时运行一个任务，最多排队 32 个。单条输入最多 8192 字节。终端展示最近 64 个任务的预览，长内容可通过 `history` 查看。

## 服务和数据

默认目录是 `~/.xh`。要隔离测试环境，请在两个终端设置相同的绝对路径，例如 `export XH_HOME="$HOME/.xh-demo"`。目录必须属于当前用户，权限设为 `0700`。请使用本地文件系统。输入和输出以明文保存在 `sessions.sqlite3`，不要输入密钥。

服务通过本地 Unix 套接字 `xh.sock` 通信。每个会话按顺序处理命令，先在 SQLite 事务中保存任务和事件，再广播变化。草稿、滚动位置和终端尺寸仅保存在各自客户端。服务意外退出后，下一次启动会保留已写入的输出，把原本运行中的任务标为 `interrupted`，仅继续执行尚未开始的队列。

- `./target/release/xh server status` 查看状态，不会启动服务。
- `./target/release/xh server stop` 在没有未完成任务时停止服务并断开所有订阅。先处理各终端的草稿。
- `./target/release/xh server start --foreground` 在前台运行并显示启动错误。自动启动的服务在没有订阅、任务或请求约 60 秒后退出，前台模式会持续运行。

## 验证

在项目根目录运行。双终端测试需要 Python 3.11 或更新版本，使用临时目录和独立伪终端，包含强制终止测试服务并重连的场景。

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo build --release --locked
python3 tests/terminal.py target/release/xh
```
