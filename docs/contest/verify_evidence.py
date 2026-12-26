"""Replay the historical 4528038 archive or verify D LoongArch LTP records and files. Never starts QEMU."""
import argparse
import csv
import hashlib
import json
import re
import runpy
import tempfile
from decimal import Decimal
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parent
EVIDENCE = ROOT / "evidence"
TOOLS = ROOT.parents[1] / "compat/tools"
report = runpy.run_path(str(TOOLS / "rv64-suite-report.py"))["build_report"]
BASIC = [l.strip() for l in (TOOLS / "arch-baseline.tsv").read_text().splitlines()
         if l.strip() and not l.startswith("#")]
LTP = {"fork01": 2, "waitid10": 5, "clock_nanosleep04": 4, "setitimer01": 18, "nanosleep01": 7}
NET = ["UDP_STREAM", "TCP_STREAM", "UDP_RR", "TCP_RR", "TCP_CRR"]


def require(ok, message):
    if not ok:
        raise ValueError(message)


SLEEP_PLAN = [(1000, 500), (2000, 500), (5000, 300), (10000, 100),
              (25000, 50), (100000, 10), (1000000, 2)]


def sleep_samples(text, label):
    """Pair each requested duration with its own median and verdict."""
    chunks = text.split("nanosleep() sleeping for ")[1:]
    values = []
    require(len(chunks) == len(SLEEP_PLAN), label + " duration count")
    for chunk, (us, n) in zip(chunks, SLEEP_PLAN):
        require(chunk.startswith(f"{us}us {n} iterations,"), label + f" expected {us}us x {n}")
        med = re.findall(r"median (\d+)us", chunk)
        results = re.findall(r"^tst_timer_test\.c:\d+: (TPASS|TFAIL): (.+)$", chunk, re.M)
        require(len(med) == len(results) == 1, label + " missing or repeated median/verdict")
        verdict, msg = results[0]
        if verdict == "TPASS":
            require(msg == "Measured times are within thresholds", label + " unexpected verdict")
        values.append((int(med[0]), verdict))
    return values


def check_assertions(block, name, label):
    """Frozen 20240524 LTP output. Ignore changing PIDs, not assertion identities."""
    passed = re.findall(r"^(\w+)\.c:\d+: TPASS: (.+)$", block, re.M)
    source = "tst_timer_test" if name == "nanosleep01" else name
    require(len(passed) == block.count("TPASS:") == LTP[name]
            and all(src == source for src, _ in passed), label + " assertion count/source")
    msgs = [msg for _, msg in passed]
    if name == "fork01":
        require(msgs[0] == "correct child status returned 42"
                and re.fullmatch(r"child_pid == pid \([1-9]\d*\)", msgs[1]), label + " child")
    elif name == "waitid10":
        require(msgs[0] == "waitid(P_ALL, 0, infop, WEXITED) passed"
                and re.fullmatch(r"infop->si_pid == pidchild \([1-9]\d*\)", msgs[1])
                and msgs[2:] == ["infop->si_status == SIGFPE (8)", "infop->si_signo == SIGCHLD (17)",
                                 "infop->si_code == CLD_DUMPED (3)"], label + " siginfo")
    elif name == "clock_nanosleep04":
        events = re.findall(r"^clock_nanosleep04\.c:\d+: (?:TINFO: Testing variant|TPASS): (.+)$",
                            block, re.M)
        clocks = ["clock_nanosleep(2) passed for clock CLOCK_" + c for c in ("MONOTONIC", "REALTIME")]
        require(events == ["vDSO or syscall with libc spec", *clocks,
                           "syscall with old kernel spec", *clocks], label + " clock variants")
    elif name == "setitimer01":
        setup = ["sys_setitimer(tc->which, value, NULL) passed",
                 "sys_setitimer(tc->which, value, ovalue) passed",
                 "ovalue->it_interval.tv_sec == time_sec (19)",
                 "ovalue->it_interval.tv_usec == time_usec (30000)"]
        for i, sig in enumerate(("SIGALRM", "SIGVTALRM", "SIGPROF")):
            require(msgs[6*i:6*i+6] == [*setup, setup[0], "Child received signal: " + sig],
                    label + " " + sig)
    elif name == "nanosleep01":
        require(all(v == "TPASS" for _, v in sleep_samples(block, label)), label + " timing")


