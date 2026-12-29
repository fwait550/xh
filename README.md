# xh (X Harness)

在同一台机器上，多个终端可以一起操作一个会话。任一终端都能提交和取消任务，其他终端会实时看到队列、输出和执行结果。所有终端断开后，后台继续处理已接收的任务。

xh 支持通过 `/login` 或 `xh login` 直接接入常见模型订阅与服务商，也支持在 `models.json` 中自定义 `openai-completion`、`openai-responses`、`anthropic-messages`、`google-gemini` 和 `google-interactions` 连接。发送消息前请先[接入模型](#接入模型)。接入后可以按会话启用文件工具、Shell、MCP、技能和子代理。

## 安装

从 [GitHub Releases](https://github.com/fwait550/xh/releases) 下载 Linux 的 `.tar.gz` 或 Windows 的 `.zip`，并下载同一版本的 `SHA256SUMS`。在下载目录核对文件的 SHA-256 值，解压后运行包内的 `xh --version`。例如，在 Linux x86_64 上检查 `v0.0.4` 的下载包可以运行以下命令。

```sh
name=xh-v0.0.4-x86_64-unknown-linux-gnu
awk -v file="$name.tar.gz" '$2 == file' SHA256SUMS | sha256sum -c - &&
  tar -xzf "$name.tar.gz" &&
  "./$name/xh" --version
```

| 系统 | 处理器 | 压缩包名称中的平台 |
| --- | --- | --- |
| Linux | `x86_64` | `x86_64-unknown-linux-gnu` |
| Linux | `aarch64` | `aarch64-unknown-linux-gnu` |
| Windows | `x64` | `x86_64-pc-windows-msvc` |

在 Windows 10 或更高版本的 PowerShell 中可以这样验证和解压。

```powershell
$name = 'xh-v0.0.4-x86_64-pc-windows-msvc'
$hash = (Get-FileHash "$name.zip" -Algorithm SHA256).Hash.ToLowerInvariant()
if ((Get-Content SHA256SUMS) -notcontains "$hash  $name.zip") { throw 'SHA-256 mismatch' }
Expand-Archive "$name.zip" -DestinationPath .
& ".\$name\xh.exe" --version
```

Linux 包使用 glibc。Windows 推荐使用 Windows Terminal，安装包内的 `xh.exe` 可直接执行。将可执行文件放到 `PATH` 中的目录后，可以直接运行 `xh`。升级时，先保存各终端尚未发送的草稿，等任务结束后运行 `xh server stop`，再启动新版。

## 在两个终端试用

先[配置模型](#接入模型)，再在两个终端使用同一个 xh 配置目录。下面的例子从源码构建。在项目根目录使用 Rust 1.100 或更新的稳定版，编译内置 SQLite 还需要 C 编译器，构建 Web 页面需要 Node.js 和 npm。使用下载包时，把命令中的 `./target/release/xh` 换成解压后的可执行文件路径。

Release 构建使用 `opt-level = "s"` 和全程序链接时优化，在缩小体积的同时保留循环向量化。脚本、样式和内置模型目录压缩后嵌入可执行文件。支持 gzip 的浏览器直接接收压缩内容，其他客户端由 xh 按需解压。安装和运行 xh 无需复制静态目录或安装 Node.js。

```sh
cargo build --release --locked
```

1. 在终端 A 创建会话。第一次启动会自动运行本地服务。输入 `/status` 查看会话 ID。

   ```sh
   ./target/release/xh new --title shared-demo
   ```

2. 用同一用户在终端 B 进入项目根目录，把下面的 `ID` 换成 A 显示的完整 ID。发送第一条消息后，也可以用 `xh resume` 在历史列表中选择 `shared-demo`。

   ```sh
   ./target/release/xh attach ID
   ```

3. 在 A 输入 `/status` 并按 Enter，可以看到 `2 connected`。按 Esc 或继续输入即可收起。B 看不到这个本地命令。先在 B 输入草稿，暂时不要发送。回到 A 输入一段文字并按 Enter。任务运行时，两个终端的输入框上边框都会显示闪烁的圆点和当前状态。两边都能看到回复，B 的草稿仍在本地。
4. 在任何一端按 Ctrl+D 断开。另一个终端仍可操作会话。再次执行 `resume` 即可查看结果。

| 操作 | 效果 |
| --- | --- |
| Enter | 空闲时开始任务。主代理工作时，把普通文字、图片或直接调用技能的输入追加到当前任务；指定子代理的消息直接唤醒或引导对应子代理 |
| Shift+Enter 或 Ctrl+J | 在光标处换行，不发送。终端无法区分 Shift+Enter 和 Enter 时使用 Ctrl+J |
| Alt+Enter | 按接收顺序提交为独立任务，等待前面的工作完成 |
| Alt+↑ | 撤回共享队列中最后一条尚未开始的消息，放回本终端的草稿 |
| `/queue` | 用 ↑ ↓ 选择待处理消息，Enter 撤回，Esc 返回 |
| Ctrl+Shift+C | 复制选区到系统剪贴板。双击选词，三击选行。拖选对话时可用滚轮跨屏，也可把指针停在正文上、下边缘自动滚动。松手后仍可滚动查看再复制。Linux 下松开鼠标只更新主选区 |
| Ctrl+Shift+V | 在光标处粘贴文字，主对话中没有文字时粘贴图片。保留换行，不会自动发送 |
| `/image PATH` | 从指定文件添加图片，光标处会插入编号占位符 |
| `/compact` | 用当前模型总结当前分支的早期对话。压缩时按 Esc 可取消 |
| Esc 或 `/cancel` | 单按 Esc 取消当前任务，保留未发送的草稿和图片。在子代理视图中只停止该代理。打开菜单或状态栏时，Esc 优先收起它们 |
| Ctrl+D 或 `/detach` | 退出当前终端，丢弃本地未发送的草稿 |
| Ctrl+C | 输入框有内容时清空当前草稿和图片。空输入框中按一次显示退出提示，两秒内再按一次退出当前客户端，已提交的任务继续执行 |
| Ctrl+U | 清空本地草稿和图片 |
| `/status` | 在当前终端查看会话的连接数、工具模式、名称和 ID，按 Esc 或继续输入可收起 |
| `/stats` | 查看当前任务的共享请求数、工具次数和耗时。空闲时显示最近有统计的任务 |
| `/` | 显示命令建议。继续输入可过滤，用 ↑ ↓ 选择，Tab 补全，Enter 使用，Esc 收起 |
| Ctrl+P | 按顺序切到下一个模型，末尾回到第一个。输入 `/model` 并按 Enter 才会打开模型列表 |
| Shift+Tab | 循环切换当前模型支持的思考等级。输入框上下两条线与底栏等级同步换色，底栏的颜色更柔和。可用 `/effort` 直接选择 |
| Ctrl+T 或 `/thinking` | 一次展开或收起当前视图的所有思考块 |
| 鼠标左键拖选 | 高亮选区，松开时自动复制。双击普通文本选词，三击选行 |
| 鼠标左键单击 `Thinking…` 或展开的思考内容 | 只切换这一段的显示状态 |
| `/new` | 在当前项目新建空白会话并进入主对话，只切换本终端 |
| `/resume` | 浏览当前目录的历史会话。按 Tab 切换到全部项目 |
| `/reload` | 重新读取配置、模型列表、凭证和客户端环境。在 `full` 会话中还会重新加载 Shell |
| 单击工具标题、预览或展开的内容 | 只展开或收起这一次调用，包括图片预览 |
| 单击树形列表的标题 | 将整组收成一行摘要，再次单击恢复之前展开的项目 |
| `/mode` | 查看和切换当前会话的工具模式，可直接输入 `/mode read`、`/mode edit` 或 `/mode full` |
| Ctrl+O 或 `/tools details` | 同时展开或收起当前视图的所有工具详情，清除单独切换的状态 |
| Ctrl+X、空输入框按 ↓ 或 `/agents` | 打开代理列表，预览主代理和子代理的工作 |
| `/stop NAME`、`/close NAME` | 停止指定代理，或关闭并将其历史归档为只读 |
| `/approve NAME ID`、`/deny NAME ID` | 仅批准或拒绝指定子代理的一次待审批操作 |
| `/tree` 或空闲时在空输入框连按两次 Esc | 在主对话输入框下方打开会话树面板，搜索、折叠或选择消息和工具节点 |
| `/login [account \| api \| 连接名]`、`/logout [连接名]` | 按账号/订阅（Account）或 API 密钥（API key）登录服务商，或退出已保存的登录。支持浏览器回调、手动粘贴授权码与设备码 |
| `/provider [连接名]` | 用所选服务商新建会话 |
| `/skills` | 浏览可用技能并补全名称 |
| 方向键 ↑ ↓ | 按可见行移动光标，包括自动折行。首行按 ↑ 或末行按 ↓ 先移到该行行首，已在行首则浏览当前会话的上一条或下一条文字提示词。越过最新一条时恢复原草稿并打开代理列表。浏览时按 Esc 恢复草稿，编辑选中的提示词会将它作为新草稿。菜单打开时方向键用于选择 |
| Page Up、Page Down 或滚轮 | 在当前终端滚动记录 |
| Ctrl+End 或单击 `↓ Jump to latest message` | 回到最新消息并继续跟随输出。保留输入草稿和光标位置 |

模型和思考等级属于会话，变更会同步到其他终端并在重启后保留。切换本身不调用模型。已提交的任务继续使用入队时的选择，新任务按新的选择计费。切换模型时会保留可用的同名等级，否则采用目标模型的默认等级。`NO_COLOR=1` 可关闭颜色。

回复、思考和工具按实际发生的顺序穿插显示。展开状态、草稿和滚动位置只属于当前终端。上翻时，输入框上方会出现居中的跳转提示，窄屏只显示短提示或向下箭头。按 End 仍会把光标移到草稿末尾。

终端能区分修饰键时，快捷键需要精确匹配。例如 `Ctrl+Shift+O` 不会触发 `Ctrl+O`。如果终端只发送传统控制字符，xh 无法辨别被终端丢弃的 Shift 状态。

### 在工作期间追加消息

在主对话发送普通文字时，正在等待子代理的主模型可以先回答你，子代理继续运行。正在生成的回复会保留已显示的文字，新的请求会带上追加内容。已经开始的文件操作和 MCP 调用会先完成。同一批尚未开始的调用会交给模型重新判断。如果 Shell 命令在收到消息一秒后还没结束，它会显示 `background`，结束后自动回传结果。按 Esc 取消当前任务时，一并停止这些命令。已单独排队的任务会按顺序继续执行，可以用 `/queue` 撤回。

在任一终端撤回尚未执行的消息后，其他终端会同步移除该项。撤回的内容放在原草稿前面。草稿容纳不下时，先发送或清空草稿再撤回。已开始的任务或已交给主代理的追加消息不能撤回。`xh ask` 仍提交独立任务。

### 添加图片

按 Ctrl+Shift+V 粘贴。支持 OSC 5522 粘贴事件的终端（如 xt 和 Kitty 0.44.1 及以上）会为本次粘贴提供一次性授权，xh 优先请求 UTF-8 文字或普通文字，只有图片时在主对话中请求 PNG。本机和 SSH 使用同一流程。Ctrl+V 不触发 xh 粘贴。Linux 下可用 Shift+Insert 粘贴主选区，终端接管的中键也可以粘贴主选区。

普通终端发送的文字照常进入输入框。若终端直接转发 Ctrl+Shift+V 按键，本机客户端尝试先读文字再读图片，SSH 客户端通过 OSC 5522 请求终端授权。xh 主动读取的文字最多 2 MiB，插入草稿仍受输入框的字节上限约束。tmux 和仅支持文字粘贴的终端可能无法直接粘贴图片。

也可以输入 `/image PATH` 选择文件。相对路径从会话目录开始解析。也支持通过终端的括号粘贴功能粘贴完整的图片 data URL。粘贴普通文件路径只会插入文字。

图片显示在输入框上方，编号对应光标处的 `[Image #1]` 等占位符。用左右键跨过占位符，Backspace 或 Delete 移除该图并更新编号。Ctrl+C 或 Ctrl+U 清空图文草稿。可以只发送图片。每条消息最多 8 张，支持 PNG、JPEG、GIF 和 WebP。点击草稿或展开的工具卡片里的图片可放大查看，再点一次或按 Esc 关闭。图片按窗口和实际字符格尺寸等比缩放。在支持 Kitty 图形协议的终端中，若草稿里的 PNG 比缓存的 RGB 缩略图更省流量，xh 会直接传输这张 PNG。工具图片和其他草稿使用最高 512×320 像素的缓存预览。SSH 下即使缺少终端名称，xh 也会主动探测图形支持。未获支持及使用 tmux、screen 时回退为半块字符预览。预览尺寸不影响发给模型的图片。

每张原图最多 64 MiB。剪贴板、`/image`、图片 data URL 和 `read` 使用相同的处理方式。图片单边不超过 8,000 像素且 Base64 编码后不超过 5 MiB 时，xh 保留原始字节。超出发送限制时，xh 对静态 PNG、JPEG 和 WebP 处理副本。尺寸允许时先按原分辨率重编码，仍过大时等比缩小。PNG 的同尺寸重编码保留像素和透明度。JPEG 重编码可能损失细节。原文件保持不变。

超出发送限制的 GIF 或动图需要先准备较小的副本。解码前还会检查原图单边尺寸、总像素和内存用量。单边超过 16,384 像素、超过 33,554,432 像素或需要超过 128 MiB 解码缓冲区的图片会被拒绝。服务商可能另有更小的限制。

图片发送或取消后，xh 会清理排队时暂存的原图。会话保留按顺序计算的图片 SHA-256 摘要，防止同一请求 ID 复用不同图片。旧会话已清理原图且没有摘要时，无法核对图片的重复请求会报错。

客户端在新建会话、提交任务和打开交互终端前检查后台协议。即使 `xh --version` 相同，工具接口也可能随开发构建改变。若看到 `Incompatible xh server`，请先等任务结束，另存各终端未发送的草稿并退出客户端，再执行 `xh server stop` 并重新打开 `xh`。协议不匹配时仍可用 `xh server status`、`xh history` 和 `xh cancel` 查询或处理已有任务。

Linux 的 Wayland 使用 `wl-paste`，X11 使用 `xclip`。Windows 使用系统 PowerShell 访问剪贴板，图片会转换为 PNG。Linux 经 SSH 粘贴需要本地终端允许 OSC 5522 读取 PNG，且中间的终端复用器能传递请求。若不支持，可将文件放在运行 xh 的机器上，使用 `/image PATH`。

只有支持图片输入的模型才能理解图片。图片仅在本轮作为附件发送，后续轮次只携带文字和占位符。排队期间图片暂存于本地 SQLite，开始、取消或撤回时移除待执行记录。撤回后本终端可编辑并重新发送。会话记录不会保存可供重新发送的图片。数据库和 WAL 可能保留已删除的字节。

### 思考和工具预览

默认把服务商返回的 `reasoning_content` 折叠成 `Thinking…`。在 `~/.xh/settings.json` 顶层设置 `thinking_display`，新开的终端按该设置显示。这个选项只控制显示，不改变模型的思考等级。

| `thinking_display` | 打开会话时 | 按 Ctrl+T 后 | 再按一次 |
| --- | --- | --- | --- |
| `collapsed`（默认） | `Thinking…` | 展开 | `Thinking…` |
| `expanded` | 展开 | `Thinking…` | 展开 |
| `hidden` | 隐藏内容和标签 | 展开 | 恢复隐藏 |

一段对话中连续出现两次或更多工具调用时，xh 按发生顺序把它们和穿插的思考列在同一棵树中。用户插话、模型正文或任务结束会分隔各组。每次调用默认只占一行。失败时，行尾显示 `failed` 和耗时，单击该行可以展开或收起错误详情。

单击标题可以把整组收成一行。再次单击后，之前打开的详情仍会展开。单击某个工具或某段思考只切换这一项。Ctrl+O 控制工具，Ctrl+T 控制思考。每个终端和代理视图各自管理展开状态。

右侧优先为耗时和失败标记留出空间，过长的命令、路径或结果摘要会截短。思考从收到第一段思考文本开始计时。整组耗时从最早一项开始，直到最后一项结束，并行执行的时间只算一次。后台命令沿用启动时的计时。服务重启后不再显示单次操作的临时计时，整轮统计仍可通过 `/stats` 或 `xh history --stats` 查看。

| 调用 | 默认显示 | 单击展开 |
|---|---|---|
| `read` 文件 | 路径、请求范围和返回行数 | 本次读取的内容和行号。Rust、Zig、JavaScript、TypeScript、Python 和 Go 支持基础语法高亮 |
| `read` 目录 | 路径及本页目录和文件数 | 本次返回的目录条目 |
| `read` 图片 | 类型、尺寸和字节数 | 当时读到的图片预览，原文件变化后也不会重读 |
| `grep`、`glob` | 查询、命中行数或文件数，截断时显示省略号 | 匹配行及上下文或文件列表 |
| `stat` | 路径、类型、大小、权限及可用的行数 | JSON 元数据 |
| `edit`、`write` | 路径或文件数及可用的增删行数 | 按文件显示差异和行号，截断时标明。大型调用的参数预览最多显示前 64 KiB |
| `shell` | 命令、运行状态、成功输出的末行或失败标记 | 命令参数、退出状态、本次保留的标准输出和标准错误 |
| 技能、子代理、MCP | 技能名称和说明、代理名称和操作，或服务器和工具名称 | 本次调用的参数和结果 |

同一会话的终端都能看到预览，包括命令和部分输出。分享屏幕时请留意这些内容。每个活动会话在内存中保留最多 512 KiB 界面预览，包括思考、工具参数和结果、图片缩略图和编辑差异。回合结束后，有界文字与结构化预览（单条文本最多 64 KiB、单条详情最多 256 KiB，不含解码后的图片像素，可能包含敏感信息）会以明文保存在本机 `sessions.sqlite3` 中，重新进入、翻页或重启后台后按需恢复，删除会话或关闭子代理时一并清理；旧版若存在 `previews.sqlite3` 会在首次打开时只读导入一次。启动后台前设置 `XH_PREVIEWS=0` 可禁用预览持久化与读取。未保存或已禁用预览的详情无法恢复，展开会提示 `Details unavailable`，不会重跑工具。

### 新建、查找、切换和删除会话

输入 `/new` 并按 Enter，或输入 `/n` 后按 Tab 补全。新会话沿用当前会话的项目目录、工具权限、主模型和思考等级。对话记录、分支、子代理和上下文用量从空白开始。命令本身不调用模型。原会话里的任务继续运行，其他终端留在原会话。有对话记录的会话可通过 `/resume` 切回去。

直接启动 `xh`、交互式 `xh new` 和 `/new` 创建的空会话只保存在服务内存中。切换模型、思考等级或工具模式、输入草稿和使用本地命令都不会让空会话出现在历史列表中。其他终端可通过 `/status` 显示的 ID 加入。最后一个客户端离开或服务停止时，空会话随之释放。

第一条消息入队时，服务会在同一事务中保存会话、当前配置和消息，随后才调用模型。即使回复中断，仍可从历史列表中找到原消息。旧版创建的空会话也会从列表中过滤，已有记录仍可通过 ID 访问。

在对话中输入 `/resume`，或在终端运行 `xh resume`。两者使用同一个列表。前者默认显示当前会话所在目录的会话，后者使用启动命令时的目录。按 Tab 在当前目录和全部项目之间切换。没有目录信息的旧会话可在全部项目中找到。`xh resume ID` 和 `xh attach ID` 仍可直接进入指定会话。

- 列表按最近活动排序。未命名的会话使用第一条消息作为摘要。`[current]` 表示当前会话，`Running`、`queued`、`Idle` 和 `connected` 会随任务及连接变化自动更新。
- 输入标题、摘要或 ID 可搜索，全部项目视图还可以按路径搜索。按 ↑ ↓ 移动，Enter 打开，Esc 取消。切换只影响本终端，原来的任务继续运行。重新打开的会话仍使用原项目目录和上次保存的工具模式。
- 搜索框有文字时，Backspace 删除一个字符，Ctrl+U 或 Esc 清空搜索。搜索框为空时，Backspace 或 Delete 显示删除确认（不可删除的会话显示原因提示），按 Esc 取消并留在列表，按 Enter 永久删除所选会话及其分支和子代理历史。项目文件不受影响。当前会话、仍有客户端连接的会话和有未完成任务的会话都不能删除。

`xh sessions --json` 和 `xh resume --json` 返回所有项目中已有消息的会话快照。`directory` 为已知的项目路径，即使会话关闭了工具也会记录创建目录。仅记录目录不会授予文件访问权限。

### 对话布局和上下文

版本号显示在首行，随对话向上滚动。用户消息的背景上下各留一行。短对话靠近输入框显示，空输入框只显示光标。任务运行时，输入框上边框的 `•` 每半秒亮灭一次。等待模型时显示 `Working`，收到思考内容后显示 `Thinking`，生成正文时显示 `Generating`，执行工具时显示 `Running`。主代理暂停工作、等待子代理回复时显示 `Waiting`。如果子代理在后台运行，主代理仍会显示自己的当前状态。有排队消息时会显示数量。任务完成、取消或中断后，圆点和任务状态消失。窗口太窄时只显示闪烁的圆点。

在 `~/.xh/settings.json` 顶层设置 `"padding": 2` 控制对话和输入区每侧留出的字符数，默认值为 2。设为 0 可以贴边显示。新开的终端读取该设置，窄屏会自动减少留白。独立的思考块上下各留一行，单次工具调用与下一段思考之间也留一行。树内各项紧凑排列。Markdown 表格按列对齐，在数据行之间绘制分隔线。长单元格会换行，行内代码和强调样式随文字一起换行。数据行比表头多出的列会保留，列名留空。极窄窗口会缩减表格留白，无法容纳列时回退到文本。代码块用原始 Markdown 围栏标出起止，代码行前不加装饰线。

按住鼠标左键拖选当前屏幕的文字。Linux 下松开鼠标更新主选区，不覆盖系统剪贴板。选区仍高亮时按 Ctrl+Shift+C 复制到系统剪贴板，Ctrl+C 保留清空草稿和退出的功能。拖选过程中画面会暂时停在原位，后台任务继续运行。复制对话正文时会去掉界面留白并拼回自动折行，保留原有换行和缩进。xh 收到复制快捷键后会清除选区。如果终端拦截 Ctrl+Shift+C，可按住 Shift 拖选，使用终端原生选区。要停止正在运行的任务，可直接按 Esc。

Linux 本机优先用 `wl-copy`（Wayland）、`xclip` 或 `xsel`（X11）。Windows 通过系统 PowerShell 写入剪贴板。通过 SSH 运行或本机工具不可用时，xh 通过 OSC 52 请求终端写入剪贴板，需要终端支持并允许该操作。部分终端也支持按住 Shift 拖动来使用终端原生选区。

底栏第一行显示项目目录。下一行右侧显示模型和思考等级，左侧显示最近一次模型请求的 token 用量、当前模型的上下文窗口及占比，例如 `2,500 / 10,000 (25%)`。用量来自服务商返回的 `usage`，各轮请求独立计算。主代理和子代理分别显示。服务商未返回计数或切换模型后尚未收到新数据时，用 `—` 表示未知。没有窗口信息或终端空间不足时隐藏此项。在 `models.json` 中为每个模型设置 `context_window`，单位为 token。界面分页不限制发送给模型的历史长度。

### 自定义主题

终端和 Web 界面默认使用 Catppuccin（深色 `catppuccin-mocha`、浅色 `catppuccin-latte`，默认强调色 `blue`）。把需要的字段合并到 `settings.json` 顶层，保留原来的 `provider` 和 `mode`。

```json
{
  "thinking_display": "collapsed",
  "theme_mode": "auto",
  "dark_theme": "catppuccin-mocha",
  "light_theme": "catppuccin-latte",
  "theme_accent": "blue",
  "theme": {
    "colors": {
      "prompt_bg": "#313244",
      "tool_bg": "#181825",
      "inline_code": "#74C7EC"
    }
  }
}
```

- `theme_mode` 默认为 `auto`（可设为 `dark` 或 `light`）。终端在 `auto` 模式下优先通过 OSC 11 与 DEC Mode 2031 探测并实时跟随终端明暗切换，无应答时当 `COLORFGBG` 的背景编号为 7 或 15 使用浅色，否则使用深色；Web 界面跟随系统明暗（也可在页面内手动切换）。正文默认沿用终端前景色，终端背景不变。
- `dark_theme` 和 `light_theme` 支持 `catppuccin-mocha`、`catppuccin-macchiato`、`catppuccin-frappe`、`catppuccin-latte`、`catppuccin` 和 `classic`。也兼容旧的 `theme.mode` 写法，或直接写 `"theme": "catppuccin-mocha"` 简写；顶层字段优先。
- `theme_accent` 支持 Catppuccin 14 种强调色名（默认 `blue`，可选 `sapphire`、`sky`、`teal`、`green`、`yellow`、`peach`、`maroon`、`red`、`mauve`、`pink`、`flamingo`、`rosewater`、`lavender`）或 `#RRGGBB`。

`theme.colors` 的值使用 `#RRGGBB`，只需填写要覆盖的终端颜色槽位。支持真彩的终端使用 24 位颜色，256 色终端取近似色，基础终端使用内置 ANSI 样式。`NO_COLOR=1` 或 `TERM=dumb` 关闭样式。通过 SSH 或 tmux 连接时，颜色能力取决于 xh 启动时看到的 `TERM` 和 `COLORTERM`。

| 界面区域 | 可设置的字段 |
| --- | --- |
| 正文和消息 | `text`、`muted`、`accent`、`prompt_fg`、`prompt_bg`、`thinking`、`inline_code`、`code` |
| 工具 | `tool_title`、`tool_argument`、`tool_output`、`tool_bg`、`tool_pending_bg`、`tool_error_bg` |
| 菜单和跳转 | `selected_fg`、`selected_bg`、`selected_text`、`scroll_hint_fg`、`scroll_hint_bg` |
| 子代理名称 | `agent_1`、`agent_2`、`agent_3`、`agent_4`、`agent_5`、`agent_6` |
| 提示和底栏 | `success`、`warning`、`error`、`working`、`footer`、`border` |
| 思考等级 | `effort_low`、`effort_medium`、`effort_high`、`effort_xhigh`、`effort_max`、`effort_ultra`、`effort_persistent` |

`border` 设置表格线和没有对应思考等级时的输入框边框。已知等级使用对应的 `effort_*` 颜色，底栏等级跟随该颜色调整亮度。

### 查看子代理

按 Ctrl+X，或在空输入框按 ↓。列表中 `main` 是主代理，运行中的子代理排在其他子代理前面。主代理和子代理结束工作后会显示最终状态和耗时。旧记录缺少计时数据时只显示状态。每行显示任务摘要、状态、运行时间、等待消息数、模型、思考等级和自定义角色。窄屏优先保留任务和状态。用 ↑ ↓ 预览任务、回复和工具调用，Page Up 和 Page Down 翻页。输入名称、角色或任务关键词可以过滤列表。按 Enter 留在所选对话，按 Esc 清除搜索后再按一次返回原对话。没有搜索词时按一次 Esc 即可返回。

主对话显示委派和汇报。子代理的工具步骤、参数和结果可在其工作视图中查看。开启主代理审批时，待审操作的参数还会发送给主模型。切换视图只影响当前终端，每个代理都保留独立草稿。在子代理视图发送普通消息相当于 `/agent NAME 消息`，新消息会进入会话队列。底栏显示该代理实际使用的模型和思考等级。切回 `main` 后可以调整主模型和思考等级，已创建的子代理保持原选择。

### 从会话树继续

在主对话输入 `/tree`，或在空闲时清空输入框并连按两次 Esc。当前分支排在前面，分叉处显示树线。↑ ↓ 选择节点，← → 折叠、展开或移动到父子节点，Page Up 和 Page Down 翻页。输入文字可搜索节点摘要。Esc 清除搜索或退出。

按 Enter 确认。选用户消息会回到它的上一节点，并在当前终端恢复原文，方便修改后再发送。选回复或 `[tool]` 会保留到该节点为止的内容。继续提问会创建分支，旧分支仍可在树中选回。切换不调用模型，不重跑工具，也不会回滚磁盘上的文件。

**确认后，同一会话的其他终端会同步切换分支。** 各终端未发送的草稿保持独立。任务运行、排队或压缩时可以浏览，等这些操作结束后再切换。如果浏览期间会话有更新，重新打开树选择即可。树最多列出 30,000 个节点。工具节点保留名称和状态。预览可用时，树中也可按路径或命令搜索，思考摘要作为只读节点展示。选择工具继续时，模型能看到仍可用的该次结果预览。预览过期后只能看到工具摘要。

## 接入模型

把配置保存到 `~/.xh/settings.json`。如果已设置 `XH_HOME`，使用 `$XH_HOME/settings.json`。一个目录共用一个后台服务和一套模型配置。想单独试用时，在两个终端都设置 `export XH_HOME="$HOME/.xh-test"`，再用 `mkdir -p -m 700 "$XH_HOME"` 创建私有目录。

如果没有配置模型，底栏显示 `No model configured`。你仍可以浏览历史和编辑草稿。按 Enter 或 Alt+Enter 时，xh 会提示你配置模型，保留草稿和图片，消息不会入队。`xh ask` 会返回错误。你可以直接在会话中输入 `/login`（或运行 `xh login`）登录订阅。手工修改配置后，在主对话输入 `/reload`，按底栏提示用 `/model` 选择模型。

### 在会话中重新加载配置

`/reload` 重新读取 `settings.json`、`models.json`、已登录账号和本地模型缓存。连接、模型凭证和请求设置对同一 `XH_HOME` 的后台生效，当前终端还会刷新主题、留白、思考显示和技能列表。已开始的请求继续使用原连接。重载不会提交消息或改变已有会话的工具权限。配置解析、默认连接验证或 Shell 启动失败时，原设置继续生效。

重载使用发起命令的 xh 客户端继承的环境。在 `full` 会话中，xh 还会按 [Shell 环境](#shell-环境) 重新加载 Bash 或 Zsh 登录配置，并使用加载后的环境读取模型密钥。其他会话保留各自的 Shell 环境。其余工具模式不运行登录脚本。若变量只在其他终端临时 `export`，请从那个终端运行 `xh attach 会话ID`，再输入 `/reload`。

### 登录订阅或保存密钥

在交互终端输入 `/login`、在 Web 侧栏点击钥匙图标（或输入 `/login`），或在命令行运行 `xh login`，会首先区分 **账号/订阅登录（`Sign in with an account`）** 与 **API 密钥配置（`Sign in with an API key`）**（也可用 `/login account` 或 `/login api` 直达对应列表）。已登录的凭证以 `0600` 私有权限保存在 `$XH_HOME/auth.json`（Windows 使用当前用户私有 ACL），OAuth 访问令牌在过期前或收到 `401` 时自动刷新。

```sh
xh login                         # 交互选择服务商与登录方式
xh login anthropic               # Claude Pro/Max 订阅（浏览器 PKCE / 粘贴授权码 / API Key）
xh login codex --method device   # ChatGPT Plus/Pro Codex 订阅（浏览器 PKCE / 设备码）
xh login copilot                 # GitHub Copilot / Enterprise 设备码
xh login kimi                    # Kimi Code 订阅设备码或 API Key
xh login anthropic --api-key     # 从终端掩码输入或标准输入管道读取 API Key
xh logout codex                  # 移除本机凭证并尝试向服务端吊销令牌
```

**账号/订阅登录（Account）** 内置按字母正序覆盖 10 个订阅与账号 OAuth 服务商：`anthropic`（别名 `claude`）、`github-copilot`（`copilot`）、`google`（`gemini`、`google-ai-ultra`，同时支持 Google AI Pro/Ultra 订阅 OAuth 与 Gemini API Key）、`kimi-coding`（`kimi`）、`meta`（`muse`）、`openai`、`openai-codex`（`codex`、`chatgpt`）、`openrouter`、`vercel-gateway`（`gateway`、`vercel`）和 `xai`（`grok`）。**API 密钥配置（API key）** 覆盖约 40 个内置 `pi` 兼容服务商（如 DeepSeek、Qwen、Z.AI、Moonshot、MiniMax、Xiaomi、Groq、Cerebras、Together、Fireworks、Mistral、Hugging Face、NVIDIA、Baseten、OpenCode、Azure、Cloudflare、Google Vertex AI、Ant Ling 等）以及用户在 `models.json` 中定义的任意自定义服务商；对于需要附加参数的服务商（如 Cloudflare Account ID / Gateway ID 或 Azure Base URL），向导会分步提示填写。TUI 服务商列表支持直接输入过滤与 Page Up / Page Down 翻页，Web 端亦提供实时筛选输入框。远程 SSH 环境下可用 `--no-browser`（或 `XH_NO_BROWSER=1`），选择设备码、复制授权码（`code#state`）或直接将浏览器重定向后的回调链接粘贴回输入框完成验证。

`auth.json` 与 `models.json` 可以同时使用：首次在未配置默认连接的环境完成登录时，xh 会自动将其设为默认连接并升级当前空白草稿会话；已有默认连接（例如 `models.json` 中的自定义网关）时，新登录的服务商不会打断正在进行的会话，随时可通过 `/provider` 或 Web 新建会话弹窗切换，无需执行 `xh server stop`。Web 端仅控制设备可执行登录与退出，只读设备（`--view`）会被拒绝。

### 配置连接和模型

在 `settings.json` 同目录创建 `models.json`。`providers` 的键是自定义连接名。下面的地址、模型 ID 和能力仅为示例，请按实际服务填写。xh 不读取其他程序的模型配置。

```json
{
  "providers": {
    "local": {
      "protocol": "openai-completion",
      "base_url": "http://127.0.0.1:8080/v1",
      "default_model": "demo/planner",
      "model_metadata": {
        "demo/planner": {
          "context_window": 131072,
          "supports_vision": true,
          "default_effort": "high",
          "reasoning_efforts": {
            "low": {"reasoning_effort": "low"},
            "high": {"reasoning_effort": "high"},
            "max": {"reasoning_effort": "max"},
            "custom": {
              "reasoning_effort": "high",
              "temperature": 0.6,
              "top_p": 0.95,
              "custom_config": {
                "enabled": true,
                "budget_tokens": 32768,
                "tags": ["analysis", "review"],
                "fallback": null
              }
            },
            "off": {}
          }
        },
        "demo/worker": {}
      }
    },
    "remote": {
      "protocol": "openai-responses",
      "base_url": "https://api.example.com/v1",
      "api_key_env": "XH_API_KEY",
      "model_metadata": {"example-model": {}}
    }
  }
}
```

在 `settings.json` 中选择默认连接和模型。`model` 是完整的模型 ID，名称中的 `/` 会原样保留。省略 `model` 时使用连接的 `default_model`。两项都省略时，使用目录中按 ID 排序的第一个模型。若使用自动发现，建议指定默认模型，避免刷新目录后改变选择。

```json
{
  "provider": "local",
  "model": "demo/planner",
  "effort": "high",
  "mode": "read",
  "padding": 0
}
```

| `protocol` | 在 `base_url` 后追加的路径 | 设置 `api_key_env` 后的认证方式 |
| --- | --- | --- |
| `openai-completion`（默认） | `/chat/completions` | `Authorization` 中的 Bearer 令牌 |
| `openai-responses` | `/responses` | `Authorization` 中的 Bearer 令牌 |
| `anthropic-messages` | `/messages` | `x-api-key`，另带 `anthropic-version` |
| `google-gemini` | `/models/模型名:streamGenerateContent?alt=sse` | `x-goog-api-key` |
| `google-interactions` | `/interactions:createPerUserQuota` | `Authorization` 中的 Bearer 令牌 |

对于 Gemini，请填写不带 `models/` 的模型名。`base_url` 包含服务要求的版本前缀。远程地址需要 HTTPS。本机 `localhost`、`127.0.0.1` 和 `[::1]` 可用 HTTP。请求不跟随重定向。

- `model_metadata` 中每个模型可设置 `context_window`、`max_output_tokens`、`supports_tool_use` 和 `supports_vision`。后两项默认启用。设为 `false` 可禁用工具或拒绝图片请求。`openai-completion` 默认发送流式用量参数，连接上设 `stream_usage: false` 即可省略。设 `send_tool_choice: false` 可以省略显式工具选择。
- `reasoning_efforts` 按声明顺序列出 `/effort` 选项，每个等级可[自定义 JSON 请求参数](#按思考等级自定义请求参数)。省略 `effort` 时使用模型的 `default_effort`，两项都未设置则不附加等级参数。
- `xh providers` 列出连接。`xh models` 列出模型，用 `--provider local` 限定连接。`xh doctor models` 在本地校验当前选择及认证配置。这些命令均支持 `--json`。
- 如需获取目录，将连接的 `fetch_models` 设为 `true`，再运行 `xh models refresh --provider local` 请求该连接的 `/models`。省略 `--provider` 会刷新所有已启用的连接。所有请求成功后一次性更新 `models-cache.json`，并通知正在运行的后台和已连接会话加载新目录。执行中的模型请求沿用原来的连接与认证。后台未运行时只写缓存，不主动启动。连接配置发生变化或当前默认模型无法继续使用时，后台保留原目录并提示原因。请核对配置并在终端输入 `/reload`。
- 手动填写的 `reasoning_efforts` 优先于模型目录。写成 `"reasoning_efforts": {}` 会禁用该模型的等级列表。省略该字段时，`openai-completion` 和 `openai-responses` 刷新目录时按顺序读取 `reasoning_levels`，缺少时读取 `supported_reasoning_levels` 中的 `effort`。自动发现的等级分别通过 `reasoning_effort` 和 `reasoning.effort` 发送。
- 若只想刷新 `model_metadata` 中已列出的模型，可在连接中同时设置 `"fetch_models": true` 和 `"only_configured_models": true`。用 `xh models --provider local --json` 检查各模型当前的等级。
- 在当前会话用 `/model` 选择连接和模型，也可输入 `/model 连接名 模型ID` 或用 Ctrl+P 轮换。旧连接改名、删除或默认模型变化后，如果会话原有的绑定失效，底栏会提示用 `/model` 重新选择。确认选择前不会自动转发历史。选择后，后续消息会带着当前会话上下文发给所选模型。
- 在启动服务的终端导出指定的环境变量。自动启动的服务空闲退出后，下次启动仍需要该变量。不要把密钥放进 JSON、URL 或会话。配置错误和服务异常都会报错。
- 更换地址、模型或密钥后可在终端输入 `/reload`。`xh server status` 可查看后台的默认模型。旧后台首次升级时，先等任务结束并保存各终端的草稿，再运行 `xh server stop`。下次打开 xh 会启动新版本。
- 会话绑定创建时的连接名、请求地址和默认模型。绑定失效后可以查看历史，恢复原配置或用 `/model` 重新选择即可继续。`/new` 沿用当前连接和模型，开启没有旧历史的新会话。
- 发送时，服务读取当前分支的有效摘要和此后的已完成问答，包括追加的用户消息。没有摘要时会带上这个分支的全部已完成问答。当前分支已完成轮次会回放保存的正式工具调用与工具结果（不会重新执行工具）；未切换连接和模型时还会按对应协议回放工具轮的思考与签名，切换模型后则只保留配对的工具调用与结果、不转发旧模型的思考或签名。已取消或中断的任务若留下了部分输出或工具记录，也会进入上下文，并标注未完成状态。单次回复上限为 64 KiB，按 JSON 转义后的文本长度计算。超限或断流会保留已保存的部分并显示中断原因。

这版只读取上面的独立连接配置。旧版 `provider` 对象和 `source` 字段不再支持。更新时请保留原有的模式、主题等个人设置，单独填写 `models.json`，并把 `settings.json` 的 `provider` 改成连接名。旧版会话缺少连接绑定时，用 `/model` 选定模型即可继续。

保存配置后，用 `xh ask "请写一句简短的问候"` 测试。交互界面的底栏会显示当前会话的模型 ID。远程调用可能产生费用。

### 按思考等级自定义请求参数

在 `models.json` 的 `providers.<连接名>.model_metadata.<模型名>.reasoning_efforts` 下为每个等级填写一个 JSON 对象。等级名可用 1 到 32 个英文字母、数字、`-` 或 `_`。手动配置的名称只用于选择和展示，xh 只合并选中的对象，不会自动发送等级名或整张映射表。

以上面的 `demo/planner` 为例，输入 `/effort custom` 会让后续请求带上 `reasoning_effort`、`temperature`、`top_p` 和 `custom_config`。切到 `/effort low` 后只附加 `"reasoning_effort": "low"`。`/effort off` 对应空对象，不附加参数。`off` 是自定义名称，上游仍可能按其默认设置进行思考。

主代理和子代理各自按本次请求的模型与等级构造请求体。基础字段和配置值都是对象时逐键递归合并，保留未指定的同级字段。其他情况使用配置值，数组整体替换，`null` 原样发送。配置只影响 JSON 请求体，地址、认证、请求头和传输方式仍由连接控制。示例中的 `custom_config` 等参数能否生效取决于上游服务与网关。

所有协议都保护顶层的 `model`、`messages`、`input`、`tools`、`tool_choice`、`stream` 和 `stream_options`。各协议还保护下表中的路径。

| 协议 | 单个等级的参数示例 | 额外保护的路径 |
| --- | --- | --- |
| `openai-completion` | `{"temperature":0.6}` | `max_completion_tokens` |
| `openai-responses` | `{"reasoning":{"effort":"max","summary":"detailed"}}` | `instructions`、`store`、`include`、`parallel_tool_calls`、`max_output_tokens` |
| `anthropic-messages` | `{"thinking":{"type":"enabled","budget_tokens":1024}}` | `system`、`max_tokens` |
| `google-gemini` | `{"generationConfig":{"thinkingConfig":{"thinkingBudget":1024}}}` | `contents`、`systemInstruction`、`generationConfig.maxOutputTokens`、`toolConfig.functionCallingConfig.mode` |
| `google-interactions` | `{"generation_config":{"thinking_level":"high","temperature":0.6}}` | `system_instruction`、`store`、`generation_config.tool_choice`、`generation_config.max_output_tokens` |

例如 `generation_config` 可增加 `temperature`，但不能覆盖受保护的 `tool_choice`，也不能用数组、普通值或 `null` 替换整个父对象。扩展对象中的同名键如 `custom_config.model` 可以使用。用 `xh doctor models` 在本地检查配置，报错路径会指出连接、模型、等级和冲突字段。

### 请求预算与统计

可给一次 `ask` 设置模型请求上限，主代理和所有子代理共用这份额度。`--stats` 在标准错误中输出单行统计，标准输出仍是回答正文。加 `--json` 时直接读取 `turn.stats`，不需要再加 `--stats`。

```sh
xh ask --mode full --max-requests 20 --stats '修复失败的测试并验证'
xh history SESSION_ID --stats
xh history SESSION_ID --json
```

也可以在用户的 `settings.json` 顶层配置 `"max_requests": 40`，输入 `/reload` 后对新任务生效。只接受正整数。命令行和配置同时指定时，以较小值为准。缺省时不额外限制请求次数。预算随排队任务保存，新一轮单独计数。给运行中的任务追加消息会沿用本轮预算。对同一 `--request-id` 重试不会再次执行已经接受的请求。

一次请求在发送前占用一个名额，连接失败、取消、用户追加消息导致的中断都会占用名额。接近上限时，模型会收到收尾提示。用尽后如仍需请求模型，任务会中断并报告 `Model request budget exhausted`。已经执行的工具可能已产生实际改动，请核对结果再继续。有上限的轮次结束后跳过额外的自动摘要请求，手动 `/compact` 属于独立操作。预算限制请求次数，不限制单次请求的 token 数或费用。

模型正常结束回复且没有输出可见正文时，如果一批工具调用中有参数无法解析为 JSON 对象，xh 会丢弃整批调用，要求模型重新生成一次。重试仍然无效时停止。主代理和每个子代理在各自任务内最多纠正两个独立批次，纠正请求照常消耗共享预算。有可见正文、调用 ID 无效、工具被禁用或预算已用尽时不会触发这种纠正。

运行中可用 `/stats` 或从另一个终端执行 `xh history SESSION_ID --stats` 查看进度。查询统计不会调用模型。任务终态统计与结果一起保存，服务异常退出前尚未结算的任务可能没有统计。JSON 包含以下字段。

| 字段 | 含义 |
| --- | --- |
| `requests`、`worker_requests`、`failed_requests`、`max_requests` | 请求总数、其中的子代理请求数、失败或被取消的请求数、共享上限 |
| `request_bytes`、`peak_request_bytes` | 实际编码的 JSON 请求体累计字节与单次峰值，不含 HTTP 头 |
| `tokens`、`usage_reports` | 有用量回报的请求的 token 总和及回报次数。没有回报时 `tokens` 为空，`turn.context_tokens` 仍表示主代理最近一次请求的上下文用量 |
| `tool_calls`、`worker_tools`、`failed_tools`、`tools` | 工具总次数、其中的子代理调用次数、失败次数和按名称汇总的次数。MCP 统一记作 `mcp` |
| `elapsed_ms`、`model_ms`、`tool_ms` | 本轮执行耗时、各请求耗时之和、各工具耗时之和。并行任务与委派等待会重叠，三者不能相加 |
| `first_tool_ms`、`first_delegation_ms`、`first_edit_ms` | 从本轮开始到首次调用工具、接受委派、尝试文件修改的时间。未发生时为空 |
| `compacted_bytes`、`duplicate_results` | 本轮新移除的文本字节和折叠的重复结果数。重放历史时已折叠的内容不重复计入，实际节省的 token 和费用取决于服务商的缓存和计价 |
| `phases` | 按完整的模型回复汇总各阶段的请求次数、模型耗时与 token。旧记录可能没有此字段 |
| `reuse_pairs`、`previous_input_tokens`、`reused_input_tokens`、`peak_reuse_gap` | 可比较的相邻请求对数、前次输入总量、估算复用量、最大单次复用缺口（token） |

`--stats` 中的 `previous input reuse` 估算上一次输入有多少在本次命中了缓存。对每个代理单独比较相邻请求，复用量按本次缓存输入与上次输入的较小值计算，汇总后除以前次输入总量。仅统计输入未缩短且用量足够的请求对。历史重写、任务被打断或工具参数纠正后重新开始比较。`peak gap` 较大时可以结合模型路由和压缩记录排查，仅凭这一差值无法确认缓存失效的原因。统计本身不会重发请求。

`xh ask --stats` 列出阶段明细，`/stats` 摘要显示模型累计耗时最长的阶段。用 `xh ask --json` 或 `xh history SESSION_ID --json` 查看 `stats.phases`。每次模型回复只计入一个阶段。带有 `edit` 或 `write` 的回复计入 `edit`，无工具的普通回复计入 `answer`，摘要请求计入 `compact`。其他工具请求按发起时的状态区分，当前轮次首次成功执行 `edit` 或 `write` 前计入 `explore`，之后计入 `post_edit`。后者包括验证和进一步检索。主子代理共享这一状态，Shell 或 MCP 修改不会切换阶段。

阶段内的 `input_tokens`、`cached_tokens`、`output_tokens` 和 `reasoning_tokens` 分别对应输入、缓存输入、输出和推理用量。推理是输出的一部分，不能重复计费。未上报的数字为空，可将对应的 `*_reports` 与阶段请求数 `requests` 对照，判断用量是否完整。完整回复中参数不是合法 JSON 对象的批次计入 `invalid_arguments` 和 `failed_requests`，保留服务商上报的用量。其他失败和取消的请求只计入轮次统计。

### 会话压缩

在主对话空闲时输入 `/compact`，xh 用当前模型和思考等级总结当前分支的早期内容，通常保留最近两轮原文。已取消或中断的任务如果仍有可回放的内容，也会计入压缩范围。即使只剩一两轮，手动压缩仍可处理高占用的上下文或首次压缩的长记录。摘要请求不会执行工具，会产生模型用量。

输入框上边框显示阶段、进度、分片数和耗时。等待模型返回摘要时，进度按等待时间估算。收到正文后跟随生成量更新，保存成功才到 100%。其他终端也能看到进度。按 Esc 可取消压缩，未提交的摘要不会替换原记录。完成后显示耗时和压缩前后的用量，`~` 表示估算，下一次模型报告实际用量后会更新。

默认开启自动压缩。主代理在同一轮中达到上下文窗口的 80% 时，可按完整的工具调用批次滚动生成摘要，保留原始问题和后续步骤。摘要计入该轮的请求上限，并为正常回复预留请求。未设上限的任务结束后也会检查是否需要压缩。优先使用服务商报告的用量，缺少用量时估算。通常会等到积累三轮新内容再压缩，长任务占用过高时可提前处理，达到 90% 时可减少保留的轮数。没有窗口信息时可手动压缩。要关闭自动压缩，在用户 `settings.json` 顶层设置 `"auto_compact": false` 并输入 `/reload`。

跨轮压缩会把新覆盖的完整轮次中最后一份滚动摘要交给模型。分支停在某个工具步骤时，后续步骤生成的摘要不会带入。自动压缩若仅保留的原文就已占满压缩前的用量，会跳过本次请求。若生成摘要后估计上下文没有缩小，xh 保留原上下文，已发出的摘要请求仍有费用。手动 `/compact` 仍可保存较长的摘要。

**查看压缩摘要**　压缩成功后，终端和 Web 的主会话时间线会在摘要覆盖的最后一轮下方显示分隔线。单轮滚动压缩的标记放在该轮末尾，多次压缩按顺序分别显示。分隔线标明压缩方式、覆盖的轮数或步骤数，以及可用的压缩前用量和压缩后估算值。百分比表示上下文长度的估计变化，不能据此推算费用。点击展开保存的摘要原文，再点收起。Web 也可用 Tab 聚焦后按 Enter 或空格。查看摘要不请求模型，不改动原消息或后续上下文。

界面最多显示当前分支最近 256 条标记。原始消息未加载时，上翻或加载更早的消息即可看到对应标记。失败和取消不会留下新标记。升级后可以查看旧会话保留下来的摘要，旧版已覆盖的滚动检查点无法恢复。连接旧后台时需要先让任务完成，重启后台后再使用此功能。

原始问答和 `/tree` 分支仍保留在 SQLite 中。摘要只用于它所覆盖的分支前缀，切换到更早的节点或其他分支时不会带入后续内容。压缩失败、取消或服务中断时，上一次成功的摘要仍可使用。摘要可能遗漏细节，必要时可以回到原记录核对。终端和 `history` 的 64 条分页只影响显示。很长的单轮工具执行仍可能触及服务商上限。

同一轮任务中，主代理和子代理分别维护发给模型的历史。通常只追加新消息，便于服务商复用已有输入。`read`、`stat`、`grep`、`glob` 和 `shell` 每次都会实际执行。如果成功结果至少有 256 字节，且与较早批次中同一工具、同一参数的最近一份原文完全一致，xh 会用标记提示模型参考前文。刚执行的 `write`、`edit` 保留原始参数供模型回放。集中整理时，较早的大参数会缩短，保留路径和大小等信息。工具错误、用户消息和终端执行详情保持原样。

上一次请求的上下文达到模型窗口的 70% 或 200,000 tokens 中较小的值，且已积累足够的新工具输出时，xh 会集中缩短较早的结果。没有用量报告时按可整理的工具输出和参数字节数判断。整理时保留最新批次、至少两份较早的原文以及约 24 KiB 预算内的近期结果。这个过程可能使部分前缀缓存失效，不额外调用模型，也不保证整个请求一定能放进模型窗口。

OpenAI 兼容接口上报输入和缓存读取量时，`/stats` 和 `xh ask --stats` 会显示缓存命中率。统计合并本轮主代理和子代理的成功请求，用已配对的缓存输入之和除以对应总输入之和。`partial` 表示只有部分成功请求提供了可用明细。JSON 中 `input_tokens` 是已上报的总输入量，`cached_tokens` 和 `cache_input_tokens` 分别是命中率的分子、分母。未缓存量按两者的差值计算。

## 启用工具

在要处理的项目目录创建会话。`--mode` 只适用于新会话，优先于 `settings.json` 顶层的 `mode`。已配置模型时，省略这两项会使用 `read`。要修改新会话的默认模式，在 `~/.xh/settings.json` 顶层设置 `"mode": "edit"` 或其他模式。没有模型时仍可查看历史。

| 模式 | 允许的操作 |
| --- | --- |
| `read` | 用 `read` 查看文件、目录和图片，`stat` 查元数据，`grep` 搜内容，`glob` 找文件。支持项目指令、技能和只读委派 |
| `edit` | 增加 `edit` 局部修改、`write` 新建或整体覆盖，均可批量操作 |
| `full` | 增加 `shell`，并启用用户另行配置的外部 MCP 工具 |

```sh
xh ask --mode read '找出配置解析入口，列出文件和行号'
xh new --mode edit --title '更新文档'
xh new --mode full --title '修改并测试'
```

在主对话中输入 `/mode` 并按 Enter，用 ↑ ↓ 选择模式，按 Enter 确认。也可以直接输入 `/mode edit`。切换只影响当前会话，所有接入该会话的终端都会同步更新。下一条消息使用新模式，恢复会话时保留上次选择。任务正在运行、排队或压缩时，需要等会话空闲后再切换。子代理的工具范围受当前会话模式、角色和创建时的权限上限共同约束。

用 `/status` 查看当前模式和项目目录。修改配置文件不会改变已有会话的权限。`/new` 沿用所在会话的模式。在 shell 里直接启动 `xh` 会重新读取默认配置。旧的 `--tools`、`/tools` 和 `settings.json` 顶层的 `tools` 仍可使用。新旧配置项只写一个。旧的 `write` 权限按 `edit` 读取。需要完全关闭工具时，可在启动时指定 `--mode off`。如果会话绑定的目录被移走或替换，请在正确的位置新建会话。

**文件工具和 Shell 以当前账号的权限运行，没有内置沙箱。** 主代理和子代理可以自动调用各自可用的工具，工具结果会传给模型。即使在 `read` 模式，模型也能读取项目外的文件，包括 `.env`、`.ssh`、`.git` 和 xh 配置目录中的内容。`edit` 和 `full` 模式还允许修改这些文件。`full` 中的 Shell 可以访问网络。MCP 服务器使用各自的权限。

- 文件工具支持绝对路径、相对于会话目录的路径、`..`、`~/` 和本地 `file://` URL。开头的 `@` 表示文件引用，访问名称以 `@` 开头的文件可写成 `./@文件名`。直接读取、查看元数据和写入时跟随符号链接。读取文本和写入新内容的上限均为 1 MiB。读取图片的限制见[添加图片](#添加图片)。
- `read` 可用 `files` 一次读取最多 32 段文本，每项填写 `path` 和可选的行范围或 `for_edit`。结果按路径分组，合计最多 24 KiB。某项失败会单独提示。读取图片和目录时使用单个 `path`。
- `read` 使用 `path` 指定文件或目录，`.` 表示会话根目录。目录只列出下一层，最多扫描 4,000 项。文本和目录支持从 1 开始的 `start_line` 和 `end_line`，每页最多 200 行。读取很长的单行时，按截断提示用 `start_line` 和 `start_column` 续读。列号从 1 开始，按 Unicode 字符计数。空文件、超过文件末尾和 CRLF 换行都有单独提示，混合换行文件会列出本页哪些行以 CRLF 结束。图片支持 PNG、JPEG、GIF 和 WebP，模型需要具备图像输入能力。图片内容会发送给服务商，不保存在工具历史中。
- `stat` 用 `path` 查看普通文件或目录的类型、字节数、八进制权限和修改时间。1 MiB 以内的 UTF-8 文本还会报告行数、换行格式和文件末尾是否换行。大文件只采样，看到 `truncated` 时请勿把缺失行数当成零。
- `grep` 和 `glob` 返回的路径可以直接用于文件工具。字面文件名 `@note` 会显示为 `./@note`，目录名 `~` 下的文件会显示为 `./~/file`，文件 URL 中的特殊字符会按路径段编码。
- `glob` 按 `pattern` 查找文件。`grep` 在文本文件中按 `pattern` 搜索，默认匹配字面量。可用 `include` 限定文件、`case_insensitive` 忽略大小写、`regex` 启用正则。`context_lines` 控制命中行前后各显示多少行，默认为 0。若模型请求超过 5 行，工具会按 5 行返回并在匹配结果中注明上限。二者都可用 `path` 指定搜索起点，默认从会话目录开始。没有 `/` 的文件模式按文件名递归匹配，含 `/` 的模式匹配相对搜索起点的路径。
- `grep` 用 `路径:行号:内容` 标出命中行，用 `路径-行号-内容` 标出上下文。命中长行时优先保留匹配附近约 4 KiB 的片段。搜索从 `path` 开始逐层读取 `.gitignore`，支持嵌套规则和 `!`，默认跳过 `target`、`node_modules`、`build` 等构建和缓存目录。`include_ignored: true` 可纳入这些路径，`exclude` 可以再排除符合 glob 的文件和目录。隐藏文件和硬链接参与搜索。递归遍历时跳过符号链接，显式传入符号链接作为 `path` 时搜索其目标。
- `grep` 的 `mode` 可选 `matches`（默认，按命中行）、`files_with_matches`（只列路径）、`count`（逐文件报告命中行数和扫描总计）。`glob` 支持 `matches` 和 `count`。`limit` 为 1 到 200，`offset` 从 0 开始。每页最多显示 200 行、约 24 KiB，上下文不计入匹配数。
- 每次最多扫描 20,000 个新目录项，`grep` 最多检查 2,000 个文件、32 MiB 内容。若结果带 `next_offset`，把值填入 `offset` 继续。若同时带 `next_cursor`，还要把它复制到 `cursor`，后续翻页保持游标直到收到新值。`glob` 计数只需游标。`partial` 表示扫描尚未完成。续查期间请保持路径、搜索条件及文件树不变。超大目录逐段排序，文件变化后请重新搜索。
- `edit` 精确替换已有 UTF-8 文件中的文本。`old_string` 不能是空串，默认必须唯一，可以补充上下文消除歧义。`new_string` 为空时删除匹配的内容。`replace_all: true` 替换所有不重叠的匹配。可用 `edits` 数组一次提交同一文件的 1 到 100 项修改，所有匹配基于原文，任一项不匹配或范围冲突时整批取消。文件统一使用 CRLF 换行时，`edit` 会自动适配按 LF 输入的文本。混合换行的文件按原样匹配。
- 调用 `read` 时传 `for_edit: true` 可取得 `edit_range`。可指定 `start_line`、`end_line` 选择几行。省略结束行时只包含该页完整显示的行。不能与 `start_column` 同用。把返回的 `edit_range` 原样传给同一路径的 `edit`，匹配范围就限定在这些行。文件内容在读取后发生变化时，需重新读取。匹配文本不含行号。
- `edit` 也可单独传 `files` 数组。每项含 `path`、`edits` 和可选 `edit_range`，一次最多修改 32 个已有文件，合计最多 100 项替换。先锁定并校验所有文件，再逐个写入。同一批次中指向同一文件的多个路径会导致校验失败。写入失败时会尝试回滚已完成的修改。其他进程能看到中间状态，进程崩溃或断电可能留下部分修改。
- `write` 用 `path` 和完整 `content` 创建文件或有意整体覆盖，自动创建缺少的父目录。修改已有大文件请用 `edit`，文件和编辑结果上限为 1 MiB。`edit` 和 `write` 对已有普通文件加锁并原地写入，其他硬链接也会看到修改。写入期间其他进程可能读到部分内容。覆盖可读的普通文件失败时，工具会尝试恢复已改动的字节。只写文件无法备份，外部并发修改也可能阻止恢复，工具会报告未能回滚的情况。新建文件的权限由系统和进程的默认设置决定。Unix 下以非阻塞方式打开文件，写入没有读取端的命名管道会立即失败。
- 批量 `write` 只传 `files` 数组，每项包含 `path` 和完整的 `content`，最多 32 个文件。可以在同一批中创建和覆盖文件。写入前校验所有目标，拒绝重复路径和指向同一文件的多个链接。批量覆盖已有文件时需要读写权限，以便备份。失败或取消时会尝试恢复已覆盖的内容并清理本次新建的文件，可能留下新建的父目录。批量写入不保证跨文件原子性。
- 一次模型回复中，`write` 的单次 JSON 参数上限为 2 MiB，其余工具为 64 KiB。整批参数合计上限为 4 MiB，原生协议回放上限为 10 MiB。JSON 转义也占空间。超过参数或回放上限时整批调用都不会执行，请分轮处理。多个独立调用通过准入后仍分别执行，相关修改需要统一校验时请使用一次 `edit` 或 `write` 的 `files` 数组。
- `shell` 在会话目录启动独立进程。默认超时 120 秒，上限 600 秒，包含启动环境的准备时间。标准输出和标准错误各保留最多 16 KiB，过长时保留首尾。设置 `brief=true` 后，成功时每个流仅保留约 2 KiB 首尾内容，失败时仍按常规上限返回。取消或超时会终止该进程组，主动脱离进程组的程序可能继续运行。取消不会撤销已经发生的修改。
- 两个终端会同步显示工具名和状态。`xh history ID --json` 可查看 `turns[].tools`。模型的工具参数、原始结果和推理字段不会作为工具记录保存。模型最终回复里引用的内容仍会随回复保存。
- 执行不会因固定的轮数或工具调用次数而结束。模型请求受服务商的上下文窗口和传输限制约束。工具进度保留最近 256 条记录，并保留仍在执行的步骤。重复的成功结果可以引用前文，较早的长输出在上下文压力较大时集中整理。

主代理和子代理会收到与实际权限匹配的工具指引，优先使用专用工具处理文件，把 `shell` 留给编译、测试、Git 和系统操作。这些提示不能阻止 Shell 写文件。若要限制子代理只能做局部修改，可在 `edit` 模式下指定 `tools: [read, grep, glob, edit]` 和 `mcp_servers: []`。新权限对新建的子代理生效，已保存的权限上限不会自动扩大。

例如，下面是一次查找和一次批量修改的工具参数。`grep` 返回带行号的结果，`edit` 使用文件中的原始文本。

```json
{"pattern":"let timeout", "path":"src", "include":"*.rs", "context_lines":2}
```

```json
{
  "path": "src/main.rs",
  "edits": [
    {"old_string": "let timeout = 30;", "new_string": "let timeout = 60;"},
    {"old_string": "let retries = 3;", "new_string": "let retries = 5;"}
  ]
}
```

### Shell 环境

`full` 会话使用创建它的客户端环境。从其他模式首次切换到 `full` 时，使用执行切换的客户端环境。主代理和拥有 `shell` 权限的子代理都在会话目录执行命令，保留客户端的 `HOME` 和 `ZDOTDIR`。其他终端接入或提交消息不会替换这套环境。在主对话显式执行 `/reload` 可以换用当前客户端的环境。服务重启后，原会话第一次提交消息时重新绑定环境。服务意外退出后自动恢复的排队任务若尚未绑定环境，调用 Shell 会得到明确的错误。

模型用 Shell 做简单的目录列表、文件读取或搜索时，xh 会在成功结果后给出相应专用工具的参数示例。`rustfmt --check`、`cargo fmt -- --check` 或 Prettier 检查报告格式差异时，xh 会提示模型在授权范围内使用格式化器并复测。这些提示不会替换命令、自动改写文件或跳过审批。

**Shell 完整继承客户端导出的变量，包括密钥和令牌。** 客户端通过当前用户的本地通信通道传递环境，xh 将其保存在服务内存中。服务内部的模型连接信息不额外注入 Shell。命令打印的内容会返回给模型，也可能被其他终端看到。请避免在共享会话中打印敏感值。stdio MCP 仍使用精简环境和服务器配置中的 `env`。

主代理和子代理的 Shell 都直接以当前账号运行。旧版 `settings.json` 中的 `shell_sandbox` 已停用，即使设置为 `true` 也不会隔离命令。`profile: clean` 仅跳过 Shell 启动配置。

Windows 默认优先使用 PowerShell 7（`pwsh.exe`），找不到时使用系统的 Windows PowerShell。`shell_path` 可以指定 `pwsh.exe`、`powershell.exe` 或 `cmd.exe` 的绝对路径。每条命令启动独立进程。

Linux 默认优先使用系统账户登记的登录 Shell。如果不可用，依次尝试客户端的 `SHELL` 和系统路径中的可用 Shell。也可以在 `settings.json` 顶层设置 `"shell_path": "/bin/zsh"`，输入 `/reload` 后对当前会话和新绑定的 Shell 生效。支持绝对路径指向的 `zsh`、`bash` 和 `sh`。

- 默认 `profile` 为 `user`。首次运行时，Zsh 以交互式登录模式读取 `.zshenv`、`.zprofile`、`.zshrc` 和 `.zlogin`，支持绝对路径的 `ZDOTDIR`。Bash 以非交互式登录模式读取登录配置，需要 `.bashrc` 时可在 `.bash_profile` 中加载它。`sh` 直接以 `-c` 执行。
- Bash 和 Zsh 缓存导出变量、别名、函数和部分 Shell 选项。常用启动文件或绝对路径的 `BASH_ENV` 文件发生变化时，下次调用会重新加载。环境和工作目录相同的会话可以复用快照。每条命令独立执行，`cd` 和 `export` 只影响本次命令。采集启动配置最多等待 10 秒，最多读取 8 MiB，失败时会报告错误并跳过本次命令。
- 模型调用 `shell` 时可以传 `{"command":"cargo --version","reload":true}` 强制重新读取启动配置。例如，修改了 `.zshrc` 间接加载的脚本后可以这样刷新。`{"command":"cargo --version","profile":"clean"}` 跳过用户启动文件，保留客户端导出的变量。`clean` 不能和 `reload: true` 同用。

## 项目指令、技能和子代理

启用工具时，xh 读取用户配置目录和会话根目录下的 `AGENTS.md`。只加载这两个位置。技能和代理使用 Markdown 文件，目录名或文件名就是调用名，文件头可以用 `description` 描述用途。

| 类型 | 项目路径 | 用户路径 |
| --- | --- | --- |
| 技能 | `.xh/skills/NAME/SKILL.md` 或 `.agents/skills/NAME/SKILL.md` | `$XH_HOME/skills/NAME/SKILL.md` |
| 子代理 | `.xh/agents/NAME.md` | `$XH_HOME/agents/NAME.md` |

同名项目定义优先。`xh skills` 和 `xh agents` 列出当前目录下可见的定义，不调用模型。模型先收到技能名称和说明，再按需调用独立的 `skill` 工具，用 `{"name":"review"}` 加载正文。也可以在会话中直接输入 `/skill NAME 任务`。例如，创建 `.xh/skills/review/SKILL.md` 后，输入 `/skill review 检查最近的改动`。

```md
---
name: review
description: 检查修改是否有遗漏的调用方或测试。
---
先列出修改涉及的公开接口。检查各个调用方，并给出文件路径和行号。
```

### 配置子代理

内置提示词建议直接处理简单查询和小任务，按需拆分复杂任务，并遵循用户和项目明确指定的委派规则。需要控制特定模型的用量时，可以为子代理单独配置模型。未指定时仍按下述优先级选择，最终回退到主代理当前的模型。

在全局 `settings.json` 中将 `subagent` 与 `provider` 并列，或在项目目录 `.xh/settings.json` 中配置 `subagent` 覆盖项（项目优先级高于全局）。以下配置使用上面的 `local` 连接，让 `demo/planner` 负责派工和验收，`demo/worker` 执行分配的任务。保存后输入 `/reload`，更换主模型时使用 `/model`。

```json
{
  "provider": "local",
  "model": "demo/planner",
  "subagent": {
    "provider": "local",
    "model": "demo/worker",
    "effort": "high",
    "report": "final",
    "approval": "parent",
    "quiet_seconds": 120
  }
}
```

子代理模型解析严格按 **创建调用参数 > 角色文件头 > 项目 `.xh/settings.json` > 全局 `settings.json` > 继承当前主代理的 provider/model/effort** 顺序执行，**不做静默回退**。若在任意层级指定了 `provider`、`model`、`effort` 中的任意一项，必须同时写全 `provider`、`model` 和 `effort`（仅当目标模型本身没有思考等级时可省略 `effort`）；参数缺失、provider 不存在、模型不可用或思考等级不支持都会直接报错。项目 `.xh/settings.json` 允许只写需要覆盖的非模型字段（如 `report`、`approval`、`quiet_seconds`），其中 `approval` 仍与全局配置取更严格项。委派需要启用工具，每次子代理请求都会产生额外用量。

直接输入 `/agent reader 读取 README.md 并总结测试步骤` 可以与子代理对话，通常会直接显示它的回复。后台意外退出后，如果第一条消息是 `/agent NAME`，会先按原顺序执行当前分支中该代理尚未开始的任务。已开始并中断的操作不会自动重跑。首次使用时优先选同名的 `reader.md`，没有该角色时使用内置 `default`。主模型通过独立的 `subagent` 工具异步委派，首次创建时可以附带长期指令和角色。例如下面的调用使用后文的 `inspector` 角色。

```json
{
  "action": "message",
  "name": "reader",
  "profile": "inspector",
  "instructions": "每次给出文件路径和行号。",
  "message": "查找配置入口。",
  "message_id": "inspect-config-1"
}
```

`name` 标识子代理。异步创建时省略 `profile` 会使用 `default`。`provider`、`model`、`effort` 按创建参数、角色文件头、项目 `.xh/settings.json`、全局 `settings.json`、当前主代理依次解析（指定模型覆盖时需提供完整参数且不回退）；`report` 按创建参数、角色文件头、项目配置、全局配置依次生效。`instructions` 追加到角色指令中。创建后沿用生效的设置和独立历史，后续只传 `action`、`name`、`message` 和可选的 `message_id`。同一代理用相同 ID 重发相同任务不会再次执行，换任务需换 ID。`/compact` 不改写子代理历史。技能加载和代理通信分别使用独立的 `skill` 和 `subagent` 工具。

主代理委派时，可附上当前子任务明确提及的文件定位信息。命名子代理成功完成后会保存最近最多 16 条工作记录，包括相对路径、请求的阅读范围、修改类型和能识别的单条校验命令的成败。同名代理返修或服务重启后可以复用这些线索。每次提供给模型的摘要按当前工具权限筛选，最多 2 KiB。工作记录不保存文件正文、完整命令、工具返回值或模型思考。路径和校验结果描述的是当时的状态，继续修改之前仍需核对当前文件。关闭子代理后重建同名代理不会获得旧记录。

主代理的系统指令要求它明确分工、审查实际改动、独立测试并在必要时退回修正。这个流程依赖模型执行，用户可以在代理列表和工具详情中核对结果。

如果任务范围清楚、无需追问或等待主代理审批，主模型可以用 `{"name":"reader","task":"查找配置入口。"}` 同步委派。子代理的结果直接随此次工具调用返回，省去单独请求 `wait` 的步骤。需要并行处理其他工作时，用上面的 `action: message` 异步委派。

异步委派后主模型可以继续自己的工作。报告会在后续模型请求中送达。如果主模型已经回答，等待中的报告到达后，它会在同一任务内继续处理。`wait` 可以等待指定代理，`status` 可按 `name` 查询当前阶段、工具计数、最近一次工具、上下文用量和最近活动时间。状态中不含思考原文、工具参数和原始结果。

#### 限制子代理的工具

默认情况下，子代理继承主会话当前模式下可用的工具和 MCP 服务器。`full` 允许子代理修改文件、执行 Shell 命令并调用 MCP，Shell 隔离设置与主代理一致。`profile` 可以进一步限制权限。在 `.xh/agents/inspector.md` 或 `$XH_HOME/agents/inspector.md` 中写入下面的内容，即可用 `/agent inspector 检查入口` 启动只读代理。

```md
---
description: 只读检查项目入口和调用关系
tools: [read]
mcp_servers: []
---
列出入口、调用方和证据所在的文件。
```

`tools` 和 `mcp_servers` 分开限制，使用单行列表。省略一项会继承该项，`[]` 表示全部禁用。`tools` 可列出 `read`、`stat`、`grep`、`glob`、`edit`、`write`、`shell`、`skill`、`subagent`。每项独立授权。需要读取文件并加载技能的角色可写 `tools: [read, skill]`。`mcp_servers` 填写服务器名称。`*` 表示全部，排除项优先，例如 `tools: [*, !shell]`。仅限制文件工具时，Shell 和 MCP 仍可能修改文件。

创建时保存角色来源、工具和 MCP 服务器的权限上限。每次任务还受当前会话模式和角色限制。收紧权限会生效，放宽配置不能突破创建时的上限。角色丢失、无效或同名角色来源变化时会报错。需要更换配置时使用新名字，或用 `/close NAME` 归档旧代理后重新创建。

#### 审批与汇报

`approval` 可在全局或角色中指定。`auto` 沿用默认的自动执行，`parent` 由主代理逐次批准，`user` 只允许用户决定。按创建时和当前配置中最严格的要求处理。审批覆盖子代理的 `edit`、`write`、`shell` 和 MCP 工具调用。它不会扩大工具权限，也不限制主代理自身。直接 `/agent` 和同步任务没有可等待的主代理，开启审批时由用户决定。开启审批后，省略名称的同步任务会获得独立的 `sync-…` 名称，方便在代理列表查看、批准或拒绝该次操作。

在 Ctrl+X 代理列表中进入待审批代理，展开工具调用核对参数。输入 `/approve ` 或 `/deny ` 后，选中待处理的代理，按 Tab 补全名称和请求 ID，再按 Enter 确认。也可以直接输入 `/approve NAME ID` 或 `/deny NAME ID`。主代理在允许时可用 `approve` 或 `deny` 并传入 `name` 和 `approval_id`。请求 ID 仅对该次调用有效，过期、停止、关闭或服务重启后失效。等待超过 120 秒会拒绝执行。主代理审批时会收到待审操作的参数，避免在命令中写入敏感值。

`report` 默认为 `final`，主代理委派的任务结束后汇报。`every_turn` 还会把直接对话的结果在下一轮主代理请求时送达。`never` 省略异步成功报告，失败或中断仍会通知。`quiet_seconds` 默认 120，设为 0 关闭静默提醒。主代理等待时，子代理的 Shell 长时间没有输出会提醒一次，命令继续运行。

拥有 `subagent` 的子代理可向 `parent` 发送 `progress`、`finding`、`blocked` 或 `question`。普通进度可以通过 `status` 查询，不会单独触发主模型请求。重要发现、阻塞和提问会唤醒等待中的主代理。主代理用 `reply` 回答指定代理的提问，用 `steer` 修正当前异步任务，用 `message` 给同名代理安排下一项任务。直接使用 `/agent` 时没有可等待的父模型回复，子代理应把问题写进最终报告。

`stop` 取消该代理的当前工作和排队消息，保留已完成的问答。`close` 同时释放名称并将已保存的历史归档为只读。归档可在 TUI 的 Ctrl+X 面板和 Web 的代理列表中查阅，不占用打开名额。复用原名时，新代理从空白上下文开始。主代理可以用 `{"action":"close","agents":["reader","tester"]}` 批量关闭，名称重复或有代理未打开时整批不执行。主对话中已显示的回复仍保留。

不同名称可以并行，同名消息按顺序处理。每个会话最多保留 256 个打开的代理，每个代理最多有 64 条消息等待处理。没有单轮累计委派次数限制。子代理不能递归委派。

具名代理的任务、设置、已完成问答和待送达的报告保存在会话的 SQLite 数据库中。服务中断后，在原分支下一轮可委派的主模型请求中，xh 会续接尚未开始的任务并补发待交付报告。已经开始的任务标记为中断，主代理需要先检查可能发生的修改。主代理完成该轮后才确认报告已送达，期间再次中断可能收到带相同 `report_id` 的报告。已取消的工作不会自动重跑。

## MCP

将 `mcp_servers` 放在用户 `settings.json` 顶层，与 `provider` 并列。可以使用 stdio 或 Streamable HTTP。以下是配置格式示例，使用时请替换为已安装的程序或可访问的地址。

```json
{
  "provider": "local",
  "model": "demo/planner",
  "mode": "read",
  "mcp_servers": {
    "local": {"command": "/absolute/path/to/server", "args": ["--stdio"]},
    "docs": {"url": "http://127.0.0.1:8080/mcp"}
  }
}
```

`xh mcp list` 只列出服务器名称。`xh mcp tools` 会启动程序或连接服务器并列出工具。两条命令都支持 `--json`。只有 `full` 会话会把工具提供给模型。每轮独立建立连接，工具名形如 `mcp__local__lookup`。stdio 可通过 `env` 显式设置环境变量。HTTP 远程地址需要 HTTPS。当前支持工具发现和调用，不支持 OAuth、资源或提示模板。

## 从脚本使用会话

[接入模型](#接入模型)后，在项目根目录的同一个 shell 中运行以下命令。`new --detach`、`new --json` 和非交互式 `new` 会预留可跨服务重启使用的 ID 及其配置。发送第一条消息前，这些 ID 不在历史列表中。`ask` 默认等到任务结束。加上 `--detach` 可以在任务入队后立即返回。

```sh
xh_bin=./target/release/xh
session=$("$xh_bin" new --detach --title script-demo)
"$xh_bin" ask --session "$session" --request-id first 'hello'
"$xh_bin" history "$session" --json
"$xh_bin" sessions
```

在同一会话内重试时，沿用相同的 `--request-id` 和原文。服务会返回已有任务，同一 ID 对应不同原文时会拒绝请求。不同终端分别发送的相同文本默认是两个独立任务。

- `"$xh_bin" attach "$session"` 直接进入指定会话。加 `--json` 后，命令只订阅事件，每行输出一条 JSON 消息。按 Ctrl+C 可停止这个订阅。
- `"$xh_bin" attach "$session" --json --after 3` 从序号 3 之后补发事件。服务保留每个会话最近 512 条事件，撤回消息会清理旧的事件回放记录。如果序号超出可用范围，或期间发生了分支切换，客户端会收到新快照。`ready` 表示已经追上订阅时的进度。
- `"$xh_bin" cancel "$session" --turn first` 按 ID 取消运行中或排队的任务。再次取消已经结束的任务会返回原来的结果。
- `"$xh_bin" history "$session" --before first --json` 读取指定任务之前的记录。默认返回当前分支，每页最多 64 条，页内从早到晚排序。用上一页的第一条任务 ID 继续向前查询。

每个会话同时运行一个任务，最多排队 32 个。单条输入最多 256 KiB。终端可以滚动查看最近 64 个任务的完整问答。更早的记录可通过 `history` 分页查看。

## Web 和远程访问

`xh` 的二进制内置 Vue 3、Vue Router、Splitpanes 和 vue-sonner 构建的 Web 应用。启动后台时自动提供页面，不弹出浏览器。Web 与本机 RPC 分别监听系统分配的 `127.0.0.1` 端口，复用同一套任务、工具和事件。普通用户无需安装 Node.js。

```sh
xh web status          # 查看 Web 地址
xh web pair            # 启动服务并生成一次性链接，2 分钟有效
xh web pair --view     # 只读设备
xh web devices
xh web revoke DEVICE_ID
xh web stop            # 仅停止 Web，已有任务和本机终端继续工作
xh web start
```

用浏览器打开配对链接并填写设备名。设备凭证有效 30 天。配对码和链接能授权访问，请勿公开。只读设备可以查看该后台的所有会话、项目路径、图片和工具详情。控制设备还能发送任务、创建会话、调整工具模式、审批和取消。授予控制权限意味着允许以后台账号读写文件和执行命令。只有本机 CLI 可以配对新设备、管理其他设备及启停后台。

网页支持历史分页、实时输出、消息排队、图片上传、工具展开、子代理观察、审批、分支跳转、上下文状态和变更预览。分支跳转和模型选择会影响所有设备。浏览器断线后按序号恢复，无法回放时获取新快照。未发出第一条消息的会话不会显示在历史列表中。CLI 和 Web 的滚动、面板、展开状态相互独立。

### 手机和长期访问

启动前设置环境变量，已有服务需要在任务结束、保存草稿后重启才能读取新配置。固定端口或使用 `xh web start`、`xh web pair` 后，服务持续运行，直到停止 Web 或停止后台。`XH_WEB_DISABLE=1` 可关闭自动开启页面服务。

```sh
XH_WEB_PORT=8787 XH_WEB_ORIGIN=https://xh.example.com xh web start
```

把示例域名改为自己的 HTTPS 源（不含路径和末尾斜杠），通过私有网络或受信任的 HTTPS 反向代理指向 `127.0.0.1:8787`。代理需要支持 WebSocket 并保留原始 `Host` 和 `Origin`。不要转发 `server.json` 中的 RPC 端口。也可仅设 `XH_WEB_PORT=8787`，通过 `ssh -L 8787:127.0.0.1:8787 user@host` 访问 `http://127.0.0.1:8787`。请为各个实例使用不同的专用域名，浏览器 Cookie 不区分同一域名的不同端口。

网页可添加到手机主屏幕。铃铛可申请系统通知。Web Push 仅发送通用任务结束提醒，需要浏览器、系统和推送服务支持。在线页面还会提示子代理审批。离线历史由侧栏的硬盘按钮开启，在本机 IndexedDB 保留最多 10 个最近会话快照，每份不超过 1 MiB，排除工具详情和图片。启用后离线也能查看文字，远程撤销无法清除此时断网设备的本地副本。仅在可信设备开启。

输入框的云按钮可开启文字草稿同步。服务器按会话和设备保存最多 32 KiB 文字，30 天后在下次访问时清理。其他设备可手动追加草稿。终端通过 `/draft save TEXT`、`/draft list` 和 `/draft load INDEX` 交接，多个终端共用 Terminal 草稿。草稿不会自动提交给模型。除上述本机界面预览外，Web 按需查询的图片和工具详情归档默认关闭，启动时设 `XH_WEB_ARCHIVE=1` 可保存之后产生的记录，按需读取，保留最长 7 天，归档内容预算 40 MiB。归档不含思考详情。注意草稿和归档均为本机明文数据。

### 多主机和会话迁移

```sh
xh remote --url https://xh.example.com pair --name desktop  # 从标准输入读取一次性配对码
xh remote hosts
xh remote overview
xh remote --host desktop list
xh remote --host desktop watch SESSION_ID
xh remote --host desktop send SESSION_ID '请继续检查'
xh remote --host desktop cancel SESSION_ID
xh remote --host desktop transfer SESSION_ID --to laptop --directory /home/me/project
xh remote forget desktop
```

`overview` 并行查询已配对主机的活动会话。启动时设置 `XH_WEB_HOSTS=1` 后，Web 控制设备也能查看后台账号已配对的主机地址和活动任务摘要，点击可跳转到对应主机，仍需在该站点配对。`forget` 删除本机凭证，若要撤销设备请在对应服务端执行 `web revoke`。

Web 界面默认跟随系统配色与浏览器语言，配对页和工作区侧栏可切换明暗主题及简体中文、英文，选择保存在当前浏览器。新建会话时，控制设备可以手动输入绝对路径、选择已有项目或点击文件夹图标浏览执行主机的目录。标题自动生成。访问模式有只读（Read）、编辑（Edit）和完全访问（Full），每次打开默认选择 Full，包含 Shell 执行权限。工作目录不限制工具访问范围。

Web 标题栏可下载当前分支的已完成文本问答。`transfer` 在目标主机以只读工具模式创建新会话，保留源会话。请先结束任务。迁移上限 2 MiB、4096 轮，每条回复至多 64 KiB。不包含图片、工具记录、中途追加消息、其他分支、运行进程、凭证或项目文件。导入不会执行任何工具，后续发送消息会使用导入的历史。

## 服务和数据

默认目录是 `~/.xh`。要隔离测试环境，请在两个终端设置相同的绝对路径，例如 `export XH_HOME="$HOME/.xh-demo"`。Linux 目录必须属于当前用户，权限设为 `0700`。Windows 默认使用 `%USERPROFILE%\.xh`，可用 `$env:XH_HOME = "$env:USERPROFILE\.xh-demo"` 指定当前用户的私有目录。请使用本地文件系统。输入和输出以明文保存在 `sessions.sqlite3`，不要输入密钥。

Linux 和 Windows 客户端统一通过本机 TCP 连接后台。第一个需要服务的客户端自动启动后台，后台独占 `server.lock`，监听 `127.0.0.1:0`，由操作系统分配空闲端口。监听就绪后，后台将端口、进程号和本次启动的随机密钥原子写入 `$XH_HOME/server.json`。后续客户端及断线重连时重新读取该文件，双向验证身份后才发送请求。同一目录的多个终端共享一份会话状态。服务正常退出时移除记录，异常退出后由下一次启动的服务替换失效记录。

请将 `server.json` 保存在当前用户的私有目录内，不要复制、同步或公开其中的密钥。这个端口仅用于本机通信，握手后的数据未加密，不要对外转发。Linux 上升级时，已有的旧版 `xh.sock` 服务可继续使用至停止。Windows 请先用旧版停止命名管道服务再切换。

每个会话按顺序处理命令，任务和回复事件先在 SQLite 事务中保存，再广播变化。未主动同步的草稿、滚动位置和终端尺寸保存在各自客户端。服务意外退出后，下一次启动会保留已写入的输出，把原本运行中的任务标为 `interrupted`，仅继续执行尚未开始的队列。

- `./target/release/xh server status` 查看状态，不会启动服务。
- `./target/release/xh server stop` 在没有未完成任务时停止服务并断开所有订阅。先处理各终端的草稿。
- `./target/release/xh server start --foreground` 在前台运行并显示启动错误。自动启动的服务在没有订阅、任务或请求约 60 秒后退出，前台模式会持续运行。

## 开发流程

仓库根目录保留在 `main`，日常开发在 `.worktree/dev` 的 `dev` 分支进行。其他开发分支从 `dev` 分出，放在仓库根目录下的 `.worktree/<分支名>`。

在仓库根目录用 `git worktree list` 查看已有工作树。若 `dev` 尚未检出，用 `git worktree add .worktree/dev dev` 创建工作树。之后可从仓库根目录运行以下命令启动 fx。

```sh
cd .worktree/dev
fx --profile xh-lead
```

主代理 `xh-lead`（`group/gpt-6.3-astra`）把实现和测试分配给 `xh-worker`（`group/deepseek-flash`），再亲自审查改动、运行检查。分工和验收要求见 [AGENTS.md](AGENTS.md)。这些角色只用于开发本项目，xh 的模型配置见[接入模型](#接入模型)。

## 发布版本

仅在发布时将 `dev` 合入 `main` 并推送版本标签。先在 `dev` 更新工作区 `Cargo.toml` 和 `Cargo.lock` 中的 xh 版本，完成[验证](#验证)后合入并推送 `main`。可以在 GitHub Actions 的 [Release 工作流](.github/workflows/release.yml) 里选择 `main` 手动试跑。也可以运行 `gh api --method POST repos/fwait550/xh/dispatches -f event_type=check-main` 检查 `main`。试跑只上传临时构建产物，普通分支推送不会触发发布。

确认本地 `main` 和已推送的版本提交一致后，在该提交上创建并推送版本标签。例如发布 `0.0.5` 时运行以下命令。

```sh
git tag -a v0.0.5 main -m 'xh v0.0.5'
git push origin refs/tags/v0.0.5
```

工作流检查标签是否匹配 `v` 加工作区版本，并确认提交在远端 `main` 的历史中。Linux x86_64、Linux ARM64 和 Windows x64 分别构建并解压验证。Linux x86_64 运行格式、Clippy、Rust 测试和终端集成测试，Windows 运行 CLI、并发服务、PowerShell 和本地模拟网关测试。全部通过后，工作流会再次核对标签和 `main`，再把三个压缩包和 `SHA256SUMS` 发布到同一个 GitHub Release。带预发布后缀的标签会生成预发布版。

如果版本标签已推送但没有触发构建，先检查 Actions 和 Releases，确认没有运行中的任务或已发布的同名版本。可以通过 GitHub 的 `repository_dispatch` 事件补跑一次。工作流会从原标签指向的提交构建，并再次检查它属于 `main`。下面的命令需要对仓库有内容写入权限。

```sh
gh api --method POST repos/fwait550/xh/dispatches -f event_type=release-tag -f 'client_payload[tag]=v0.0.5'
```

## 验证

调优前先看 [Harness 评测与实验记录](eval/README.md)。文档列出指标口径、离线基准、可选的真实模型实验和当前结论。

在 Windows 上使用 MSVC 工具链和 Python 3，运行 `cargo build --release --locked`、`cargo test --locked --test cli --test concurrent`、`cargo test --locked --bin xh -- tools::shell::windows::tests` 和 `python -B tests/windows_smoke.py target/release/xh.exe`。

从源码构建需要 Rust、Node.js 22.12 或更高的受支持版本和 npm。Cargo 构建脚本根据 `web/package-lock.json` 安装前端依赖并把 Vite 输出嵌入二进制，首次构建需要访问 npm 仓库。浏览器集成测试使用 `agent-browser` 和 Chrome 或 Chromium，可设置 `AGENT_BROWSER_EXECUTABLE_PATH`。下面是 Linux 的验证命令，在项目根目录运行。双终端测试需要 Python 3.11 或更新版本，使用临时目录和独立伪终端，包含强制终止测试服务并重连的场景。

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo build --release --locked
python3 -B tests/terminal.py target/release/xh
python3 -B tests/provider.py target/release/xh
python3 -B tests/login.py target/release/xh
python3 -B tests/connections.py target/release/xh
python3 -B tests/service_ipc.py target/release/xh
npm --prefix web test
python3 -B tests/web_gateway.py target/release/xh
python3 -B tests/web_browser.py target/release/xh
python3 -B tests/web_remote.py target/release/xh
python3 -B tests/registry.py target/release/xh
python3 -B tests/reload.py target/release/xh
python3 -B tests/model_commands.py target/release/xh
python3 -B tests/protocols.py target/release/xh
python3 -B tests/tools.py target/release/xh
python3 -B tests/metrics.py target/release/xh
python3 -B tests/tool_correction.py target/release/xh
python3 -B tests/live_stats.py target/release/xh
python3 -B tests/efficiency.py target/release/xh
python3 -B tests/efficiency.py --benchmark target/release/xh
python3 -B tests/shell.py target/release/xh
python3 -B tests/agents.py target/release/xh
python3 -B tests/subagent_settings.py target/release/xh
python3 -B tests/agent_approval.py target/release/xh
python3 -B tests/agent_reports.py target/release/xh
python3 -B tests/agent_recovery.py target/release/xh
python3 -B tests/mcp.py target/release/xh
python3 -B tests/progress.py target/release/xh
python3 -B tests/delegation.py target/release/xh
python3 -B tests/controls.py target/release/xh
python3 -B tests/details.py target/release/xh
python3 -B tests/models.py target/release/xh
python3 -B tests/files.py target/release/xh
python3 -B tests/timeline.py target/release/xh
python3 -B tests/views.py target/release/xh
python3 -B tests/tree.py target/release/xh
python3 -B tests/session_list.py target/release/xh
python3 -B tests/resume.py target/release/xh
python3 -B tests/new.py target/release/xh
python3 -B tests/empty.py target/release/xh
python3 -B tests/working.py target/release/xh
python3 -B tests/thinking.py target/release/xh
python3 -B tests/presentation.py target/release/xh
python3 -B tests/jump.py target/release/xh
python3 -B tests/theme.py target/release/xh
python3 -B tests/layout.py target/release/xh
python3 -B tests/markdown.py target/release/xh
python3 -B tests/context.py target/release/xh
python3 -B tests/steering.py target/release/xh
python3 -B tests/recall.py target/release/xh
python3 -B tests/foreground.py target/release/xh
python3 -B tests/agent_status.py target/release/xh
python3 -B tests/mail.py target/release/xh
python3 -B tests/child_steer.py target/release/xh
python3 -B tests/grouped.py target/release/xh
python3 -B tests/images.py target/release/xh
python3 -B tests/ssh_image.py target/release/xh
python3 -B tests/visual_images.py target/release/xh
python3 -B tests/kitty_ssh.py target/release/xh
python3 -B tests/large_images.py target/release/xh
python3 -B tests/activity.py target/release/xh
python3 -B tests/timing.py target/release/xh
python3 -B tests/compact.py target/release/xh
python3 -B tests/rolling_compaction.py target/release/xh
python3 -B tests/unbounded.py target/release/xh
```

这些测试使用临时目录和本地模拟网关，覆盖排队撤回、执行中追加消息、压缩和恢复、大图粘贴与展开、模型流式响应、工具与思考的顺序和计时、编辑差异、图片读取、并行委派、代理视图、会话新建、切换和删除、运行指示器、会话树、Markdown 表格、思考和工具折叠、滚动跳转、终端配色、上下文统计、MCP、断流和跨终端取消。测试不会调用真实模型。

`tests/efficiency.py --benchmark` 用本地模拟网关执行固定的 17 次模型请求，包括 15 次文件读取和一次实际编辑。它按网关收到的请求体原始字节报告单次峰值和累计大小。对比不同版本时，使用同一份脚本，分别传入对应的 `xh` 二进制路径。这个基准能衡量重复工具结果带来的传输开销，无法预测实际模型会调用多少次工具。
