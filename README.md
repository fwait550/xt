# xt

xt 是面向 Linux Wayland 的终端模拟器，使用 Rust stable 与 2024 edition，解析器、状态机、网格、历史、输入编码、Kitty graphics 与 OSC 5522 均为自研。`portable-pty` 负责系统 PTY，PangoCairo 与 softbuffer 负责绘制呈现，剪贴板通过 Wayland 协议读写。

## 前提与运行

需要 Linux Wayland 会话，目前只启用 Wayland 后端，Rust 工具链见 `rust-toolchain.toml`。构建需 `pkg-config`、C 编译器、PangoCairo/Cairo 开发包与 Wayland client 开发包，运行需 Wayland client 运行库、libxkbcommon 与可用字体。

```sh
cargo build --locked
cargo run --locked
cargo run --locked -- -W 100x30 -f "Monospace 12" -T demo
cargo run --locked -- -c xt.ini -W 100x30 -H sh -c 'printf "hello\n"; sleep 1'
```

默认运行 `$SHELL`，为空时回退 `/bin/sh`。子进程设置 `TERM`（默认 `xterm-256color`）、`COLORTERM=truecolor`、`TERM_PROGRAM=xt`、`TERM_PROGRAM_VERSION` 并清除冲突终端标识，`-D/--working-directory DIR` 校验目录后作为工作目录。关闭窗口仍向子进程发送 SIGHUP。子进程由等待线程回收，关闭流程不再等待其退出而阻塞 UI。

| 选项 | 说明 |
| --- | --- |
| `-W, --window-size-chars COLSxROWS` | 初始网格，默认 `90x28`，CLI 列 `1..=1024`、行 `1..=512` |
| `-c, --config FILE` | 指定配置文件替代默认 `xt.ini` |
| `-f, --font FONT`、`-T, --title TITLE` | 字体（默认 `Monospace 12`，覆盖配置）、标题（默认 `xt`） |
| `-D, --working-directory DIR`、`-t, --term TERM` | 启动目录、`TERM`（默认 `xterm-256color`） |
| `-H, --hold`、`-m, --maximized`、`-F, --fullscreen` | 保留窗口、最大化或全屏（`-m` 与 `-F` 同时给出时后出现的生效） |
| `-h, --help`、`-v, --version` | 帮助与版本 |

第一个非选项参数起视为命令，后续参数原样透传，即使以 `-` 开头。`-c` 只消费自身文件值，不需要额外分隔命令。也可用 `-e` 或 `--` 明确分隔，例如 `cargo run --locked -- sh -c 'echo hello'`、`cargo run --locked -- -c xt.ini sh -c 'echo hello'` 与 `cargo run --locked -- -e sh -c 'echo --help'`。

## 配置与 xt.ini

配置是 `key=value` 的 UTF-8 文本，最大 64 KiB，`#` 或 `;` 开头为注释，错误按 `文件:行号` 报告并以状态 2 退出。`-c FILE` 显式指定文件，不存在或无法读取即报错。未给 `-c` 时，绝对路径的 `XDG_CONFIG_HOME` 使用 `$XDG_CONFIG_HOME/xt/xt.ini`，否则使用 `$HOME/.config/xt/xt.ini`，默认文件不存在时静默用内置默认值。仓库 `xt.ini` 是完整注释示例。

```sh
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/xt"
cp -n xt.ini "${XDG_CONFIG_HOME:-$HOME/.config}/xt/xt.ini"
cargo run --locked
```