def check_identity(text, la, suites):
    arch, runner = ("loongarch64", "LoongArch64") if la else ("riscv64", "RV64")
    require(re.findall(r"^arch = (.*)$", text, re.M) == [arch], "wrong or missing boot architecture")
    # Tie each declaration to its own first group, not just to two lines anywhere in the log.
    actual = [line for line in text.splitlines() if "original disk suite" in line
              or line.startswith("#### OS COMP TEST GROUP ")]
    expected = []
    for abi in ("glibc", "musl"):
        expected.append(f'[test_runner] {runner} original disk suite ABI={abi} '
                        f'filter=Some("{",".join(suites)}")')
        for suite in suites:
            # netperf prints nested runner and disk-script group banners.
            for event in ("START", "END"):
                expected += [f"#### OS COMP TEST GROUP {event} {suite}-{abi} ####"] * (
                    2 if suite == "netperf" else 1)
    require(actual == expected, "architecture, ABI, suite filter or group sequence")
    require(text.count("[test_runner] all suites completed.") == 1
            and text.count("[reaper] final sweep:") == 1, "missing or repeated termination")


def check_ltp(lines, name, label):
    """Validate one runner record, including the framing consumed by the public parser."""
    require(lines[0] == f"RUN LTP CASE {name}", label + " missing RUN")
    require(lines.count("Summary:") == 1, label + " summary header")
    pos = lines.index("Summary:")
    check_assertions("\n".join(lines[1:pos]), name, label)
    counts = [line.split() for line in lines[pos+1:pos+6]]
    require(counts == [["passed", str(LTP[name])], ["failed", "0"], ["broken", "0"],
                       ["skipped", "0"], ["warnings", "0"]], label + " contiguous summary")
    # Check raw and structured cleanup against the same session, in order.
    tail = lines[pos+6:]
    require(len(tail) == 4, label + " unexpected footer")
    runner = re.fullmatch(rf"\[test_runner\] {name}: session=(\d+) .*remaining_pcbs=0", tail[0])
    require(runner and tail[1] == f"[SUITE-CLEANUP] {name} session={runner[1]} remaining=0",
            label + " session cleanup")
    require(tail[2:] == [f"FAIL LTP CASE {name} : 0", f"[SUITE-CASE] {name} status=pass exit=0"],
            label + " raw or structured exit")


def check_run(path, suites, status, *, la):
    """Require the frozen plan, assertion counts, host and guest termination."""
    require(status == 0, f"host exit {status}")
    text = (path / "serial.log").read_text(encoding="utf-8")
    text = re.sub(r"\x1b\[[0-9;]*m", "", text).replace("\r", "")
    require("ext4 mounted successfully" in text and "PID 1 ready" in text, "root or init")
    require(not re.search(r"\b(TFAIL|TBROK|TWARN|TCONF):|panicked at|cleanup incomplete", text),
            "negative guest verdict")
    check_identity(text, la, suites)
    lines = text.split("\n")
    if "ltp" in suites:
        markers = [s.strip() for s in lines if s.strip().startswith(
            ("RUN LTP CASE", "FAIL LTP CASE", "Summary:"))]
        require(markers == [item for name in LTP for item in
                            (f"RUN LTP CASE {name}", "Summary:", f"FAIL LTP CASE {name} : 0")] * 2,
                "extra, missing or reordered LTP markers")
    for abi in ("glibc", "musl"):
        data = report(abi, [path], multi_abi=True)
        run = data["runs"][0]
        sweep = run["final_sweep"]
        require(run["runner_completed"] and sweep and sweep["pcbs_left_including_init"] == 1
                and sweep["line"] > run["runner_completed"]["line"], "final sweep")
        for suite in suites:
            key = f"{suite}-{abi}"
            group = data["groups"][key]
            cases = group["cases"]
            plan = {"basic": BASIC, "ltp": list(LTP), "netperf": NET}[suite]
            require(list(cases) == plan and group["ended"] and not group["unclosed_runs"], key)
            require(group["cleanup"] and all(c["remaining"] == 0 for c in group["cleanup"]),
                    key + " cleanup")
            if suite == "netperf":
                require([x["exit_code"] for x in group["shell_exits"]] == [0], key + " shell")
                segment = text.split("START " + key + " ####")[-1].split("END " + key + " ####")[0]
                events = re.findall(r"^====== netperf (\S+) (.+) ======$", segment, re.M)
                require(events == [(n, e) for n in NET for e in ("begin", "end: success")],
                        key + " network order")
            else:
                require([c["case"] for c in group["cleanup"]] == plan, key + " cleanup order")
            for name, case in cases.items():
                label = key + "/" + name
                require(case["status"] == "pass" and len(case["planned"]) == 1
                        and len(case["result_history"]) == 1, label)
                if suite == "netperf":
                    continue
                require(len(case["started"]) == 1 and case["exit_code"] == 0, label + " exit")
                start, end = case["started"][0]["line"], case["result_history"][0]["line"]
                require(group["start"][0]["line"] < start < end < group["end"][0]["line"]
                        < run["runner_completed"]["line"], label + " ordering")
                if suite == "ltp":
                    require(case["ltp_result"]["status"] == "pass", label + " subtests")
                    check_ltp(lines[start:end], name, label)


