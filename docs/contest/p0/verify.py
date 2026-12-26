"""Replay the two P0 boots. No guest is started and paths in the logs are never opened."""
import argparse
import csv
import hashlib
import re
import runpy
import shlex
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent
V = runpy.run_path(str(ROOT.parent / "verify_evidence.py"))
require = V["require"]
SOURCE = "8c7db1957dd056c141322cb84e442fb6de1c8753"
TREE = "6b787fee8fbd446117d23feabab045bd870028bc"
SUITES = ["basic", "ltp", "netperf"]
CASES = "fork01:60,waitid10:60,clock_nanosleep04:90,setitimer01:180,nanosleep01:180"
ARCHES = {"rv": "riscv64", "la": "loongarch64"}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def validate_output(text, arch):
    require(text.count("All test suites completed!") == 1
            and text.index("[reaper] final sweep:") < text.index("All test suites completed!")
            and not re.search(r"timed out after|Test timeouted|watchdog expired", text, re.I),
            arch + " termination")
    pairs = re.findall(
        r"^\[test_runner\] (\S+): session=(\d+) initial_live_tasks=(\d+) sigkill_queued=(\d+) remaining_pcbs=0\n"
        r"\[SUITE-CLEANUP\] \1 session=\2 remaining=0$", text, re.M)
    expected = [case for abi in ("glibc", "musl")
                for case in [*V["BASIC"], *V["LTP"], "netperf-" + abi]]
    require([p[0] for p in pairs] == expected and len(set(p[1] for p in pairs)) == 76
            and text.count("[SUITE-CLEANUP]") == 76, arch + " session/cleanup")
    for abi in ("glibc", "musl"):
        group = f"netperf-{abi}"
        script = text.split(f"START {group} ####")[-1].split(f"END {group} ####")[0]
        rates = []
        for name in V["NET"]:
            part = script.split(f"====== netperf {name} begin ======\n")[1].split("======")[0]
            width = {"UDP_STREAM": (6, 4), "TCP_STREAM": (5,)}.get(name, (6,))
            data = [line.split() for line in part.splitlines()
                    if line.lstrip().startswith("65536 ") and len(line.split()) > 2]
            require(tuple(map(len, data)) == width, group + "/" + name + " missing samples")
            for row in data:
                duration = row[2] if name == "UDP_STREAM" and len(row) == 6 else row[1] if len(row) == 4 else row[-2]
                require(all(re.fullmatch(r"\d+(?:\.\d+)?", x) and float(x) > 0
                            for x in (duration, row[-1])), group + "/" + name + " invalid sample")
            rates.append(name + "=" + "/".join(row[-1] for row in data))
        killed = next(row[3] for row in pairs if row[0] == group)
        print(arch, abi, "basic 32/32, LTP 5/5 (36 TPASS), netperf 5/5, netperf SIGKILL queued",
              killed, *rates)