`[main]` 支持 `font`（默认 `Monospace 12`）、`padding`（窗口逻辑像素内边距，默认 `8x8`，支持 `XxY` 水平×垂直或单数字 `N` 简写，可设 `0x0` 紧贴窗口边缘）、`theme`（默认 `auto`，可选 `auto`/`dark`/`light` 或直接指定兼容旧配置的内置主题名）、`dark-theme`（默认 `catppuccin-mocha`）、`light-theme`（默认 `catppuccin-latte`，二者均支持 `catppuccin-mocha`、`catppuccin-macchiato`、`catppuccin-frappe`、`catppuccin-latte`）与 `accent`（Catppuccin 强调色名如 `blue` 或 `#RRGGBB`，命名强调色会随激活主题自动切换）。`theme=auto` 通过 XDG Desktop Portal（`org.freedesktop.appearance` / `color-scheme`）在启动时读取并在运行时监听系统明暗切换，无 Portal 或返回无偏好时回退暗色；切换时同步更新窗口装饰主题、Kitty 索引色图像，并保留应用通过 OSC 4/10/11/12 主动覆盖的颜色槽位直到重置。

`[cursor]` 支持 `style=block|beam|underline|hollow`（默认 `beam`）、`beam-width`（默认 2 逻辑像素）、`beam-height`（`1%..=100%`，默认 95%）、`color=auto|#RRGGBB`（默认 `auto`，暗色主题使用 `#ffffff`，浅色主题使用 `#4c4f69`）、`blink=yes|no`、`blink-rate`（毫秒，默认 550）、`unfocused=steady|blink`、`unfocused-style=block|beam|underline|hollow|same`、`trail-threshold`（默认 2 格，水平或垂直移动超过该值启动拖尾）与 `trail-duration`（默认 180 毫秒，0 关闭）。DECSCUSR 可覆盖运行时形状，拖尾在失焦、预编辑、滚动、切换备用屏或切屏时清除。

`[key-bindings]` 支持 `copy`、`paste`、`paste-primary`、`scroll-up`、`scroll-down`、`zoom-in`、`zoom-out`、`zoom-reset`、`url-mode`，默认依次为 `Ctrl+Shift+C`、`Ctrl+Shift+V`、`Shift+Insert`、`Shift+Page_Up`、`Shift+Page_Down`、`Ctrl+Shift+plus`、`Ctrl+Shift+underscore`、`Ctrl+0`、`Ctrl+Shift+O`。值 `none` 表示禁用终端快捷键，按键会透传给应用。自定义绑定由一个或多个 `Ctrl`/`Alt`/`Shift`/`Super` 加键名构成，Shift 键写结果符号，自定义优先，只有 `paste` 保持默认时启用 Ctrl+V 的 PNG 优先行为。

## 快捷键与鼠标

- 默认快捷键同 `[key-bindings]`，可在配置中改写或关闭。
- 按 `Ctrl+Shift+O` 后，当前视口中识别到的前 26 个纯文本链接会显示细下划线和字母标签。按对应字母（无需按住 `Shift`）即可通过 `xdg-open` 打开链接，按 `Esc` 取消。滚动或文本变化时提示会自动消失。可在 `[key-bindings]` 中设置 `url-mode=none` 让快捷键透传给应用。
- 本地左键拖动在移到新格后建立选区，在首/末行沿同一列向外拖出也会开始。
  拖到首行靠上或末行靠下停留后即使鼠标不动也继续滚，拖出越远越快，移回中间、松开、失焦或到达边界停止。
  选区可跨屏覆盖历史与当前画面文本，普通拖选和按词拖选都会在松开左键时复制到主选区，单击不拖动不复制。应用接管鼠标时按住 `Shift` 仍绕过鼠标上报并本地选择。
- 400ms 内双击同格或同行近处按词选择，词由 Unicode 字母数字与 `@-./_~?&=%+#` 组成并识别协议 `://`，可跨软折行，非词字符按单字形选择，空白不复制。双击后按住可按词双向拖动。
- 本地拖选时，程序刷新屏幕不会打断选择。松开左键后，即使 TUI 重绘使高亮消失，`Ctrl+Shift+C` 仍可复制松手时选中的文字。重新点击左键、输入文字或切换屏幕会清除旧选区。
  普通屏滚动产生新历史时，视口停留在正在阅读的内容上，可用滚轮回到底部。历史淘汰时平移并裁剪选区，全部淘汰时取消。