def table(markdown, header, size=7):
    marker = "| " + header + " |"
    require(markdown.count(marker) == 1, header + " missing or ambiguous table header")
    lines = markdown.split(marker, 1)[1].splitlines()[2:]
    rows = []
    for line in lines:
        if not line.startswith("|"):
            break
        rows.append([cell.strip() for cell in line.strip("|").split("|")])
    require(len(rows) == size, header + " table")
    return rows


def check_history(logs):
    """Recompute the data behind figures 9 and 14, including failed observations."""
    doc = (ROOT / "review-4528038.md").read_text(encoding="utf-8")
    rows = table(doc, "请求 ms | 样本数 | B RV64 中位数 ms | B 龙芯中位数 ms | C 重装后龙芯中位数 ms | B 龙芯 | C 龙芯")
    for col, key in enumerate(("rv-period", "la-period", "la-rearm"), 2):
        observed = sleep_samples(logs[key], key)
        for i, (us, verdict) in enumerate(observed):
            row = rows[i]
            require((int(row[0]) * 1000, int(row[1])) == SLEEP_PLAN[i]
                    and Decimal(row[col]) * 1000 == us
                    and verdict == ("TPASS" if col == 2 else row[col + 2]), key + " table mismatch")
        print("SLEEP", key, sum(v == "TPASS" for _, v in observed), "/ 7")
    first = logs["la-first"]
    require("[SUITE-CASE-START] setitimer01" in first and "[SUITE-CASE] setitimer01" not in first
            and "final sweep" not in first, "la-first timeout evidence")
    print("TIMEOUT (recorded failure) la-first setitimer01")

    rows = table(doc, "测点 | glibc 优化前 | glibc 优化后 | 变化 | musl 优化前 | musl 优化后 | 变化")
    labels = ["readers", "re-readers", "random readers", "reverse readers",
              "stride readers", "freaders", "pread readers"]
    names = ["顺序读", "重读", "随机读", "逆序读", "跨步读", "fread", "pread"]
    require([row[0] for row in rows] == names, "iozone labels")
    for col, abi in ((1, "glibc"), (4, "musl")):
        series = {}
        for version in ("baseline", "candidate"):
            for run in (1, 2):
                text = logs[f"io-{version}-{run}"]
                section = text.split("START iozone-" + abi)[1].split("END iozone-" + abi)[0]
                groups = re.findall(r"Parent sees throughput for\s+4 (.*?)\s*=\s*([\d.]+) kB/sec\n"
                                    r"\s*Min throughput per process\s*=\s*([\d.]+) kB/sec\n"
                                    r"\s*Max throughput per process\s*=\s*([\d.]+) kB/sec",
                                    section)
                reads = [(label, Decimal(total), Decimal(peak), Decimal(low))
                         for label, total, low, peak in groups if label in labels]
                require([r[0] for r in reads] == labels, abi + " missing iozone measurement")
                series[version, run] = reads
        def abba(index, field):
            return [series[key][index][field] for key in (
                ("baseline", 1), ("candidate", 1), ("candidate", 2), ("baseline", 2))]

        def both_higher(field):
            return sum(b > a and c > d for a, b, c, d in
                       (abba(i, field) for i in range(len(labels))))

        positives = (both_higher(2), both_higher(1))
        require(positives == ((7, 6) if abi == "glibc" else (3, 2)), abi + " paired directions")
        print("ABBA", abi, "higher in both pairs (peak, total)", positives)
        if abi == "musl":
            metrics = [("重读最高", 1, 2), ("重读最低", 1, 3), ("重读合计", 1, 1), ("fread 合计", 5, 1)]
            for row, (title, index, field) in zip(table(doc, "musl 指标 | 原 1 | 优 1 | 优 2 | 原 2 | 第一对 | 第二对 | 汇总", 4), metrics):
                a, b, c, d = abba(index, field)
                ratios = (b/a, c/d, median((b, c))/median((a, d)))
                require(row[0] == title and list(map(Decimal, row[1:5])) == [a, b, c, d]
                        and row[5:] == [f"{(r-1)*100:+.2f}%" for r in ratios], title + " paired data")

        changes = []
        for i, row in enumerate(rows):
            def pair(field):
                return [median(series[v, r][i][field] for r in (1, 2))
                        for v in ("baseline", "candidate")]
            before, after = pair(2)
            pct = (after / before - 1) * 100
            require([before, after] == [Decimal(n) for n in row[col:col+2]]
                    and round(pct, 2) == Decimal(row[col+2].removesuffix("%")), abi + " " + row[0])
            changes.append(pct)
            if abi == "musl" and labels[i] in ("re-readers", "freaders"):
                a, b = pair(1)
                print("PARENT", abi, labels[i], f"{(b/a-1)*100:+.2f}%")
        print("IOZONE", abi, "median of 7 peak changes", f"{median(changes):+.2f}%")


