# 性能记录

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