- 中键粘贴主选区。滚轮在鼠标上报且未按 `Shift` 时上报，否则备用屏在 `ALTERNATE_SCROLL`（默认开启）下每格发三次上下方向键，普通屏滚动历史每格三行。鼠标上报支持 SGR 优先及 UTF-8/legacy，覆盖 `1000/1002/1003` 的点击、释放、拖动和滚轮，手势按下后改变 Shift 不改归属。
- 在 Helix、xh 等接管鼠标的 TUI 中，直接用左键拖选后按 `Ctrl+Shift+C` 即可复制到宿主机剪贴板。xt 仍将鼠标事件交给应用，优先复制应用通过 OSC 52 返回的选区。若应用没有返回文字，则复制拖选范围内的可见文本，其中可能包含行号等界面内容。按住 `Shift` 拖选可强制使用 xt 的本地选区。
- 复制快捷键写入普通剪贴板，显式粘贴从 Wayland 读取。覆盖写入后的行在复制时保留显式换行，软换行继续拼接。
- 窗口聚焦时，SSH 远端程序可用 OSC 52 写入本机剪贴板或主选区，单次最多 8 MiB UTF-8 文本。远端 Helix 可用 `%` 全选后按 `Space y` 复制全文。若 Helix 没有自动选用 `termcode`，可在远端 `config.toml` 的 `[editor]` 下设置 `clipboard-provider = "termcode"`。
  剪贴板读写与快照采集在后台线程进行，命令和结果队列有界，不阻塞 UI。请求带序号与截止时间，过期或状态变化后的结果会丢弃。等待期间最多延后 64 条或 64 KiB 输入，保留用户已键入内容的先后顺序。纯文本读取等待 2 秒，多格式管道读取 500ms，UI 超时 750ms。
  括号粘贴 `?2004h` 使用 `ESC[200~`/`ESC[201~`，粘贴文本过滤 C0 与 DEL，原始文本限 8 MiB，括号标记开销另计。PTY 写队列仍有界，可容纳最大文本及标记。

## 终端与渲染

- 自研 VT 解析与网格支持 UTF-8、宽字符、组合字符、滚动区域、备用屏、制表位、DEC 线条字符、常用 ANSI 编辑/光标操作、查询回复（`CSI 6n`、DA1/DA2、DECRQM、DECRQSS）、尺寸重排和带样式滚动填充。
- **同步刷新**收到 `CSI ? 2026 h` 后继续处理输出和查询，保留上一帧画面，直到收到 `CSI ? 2026 l` 再绘制，避免显示清屏和光标跳转的中间状态。若应用漏发结束标记，150 毫秒后自动恢复刷新。
- **压缩历史**普通屏最多 5000 行，备用屏无历史。
  默认样式的纯 ASCII 行按字节存储，保留未写入位置与显式空格的区别。空行共享空白内容。
  默认样式的连续 ASCII 与双列字混排且无空洞时，可按字符序列紧凑存储并追加。
  从空白行开头一次写入一批连续双列字符时，空的 ASCII 行至少 2 个，由完整单元格表示的空白行至少 8 个。
  紧凑 ASCII 字节行可连续追加样式区段，相邻同样式合并，整行全宽写入可直接覆盖。
  滚入历史后仍沿用紧凑格式，单纯 ASCII 历史仍按字节压缩。
  视口只解码当前窗口。
  普通表情在紧凑行尾做组合检查时可直接读取末字符。
  追加组合符、局部覆盖样式区段、不连续的着色写入等按需展开为单元格。
  带样式的历史行只保存已用部分。
  单元格可直接复制，能容纳最多三个附加的 Unicode 标量值。
- **行版本号**每个实时行带惰性生成、写入或布局变化即失效的全局版本号。
  渲染器在选区未触及该行且版本号与上次快照相同时直接跳过，不展开行也不比较单元格。
  历史行没有版本号，回退按内容比较并跳过未变化行。
