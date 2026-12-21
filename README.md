# xh (X Harness)

在同一台机器上，多个终端可以一起操作一个会话。任一终端都能提交和取消任务，其他终端会实时看到队列、输出和执行结果。所有终端断开后，后台继续处理已接收的任务。

xh 支持 OpenAI 兼容的 Chat Completions 接口。发送消息前请先[接入模型](#接入模型)。接入后可以按会话启用文件工具、Shell、MCP、技能和子代理。

## 安装

从 [GitHub Releases](https://github.com/fwait550/xh/releases) 下载对应平台的 `.tar.gz` 和 `SHA256SUMS`。在下载目录核对文件的 SHA-256 值，解压后运行包内的 `xh --version`。例如，在 Linux x86_64 上检查 `v0.0.1` 的下载包可以运行以下命令。

```sh
name=xh-v0.0.1-x86_64-unknown-linux-gnu
awk -v file="$name.tar.gz" '$2 == file' SHA256SUMS | sha256sum -c - &&
  tar -xzf "$name.tar.gz" &&
  "./$name/xh" --version
```

| 系统 | `uname -m` | 压缩包名称中的平台 |
| --- | --- | --- |
| Linux | `x86_64` | `x86_64-unknown-linux-gnu` |
| Linux | `aarch64` | `aarch64-unknown-linux-gnu` |
| macOS | `x86_64` | `x86_64-apple-darwin` |
| macOS | `arm64` | `aarch64-apple-darwin` |

Linux 包使用 glibc。macOS 可用 `shasum -a 256` 核对文件。将 `xh` 可执行文件放到 `PATH` 中的目录后，可以直接运行 `xh`。升级时，先保存各终端尚未发送的草稿，等任务结束后运行 `xh server stop`，再启动新版。

## 在两个终端试用

先[配置模型](#接入模型)，再在两个终端使用同一个 xh 配置目录。下面的例子从源码构建。在项目根目录使用 Rust 1.100 或更新的稳定版，编译内置 SQLite 还需要 C 编译器。使用下载包时，把命令中的 `./target/release/xh` 换成解压后的可执行文件路径。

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
| Enter | 空闲时开始任务。主代理工作时，把普通文字追加到当前任务。带图片的消息和直接调用技能或代理的命令单独排队 |
| Shift+Enter 或 Ctrl+J | 在光标处换行，不发送。终端无法区分 Shift+Enter 和 Enter 时使用 Ctrl+J |
| Alt+Enter | 按接收顺序提交为独立任务，等待前面的工作完成 |
| Alt+↑ | 撤回共享队列中最后一条尚未开始的消息，放回本终端的草稿 |
| `/queue` | 用 ↑ ↓ 选择待处理消息，Enter 撤回，Esc 返回 |
| Ctrl+Shift+C | 复制选中的文字 |
| Ctrl+Shift+V | 在光标处粘贴文字，保留换行，不会自动发送 |
| Ctrl+V 或 `/image PATH` | 从剪贴板或指定文件添加图片，光标处会插入编号占位符 |
| `/compact` | 用当前模型总结当前分支的早期对话。压缩时按 Esc 可取消 |
| Esc 或 `/cancel` | 单按 Esc 取消当前任务，保留未发送的草稿和图片。在子代理视图中只停止该代理。打开菜单或状态栏时，Esc 优先收起它们 |
| Ctrl+D 或 `/detach` | 退出当前终端，丢弃本地未发送的草稿 |
| Ctrl+C | 有选区时复制。输入框有内容时清空当前草稿和图片。空输入框中按一次显示退出提示，两秒内再按一次退出当前客户端，已提交的任务继续执行 |
| Ctrl+U | 清空本地草稿和图片 |
| `/status` | 在当前终端查看会话的连接数、工具模式、名称和 ID，按 Esc 或继续输入可收起 |
| `/` | 显示命令建议。继续输入可过滤，用 ↑ ↓ 选择，Tab 补全，Enter 使用，Esc 收起 |
| Ctrl+P | 按顺序切到下一个模型，末尾回到第一个。输入 `/model` 并按 Enter 才会打开模型列表 |
| Shift+Tab | 循环切换当前模型支持的思考等级。输入框上下两条线与底栏等级同步换色，底栏的颜色更柔和。可用 `/effort` 直接选择 |
| Ctrl+T 或 `/thinking` | 一次展开或收起当前视图的所有思考块 |
| 鼠标左键拖选 | 高亮选区，松开时自动复制。双击普通文本选词，三击选行 |
| 鼠标左键单击 `Thinking…` 或展开的思考内容 | 只切换这一段的显示状态 |
| `/new` | 在当前项目新建空白会话并进入主对话，只切换本终端 |
| `/resume` | 浏览当前目录的历史会话。按 Tab 切换到全部项目 |
| 单击工具标题、预览或展开的内容 | 只展开或收起这一次调用，包括图片预览 |
| 单击树形列表的标题 | 将整组收成一行摘要，再次单击恢复之前展开的项目 |
| `/mode` | 查看和切换当前会话的工具模式，可直接输入 `/mode read`、`/mode edit` 或 `/mode full` |
| Ctrl+O 或 `/tools details` | 同时展开或收起当前视图的所有工具详情，清除单独切换的状态 |
| Ctrl+X、空输入框按 ↓ 或 `/agents` | 打开代理列表，预览主代理和子代理的工作 |
| `/stop NAME`、`/close NAME` | 停止指定代理，或关闭并清除该代理的独立历史 |
| `/tree` 或空闲时在空输入框连按两次 Esc | 在主对话中打开会话树，选择消息或工具节点 |
| `/skills` | 浏览可用技能并补全名称 |
| 方向键 ↑ ↓、Page Up、Page Down 或滚轮 | 在当前终端滚动记录。菜单打开后方向键用于选择，空输入框按 ↓ 打开代理列表 |
| Ctrl+End 或单击 `↓ Jump to latest message` | 回到最新消息并继续跟随输出。保留输入草稿和光标位置 |

模型和思考等级属于会话，变更会同步到其他终端并在重启后保留。切换本身不调用模型。已提交的任务继续使用入队时的选择，新任务按新的选择计费。切换模型时会保留可用的同名等级，否则采用目标模型支持的最高等级。`NO_COLOR=1` 可关闭颜色。

回复、思考和工具按实际发生的顺序穿插显示。展开状态、草稿和滚动位置只属于当前终端。上翻时，输入框上方会出现居中的跳转提示，窄屏只显示短提示或向下箭头。按 End 仍会把光标移到草稿末尾。

### 在工作期间追加消息

在主对话发送普通文字时，正在等待子代理的主模型可以先回答你，子代理继续运行。正在生成的回复会保留已显示的文字，新的请求会带上追加内容。已经开始的文件操作和 MCP 调用会先完成。同一批尚未开始的调用会交给模型重新判断。如果 Shell 命令在收到消息一秒后还没结束，它会显示 `background`，结束后自动回传结果。按 Esc 取消当前任务时，一并停止这些命令。已单独排队的任务会按顺序继续执行，可以用 `/queue` 撤回。

在任一终端撤回尚未执行的消息后，其他终端会同步移除该项。撤回的内容放在原草稿前面。草稿容纳不下时，先发送或清空草稿再撤回。已开始的任务或已交给主代理的追加消息不能撤回。`xh ask` 仍提交独立任务。

### 添加图片

终端通常会直接处理 Ctrl+Shift+V，把剪贴板中的文字发送给 xh。终端把组合键传给 xh 时，xh 优先粘贴文字，主对话中没有文字可用时再读取图片。通过 SSH 传递组合键时需要终端支持并允许 OSC 5522 读取。xh 主动读取的文字最多 2 MiB，插入草稿仍受输入框的字节上限约束。

在主对话按 Ctrl+V 从剪贴板粘贴图片，或者输入 `/image PATH` 选择文件。相对路径从会话目录开始解析。也支持通过终端的括号粘贴功能粘贴完整的图片 data URL。粘贴普通文件路径只会插入文字。

图片显示在输入框上方，编号对应光标处的 `[Image #1]` 等占位符。用左右键跨过占位符，Backspace 或 Delete 移除该图并更新编号。Ctrl+C（无选区时）或 Ctrl+U 清空图文草稿。可以只发送图片。每条消息最多 8 张，支持 PNG、JPEG、GIF 和 WebP。图片预览用终端字符绘制，清晰度取决于窗口大小和颜色支持。

每张原图最多 64 MiB。剪贴板、`/image`、图片 data URL 和 `read` 使用相同的处理方式。图片单边不超过 8,000 像素且 Base64 编码后不超过 5 MiB 时，xh 保留原始字节。超出发送限制时，xh 对静态 PNG、JPEG 和 WebP 处理副本。尺寸允许时先按原分辨率重编码，仍过大时等比缩小。PNG 的同尺寸重编码保留像素和透明度。JPEG 重编码可能损失细节。原文件保持不变。

超出发送限制的 GIF 或动图需要先准备较小的副本。解码前还会检查原图单边尺寸、总像素和内存用量。单边超过 16,384 像素、超过 33,554,432 像素或需要超过 128 MiB 解码缓冲区的图片会被拒绝。服务商可能另有更小的限制。

如果发送时看到 `Older xh server`，当前服务仍在使用旧版。先把各终端未发送的草稿另存，退出客户端，再执行 `xh server stop` 并重新打开 `xh`。

本机 Wayland 使用 `wl-paste`，X11 使用 `xclip`，macOS 使用 `pngpaste`。经 SSH 粘贴需要本地终端允许 OSC 5522 读取 PNG，且中间的终端复用器能传递请求。若不支持，可将文件放在运行 xh 的机器上，使用 `/image PATH`。

只有支持图片输入的模型才能理解图片。图片仅在本轮作为附件发送，后续轮次只携带文字和占位符。排队期间图片暂存于本地 SQLite，开始、取消或撤回时移除待执行记录。撤回后本终端可编辑并重新发送。会话记录不会保存可供重新发送的图片。数据库和 WAL 可能保留已删除的字节。

### 思考和工具预览

默认把服务商返回的 `reasoning_content` 折叠成 `Thinking…`。在 `~/.xh/settings.json` 顶层设置 `thinking_display`，新开的终端按该设置显示。这个选项只控制显示，不改变模型的思考等级。

| `thinking_display` | 打开会话时 | 按 Ctrl+T 后 | 再按一次 |
| --- | --- | --- | --- |
| `collapsed`（默认） | `Thinking…` | 展开 | `Thinking…` |
| `expanded` | 展开 | `Thinking…` | 展开 |
| `hidden` | 隐藏内容和标签 | 展开 | 恢复隐藏 |

一段对话中连续出现两次或更多工具调用时，xh 按发生顺序把它们和穿插的思考列在同一棵树中。用户插话、模型正文或任务结束会分隔各组。单次调用只占一行，失败时会多显示错误摘要。

单击标题可以把整组收成一行。再次单击后，之前打开的详情仍会展开。单击某个工具或某段思考只切换这一项。Ctrl+O 控制工具，Ctrl+T 控制思考。每个终端和代理视图各自管理展开状态。

空间足够时，右侧显示本次操作的耗时。思考从收到第一段思考文本开始计时。整组耗时从最早一项开始，直到最后一项结束，并行执行的时间只算一次。后台命令沿用启动时的计时。服务重启后，已结束的操作不再显示耗时。

| 调用 | 默认显示 | 单击展开 |
|---|---|---|
| `read` 文件 | 路径、请求范围和返回行数 | 本次读取的内容和行号。Rust、Zig、JavaScript、TypeScript、Python 和 Go 支持基础语法高亮 |
| `read` 目录 | 路径及本页目录和文件数 | 本次返回的目录条目 |
| `read` 图片 | 类型、尺寸和字节数 | 当时读到的图片预览，原文件变化后也不会重读 |
| `edit` | 路径及可用的增删行数 | 本次写入前后的差异和行号。长差异会标明截断，无法生成差异时可查看调用参数和结果 |
| `shell` | 命令、运行状态、成功输出的末行或错误摘要 | 命令参数、退出状态、本次保留的标准输出和标准错误 |
| 技能、子代理、MCP | 技能名称和说明、代理名称和操作，或服务器和工具名称 | 本次调用的参数和结果 |

同一会话的终端都能看到预览，包括命令和部分输出。分享屏幕时请留意这些内容。原始思考、工具参数和结果只在活动会话内存中保留有限预览，合计最多 512 KiB。详情过期或服务重启后仍有工具名称和状态，展开会提示 `Details unavailable`，不会重跑工具。图片缩略图和编辑差异也计入这个预算。旧会话中的 `write` 记录按原名显示。新调用使用 `edit`。

### 新建、查找、切换和删除会话

输入 `/new` 并按 Enter，或输入 `/n` 后按 Tab 补全。新会话沿用当前会话的项目目录、工具权限、主模型和思考等级。对话记录、分支、子代理和上下文用量从空白开始。命令本身不调用模型。原会话里的任务继续运行，其他终端留在原会话。有对话记录的会话可通过 `/resume` 切回去。

直接启动 `xh`、交互式 `xh new` 和 `/new` 创建的空会话只保存在服务内存中。切换模型、思考等级或工具模式、输入草稿和使用本地命令都不会让空会话出现在历史列表中。其他终端可通过 `/status` 显示的 ID 加入。最后一个客户端离开或服务停止时，空会话随之释放。

第一条消息入队时，服务会在同一事务中保存会话、当前配置和消息，随后才调用模型。即使回复中断，仍可从历史列表中找到原消息。旧版创建的空会话也会从列表中过滤，已有记录仍可通过 ID 访问。

在对话中输入 `/resume`，或在终端运行 `xh resume`。两者使用同一个列表。前者默认显示当前会话所在目录的会话，后者使用启动命令时的目录。按 Tab 在当前目录和全部项目之间切换。没有目录信息的旧会话可在全部项目中找到。`xh resume ID` 和 `xh attach ID` 仍可直接进入指定会话。

- 列表按最近活动排序。未命名的会话使用第一条消息作为摘要。`[current]` 表示当前会话，`Running`、`queued`、`Idle` 和 `connected` 会随任务及连接变化自动更新。
- 输入标题、摘要或 ID 可搜索，全部项目视图还可以按路径搜索。按 ↑ ↓ 移动，Enter 打开，Esc 取消。切换只影响本终端，原来的任务继续运行。重新打开的会话仍使用原项目目录和上次保存的工具模式。
- 搜索框有文字时，Backspace 删除一个字符，Ctrl+U 清空搜索。搜索框为空时，Backspace 显示删除确认。按 Esc 取消，按 Enter 永久删除所选会话及其分支和子代理历史。项目文件不受影响。当前会话、仍有客户端连接的会话和有未完成任务的会话都不能删除。

`xh sessions --json` 和 `xh resume --json` 返回所有项目中已有消息的会话快照。`directory` 为已知的项目路径，即使会话关闭了工具也会记录创建目录。仅记录目录不会授予文件访问权限。

### 对话布局和上下文

版本号显示在首行，随对话向上滚动。用户消息的背景上下各留一行。短对话靠近输入框显示，空输入框只显示光标。任务运行时，输入框上边框的 `•` 每半秒亮灭一次。等待模型时显示 `Working`，收到思考内容后显示 `Thinking`，生成正文时显示 `Generating`，执行工具时显示 `Running`。主代理暂停工作、等待子代理回复时显示 `Waiting`。如果子代理在后台运行，主代理仍会显示自己的当前状态。有排队消息时会显示数量。任务完成、取消或中断后，圆点和任务状态消失。窗口太窄时只显示闪烁的圆点。

在 `~/.xh/settings.json` 顶层设置 `"padding": 2` 控制对话和输入区每侧留出的字符数，默认值为 2。设为 0 可以贴边显示。新开的终端读取该设置，窄屏会自动减少留白。独立的思考块上下各留一行，单次工具调用与下一段思考之间也留一行。树内各项紧凑排列。Markdown 表格按列对齐，在数据行之间绘制分隔线。长单元格会换行，行内代码和强调样式随文字一起换行。数据行比表头多出的列会保留，列名留空。极窄窗口会缩减表格留白，无法容纳列时回退到文本。代码块用原始 Markdown 围栏标出起止，代码行前不加装饰线。

按住鼠标左键拖选当前屏幕的文字，松开时自动复制。拖选过程中画面会暂时停在原位，后台任务继续运行。复制对话正文时会去掉界面留白并拼回自动折行，保留原有换行和缩进。选区仍高亮时，按 Ctrl+Shift+C 或 Ctrl+C 可以再次复制。xh 收到复制快捷键后会清除选区。终端自己处理 Ctrl+Shift+C 时，按住 Shift 拖选可以使用终端原生选区。要停止正在运行的任务，可直接按 Esc。

本机优先用 `wl-copy`（Wayland）、`xclip` 或 `xsel`（X11）、`pbcopy`（macOS）。通过 SSH 运行或本机工具不可用时，xh 通过 OSC 52 请求终端写入剪贴板，需要终端支持并允许该操作。部分终端也支持按住 Shift 拖动来使用终端原生选区。

底栏第一行显示项目目录。下一行右侧显示模型和思考等级，左侧显示最近一次模型请求的 token 用量、当前模型的上下文窗口及占比，例如 `2,500 / 10,000 (25%)`。用量来自服务商返回的 `usage`，各轮请求独立计算。主代理和子代理分别显示。服务商未返回计数或切换模型后尚未收到新数据时，用 `—` 表示未知。没有窗口信息或终端空间不足时隐藏此项。Magpie 从模型目录读取 `context_window`。直连服务可在 `provider` 内设置该字段，单位为 token。界面分页不限制发送给模型的历史长度。

### 自定义主题

把需要的字段合并到 `settings.json` 顶层，保留原来的 `provider` 和 `mode`。下例使用默认的折叠方式，并指定部分深色主题颜色。

```json
{
  "thinking_display": "collapsed",
  "theme": {
    "mode": "dark",
    "colors": {
      "prompt_bg": "#475363",
      "thinking": "#8999B5",
      "tool_bg": "#0B1622",
      "tool_title": "#9AB8E8",
      "inline_code": "#8FCBC9"
    }
  }
}
```

`theme.mode` 默认为 `auto`。当 `COLORFGBG` 的背景编号为 7 或 15 时使用浅色，否则使用深色。可指定 `dark` 或 `light`。正文默认沿用终端前景色，终端背景不变。

`theme.colors` 的值使用 `#RRGGBB`。只需填写要覆盖的颜色。支持真彩的终端使用 24 位颜色，256 色终端取近似色，基础终端使用内置 ANSI 样式。`NO_COLOR=1` 或 `TERM=dumb` 关闭样式。通过 SSH 或 tmux 连接时，颜色能力取决于 xh 启动时看到的 `TERM` 和 `COLORTERM`。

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

按 Ctrl+X，或在空输入框按 ↓。列表中 `main` 是主代理，运行中的子代理排在空闲代理前面。每行显示任务摘要、状态、运行时间、等待消息数、模型、思考等级和自定义角色。窄屏优先保留任务和状态。用 ↑ ↓ 预览任务、回复和工具调用，Page Up 和 Page Down 翻页。输入名称、角色或任务关键词可以过滤列表。按 Enter 留在所选对话，按 Esc 清除搜索后再按一次返回原对话。没有搜索词时按一次 Esc 即可返回。

主对话显示委派和汇报。子代理内部的工具步骤、参数和结果只在其工作视图中展示。切换视图只影响当前终端，每个代理都保留独立草稿。在子代理视图发送普通消息相当于 `/agent NAME 消息`，新消息会进入会话队列。子代理固定使用 DeepSeek Flash 的 `persistent` 等级。切回 `main` 后可以调整主模型和思考等级。

### 从会话树继续

在主对话输入 `/tree`，或在空闲时清空输入框并连按两次 Esc。当前分支排在前面，分叉处显示树线。↑ ↓ 选择节点，← → 折叠、展开或移动到父子节点，Page Up 和 Page Down 翻页。输入文字可搜索节点摘要。Esc 清除搜索或退出。

按 Enter 确认。选用户消息会回到它的上一节点，并在当前终端恢复原文，方便修改后再发送。选回复或 `[tool]` 会保留到该节点为止的内容。继续提问会创建分支，旧分支仍可在树中选回。切换不调用模型，不重跑工具，也不会回滚磁盘上的文件。

**确认后，同一会话的其他终端会同步切换分支。** 各终端未发送的草稿保持独立。任务运行、排队或压缩时可以浏览，等这些操作结束后再切换。如果浏览期间会话有更新，重新打开树选择即可。树最多列出 30,000 个节点。工具节点保留名称和状态。详情仍在内存时，树中也可按路径或命令搜索。选择工具继续时，模型能看到内存中仍可用的该次结果预览。预览过期后只能看到工具摘要。

## 接入模型

把配置保存到 `~/.xh/settings.json`。如果已设置 `XH_HOME`，使用 `$XH_HOME/settings.json`。一个目录共用一个后台服务和一套模型配置。想单独试用时，在两个终端都设置 `export XH_HOME="$HOME/.xh-test"`，再用 `mkdir -p -m 700 "$XH_HOME"` 创建私有目录。

如果没有配置模型，底栏显示 `No model configured`。你仍可以浏览历史和编辑草稿。按 Enter 或 Alt+Enter 时，xh 会提示你配置模型，保留草稿和图片，消息不会入队。`xh ask` 会返回错误。保存配置后，先另存未发送的草稿，退出旧客户端，运行 `xh server stop`，再用 `xh new` 创建会话。

### 使用 fx 配置中的 Magpie

如果 fx 已配置本机 Magpie，以下内容可直接保存为 xh 的 `settings.json`。

```json
{
  "provider": {
    "source": "fx",
    "model": "group/deepseek-flash"
  },
  "mode": "read",
  "padding": 2
}
```

xh 从 `FX_HOME` 或默认的 `~/.fx` 读取 `settings.json`。如果 `fx status --json` 中的 `fx_home` 指向另一个目录，在 `provider` 内加上 `"fx_home": "/absolute/path/to/fx-profile"`。这个字段优先于 `FX_HOME`。

这个入口只支持本机、无需额外认证的 Magpie Chat Completions 网关。新会话默认使用 `group/deepseek-flash` 和 `persistent`。Ctrl+P 和 `/model` 从同一 Magpie 服务商的模型目录中选择。子代理始终使用 `group/deepseek-flash` 和 `persistent`。如果 fx 的模型目录没有这一档，xh 会给出错误。切换 fx 当前使用的模型不会改变 xh 的选择。xh 不会写入 fx 的配置、会话或密钥。

### 直接配置 OpenAI 兼容接口

以下示例假设本机已有兼容服务监听 8080 端口，模型 ID 是 `smollm2`。xh 不会安装或启动模型服务。

```json
{
  "provider": {
    "base_url": "http://127.0.0.1:8080/v1",
    "model": "smollm2"
  }
}
```

使用需要 Bearer 认证的服务时，填写服务商提供的 API 根地址和模型 ID，将 `api_key_env` 设为保存密钥的环境变量名。以下地址和模型名是占位符。

```json
{
  "provider": {
    "base_url": "https://api.example.com/v1",
    "model": "your-model-id",
    "api_key_env": "XH_API_KEY"
  }
}
```

- xh 在 `base_url` 后追加 `/chat/completions`。远程地址需要 HTTPS。本机的 `localhost`、`127.0.0.1` 和 `[::1]` 可用 HTTP。请求不跟随重定向。
- 在启动服务的终端导出指定的环境变量。自动启动的服务空闲退出后，下次启动仍需要该变量。不要把密钥放进 JSON、URL 或会话。配置错误和服务异常都会报错。
- 更换地址、模型或密钥前，先等任务结束并处理各终端的草稿，再运行 `xh server stop`。该命令会断开当前 `XH_HOME` 中的所有订阅。下一次启动时加载新配置。`xh server status` 可查看运行中的服务使用的模型。
- 会话绑定创建时的服务地址和配置中的默认模型。手动选择只影响该会话。改变配置中的地址或默认模型后可以查看旧会话，继续发送需要恢复原配置。若要使用新的配置，请运行 `xh new`。未绑定模型的旧会话可以查看历史。新配置不会将这些历史发送给模型。
- 发送时，服务读取当前分支的有效摘要和此后的已完成问答，包括追加的用户消息。没有摘要时会带上这个分支的全部已完成问答。取消和中断的任务不进入上下文。单次回复上限为 64 KiB，按 JSON 转义后的文本长度计算。超限或断流会保留已保存的部分并显示中断原因。

保存配置后，用 `xh ask "请写一句简短的问候"` 测试。交互界面的底栏会显示当前会话的模型 ID。远程调用可能产生费用。

### 会话压缩

在主对话空闲时输入 `/compact`。至少有三轮已完成的问答时，xh 用当前模型和思考等级总结早期内容，保留最近两轮原文。历史很长时会拆成多次请求，逐段更新摘要。压缩不启用工具，会产生模型用量。输入框上边框显示准备、生成摘要和保存阶段，以及进度、分片和耗时。百分比按实际阶段和已完成的分片推进。其他终端也能看到进度。结束后上边框恢复为横线，成功提示在边框上方短暂显示，失败或取消时会显示原因或进度。按 Esc 可取消，仍在队列中的任务会在压缩结束后继续。

默认开启自动压缩。主代理完成一轮后，若使用量达到模型上下文窗口的 80%，xh 会尝试压缩。优先采用服务商报告的用量，缺少用量时估算文本 token。没有窗口信息时可手动压缩。为避免连续触发，已有摘要时至少再积累三轮。要关闭自动压缩，在用户 `settings.json` 顶层设置 `"auto_compact": false` 并重启服务。

原始问答和 `/tree` 分支仍保留在 SQLite 中。摘要只用于它所覆盖的分支前缀，切换到更早的节点或其他分支时不会带入后续内容。压缩失败、取消或服务中断时，上一次成功的摘要仍可使用。摘要可能遗漏细节，必要时可以回到原记录核对。终端和 `history` 的 64 条分页只影响显示。很长的单轮工具执行仍可能触及服务商上限。

## 启用工具

在要处理的项目目录创建会话。`--mode` 只适用于新会话，优先于 `settings.json` 顶层的 `mode`。已配置模型时，省略这两项会使用 `read`。要修改新会话的默认模式，在 `~/.xh/settings.json` 顶层设置 `"mode": "edit"` 或其他模式。没有模型时仍可查看历史。

| 模式 | 允许的操作 |
| --- | --- |
| `read` | 用 `read` 读文件、目录和图片，加载项目指令和技能。模型目录含 DeepSeek Flash 时可委派只读任务 |
| `edit` | 增加 `edit`，创建或整体覆盖 UTF-8 文件，自动创建缺失的父目录 |
| `full` | 增加 `shell`，并启用用户另行配置的外部 MCP 工具 |

```sh
xh ask --mode read '找出配置解析入口，列出文件和行号'
xh new --mode edit --title '更新文档'
xh new --mode full --title '修改并测试'
```

在主对话中输入 `/mode` 并按 Enter，用 ↑ ↓ 选择模式，按 Enter 确认。也可以直接输入 `/mode edit`。切换只影响当前会话，所有接入该会话的终端都会同步更新。下一条消息使用新模式，恢复会话时保留上次选择。任务正在运行、排队或压缩时，需要等会话空闲后再切换。子代理的工具范围由当前会话模式和角色共同决定。

用 `/status` 查看当前模式和项目目录。修改配置文件不会改变已有会话的权限。`/new` 沿用所在会话的模式。在 shell 里直接启动 `xh` 会重新读取默认配置。旧的 `--tools`、`/tools` 和 `settings.json` 顶层的 `tools` 仍可使用。新旧配置项只写一个。旧的 `write` 权限按 `edit` 读取。需要完全关闭工具时，可在启动时指定 `--mode off`。如果会话绑定的目录被移走或替换，请在正确的位置新建会话。

**只在信任的目录启用工具。** 允许的工具可自动运行，文件和工具结果会传给模型。`full` 中的 Shell 以当前用户身份运行，没有文件系统或网络沙箱，能访问项目以外的位置。MCP 服务器也有自己的权限。不要在不可信项目中启用 `full`。

- 主代理和子代理只要能使用 `read`，就可以通过绝对路径读取项目外的普通文件、目录和图片，无需逐次确认。相对路径以会话目录为起点，路径不能包含 `..`。文件工具跳过软链接、硬链接、特殊文件及 `.git`、`.xh`、`.fx`、`.env*` 等受保护路径。绝对路径也不能进入 `/proc`、`/sys`、`/dev` 或当前 xh 配置目录。按文件名过滤无法识别任意文件中的敏感内容。读取文本和写入新内容的上限均为 1 MiB。读取图片的限制见[添加图片](#添加图片)。
- `read` 使用 `path` 指定文件或目录，`.` 表示会话根目录。目录只列出下一层，最多扫描 4,000 项。文本和目录支持从 1 开始的 `start_line` 和 `end_line`，每页最多 200 行。图片支持 PNG、JPEG、GIF 和 WebP，模型需要具备图像输入能力。图片内容会发送给服务商，不保存在工具历史中。
- `edit` 使用 `path` 和 `content`。`edit` 和 `full` 模式可用绝对路径在项目外创建或覆盖文件，自动创建缺少的父目录，无需逐次确认。更新已有文件时需提供完整的新内容。`read` 模式没有写入权限。
- `shell` 用 `/bin/sh` 在会话目录执行，使用精简环境，`HOME` 指向会话目录。默认超时 120 秒，上限 600 秒。标准输出和标准错误各保留前 30 KiB。取消或超时会终止该进程组，主动脱离进程组的程序可能继续运行。取消不会撤销已经发生的修改。
- 两个终端会同步显示工具名和状态。`xh history ID --json` 可查看 `turns[].tools`。模型的工具参数、原始结果和推理字段不会作为工具记录保存。模型最终回复里引用的内容仍会随回复保存。
- 执行不会因固定的轮数或工具调用次数而结束。模型请求受服务商的上下文窗口和传输限制约束。工具进度保留最近 256 条记录，并保留仍在执行的步骤。

## 项目指令、技能和子代理

启用工具时，xh 读取用户配置目录和会话根目录下的 `AGENTS.md`。只加载这两个位置。技能和代理使用 Markdown 文件，目录名或文件名就是调用名，文件头可以用 `description` 描述用途。

| 类型 | 项目路径 | 用户路径 |
| --- | --- | --- |
| 技能 | `.xh/skills/NAME/SKILL.md` 或 `.agents/skills/NAME/SKILL.md` | `$XH_HOME/skills/NAME/SKILL.md` |
| 子代理 | `.xh/agents/NAME.md` | `$XH_HOME/agents/NAME.md` |

同名项目定义优先。`xh skills` 和 `xh agents` 列出当前目录下可见的定义，不调用模型。模型先收到技能名称和说明，再按需给 `read` 传入 `skill` 参数加载正文。也可以在会话中直接输入 `/skill NAME 任务`。例如，创建 `.xh/skills/review/SKILL.md` 后，输入 `/skill review 检查最近的改动`。

```md
---
name: review
description: 检查修改是否有遗漏的调用方或测试。
---
先列出修改涉及的公开接口。检查各个调用方，并给出文件路径和行号。
```

服务商目录包含 `group/deepseek-flash` 时，可直接输入 `/agent reader 读取 README.md 并总结测试步骤`。首次使用的名字会创建独立对话。如果有对应的 `reader.md`，就使用它的角色指令，否则使用默认角色。再次向同名代理分配工作会沿用上下文。每个代理的已完成问答独立保存在本会话的 SQLite 数据库中。主会话的 `/compact` 不改写子代理的历史。空闲代理不占用运行任务。

主模型可通过 `read` 的 `agent` 参数异步委派，例如 `{"agent":{"action":"message","name":"reader","message":"查找入口"}}`。`name` 是自取的代理名，首次派发无需预先定义角色。只有存在自定义角色时，工具才会列出可选的 `profile` 参数。创建时可以指定列表中的角色，主模型发送 `message` 时省略角色，新的子代理会使用内置 `default`。给已创建的代理发后续消息时省略 `profile`，它会沿用原角色和历史。无效角色会在创建前返回错误，不会发起子代理模型请求。

委派后主模型可以继续自己的工作。报告会在后续模型请求中送达。如果主模型已经回答，等待中的报告到达后，它会在同一任务内继续处理。`wait` 可以等待指定代理，`status` 可按 `name` 查询当前阶段、工具计数、最近一次工具、上下文用量和最近活动时间。状态中不含思考原文、工具参数和原始结果。

#### 限制子代理的工具

默认情况下，子代理继承主会话当前模式下可用的工具和 MCP 服务器。`full` 允许子代理写文件、执行没有沙箱的 Shell 命令并调用 MCP。`profile` 可以进一步限制权限。在 `.xh/agents/inspector.md` 或 `$XH_HOME/agents/inspector.md` 中写入下面的内容，即可用 `/agent inspector 检查入口` 启动只读代理。

```md
---
description: 只读检查项目入口和调用关系
tools: [read]
mcp_servers: []
---
列出入口、调用方和证据所在的文件。
```

`tools` 和 `mcp_servers` 分开限制，使用单行列表。省略一项会继承该项，`[]` 表示全部禁用。`tools` 可列出 `read`、`edit`、`shell`，`mcp_servers` 填写已配置的服务器名称。角色不能增加会话没有的权限。仅限制 `tools` 时，继承的 MCP 服务器仍可能提供写入工具。保留 `shell` 也允许通过命令修改文件。

同名子代理沿用已保存的角色名。每次新任务按当时的会话模式和角色文件确定权限，切换主会话模式后无需重新创建子代理。在子代理视图中用 `/status` 查看会话模式和自定义角色名。模型可以指定 `profile`，不能直接传入 `mode` 或 `tools` 提权。

拥有 `read` 的子代理可向 `parent` 发送 `progress`、`finding`、`blocked` 或 `question`。普通进度可以通过 `status` 查询，不会单独触发主模型请求。重要发现、阻塞和提问会唤醒等待中的主代理。主代理用 `reply` 回答指定代理的提问，用 `steer` 修正当前异步任务，用 `message` 给同名代理安排下一项任务。直接使用 `/agent` 时没有可等待的父模型回复，子代理应把问题写进最终报告。

`stop` 取消该代理的当前工作和排队消息，保留已完成的问答。`close` 同时删除独立历史，之后可以用相同名字重新创建。主对话中已显示的回复仍保留。

不同名称可以并行，同名消息按顺序处理。每个会话最多保留 256 个打开的代理，每个代理最多有 64 条消息等待处理。没有单轮累计委派次数限制。子代理不能递归委派。每次子代理模型请求都会产生额外用量。

## MCP

将 `mcp_servers` 放在用户 `settings.json` 顶层，与 `provider` 并列。可以使用 stdio 或 Streamable HTTP。以下是配置格式示例，使用时请替换为已安装的程序或可访问的地址。

```json
{
  "provider": {"source": "fx"},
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

每个会话同时运行一个任务，最多排队 32 个。单条输入最多 8192 字节。终端可以滚动查看最近 64 个任务的完整问答。更早的记录可通过 `history` 分页查看。

## 服务和数据

默认目录是 `~/.xh`。要隔离测试环境，请在两个终端设置相同的绝对路径，例如 `export XH_HOME="$HOME/.xh-demo"`。目录必须属于当前用户，权限设为 `0700`。请使用本地文件系统。输入和输出以明文保存在 `sessions.sqlite3`，不要输入密钥。

服务通过本地 Unix 套接字 `xh.sock` 通信。每个会话按顺序处理命令，任务和回复事件先在 SQLite 事务中保存，再广播变化。草稿、滚动位置和终端尺寸仅保存在各自客户端。服务意外退出后，下一次启动会保留已写入的输出，把原本运行中的任务标为 `interrupted`，仅继续执行尚未开始的队列。

- `./target/release/xh server status` 查看状态，不会启动服务。
- `./target/release/xh server stop` 在没有未完成任务时停止服务并断开所有订阅。先处理各终端的草稿。
- `./target/release/xh server start --foreground` 在前台运行并显示启动错误。自动启动的服务在没有订阅、任务或请求约 60 秒后退出，前台模式会持续运行。

## 发布版本

日常开发使用 `dev`。发布前更新工作区 `Cargo.toml` 和 `Cargo.lock` 中的 xh 版本，完成验证后将该提交合入 `main`。可以在 GitHub Actions 的 [Release 工作流](.github/workflows/release.yml) 里选择 `main` 手动试跑。也可以运行 `gh api --method POST repos/fwait550/xh/dispatches -f event_type=check-main` 检查 `main`。试跑只上传临时构建产物，普通分支推送不会触发发布。

确认本地 `main` 和已推送的版本提交一致后，在该提交上创建并推送版本标签。例如发布 `0.0.1` 时运行以下命令。

```sh
git tag -a v0.0.1 main -m 'xh v0.0.1'
git push origin refs/tags/v0.0.1
```

工作流检查标签是否匹配 `v` 加工作区版本，并确认提交在远端 `main` 的历史中。四个平台分别构建和解压验证，Linux x86_64 还运行格式、Clippy、Rust 测试和终端集成测试。全部通过后，工作流会再次核对标签和 `main`，再把四个压缩包和 `SHA256SUMS` 发布到同一个 GitHub Release。带预发布后缀的标签会生成预发布版。

如果版本标签已推送但没有触发构建，先检查 Actions 和 Releases，确认没有运行中的任务或已发布的同名版本。可以通过 GitHub 的 `repository_dispatch` 事件补跑一次。工作流会从原标签指向的提交构建，并再次检查它属于 `main`。下面的命令需要对仓库有内容写入权限。

```sh
gh api --method POST repos/fwait550/xh/dispatches -f event_type=release-tag -f 'client_payload[tag]=v0.0.1'
```

## 验证

在项目根目录运行。双终端测试需要 Python 3.11 或更新版本，使用临时目录和独立伪终端，包含强制终止测试服务并重连的场景。

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo build --release --locked
python3 -B tests/terminal.py target/release/xh
python3 -B tests/provider.py target/release/xh
python3 -B tests/magpie.py target/release/xh
python3 -B tests/tools.py target/release/xh
python3 -B tests/agents.py target/release/xh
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
python3 -B tests/large_images.py target/release/xh
python3 -B tests/activity.py target/release/xh
python3 -B tests/timing.py target/release/xh
python3 -B tests/compact.py target/release/xh
python3 -B tests/unbounded.py target/release/xh
```

这些测试使用临时目录和本地模拟网关，覆盖排队撤回、执行中追加消息、压缩和恢复、大图粘贴与展开、模型流式响应、工具与思考的顺序和计时、编辑差异、图片读取、并行委派、代理视图、会话新建、切换和删除、运行指示器、会话树、Markdown 表格、思考和工具折叠、滚动跳转、终端配色、上下文统计、MCP、断流和跨终端取消。测试不会调用真实模型。
