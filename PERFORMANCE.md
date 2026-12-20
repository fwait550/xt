# 性能记录

[跳转到第五阶段最新数据](#第五阶段独立快照)

2026-12-20 时间快照，以下结果只代表该时间点的代码与构建。Linux，Intel Core i7-12700H，1920×1080 私有 Sway headless + Pixman。
xt 为 Rust stable 1.100.1 release，zoot 为 Zig 0.17.1、提交 98dcfdc 的 ReleaseFast 构建。初版 xt 为本轮改动前另存的快照，两版 xt 均未提交。

## PTY 吞吐

在仓库内用 `scripts/bench-pty.py` 实跑，`taskset -c 2` 绑定进程树，包含终端与写入子进程。
三个程序各跑五次，五轮运行轮换三个程序的顺序。脚本每轮预热 1 次、测量 9 次，取五个中位数的中位数。
三者均报告 120×36 与像素 1200×828。

| 程序 | 普通 | ANSI | Unicode |
| --- | ---: | ---: | ---: |
| 初版 xt | 48.130 | 47.852 | 51.067 |
| 新 xt | 115.142 | 85.268 | 61.450 |
| zoot | 429.694 | 136.656 | 210.749 |

单位为 MiB/s。这些数字测量真实 PTY 写入与终端解析路径的吞吐，不是显示延迟，也不应与 zoot 的无合成器微基准混用。

## 仓库命令

初版 xt 没有固定仓库路径，示例用 `OLD_XT` 作为参数占位。

```sh
cargo build --release --locked
(cd ../zoot && zig build --release=fast)
taskset -c 2 python3 scripts/bench-pty.py "$OLD_XT" target/release/xt ../zoot/zig-out/bin/zoot
```

## 独立 RSS 样本

该样本与基准脚本分开，使用用户原字体环境、scale 1 和浮动完整窗口 976×808。字体字号与基准脚本隔离 `XDG_CONFIG_HOME` 后的环境不同，两组数字不能直接等同比较。
每个程序以以下命令启动，启动后 0.27s 确认标题为 `done`，并对终端本身执行 `ps -o rss=`。每个程序独立运行 5 次取中位数。

```sh
$EXE -W 120x36 -- /bin/sh -c 'seq 1 10000; printf "\033]2;done\007"; sleep 0.55'
```

RSS 中位数分别为初版 58044 KiB、新 xt 30340 KiB、zoot 25600 KiB。RSS 包含共享页面与字体，不等同于堆占用或峰值内存。

早期记录中的 `新 xt` 为第二阶段结果，现可由提交 `98ea646` 复现，另一个提交 `b6e5b2a` 只补充分支约定，不改变实现。

## 第三阶段独立快照

2026-12-20 第三阶段独立时间快照。Linux，同一 Intel Core i7-12700H，Rust stable 1.100.1 release，zoot 为 Zig 0.17.1、提交 98dcfdc 的 ReleaseFast，私有 Sway 1.12 + Pixman。
`taskset -c 2` 绑定同一 CPU。使用 `scripts/bench-pty.py` 跑 5 轮，每轮脚本预热 1 次、测量 9 次，轮换程序顺序，取五个中位数的中位数。
三者均报告 120×36 与像素 1200×828。

| 程序 | 普通 | 彩色 | 中文 |
| --- | ---: | ---: | ---: |
| 旧 xt | 115.169 | 78.813 | 59.102 |
| 第三阶段候选 xt | 323.185 | 104.472 | 109.717 |
| Zig zoot | 413.401 | 130.668 | 196.821 |

单位为 MiB/s。这些数字测量真实 PTY 写入与终端解析路径的吞吐，不是显示延迟。

### 无窗口基准

本轮新增的 `src/bench.rs` 以同一代码手动挂到两个快照后运行。每项 2 次预热、7 次测量，5 轮取中位数，单位为 ns/op，8 项校验和新旧一致。

```sh
cargo test --release --locked --bin xt bench:: -- --ignored --nocapture
```

| 场景 | 旧 xt | 第三阶段候选 |
| --- | ---: | ---: |
| log_ascii_256 | 124125 | 15280 |
| log_ansi_256 | 160162 | 104345 |
| log_unicode_256 | 259234 | 109979 |
| resize_5000_short | 12411 | 3290 |
| render_static_120x36 | 39972 | 301 |
| render_edit_single_cell | 62302 | 9036 |
| render_unicode_repeat | 6282342 | 1652881 |
| render_image_256x256 | 189597 | 124974 |

`render_unicode_repeat` 通过反显切换强制完整中文重绘，`render_image_256x256` 复用同一图像。

### 第三阶段 RSS 样本

样本使用 10000 行输出、scale 1 常用字体环境、浮动窗口 976×808 和 tty raw Python 输出。启动后 0.27s 确认标题为 `ready`，再用 `ps` 读取终端进程 RSS，每个程序 5 次取中位数，单位为 KiB。

| 数据 | 旧 xt | 第三阶段候选 |
| --- | ---: | ---: |
| 固定短行 12345 | 30448 | 30320 |
| 同脚本彩色 | 39180 | 38820 |
| 中文 | 43932 | 43700 |

三组 RSS 差异都很小，包含共享页面与字体，不等同于堆占用或峰值内存。上述吞吐与无窗口数字不是显示延迟，不主张 xt 已与 zoot 全部对齐。

## 第四阶段独立快照

2026-12-20 第四阶段独立时间快照。Linux，Intel Core i7-12700H，同一私有 Sway 1.12 headless Pixman，1920×1080 scale 1。
xt 优化前 736f813（初始保存的二进制源码和该提交相同），优化后 9feb1f9，均为 Rust 1.100.1 release。zoot 为 98dcfdc 的 Zig 0.17.1 ReleaseFast。
两版 xt 均以 `cargo build --release --locked` 构建，使用当前 `scripts/bench-pty.py --extended` 测三个程序，示例命令如下。

```sh
taskset -c 2 python3 scripts/bench-pty.py --extended "$OLD_XT" target/release/xt ../zoot/zig-out/bin/zoot
```

9 轮轮换顺序，每轮 1 次预热、9 次采样，先取每轮中位数再取 9 轮中位数。三者均报告 120×36 与像素 1200×828，每组约 1 MiB。

下表吞吐量单位为 MiB/s。计时从写入开始，到收到光标位置查询回复为止，不包含等待屏幕显示的时间。

| 场景 | 旧 xt | 新 xt | zoot | xt 提升 |
| --- | ---: | ---: | ---: | ---: |
| `ascii` 普通日志 | 322.901 | 351.943 | 408.928 | 9.0% |
| `ansi` 彩色日志 | 101.508 | 161.811 | 134.427 | 59.4% |
| `unicode` 整行中文 | 107.811 | 280.173 | 204.917 | 159.9% |
| `short` 多条短行 | 75.834 | 116.729 | 122.710 | 53.9% |
| `mixed` 中英数字混排 | 79.435 | 129.972 | 181.242 | 63.6% |
| `emoji` 表情和组合符 | 48.912 | 69.813 | 105.237 | 42.7% |
| `rich` 多样式与真彩混排 | 93.148 | 156.242 | 126.924 | 67.7% |
| `wrap` 超宽长行换行 | 83.957 | 121.016 | 221.714 | 44.1% |

8 组真实 PTY 新版均提升，`ansi`、`unicode` 与 `rich` 三组超过 zoot，`wrap` 长行换行仍最落后。

### 无窗口基准

使用 `cargo test --release --locked --bin xt bench:: -- --ignored --nocapture` 在 `taskset` CPU 2 上轮换 9 轮，每项 2 次预热、7 次采样，8 项 checksum 一致，单位为 ns/op。

| 场景 | 旧 xt | 新 xt |
| --- | ---: | ---: |
| log_ascii_256 | 15303 | 9769 |
| log_ansi_256 | 98074 | 53444 |
| log_unicode_256 | 103957 | 24250 |
| resize_5000_short | 3277 | 485 |
| render_static_120x36 | 299 | 298 |
| render_edit_single_cell | 9110 | 8855 |
| render_unicode_repeat | 1583810 | 1586474 |
| render_image_256x256 | 124335 | 118357 |

`resize_5000_short` 为连续调宽、历史未变，初次或变更后仍需扫描，含重排另计。log 与 resize 改善明显，render_static 与 render_unicode_repeat 基本持平，render_edit 与 render_image 小幅改善。

### 第四阶段 RSS 样本

独立样本使用常用字体环境、完整浮动窗口 976×808、tty raw Python 输出 10000 行。启动 0.27s 确认标题 `ready` 后执行 `ps -o rss=`，每个程序 5 次取中位数，单位为 KiB。

| 数据 | 旧 xt | 新 xt | Zig zoot |
| --- | ---: | ---: | ---: |
| 短行 12345 | 30404 | 30300 | 25588 |
| 同脚本 ansi | 38996 | 37748 | 27248 |
| 同脚本 unicode | 43832 | 35300 | 30316 |

新版 RSS 均低于旧版，unicode 降幅更明显，但仍高于 zoot。RSS 包含共享页面和字体，无法单独反映堆占用或峰值内存。

## 第五阶段独立快照

2026-12-20 第五阶段独立时间快照。Linux，Intel Core i7-12700H，headless Sway 1.12 + Pixman，1920×1080 scale 1。
旧 xt 为 3746385，新 xt 为 4dc8463，两版均以 Rust stable 1.100.1 和原生 `cargo build --locked --release` 从独立源码按同条件构建。zoot 为 Zig 0.17.1、提交 98dcfdc 的 ReleaseFast。

### PTY 吞吐

使用以下命令，轮换三个程序顺序跑 9 轮，每轮 1 次预热、9 次实测取中位数，再取 9 轮中位数。三者均报告 120×36 与像素 1200×828，每组约 1 MiB。计时从写入开始，到收到光标位置查询回复为止，不包含等待画面显示的时间。

```sh
taskset -c 2 python3 scripts/bench-pty.py --extended "$OLD_XT" "$NEW_XT" "$ZOOT"
```

下表旧 xt、新 xt、zoot 三列吞吐量单位为 MiB/s，`xt 变化` 为新 xt 相对旧 xt 的百分数。

| 场景 | 旧 xt | 新 xt | zoot | xt 变化 |
| --- | ---: | ---: | ---: | ---: |
| `ascii` 普通日志 | 352.385 | 358.480 | 423.351 | +1.7% |
| `ansi` 彩色日志 | 163.719 | 161.708 | 138.064 | -1.2% |
| `unicode` 整行中文 | 276.631 | 290.025 | 209.743 | +4.8% |
| `short` 多条短行 | 122.361 | 126.604 | 125.064 | +3.5% |
| `mixed` 中英数字混排 | 140.575 | 228.108 | 185.141 | +62.3% |
| `emoji` 表情和组合符 | 73.403 | 98.950 | 105.588 | +34.8% |
| `rich` 多样式与真彩混排 | 156.314 | 160.663 | 136.668 | +2.8% |
| `wrap` 超宽长行换行 | 128.079 | 212.109 | 221.604 | +65.6% |

新版在 `wrap`、`mixed` 与 `emoji` 提升明显，`ansi` 为 -1.2%。`short` 新 xt 126.604 对 zoot 125.064，领先微弱。普通 ASCII、表情和超宽换行的吞吐量仍低于 zoot。

### 无窗口基准

两版均使用新版 `src/bench.rs`，旧版仅替换测试文件。在 release 下绑定 CPU 2，轮换 9 轮，每项 2 次预热、7 次测量取中位数，11 项校验值一致。下表为耗时，单位为 ns/op。

```sh
taskset -c 2 cargo test --release --locked --bin xt bench:: -- --ignored --nocapture
```

| 场景 | 旧 xt | 新 xt |
| --- | ---: | ---: |
| log_ascii_256 | 10237 | 9420 |
| log_ansi_256 | 55738 | 54766 |
| log_unicode_256 | 22073 | 21851 |
| log_mixed_256 | 57228 | 18469 |
| log_emoji_256 | 164971 | 114613 |
| log_wrap_256 | 292254 | 161701 |
| resize_5000_short | 472 | 496 |
| render_static_120x36 | 301 | 309 |
| render_edit_single_cell | 8899 | 8806 |
| render_unicode_repeat | 1634701 | 1659513 |
| render_image_256x256 | 122775 | 120102 |

`log_mixed_256`、`log_emoji_256` 与 `log_wrap_256` 耗时下降，`resize_5000_short` 为 472 到 496 ns/op（+24 ns）。`render_static_120x36` 与 `render_unicode_repeat` 没有改善，其余多为小幅变化。

### 第五阶段 RSS 样本

独立样本沿用原有字体环境、976×808 浮动窗口，Python 子进程将终端切到 raw 模式后写入数据。每次输出 10000 条 CRLF 逻辑行，首组为 12345，其它组取同名脚本样本循环至 10000 条，超宽行会自动换成更多物理行。启动 0.27s 确认标题 `ready` 后执行 `ps -o rss=`，每个程序独立启动 5 次取中位数，单位为 KiB，含共享页面与字体。

| 数据 | 旧 xt | 新 xt | zoot | xt 变化 |
| --- | ---: | ---: | ---: | ---: |
| 12345 固定短行 | 30176 | 30128 | 25564 | -0.2% |
| 同脚本 ansi | 37540 | 37760 | 27216 | +0.6% |
| 同脚本 unicode | 35084 | 35292 | 30288 | +0.6% |
| 同脚本 mixed | 44320 | 35156 | 30252 | -20.7% |
| 同脚本 emoji | 46400 | 44004 | 37256 | -5.2% |
| 同脚本 wrap | 53056 | 40956 | 31276 | -22.8% |

短行、彩色与中文三组 xt 变化很小，混排、表情与长行下降较明显。zoot 六组均低于新 xt。
