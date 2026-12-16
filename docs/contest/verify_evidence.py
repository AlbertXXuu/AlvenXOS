"""Replay the report's evidence or check one fresh D LoongArch LTP run."""
import argparse
import csv
import hashlib
import re
import runpy
import tempfile
from pathlib import Path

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


def check_run(path, suites, status):
    """Require the frozen plan, assertion counts, host and guest termination."""
    require(status == 0, f"host exit {status}")
    text = (path / "serial.log").read_text(encoding="utf-8")
    text = re.sub(r"\x1b\[[0-9;]*m", "", text).replace("\r", "")
    require("ext4 mounted successfully" in text and "PID 1 ready" in text, "root or init")
    require(not re.search(r"\b(TFAIL|TBROK|TWARN|TCONF):|panicked at|cleanup incomplete", text),
            "negative guest verdict")
    markers = re.findall(r"#### OS COMP TEST GROUP (START|END) (\S+) ####", text)
    expected = []
    for abi in ("glibc", "musl"):
        data = report(abi, [path], multi_abi=True)
        run = data["runs"][0]
        sweep = run["final_sweep"]
        require(run["runner_completed"] and sweep and sweep["pcbs_left_including_init"] == 1
                and sweep["line"] > run["runner_completed"]["line"], "final sweep")
        for suite in suites:
            key = f"{suite}-{abi}"
            group = data["groups"][key]
            # Netperf has nested runner and disk-script banners.
            n = 2 if suite == "netperf" else 1
            expected += [("START", key)] * n + [("END", key)] * n
            cases = group["cases"]
            plan = {"basic": BASIC, "ltp": list(LTP), "netperf": NET}[suite]
            require(list(cases) == plan and group["ended"] and not group["unclosed_runs"], key)
            require(group["cleanup"] and all(c["remaining"] == 0 for c in group["cleanup"]),
                    key + " cleanup")
            if suite == "netperf":
                require([x["exit_code"] for x in group["shell_exits"]] == [0], key + " shell")
            else:
                require([c["case"] for c in group["cleanup"]] == plan, key + " cleanup order")
            for name, case in cases.items():
                label = key + "/" + name
                require(case["status"] == "pass" and len(case["planned"]) == 1
                        and len(case["result_history"]) == 1, label)
                if suite == "netperf":
                    require(text.count(f"netperf {name} begin") == 2, label + " begin")
                    continue
                require(len(case["started"]) == 1 and case["exit_code"] == 0, label + " exit")
                start, end = case["started"][0]["line"], case["result_history"][0]["line"]
                require(group["start"][0]["line"] < start < end < group["end"][0]["line"]
                        < run["runner_completed"]["line"], label + " ordering")
                if suite == "ltp":
                    block = "\n".join(text.split("\n")[start:end])
                    runner = re.findall(r"^\[test_runner\] (\S+): session=(\d+) .*?remaining_pcbs=(\d+)$",
                                        block, re.M)
                    cleanup = re.findall(r"^\[SUITE-CLEANUP\] (\S+) session=(\d+) remaining=(\d+)$",
                                         block, re.M)
                    exit_codes = re.findall(r"^FAIL LTP CASE (\S+)\s*:\s*(-?\d+)$", block, re.M)
                    require(len(runner) == 1 and runner == cleanup and runner[0][0] == name
                            and runner[0][2] == "0" and exit_codes == [(name, "0")],
                            label + " raw exit or session cleanup")
                    require(case["ltp_result"]["status"] == "pass"
                            and block.count("TPASS:") == LTP[name], label + " subtests")
                    counts = re.findall(r"^(passed|failed|broken|skipped|warnings)\s+(\d+)$", block, re.M)
                    require(counts == [("passed", str(LTP[name])), ("failed", "0"), ("broken", "0"),
                                       ("skipped", "0"), ("warnings", "0")], label + " summary")
    require(markers == expected, "unexpected or incomplete group sequence")


def digests(path):
    return [line.split()[0] for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--la-ltp", type=Path, help="new kernel-la + LA disk run directory")
    args = parser.parse_args()
    with (EVIDENCE / "runs.tsv").open(encoding="utf-8") as f:
        rows = {r["id"]: r for r in csv.DictReader(f, delimiter="\t")}
    if args.la_ltp:
        path = args.la_ltp
        expected = [rows["la-ltp"][k] for k in ("kernel_in", "disk_in")]
        for phase in ("input", "output"):
            require(digests(path / f"{phase}.sha256") == expected, phase + " identity mismatch")
        check_run(path, ["ltp"], int((path / "host-status.txt").read_text()))
        print("PASS D la-ltp: 2 x 5 cases, 2 x 36 assertions")
        return

    good = {"rv-basic": ["basic"], "la-basic": ["basic"],
            "la-ltp": ["ltp"], "rv-ltp-net": ["ltp", "netperf"]}
    required = set(good) | {"la-net", "la-net-musl", "la-first", "la-period", "la-rearm",
                            "rv-period", "io-baseline-1", "io-baseline-2",
                            "io-candidate-1", "io-candidate-2"}
    require(set(rows) == required, "archive inventory")
    for name, row in rows.items():
        log = (EVIDENCE / f"{name}.txt").read_bytes().replace(b"\r\n", b"\n")
        require(hashlib.sha256(log).hexdigest() == row["text_sha256"], name + " serial")
        for key in ("kernel", "disk"):
            require(row[key + "_in"] == row[key + "_out"], name + " " + key)
        if name in good:
            with tempfile.TemporaryDirectory() as tmp:
                (Path(tmp) / "serial.log").write_bytes(log)
                check_run(Path(tmp), good[name], int(row["host"]))
            print("PASS", name)
        elif name in ("la-net", "la-net-musl"):
            abi = "musl" if name.endswith("musl") else "glibc"
            require(row["host"] == "124" and f"START netperf-{abi}".encode() in log
                    and b"netperf UDP_STREAM begin" in log and b"netperf UDP_STREAM end" not in log
                    and b"final sweep" not in log, name + " timeout evidence")
            print("TIMEOUT (recorded failure)", name)
        else:
            print("DIGEST ONLY", name)
    print("Archive consistent. This does not certify a new kernel run.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, IndexError, TypeError) as error:
        raise SystemExit(f"Verification failed: {error}") from error