- **Pango 短文本缓存**每个渲染器固定 256 项，按 128 组每组 2 路 LRU 组织。
  命中键为字体样式变体（常规、粗体、斜体、粗斜体）与精确文本内容，命中后复用宽度和基线。
  绘制单行短文本时直接借用缓存中的 Pango 行，省去遍历完整布局的开销。
  含换行符或多行的文本回退完整布局。
  超过 64 UTF-8 字节的长文本使用单个可复用临时布局而不进入缓存，也回退完整布局绘制。
  IME 预编辑绕过缓存，直接使用主布局绘制，锚定实时屏光标格而不依赖光标可见性。
  滚动查看历史时没有预编辑锚点，不绘制预编辑，也不更新输入法候选区位置。
- **内置符号绘制**`U+2500..=U+257F` 线框、`U+2580..=U+259F` 块元素以及 Powerline 实心半圆 `U+E0B6`/`U+E0B4`、三角 `U+E0B0`/`U+E0B2` 按物理网格自绘。
  保留虚线样式且不超出单元格，其他字符仍由字体绘制，带附加组合符的字符与普通 ASCII 短横线不受影响。
  当前仅自绘未附加组合字符的单列字符，缩放 1.1 等按实际像素列对齐。
  Powerline 半圆在条件适合时按物理尺寸与最终前景/背景色缓存绘制好的半圆，每个渲染器最多保存 16 个，遇到图片、光标覆盖或相邻字形可能越界时沿用原矢量绘制。
- **SGR** 支持粗体、暗显、斜体、下划线、闪烁、反显、隐藏、删除线及重置，16/256 色与 truecolor，`38/48/58/59`、`39/49`，空参数与 `0` 重置。`OSC 0/2` 设置标题，`4/104` 查询/设置/重置索引色，`10/11/12` 与 `110/111/112` 处理前/背景和光标色；支持 `CSI ? 996 n` 查询明暗模式与 `CSI ? 2031 h/l/$p` 主题切换主动通知（回复 `CSI ? 997 ; 1/2 n`）。
- **增量绘制**按行比较内容、样式、选区、光标与闪烁快照，只复制并提交受损行。
  窗口初始 scale 为 1 时复用创建前已配置的渲染器，缩放或字号变化时才重建。
  buffer age 为 2 时，后备缓冲存的是两帧前画面，复制前次与本次受损行的并集，通知只提交本次受损行。
  异常 age、尺寸变化或渲染器重建后保守使用完整画面，窗口缩放、字体/主题/颜色/反显/accent/原点变化同样完整绘制。
  光标拖尾活跃或刚结束时仍绘制完整画面。

## 键盘协议

- 传统路径支持 ANSI/SS3、应用光标/小键盘、`LINE_FEED_NEW_LINE`、括号粘贴、焦点事件与 IME 预编辑/提交。
- **传统 Ctrl 回退** Ctrl 加单个非 ASCII 逻辑字符且物理键为 `A`–`Z` 时回退到对应 ASCII 字母，用于控制编码、快捷键匹配和 Ctrl+V 的 PNG 粘贴判定，快捷键先匹配原逻辑键再尝试回退键。AltGr/Ctrl+Alt、Super、IME/Dead 键、多字符、未映射物理键和 ASCII 布局不回退。Kitty 启用标志 1、2 或 8 之一时，终端输入编码保留原始逻辑字符，仅启用 4 或 16 仍走传统编码。modifyOtherKeys=2 时也保留原始逻辑字符。
- **Kitty Keyboard** 每屏维护深度 8 的标志栈，支持 `CSI > flags u` 压栈、`CSI < n u` 弹栈、`CSI = flags;mode u` 设置/按位或/按位清除、`CSI ? u` 查询，重置清空。标志位 `1` 消除歧义、`2` 报告事件类型、`4` 报告替换键、`8` 报告所有键、`16` 关联文本，按协商标志编码，未要求转义的普通文本仍发送 UTF-8。
- **modifyOtherKeys** `CSI > 4 ; N m`（N 为 0/1/2，单参数视为 1）配置，仅 N=2 在传统路径启用 `CSI 27 ; modifier ; code ~`，`CSI > 4 n` 重置 1，`CSI ? 4 m` 查询，软/硬重置恢复 1。