def check(path, key, row, frozen):
    arch = ARCHES[key]
    def read(name):
        return (path / name).read_text(encoding="utf-8")
    ctx = dict(line.split("=", 1) for line in read("context.txt").splitlines())
    require((ctx["arch"], ctx["source"], ctx["tree"], ctx["qemu"], ctx["host_timeout_seconds"]) ==
            (arch, SOURCE, TREE, "QEMU emulator version 10.0.2", "330"), arch + " runtime")
    require(read("host-status.txt").strip() == read("build.exit").strip() == "0", arch + " exit")
    fields = [line.split(None, 1) for line in read("input.sha256").splitlines()]
    require([p for _, p in fields] == [ctx["kernel"], ctx["run_disk"]]
            and read("input.sha256") == read("output.sha256"), arch + " input identities")
    kernel, disk = [v for v, _ in fields]
    require(disk == row["disk_sha256"] and re.fullmatch("[a-f0-9]{64}", kernel), arch + " kernel/disk")
    command = shlex.split(read("qemu-effective-argv.txt"))
    is_rv = key == "rv"
    devices = (["virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0", "virtio-net-device,netdev=net"]
               if is_rv else ["virtio-blk-pci,drive=x0", "virtio-net-pci,netdev=net0"])
    require([command[i+1] for i, arg in enumerate(command) if arg == "-device"] == devices,
            arch + " virtio devices")
    net = "net" if is_rv else "net0"
    serial = PurePosixPath(ctx["kernel"]).with_name("serial.log")
    for opt, value in (("-serial", "file:" + str(serial)),
                       ("-netdev", f"user,id={net},restrict=on"), ("-kernel", ctx["kernel"]), ("-smp", "1"), ("-m", "1G"), ("-machine", "virt"),
                       ("-drive", "file=" + ctx["run_disk"] + ",if=none,format=raw,id=x0")):
        require(command.count(opt) == 1 and command[command.index(opt) + 1] == value, arch + " " + opt)
    require(Path(command[0]).name == "qemu-system-" + arch and command.count("-snapshot") == 1, arch + " boot options")
    deps = read("compiled-env.txt").splitlines()
    for var, val in (("TEST_ABI", "both"), ("TEST_SUITES", ",".join(SUITES)), ("LTP_CASES", CASES)):
        require("# env-dep:ALVENX_" + var + "=" + val in deps, arch + " " + var)
    raw = (path / "serial.log").read_bytes()
    text = re.sub(r"\x1b\[[0-9;]*m", "", raw.decode("utf-8")).replace("\r", "")
    if frozen:
        cleaned = ("\n".join(line.rstrip() for line in text.splitlines()) + "\n").encode()
        require(row["source"] == SOURCE and row["tree"] == TREE and row["host"] == "0"
                and row["start_utc"] == ctx["started_utc"] and row["end_utc"] == ctx["finished_utc"]
                and row["kernel_sha256"] == kernel and row["raw_serial_sha256"] == digest(raw)
                and row["text_sha256"] == digest(cleaned)
                and (path.parent != ROOT or cleaned == (ROOT / (key + ".txt")).read_bytes()), arch + " archive")
    V["check_run"](path, SUITES, 0, la=key == "la")
    for abi in ("glibc", "musl"):
        report = V["report"](abi, [path], multi_abi=True)
        require(not report["identity_incomplete"] and report["identity"] == {
            "source": SOURCE, "kernel_sha256": kernel, "image_sha256": disk}, arch + " report inputs")
    validate_output(text, arch)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--runs", type=Path, help="new run directory with rv/ and la/ records")
    mode.add_argument("--rebuild", action="store_true", help="verify the separate script rehearsal")
    args = parser.parse_args()
    archive = ROOT / "rebuild" if args.rebuild else ROOT

    def inventory(folder):
        with (folder / "runs.tsv").open(encoding="utf-8") as f:
            rows = list(csv.DictReader(f, delimiter="\t"))
        require([row["arch"] for row in rows] == list(ARCHES.values()), "inventory")
        return rows

    rows = inventory(archive)
    if args.rebuild:
        require([r["disk_sha256"] for r in rows] == [r["disk_sha256"] for r in inventory(ROOT)],
                "rebuild media differ from the original run")
    defaults = (archive / "defaults.sha256").read_text(encoding="utf-8").splitlines()
    require(defaults == [row["default_kernel_sha256"] + "  kernel-" + key
                         for key, row in zip(ARCHES, rows)], "default kernel digests")
    for key, row in zip(ARCHES, rows):
        for field in ("default_kernel", "kernel", "disk", "raw_serial", "text"):
            require(re.fullmatch("[a-f0-9]{64}", row[field + "_sha256"] or ""), key + " invalid " + field)
        check((args.runs or archive) / key, key, row, args.runs is None)
    print("P0 records passed. Both boots ended with only init. No kernel or disk file was read.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, IndexError, TypeError) as error:
        raise SystemExit(f"P0 rejected: {error}") from error