def check_excerpts():
    # These files contain selections, not full test sequences.
    found = set()
    with (EVIDENCE / "excerpts.tsv").open(encoding="utf-8") as f:
        for row in csv.DictReader(f, delimiter="\t"):
            name = row["file"]
            require(name in ("applications.txt", "vm-wait.txt", "timer-stop.txt") and name not in found, "excerpt ID")
            found.add(name)
            data = (EVIDENCE / name).read_bytes().replace(b"\r\n", b"\n")
            require(hashlib.sha256(data).hexdigest() == row["text_sha256"]
                    and len(re.findall(rb"^serial\.sha256  [0-9a-f]{64}$", data, re.M))
                    == int(row["sources"]), name + " excerpt")
            print("EXCERPT (digest only)", name)
    require(len(found) == 3, "missing excerpt")


REBUILDS = ("la-rebuilt", "la-rebuilt-2", "la-rebuilt-3")


def check_reboots(rows, logs):
    """Cross-check three distinct captures against one kernel and the 42 reported medians."""
    captures = [rows[name] for name in REBUILDS]
    for field in ("kernel_in", "disk_in"):
        require(len({run[field] for run in captures}) == 1, "rebuild " + field)
    for field in ("raw_serial_sha256", "text_sha256"):
        require(len({run[field] for run in captures}) == len(captures), "repeated " + field)
    report = (ROOT / "review-4528038.md").read_text(encoding="utf-8")
    values = table(report, "D 的请求 ms | glibc 1 | glibc 2 | glibc 3 | musl 1 | musl 2 | musl 3")
    for i, name in enumerate(REBUILDS):
        for j, abi in enumerate(("glibc", "musl")):
            group = logs[name].split(f"START ltp-{abi} ####")[1].split(f"END ltp-{abi} ####")[0]
            for row, plan, (us, _) in zip(values, SLEEP_PLAN, sleep_samples(group, name)):
                require(len(row) == 7 and int(row[0]) * 1000 == plan[0]
                        and Decimal(row[1 + i + j * len(REBUILDS)]) * 1000 == us,
                        f"{name} {abi} median at {plan[0]} us")


