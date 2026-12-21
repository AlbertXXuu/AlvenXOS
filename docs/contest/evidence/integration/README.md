# 12 月 21 日集成复核材料

[返回设计报告](../../design-report.md) · [逐批运行与摘要](runs.json)

| 版本 | 源码身份 | 用途 |
| --- | --- | --- |
| D | `ec337ec65654613f74b878e4ce6de443497b25e6` | 已发布的主线与龙芯网络对照 |
| N | `0adefbc`，树 `4445130b8756531b9f9511e26f5b21569261ccfd` | 龙芯系统调用中断与 TCP 短写修复，EXT4 实验对照 |
| E | `8c7db1957dd056c141322cb84e442fb6de1c8753`，树 `6b787fee8fbd446117d23feabab045bd870028bc` | N 加 EXT4 定位及范围读 |

完整提交、实际内核和镜像的 SHA-256，以及宿主退出值均在 `runs.json`。串口 `.txt` 只移除了 ANSI 颜色并统一换行，保留原始字节的摘要。原始串口与可阅读串口分别计算摘要。

## 重建源码与运行龙芯原盘测例

在临时检出中以 D 为起点。将绝对路径下的补丁应用到索引，然后检查 Git 树。补丁即 E 与 D 的源码差异。

```bash
git checkout --detach ec337ec65654613f74b878e4ce6de443497b25e6
git apply --index /path/to/kernel-update.patch
test "$(git write-tree)" = 6b787fee8fbd446117d23feabab045bd870028bc
export ALVENX_TEST_ABI=both ALVENX_TEST_SUITES=basic,netperf RUNNER_ONLY=
make kernel-la
sha256sum kernel-la "$LA_IMAGE"
timeout --kill-after=4s 85s qemu-system-loongarch64 \
  -machine virt -kernel kernel-la -m 1G -smp 1 \
  -display none -serial stdio -monitor none \
  -drive "file=$LA_IMAGE,if=none,format=raw,id=x0" -device virtio-blk-pci,drive=x0 \
  -device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
  -no-reboot -rtc base=utc -snapshot > serial.log 2>&1
```

使用 QEMU 10.0.2。若发行版将机器模块和固件拆成独立包，按安装路径配置 `QEMU_MODULE_DIR` 和 `-L`。`LA_IMAGE` 指向队内原盘组合镜像。逐次保留宿主退出值、每项结束标记及最终清场。运行清单里的摘要用于识别本轮输入。

## 重跑 RV64 范围读探针

以 N、E 分别编译 `ALVENX_TEST_ABI=both ALVENX_TEST_SUITES=basic make kernel-rv`。N 可以从 D 应用 [网络补丁](network-update.patch) 重建。使用 QEMU 8.2.2 和同一张含 12 MiB 稀疏文件的只读 EXT4 探针盘，单核 1 GiB，保留 `-icount shift=1,align=off,sleep=off`。以下脚本根据公开原盘的 BusyBox 和本目录的探针源码重建等形状的输入镜像。不同 mkfs 版本或 inode 布局会改变散列，复测的两侧共用一次构建所得镜像。

```bash
mkdir -p fixture/{glibc,musl}/basic
install -m 755 /path/to/riscv64/busybox fixture/glibc/busybox
install -m 755 fixture/glibc/busybox fixture/musl/busybox
riscv64-linux-gnu-gcc -O2 -static perf.c -o fixture/glibc/basic/perf_probe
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
FS_IMG=fixture.ext4
timeout --kill-after=4s 65s qemu-system-riscv64 \
  -machine virt -kernel kernel-rv -m 1G -smp 1 -bios default -nographic \
  -drive "file=$FS_IMG,if=none,format=raw,id=x0" -device virtio-blk-device,drive=x0 \
  -device virtio-net-device,netdev=net -netdev user,id=net \
  -no-reboot -rtc base=utc -snapshot -icount shift=1,align=off,sleep=off > serial.log 2>&1
```

确认 `PERF_CHECKS_OK`、探针退出 0 和串口末尾的正常完成。另取输入镜像副本，使用 `debugfs -w -R 'fallocate /range-data 1794 1794' fixture-unwritten.ext4` 构造未写入 extent，观察 E 对分配未写块的零值读回。本次计时采用普通稀疏盘，未写入 extent 独立判定。

离线验证从文档分支根目录执行 `python3 -B docs/contest/verify_evidence.py`。
