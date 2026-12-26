# 12 月 21 日集成复核材料

[当前验收](../../p0/README.md) · [历史正文](../../review-4528038.md) · [本批运行与摘要](runs.json)

本批共 12 份串口，归档于文档提交 `45280383f94065582852dc60e76a3d6157a27469`。本批与双架构统一验收使用各自的内核、镜像和命令。

| 版本 | 源码身份 | 用途 |
| --- | --- | --- |
| D | `ec337ec65654613f74b878e4ce6de443497b25e6` | 联调时的基线与龙芯网络对照 |
| N | `0adefbc8d0de19aa330e5fb8bd21e80ff759613d`，树 `4445130b8756531b9f9511e26f5b21569261ccfd` | 龙芯系统调用中断与 TCP 短写修复，EXT4 实验对照 |
| E | `8c7db1957dd056c141322cb84e442fb6de1c8753`，树 `6b787fee8fbd446117d23feabab045bd870028bc` | N 加 EXT4 定位及范围读 |

完整提交、实际内核和镜像的 SHA-256，以及宿主退出值均在 `runs.json`。串口 `.txt` 只移除了 ANSI 颜色并统一换行，保留原始字节的摘要。原始串口与可阅读串口分别计算摘要。

| 运行 | 可核对的事实 |
|---|---|
| 龙芯 D [基线](baseline-1.txt) | glibc basic 32 项通过，UDP_STREAM 控制连接失败，TCP_STREAM 开始后宿主超时退出 124，未运行 musl。 |
| 龙芯 N [第一轮](candidate-1.txt) / [第二轮](candidate-2.txt)，E [第一轮](ext4-1.txt) / [第二轮](ext4-2.txt) | 每轮双目录合计 basic 64/64、netperf 10/10，宿主退出 0，终场仅 init。N 第二轮和 E 第一轮的 musl 网络均由 runner 向 1 个任务发出 SIGKILL 后清零。这些记录无法单独区分系统调用中断和 TCP 短写两项改动的作用。 |
| RV64 N、E 共六轮与 [E 未写入区段](pread-unwritten.txt) | 仅执行 glibc 的 `perf_probe`。musl 目录缺少 `basic/run-all.sh`。七轮均完成探针，宿主退出 0。部分文本保留启动时的空字节，按文本查找可用 `grep -a`。 |

本批五轮龙芯共用的盘 SHA-256 为 `ae3d452759d3b79453dcc90766b473291ccac6fa77925b3b7c07e24b28624f30`，与[历史附录第 9.1 节](../../appendix.md)的 `9b6ad5b4…` 不同。D 的两组历史 UDP 超时另见[早期清单](../runs.tsv)。

## 重建源码与运行龙芯原盘测例

以下命令从含本文的仓库根目录执行，需完整的 D 提交对象。准备 `LA_IMAGE` 为本批镜像的绝对路径。在新建的临时工作树中从 D 应用[源码差异](kernel-update.patch)，核对 E 的树，再运行测试。

```bash
set -eu
inputs="$PWD/docs/contest/evidence/integration"
trial=$(mktemp -d)
git worktree add --detach "$trial/src" ec337ec65654613f74b878e4ce6de443497b25e6
cd "$trial/src"
git apply --index "$inputs/kernel-update.patch"
test "$(git write-tree)" = 6b787fee8fbd446117d23feabab045bd870028bc
export ALVENX_TEST_ABI=both ALVENX_TEST_SUITES=basic,netperf RUNNER_ONLY=
make kernel-la
sha256sum kernel-la "${LA_IMAGE:?}"
status=0
timeout --kill-after=4s 85s qemu-system-loongarch64 \
  -machine virt -kernel kernel-la -m 1G -smp 1 \
  -display none -serial stdio -monitor none \
  -drive "file=$LA_IMAGE,if=none,format=raw,id=x0" -device virtio-blk-pci,drive=x0 \
  -device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
  -no-reboot -rtc base=utc -snapshot > serial.log 2>&1 || status=$?
printf '%s\n' "$status" > host-status.txt
test "$status" -eq 0
```