def check_network_table(log):
    """Compare the two measured streams (including both UDP sides) with the report."""
    rows = table((ROOT / "review-4528038.md").read_text(encoding="utf-8"), "D 的回环测点 | glibc | musl | 单位", 5)
    for i, abi in enumerate(("glibc", "musl"), 1):
        group = log.split(f"START netperf-{abi} ####")[-1].split(f"END netperf-{abi} ####")[0]
        for name, row in zip(NET, rows):
            sample = group.split(f"====== netperf {name} begin ======")[1].split("======")[0]
            rates = [l.split()[-1] for l in sample.splitlines()
                     if l.lstrip().startswith("65536") and "1.00" in l.split()]
            count = 2 if name == "UDP_STREAM" else 1
            units = "Mbit/s" if name.endswith("STREAM") else "次/秒"
            require(len(rates) == count and row[0].split()[0] == name
                    and row[i] == " / ".join(rates) and row[3] == units,
                    f"{abi} {name} throughput or unit")


def check_manifest(rows):
    """Bind the TSV to the run directories and input tables in appendix sections 9.1–9.3."""
    doc = (ROOT / "appendix.md").read_text(encoding="utf-8")
    disks = {tag: sha for tag, _, sha in table(doc, "盘 | 内容 | SHA-256", 4)}
    runs = {path.strip("`"): (label, disk, kernel, host)
            for label, disk, kernel, host, path in table(doc, "代码与用途", 28)}
    # Directory IDs distinguish same-version runs, including both network timeouts.
    batches = {
        "rv-basic": ("D", "发布/runs/check-dual-riscv64.vDxu4ZO2"),
        "la-basic": ("D", "发布/runs/check-dual-loongarch64.ogCag27s"),
        "rv-ltp-net": ("D", "发布/rv-ltp-net/run"),
        "la-ltp": ("D", "发布/la-ltp/run"),
        "la-rebuilt": ("D", "复建/run"),
        "la-rebuilt-2": ("D", "复建/run2"),
        "la-rebuilt-3": ("D", "复建/run3"),
        "la-net": ("D", "发布/la-net/run"),
        "la-net-musl": ("D", "发布/la-net-musl/run"),
        "rv-period": ("B", "组合/rv64-clock-musl/run"),
        "la-period": ("B", "组合/loongarch-clock-musl/run"),
        "la-first": ("C", "组合/loongarch-deadline-musl/run"),
        "la-rearm": ("C", "组合/loongarch-deadline-musl-rearm/run"),
    }
    expected = {}
    for name, (version, directory) in batches.items():
        label, disk, kernel, host = runs[directory]
        require(label.split(" · ")[0] == version, name + " appendix version")
        require(disk == ("LA" if name.startswith("la-") else "RV"), name + " appendix disk")
        expected[name] = (version, host, kernel, disks[disk])

    io = table(doc, "批次 | 优化前 e4dbb43 | 优化后 0efbdc4", 3)
    before, after = {label: (a, b) for label, a, b in io}["iozone"]
    for i in (1, 2):
        expected[f"io-baseline-{i}"] = ("e4dbb43", "0", before, disks["RV"])
        expected[f"io-candidate-{i}"] = ("0efbdc4", "0", after, disks["RV"])

    require(rows.keys() == expected.keys(), "archive inventory")
    for name, (version, host, kernel, disk) in expected.items():
        row = rows[name]
        require(row["version"] == version, name + " version")
        for field in ("raw_serial_sha256", "text_sha256"):
            require(re.fullmatch(r"[a-f0-9]{64}", row[field] or ""), f"{name} invalid {field}")
        status = "124" if name in ("la-net", "la-net-musl", "la-first") else "0"
        require(row["host"] == host == status, name + " host vs appendix")
        for key, digest in (("kernel", kernel), ("disk", disk)):
            require(re.fullmatch(r"`[a-f0-9]{64}`", digest)
                    and row[key + "_in"] == row[key + "_out"] == digest.strip("`"),
                    f"{name} {key} vs appendix")


