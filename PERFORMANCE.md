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