使用 QEMU 10.0.2。若发行版将机器模块和固件拆成独立包，按安装路径配置 `QEMU_MODULE_DIR` 和 `-L`。`LA_IMAGE` 指向队内原盘组合镜像。逐次保留宿主退出值、每项结束标记及最终清场。运行清单里的摘要用于识别本轮输入。

## 重跑 RV64 范围读探针

以 N、E 分别编译 `ALVENX_TEST_ABI=both ALVENX_TEST_SUITES=basic make kernel-rv`。N 可以从 D 应用 [网络补丁](network-update.patch) 重建。使用 QEMU 8.2.2 和同一张含 12 MiB 稀疏文件的只读 EXT4 探针盘，单核 1 GiB，保留 `-icount shift=1,align=off,sleep=off`。在各自独立、干净的工作树中编译内核，`inputs` 指向本文所在目录的绝对路径，`RV_BUSYBOX` 指向 RV64 原盘的 BusyBox。以下 Bash 脚本在空目录中执行一次。不同 mkfs 版本或 inode 布局会改变散列，复测的两侧共用一次构建所得镜像。

```bash
set -eu
mkdir -p fixture/{glibc,musl}/basic
install -m 755 "${RV_BUSYBOX:?}" fixture/glibc/busybox
install -m 755 fixture/glibc/busybox fixture/musl/busybox
riscv64-linux-gnu-gcc -O2 -static "${inputs:?}/perf.c" -o fixture/glibc/basic/perf_probe
printf 'tests="perf_probe"\n' > fixture/glibc/basic/run-all.sh
python3 - <<'PY'
from pathlib import Path
stride = 32768
with Path("fixture/range-data").open("wb") as image:
    image.truncate(12 * 1024 * 1024)
    for i in range(12 * 1024 * 1024 // stride):
        image.seek(i * stride)
        image.write(bytes([1 + i % 251]) * 4096)
PY
truncate -s 32M fixture.ext4
mke2fs -q -F -b 4096 -t ext4 -d fixture fixture.ext4
export FS_IMG="$PWD/fixture.ext4"
sha256sum "$FS_IMG"
```

在六个独立运行目录中分别执行下一段。保留同一 `FS_IMG`，用绝对路径 `KERNEL_RV` 选择 N 或 E 的构建产物，各运行三轮。

```bash
set -eu
sha256sum "${KERNEL_RV:?}" "${FS_IMG:?}"
status=0
timeout --kill-after=4s 65s qemu-system-riscv64 \
  -machine virt -kernel "$KERNEL_RV" -m 1G -smp 1 -bios default -nographic \
  -drive "file=$FS_IMG,if=none,format=raw,id=x0" -device virtio-blk-device,drive=x0 \
  -device virtio-net-device,netdev=net -netdev user,id=net \
  -no-reboot -rtc base=utc -snapshot -icount shift=1,align=off,sleep=off > serial.log 2>&1 || status=$?
printf '%s\n' "$status" > host-status.txt
test "$status" -eq 0
```

确认 `PERF_CHECKS_OK`、探针退出 0 和串口末尾的正常完成。另取输入镜像副本，使用 `debugfs -w -R 'fallocate /range-data 1794 1794' fixture-unwritten.ext4` 构造未写入 extent，观察 E 对分配未写块的零值读回。本次计时采用普通稀疏盘，未写入 extent 独立判定。

[探针](perf.c#L48-62)的计时区间含 16 次 4 KiB 读取及逐字节核验，跨边界、文件尾及未写区段等五次额外检查位于计时区间之外。六轮普通稀疏盘的中位数从 N 的 915.1801 ms 降至 E 的 10.3417 ms，表示本组 QEMU 指令计时下的虚拟耗时。第七轮使用独立镜像，验证读取内容，不纳入中位数。

离线验证从含本文的仓库根目录执行 `python3 -B docs/contest/verify_evidence.py`。