def check_la_ltp(path, disk, expected):
    """Use only caller-selected files. The paths in sha256sum logs are labels, not inputs."""
    for phase in ("input", "output"):
        lines = (path / f"{phase}.sha256").read_text(encoding="utf-8").splitlines()
        require([line.split()[0] for line in lines if line.strip()] == expected,
                phase + " identity mismatch")
    check_run(path, ["ltp"], int((path / "host-status.txt").read_text()), la=True)
    for source, reference in ((path / "kernel-la", expected[0]), (disk, expected[1])):
        require(source.is_file(), f"missing file: {source}")
        digest = hashlib.sha256()
        with source.open("rb") as f:
            while block := f.read(1 << 20):
                digest.update(block)
        require(digest.hexdigest() == reference, f"file identity mismatch: {source}")


def check_integration():
    directory = EVIDENCE / "integration"
    # The historical branch is frozen. Bind source, kernel, disk and raw hashes
    # to its original manifest, even when the serial text still matches.
    manifest = (directory / "runs.json").read_bytes().replace(b"\r\n", b"\n")
    require(hashlib.sha256(manifest).hexdigest() ==
            "ed2b70971868ae41165b169020231cf098dff837ad10d2938b0ec6cb8a80bd91",
            "integration runs.json differs from 4528038")
    records = json.loads(manifest)
    rows = {row["name"]: row for row in records}
    network = ["baseline-1", "candidate-1", "candidate-2", "ext4-1", "ext4-2"]
    before = [f"pread-before-{i}" for i in (1, 2, 3)]
    after = [f"pread-after-{i}" for i in (1, 2, 3)]
    probes = before + after + ["pread-unwritten"]
    require(len(rows) == len(records) and set(rows) == set(network + probes), "integration run list")
    require(len({rows[name]["disk_sha256"] for name in network}) == 1, "LoongArch input disk")
    require(len({rows[name]["disk_sha256"] for name in before + after}) == 1, "EXT4 input disk")
    require(rows["pread-unwritten"]["disk_sha256"] != rows[after[0]]["disk_sha256"], "unwritten input disk")

    for name in network + probes:
        row = rows[name]
        log = (directory / f"{name}.txt").read_bytes().replace(b"\r\n", b"\n")
        require(hashlib.sha256(log).hexdigest() == row["serial_sha256"], name + " serial digest")
        text = log.decode("utf-8")
        complete = "All test suites completed!" in text
        require(complete == row["complete"], name + " completion record")
        if name == "baseline-1":
            require(row["exit"] == 124 and not complete and
                    "establish_control could not establish the control connection" in text and
                    "netperf UDP_STREAM end: fail" in text and
                    "netperf TCP_STREAM begin" in text and "netperf TCP_STREAM end" not in text and
                    "START basic-musl" not in text and
                    len(re.findall(r"^\[SUITE-CASE\] \S+ status=pass exit=0$", text, re.M)) == 32,
                    name + " recorded timeout")
        elif name in network:
            with tempfile.TemporaryDirectory() as tmp:
                (Path(tmp) / "serial.log").write_bytes(log)
                check_run(Path(tmp), ["basic", "netperf"], row["exit"], la=True)
            require(row["basic"] == [32, 32] and row["netperf"] == [5, 5] and
                    row["connection_refused"] == text.count("Connection refused") == 0,
                    name + " network totals")
            rate = re.findall(r"^\s+65536\s+65536\s+1000\s+\d+\.\d+\s+(\d+\.\d+)", text, re.M)
            require(rate == row["stream_mbps"], name + " TCP_STREAM throughput")
        else:
            samples = re.findall(r"^PERF ext4_pread16_ns=(\d+)$", text, re.M)
            require(row["exit"] == 0 and complete and row["probe_pass"] and
                    "arch = riscv64" in text and
                    "PERF_CHECKS_OK" in text and "[SUITE-CASE] perf_probe status=pass exit=0" in text and
                    len(samples) == 1 and [int(v) for v in samples] == row["pread_ns"],
                    name + " EXT4 evidence")

    doc = (ROOT / "review-4528038.md").read_text(encoding="utf-8")
    cells = table(doc, "运行次数 | 改动前（ms） | 改动后（ms）", 4)
    values = [[Decimal(rows[name]["pread_ns"][0]) / 1_000_000 for name in batch]
              for batch in (before, after)]
    for idx, cell in enumerate(cells):
        expected = [batch[idx] if idx < 3 else median(batch) for batch in values]
        require([Decimal(cell[1]), Decimal(cell[2])] == expected, "EXT4 report table")
    print("PASS integration archive: 4 dual-ABI LA runs, 1 recorded timeout, 7 RV64 probes")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--la-ltp", type=Path, help="run directory containing kernel-la and records")
    parser.add_argument("--disk", type=Path, help="actual LA composite image used with --la-ltp")
    parser.add_argument("--rebuilt-kernel", metavar="SHA256",
                        help="verify a separate build against its pre-boot digest, not D's binary")
    args = parser.parse_args()
    if args.rebuilt_kernel is not None and not args.la_ltp:
        parser.error("--rebuilt-kernel requires --la-ltp and --disk")
    if bool(args.la_ltp) != bool(args.disk):
        parser.error("--la-ltp and --disk must be supplied together")
    with (EVIDENCE / "runs.tsv").open(encoding="utf-8") as f:
        records = list(csv.DictReader(f, delimiter="\t"))
    rows = {r["id"]: r for r in records}
    require(len(rows) == len(records), "duplicate archive ID")
    check_manifest(rows)
    if args.la_ltp:
        kernel, label = rows["la-ltp"]["kernel_in"], "MATCH D la-ltp"
        if args.rebuilt_kernel is not None:
            require(re.fullmatch("[a-f0-9]{64}", args.rebuilt_kernel), "invalid pre-boot SHA-256")
            kernel, label = args.rebuilt_kernel, "REBUILT la-ltp (caller-provided digest, source not verified)"
        check_la_ltp(args.la_ltp, args.disk, [kernel, rows["la-ltp"]["disk_in"]])
        print(f"{label}: kernel {kernel}, LA disk matched, recorded 2 x 5 cases, 2 x 36 assertions."
              " No guest launched by verifier.")
        return

    good = {"rv-basic": ["basic"], "la-basic": ["basic"],
            "la-ltp": ["ltp"], "rv-ltp-net": ["ltp", "netperf"]}
    good.update({name: ["ltp"] for name in REBUILDS})
    history, boots = {}, {}
    for name, row in rows.items():
        log = (EVIDENCE / f"{name}.txt").read_bytes().replace(b"\r\n", b"\n")
        require(hashlib.sha256(log).hexdigest() == row["text_sha256"], name + " serial")
        if name in good:
            with tempfile.TemporaryDirectory() as tmp:
                (Path(tmp) / "serial.log").write_bytes(log)
                check_run(Path(tmp), good[name], int(row["host"]), la=name.startswith("la-"))
            if name == "rv-ltp-net":
                check_network_table(log.decode("utf-8"))
            if name in REBUILDS:
                boots[name] = log.decode("utf-8")
            print("PASS", name)
        elif name in ("la-net", "la-net-musl"):
            abi = "musl" if name.endswith("musl") else "glibc"
            require(f"START netperf-{abi}".encode() in log
                    and b"netperf UDP_STREAM begin" in log and b"netperf UDP_STREAM end" not in log
                    and b"final sweep" not in log, name + " timeout evidence")
            print("TIMEOUT (recorded failure)", name)
        else:
            history[name] = log.decode("utf-8")
            if name != "la-first":
                require("1 pcb(s) left in table (init included)" in history[name], name + " final sweep")
    check_reboots(rows, boots)
    check_history(history)
    check_excerpts()
    check_integration()
    print("Archive consistent. Historical 4528038 only. See p0/verify.py for the new runs.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, IndexError, TypeError) as error:
        raise SystemExit(f"Verification failed: {error}") from error