## Kitty graphics

支持 APC `ESC _ G <control>;<payload> ESC \`，普通屏和备用屏各有独立图像库，支持分片 `m=1`、OK/错误回复、`q=0/1/2` 静默。动作有 `a=t`/`T` 传输或传输显示、`a=p` 放置、`a=d` 删除、`a=f` 动画帧、`a=a` 动画控制、`a=c` 帧合成、`a=q` 查询。

- **文件媒介**默认 `t=d` 直接 base64，另有 `t=f` 普通文件、`t=t` 临时文件、`t=s` `/dev/shm` 共享内存。文件经 `openat2`/`NOFOLLOW` 固定 inode，只接受普通文件以及受支持的文件系统类型（包含部分网络/FUSE 挂载），不承诺覆盖所有挂载类型，拒绝 magic link、目录和 procfs/sysfs 等内核文件系统。临时文件只在受信任目录清理，共享内存检查属主和链接数。支持 `o=z` zlib 压缩、PNG（不限 RGBA 输入，解码后展开为 8 位 RGBA/灰度带 alpha）及原始数组 32 位 RGBA、24 位 RGB、8/16 位索引色。
- **动画与合成** `a=f` 新增或修补帧，`X=1` 控制替换合成，`z` 为延迟毫秒（默认 40）。`a=a` 控制停止/加载/运行（`s=1/2/3`）、循环（`v`）、当前帧（`c`）和延迟。`a=c` 支持帧间复制/合成，`C=1` 控制替换合成。计时器驱动播放，加载态停在末帧，零延迟循环不忙等，索引色图像不能作动画帧或参与合成。
- **占位符与放置**支持绝对放置、相对父放置（`P`/`Q`、`H`/`V`）和 `U=1` 虚拟放置。`U+10EEEE` 配合 SGR 前景/下划线色与 297 个组合变音符编码图像/放置 ID 与行列，按单元格裁剪平铺，支持层次、裁剪、滚动、窗口尺寸变化和清屏生命周期。
  相对子图的坐标删除与清屏按实时屏占位符解析锚点，查看历史时也以实时屏为准。
- **Cairo 图片缓存**普通屏与备用屏各自缓存解码后的图片表面，每屏上限 24 MiB 且最多 16 项，按最近使用淘汰。
  图片替换、调色板重着色、帧切换或删除时对应缓存失效。
  单张超出预算的图像不进入常驻缓存，只在同一次绘制调用内通过临时表复用，不挤占常驻缓存。
- **图片重绘**图像未变化且按原始像素尺寸显示时按行重绘并可跳过无变化帧。
  窗口中有缩放图片时，即使只修改文字，也会重绘整帧，以保证图片取样一致。
  虚拟放置依赖占位符布局时仍完整绘制。
  图片出现、删除、替换、动画换帧、视口变化等状态变化仍完整绘制。
- 资源上限为每屏 4096 张图像、8192 个放置、每图 4096 帧，单次解码像素数据/传输各限 128 MiB，每屏图像库存配额 320 MiB（不是进程总占用）。

## OSC 5522

默认关闭，需启用 `CSI ? 5522 h`（`l` 关闭，`$p` 查询，重置清除）。启用后，聚焦窗口的显式粘贴（粘贴快捷键或中键）才为普通/主选区建立快照并发送一次性列表响应，包含 MIME 与随机 `pw=`。快照采集在后台线程完成，授权与安装仍在 UI 线程。授权 5 秒内有效、仅能读取一次并绑定选区类型，失焦、再次粘贴、过期、关闭模式或重置会撤销。

- 应用读取需发送 `type=read`、匹配 `pw=`、`name=`（base64 UTF-8 名称）及主选区时的 `loc=primary`，负载为 base64 MIME 列表（`.` 求列表）。一次授权读取后失效，错误/过期返回 `EPERM`，并发返回 `EBUSY`。支持 `text/plain`、`image/png`、`image/jpeg`、`image/webp`、`image/gif`，每种格式最多 8 MiB，分块 base64 返回直到 `DONE`。
- 多格式及图片依赖 Wayland data-control，缺协议或主选区不支持时回退 `smithay-clipboard` 文本（仅 `text/plain`），PNG-only 不回退。`Ctrl+V` 的 PNG 优先仅在 `paste` 为默认绑定、`?5522` 已启用、窗口聚焦、严格 `Ctrl+V` 且剪贴板含 PNG 时生效，无 PNG 可读时退回普通按键路径。未启用 `?5522` 时显式粘贴只走文本路径。

## 主要局限

- 仅 Wayland 后端，暂不支持 OSC 8 超链接。不响应 OSC 52 读取请求，远端程序无法通过该协议读取本机剪贴板。
- SGR 下划线只区分开关和颜色，不区分双线/点线/波浪等样式。
- 松开左键后，新输出可能清除高亮。显式清历史、切屏、重置或尺寸改变会取消选区并清除保留的文字。备用屏无历史，拖选不会触发边缘自动滚动。
- winit 0.30 不暴露 CapsLock/NumLock 锁状态和基础键盘布局组，无法生成 Kitty 锁修饰位及基础布局替换键码，也不提供已消费修饰键状态，Shift 消耗采用近似判断。
- Kitty graphics 仅支持 Kitty APC 协议，不含 Sixel/iTerm2，文件媒介受文件类型/路径/权限检查限制，远程 URL 不支持，索引色图像不参与动画/合成，未知或不支持的命令返回 Kitty 图形错误。
- 有缩放图片时的文字编辑、虚拟图片放置和光标拖尾仍可能触发整帧重绘。

## 测试与性能

无显示环境运行单元测试和无显示 CLI 测试不需要 Wayland，命令为 `cargo test --locked`。四个 Wayland CLI 测试需隔离合成器，分别是 PTY 验收、光标查询回环、同步输出延迟刷新与超时恢复以及 Python3 协议回环，串行运行。

```sh
cargo test --locked --test cli -- --include-ignored --test-threads=1
```

独立无窗口基准在进程内直接驱动终端与渲染器，不创建窗口。
`bench::benchmark` 共 14 项，含 7 项日志（含 rich 真彩色）、1 项连续调整宽度和 6 项绘制（含图片强制重绘、静止帧与编辑帧）。
`bench::benchmark_copy_xrgb8888` 另有 5 项像素复制测试。
`bench::benchmark_symbols` 另有 3 项符号绘制测试，覆盖 Yazi 类界面高亮在两行间移动、同界面整帧重绘和密集半圆全帧重绘。
`bench::benchmark_text` 另有 4 项文本绘制测试，基于 1.1 倍缩放 120×36 网格与约 900 个不同 CJK 码点，覆盖复杂中文逐行滚动、整屏双帧强制重绘、普通单行文本滚动以及组合符/Emoji 混合滚动，均禁用光标并校验文本、整屏 damage 与校验和。
四者均标记为 ignored，需要手动以 release 运行并输出各场景耗时与校验和。

```sh
# 只测 bench::benchmark
cargo test --release --locked --bin xt bench::benchmark -- --exact --ignored --nocapture --test-threads=1
# 只测 bench::benchmark_copy_xrgb8888
cargo test --release --locked --bin xt bench::benchmark_copy_xrgb8888 -- --exact --ignored --nocapture --test-threads=1
# 只测 bench::benchmark_symbols
cargo test --release --locked --bin xt bench::benchmark_symbols -- --exact --ignored --nocapture --test-threads=1
# 只测 bench::benchmark_text
cargo test --release --locked --bin xt bench::benchmark_text -- --exact --ignored --nocapture --test-threads=1
# 整组 26 项单线程
cargo test --release --locked --bin xt bench:: -- --ignored --nocapture --test-threads=1
```

另有手动无窗口真实 PTY 三层测试，依赖 Python 3，三层均使用 `portable-pty`。
`direct` 同线程读取并解析，`channel` 增加读线程和有界队列，`session` 使用正式 `Session`。
先使用默认调度，也可再用 `taskset` 固定 CPU 做对照。
三层都用同一份 ASCII 日志，写入子进程收到光标位置回复时停止计时。

```sh
cargo test --release --locked --bin xt pty_layers:: -- --ignored --nocapture --test-threads=1
```

PTY 吞吐基准在真实 PTY 比较一个或多个终端，先 `cargo build --locked --release` 后运行。

```sh
python3 scripts/bench-pty.py target/release/xt
```

默认仍运行 ascii、ansi、unicode 三组原始数据，其中 unicode 使用整行中文。加 `--extended` 会追加 short、mixed、emoji、rich、wrap 五组固定语料，分别覆盖短行、中英文与数字混合日志、emoji 与组合符及中文、多种 SGR 与 truecolor 的中英文交替文本、超过一屏宽的长行，每组约 1 MiB 并以 CRLF 收尾。也支持同时比较多个终端 `python3 scripts/bench-pty.py [--extended] EXE [EXE...]`，说明与结果见 [性能记录](PERFORMANCE.md)。

## 更新依赖

新增依赖用 `cargo add <crate>` 获取最新稳定版。在项目根目录执行以下命令更新已有依赖。

```sh
./scripts/update-deps.sh
```

脚本把 `cargo-upgrade` 安装到 `target/tools`，更新 `Cargo.toml` 中的直接依赖（包括跨主版本和固定版本），再用 `cargo update` 将间接依赖更新到约束允许的最新版本。最后用新的 `Cargo.lock` 运行测试和 Clippy。若新版 API 需要适配，脚本会在检查失败时停止，保留改动供修复。

日常构建使用 `cargo build --locked`。将 `Cargo.lock` 与依赖声明一起纳入版本控制，确保构建可复现。项目托管到 GitHub 并启用 Dependabot 后，它会按 `daily` 计划检查 Cargo 更新并提出合并请求。

## 发布流程

日常开发在 `dev` 分支进行。需要发版时，先将包含 `.github/workflows/release.yml` 以及目标 `Cargo.toml`、`Cargo.lock` 版本的提交合入 `main` 并推送，再推送指向 `main` 上该提交的稳定版本标签 `vX.Y.Z`。仅向 `main` 推送不会触发打包。工作流会检查标签，检查失败时不会发布。

工作流使用内置 `GITHUB_TOKEN`，构建 job 只读，发布 job 拥有写 `Contents` 权限。它分别在原生 `ubuntu-24.04` 与 `ubuntu-24.04-arm` 上构建 Linux `x86_64` 与 `aarch64` 产物，生成 `xt-vX.Y.Z-linux-ARCH.tar.gz` 与 `xt-vX.Y.Z-linux-ARCH.tar.gz.sha256`。压缩包包含 `bin/xt` 与 `share/xt/xt.ini`。

下载后先校验再解压。

```sh
sha256sum -c xt-vX.Y.Z-linux-ARCH.tar.gz.sha256
tar -xzf xt-vX.Y.Z-linux-ARCH.tar.gz
```

运行需要 Wayland 会话、Wayland client 运行时库、libxkbcommon 以及 PangoCairo/Cairo 等动态库。发版前可在独立 headless Weston 中执行 `bash scripts/test-wayland.sh`，该脚本运行 Release 全部测试并包含手动基准。
