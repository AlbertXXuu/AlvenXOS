#!/usr/bin/env python3
"""Summarize RV64 suite serial logs without treating a shell exit as case success.

Use --libc to choose the report. Pass one or more run directories containing
serial.log; context.txt, host-status.txt and SHA-256 ledgers are optional.
Pass --inventory to list expected cases before their group is reached.
Exit zero means the report was written, irrespective of the test verdicts.
"""

import argparse
from collections import Counter
import json
from pathlib import Path
import re


SUITES = (
    "busybox", "basic", "lua", "libctest", "iozone", "unixbench",
    "iperf", "libcbench", "lmbench", "cyclictest", "ltp", "netperf",
)
STATUSES = ("pass", "fail", "skip", "timeout", "not_run")
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
GROUP = re.compile(r"OS COMP TEST GROUP (START|END) ([a-z][a-z0-9]*-(?:glibc|musl))\b")
PLAN = re.compile(r"^\s*\[SUITE-PLAN\]\s+(\S+)(?=\s|$)")
CASE_START = re.compile(r"^\s*\[SUITE-CASE-START\]\s+(\S+)(?=\s|$)")
CASE = re.compile(
    r"^\s*\[SUITE-CASE\]\s+(\S+)\s+"
    r"status=(pass|fail|skip|timeout|not_run|reported)\s+exit=(-?\d+|-)(?=\s|$)"
)
CLEANUP = re.compile(r"\[SUITE-CLEANUP\]\s+(\S+)\s+session=(\d+)\s+remaining=(\d+)\b")
SESSION = re.compile(
    r"\[test_runner\]\s+(\S+): session=(\d+) initial_live_tasks=(\d+) "
    r"sigkill_queued=(\d+) remaining_pcbs=(\d+)\b"
)
SHELL = re.compile(r"\[test_runner\]\s+(\S+): shell exit (-?\d+)\b")
NETWORK = re.compile(r"====+ (iperf|cyclictest|netperf) (\S+) end: (success|fail) ====+")
APPLET = re.compile(r"\btestcase (busybox|lua) (.+?) (success|fail)\s*$")
LTP = re.compile(r"\b(TPASS|TFAIL|TCONF|TBROK|TWARN|TINFO)\s*:")
LTP_WATCHDOG = "Test timeouted, sending SIGKILL!"
IOZONE_COMMAND = re.compile(r"Command line used:\s+(\S.*)")
IOZONE_UNAVAILABLE = "Selected test not available on the version."
IOZONE_COMPLETE = "iozone test complete."
UNIXBENCH = re.compile(r"\bUnixbench ([A-Z0-9_]+) test\(([^)]+)\):\s*(\d+(?:\.\d+)?)\b")
LIBCTEST = re.compile(r"=+ (START|END) (?:\S*/)?entry-(static|dynamic)\.exe (\S+) =+")
LIBCTEST_FAIL = re.compile(r"^\s*FAIL (\S+) \[([^]]+)\]")
LIBCBENCH_LABEL = re.compile(r"^\s*(b_\w+) \((.*)\)\s*$")
LIBCBENCH_METRICS = re.compile(
    r"^\s*time:\s*\d+\.\d{9}, virt:\s*\d+, res:\s*\d+, dirty:\s*\d+\b"
)
RAW_OUTCOME = "original script or program output"
FINAL_REAP = re.compile(r"final sweep:\s+reaped (\d+) zombie\(s\);\s+(\d+) pcb\(s\) left")


def optional_text(directory, name):
    path = directory / name
    return path.read_text(encoding="utf-8", errors="replace") if path.is_file() else ""


def hashes(directory, name):
    entries = []
    for line in optional_text(directory, name).splitlines():
        match = re.fullmatch(r"([a-fA-F0-9]{64})\s+\*?(.+)", line)
        if match:
            digest, path = match.groups()
            entries.append({"path": path, "sha256": digest.lower()})
    return entries


def input_identity(context, entries):
    """Identify the exact inputs hashed for this boot, not just the disk template."""
    source = context.get("source", "")
    if not re.fullmatch(r"(?:[a-fA-F0-9]{40}|[a-fA-F0-9]{64})", source):
        source = None

    def single_digest(paths):
        digests = {entry["sha256"] for entry in paths}
        return next(iter(digests)) if len(digests) == 1 else None

    def basename(entry):
        return entry["path"].replace("\\", "/").rsplit("/", 1)[-1]

    kernel = single_digest(entry for entry in entries if basename(entry) == "kernel-rv")
    if "run_disk" in context:
        image = single_digest(
            entry for entry in entries if entry["path"] == context["run_disk"]
        )
    else:
        # Older monitors omitted run_disk, but still named the running copy.
        copies = [entry for entry in entries if basename(entry) in {"disk.img", "test-disk.img"}]
        image = single_digest(
            copies or (entry for entry in entries if basename(entry) == "sdcard-rv.img")
        )
    return {"source": source.lower() if source else None, "kernel_sha256": kernel, "image_sha256": image}


def location(run_id, number):
    return {"run": run_id, "line": number}


def record_case(group, name):
    return group["cases"].setdefault(
        name, {"planned": [], "started": [], "result_history": []}
    )


def add_result(group, case, status, exit_code, where, evidence):
    record_case(group, case)["result_history"].append({
        **where, "status": status, "exit_code": exit_code, "evidence": evidence,
    })


def read_iozone(line, where, group, commands, current, unsupported):
    if IOZONE_UNAVAILABLE in line:
        group["raw_markers"].append({**where, "case": current, "text": line})
        unsupported = True
    elif match := IOZONE_COMMAND.search(line):
        command = tuple(match[1].split())
        current = commands.get(command)
        group["raw_markers"].append({**where, "case": current, "text": line})
        if current:
            record_case(group, current)["started"].append(where)
    elif IOZONE_COMPLETE in line:
        group["raw_markers"].append({**where, "case": current, "text": line})
        if current:
            status = "skip" if unsupported else "pass"
            add_result(group, current, status, None, where, RAW_OUTCOME)
        current = None
        unsupported = False
    return current, unsupported


def read_libctest(line, where, group, current):
    if match := LIBCTEST.search(line):
        direction, kind, test = match.groups()
        case = f"{kind}-{test}"
        if direction == "START":
            group["raw_markers"].append({**where, "case": case, "text": line})
            record_case(group, case)["started"].append(where)
            return case
        return None
    if current and line.strip() == "Pass!":
        add_result(group, current, "pass", 0, where, RAW_OUTCOME)
    elif current and (match := LIBCTEST_FAIL.match(line)):
        reason = match[2]
        status = "timeout" if reason == "timed out" else "fail"
        exit_code = int(reason[7:]) if re.fullmatch(r"status \d+", reason) else None
        add_result(group, current, status, exit_code, where, RAW_OUTCOME)
        group["raw_markers"].append({**where, "case": current, "text": line})
    return current


def collect_run(directory, libc, groups, run_id):
    serial = directory / "serial.log"
    host_text = optional_text(directory, "host-status.txt").strip()
    host_exit = int(host_text) if host_text else None
    run = {
        "index": run_id,
        "directory": str(directory.resolve()),
        "serial_log": str(serial.resolve()),
        "host_exit": host_exit,
        "context": dict(
            line.split("=", 1) for line in optional_text(directory, "context.txt").splitlines()
            if "=" in line
        ),
        "input_sha256": hashes(directory, "input.sha256"),
        "output_sha256": hashes(directory, "output.sha256"),
        "checkpoints": [],
        "final_sweep": None,
    }
    run["identity"] = input_identity(run["context"], run["input_sha256"])
    run["identity_incomplete"] = any(value is None for value in run["identity"].values())
    active = None
    depth = 0
    inflight = None
    applets = []
    iozone_commands = {
        tuple(case["inventory"]["command"].split()): name
        for name, case in groups[f"iozone-{libc}"]["cases"].items()
        if case.get("inventory", {}).get("command")
    }
    iozone_case = None
    iozone_unsupported = False
    libctest_case = None
    libcbench_case = None
    with serial.open(encoding="utf-8", errors="replace") as stream:
        for number, raw in enumerate(stream, 1):
            line = ANSI.sub("", raw).strip("\0\r\n")
            where = location(run_id, number)
            if match := GROUP.search(line):
                direction, group = match.groups()
                if group in groups:
                    groups[group][direction.lower()].append(where)
                    if direction == "START":
                        if active == group:
                            depth += 1
                        else:
                            depth = 1
                            active = group
                            inflight = None
                    elif active == group:
                        depth -= 1
                        if depth == 0:
                            active = None
                            inflight = None

            group = groups.get(active)
            if group is not None and (match := PLAN.match(line)):
                record_case(group, match[1])["planned"].append(where)
            elif group is not None and (match := CASE_START.match(line)):
                inflight = match[1]
                record_case(group, inflight)["started"].append(where)
            elif group is not None and (match := CASE.match(line)):
                case, status, exit_text = match.groups()
                exit_code = None if exit_text == "-" else int(exit_text)
                add_result(group, case, status, exit_code, where, line)
                if case == inflight:
                    inflight = None

            if group is not None and (match := CLEANUP.search(line)):
                case, session, remaining = match.groups()
                group["cleanup"].append({
                    **where, "case": case, "session": int(session), "remaining": int(remaining),
                })
            elif match := SESSION.search(line):
                name, session, initial, signalled, remaining = match.groups()
                if name in groups:
                    groups[name]["cleanup"].append({
                        **where, "session": int(session), "remaining": int(remaining),
                        "initial_live_tasks": int(initial), "sigkill_queued": int(signalled),
                    })
            elif match := SHELL.search(line):
                if match[1] in groups:
                    groups[match[1]]["shell_exits"].append({**where, "exit_code": int(match[2])})

            if match := NETWORK.search(line):
                suite, case, outcome = match.groups()
                result = "pass" if outcome == "success" else "fail"
                target = groups[f"{suite}-{libc}"]
                if active == f"{suite}-{libc}":
                    target["raw_markers"].append({**where, "case": case, "text": line})
                    add_result(target, case, result, None, where, RAW_OUTCOME)
            elif active in (f"busybox-{libc}", f"lua-{libc}") and (match := APPLET.search(line)):
                suite, case, outcome = match.groups()
                if active == f"{suite}-{libc}":
                    result = "pass" if outcome == "success" else "fail"
                    group["raw_markers"].append({**where, "case": case, "text": line})
                    if suite == "lua":
                        add_result(group, case, result, None, where, RAW_OUTCOME)
                    else:
                        applets.append((where, result))
            elif active == f"ltp-{libc}":
                match = LTP.search(line)
                flag = "TIMEOUT" if LTP_WATCHDOG in line else match[1] if match else None
                if flag:
                    group["raw_markers"].append({
                        **where, "case": inflight, "flag": flag, "text": line,
                    })
            elif active == f"iozone-{libc}":
                iozone_case, iozone_unsupported = read_iozone(
                    line, where, group, iozone_commands, iozone_case, iozone_unsupported,
                )
            elif active == f"libctest-{libc}":
                libctest_case = read_libctest(line, where, group, libctest_case)
            elif active == f"unixbench-{libc}" and (match := UNIXBENCH.search(line)):
                case, unit, value = match.groups()
                group["raw_markers"].append({**where, "case": case, "unit": unit, "value": value})
                # The original image lacks sort.src for the three shell cases.
                # Their enclosing loop may still publish a score on that error path.
                incomplete = case in ("SHELL1", "SHELL8", "SHELL16") or float(value) == 0
                status = "reported" if incomplete else "pass"
                add_result(group, case, status, None, where, RAW_OUTCOME)
            elif active == f"libcbench-{libc}":
                if match := LIBCBENCH_LABEL.match(line):
                    libcbench_case = f"{match[1]}({match[2]})"
                    record_case(group, libcbench_case)["started"].append(where)
                elif libcbench_case and LIBCBENCH_METRICS.match(line):
                    group["raw_markers"].append({**where, "case": libcbench_case, "text": line})
                    add_result(group, libcbench_case, "pass", None, where, RAW_OUTCOME)
                    libcbench_case = None

            if match := FINAL_REAP.search(line):
                run["final_sweep"] = {
                    **where, "zombies_reaped": int(match[1]), "pcbs_left_including_init": int(match[2]),
                }
            if any(phrase in line for phrase in (
                "timed out", "cleanup incomplete", "all suites completed", "final sweep", "panicked at",
            )):
                run["checkpoints"].append({**where, "text": line})

    # The original BusyBox test uses ordered commands. A partial stream cannot
    # tell us which marker was lost, so only map a complete 55-marker stream.
    if len(applets) == 55:
        group = groups[f"busybox-{libc}"]
        for index, (where, result) in enumerate(applets, 1):
            add_result(group, f"cmd-{index:02}", result, None, where, RAW_OUTCOME)

    # A host timeout can only identify the most recently started unfinished
    # case. Other absent cases stay in the report as not_run or reported.
    unfinished = inflight
    if active == f"iozone-{libc}" and iozone_case:
        unfinished = iozone_case
    elif active == f"libctest-{libc}" and libctest_case:
        unfinished = libctest_case
    elif active == f"libcbench-{libc}" and libcbench_case:
        unfinished = libcbench_case
    if host_exit == 124 and active is not None and unfinished is not None:
        groups[active]["cases"][unfinished]["result_history"].append({
            "run": run_id, "line": None, "status": "timeout", "exit_code": None,
            "evidence": "host exited 124 while this case had no terminal record",
        })
    return run


def ltp_outcome(record, observations):
    # The LTP harness can return zero even after subtests explicitly fail.
    # Preserve that actual process exit independently of the semantic result.
    if not observations or (record and record["status"] in ("timeout", "not_run")):
        return record
    run = record["run"] if record else observations[-1]["run"]
    first = {}
    for marker in observations:
        if marker["run"] == run:
            first.setdefault(marker["flag"], marker)
    if detail := first.get("TIMEOUT"):
        status = "timeout"
    elif detail := first.get("TFAIL") or first.get("TBROK"):
        status = "fail"
    elif record and "TPASS" not in first and (detail := first.get("TCONF")):
        status = "skip"
    else:
        return record
    return {
        "run": run, "line": detail["line"], "status": status,
        "exit_code": record["exit_code"] if record else None,
        "evidence": detail["text"],
    }


def finalize_case(case, ltp_markers=()):
    history = case["result_history"]
    record = None
    if history:
        last_run = max(result["run"] for result in history)
        recent = [result for result in history if result["run"] == last_run]
        # A structured terminal result supersedes the original script
        # marker in the same run. A generic reported marker carries no verdict.
        terminal = [result for result in recent if result["status"] != "reported"]
        structured = [result for result in terminal if result["evidence"] != RAW_OUTCOME]
        record = (structured or terminal or recent)[-1]
    record = ltp_outcome(record, ltp_markers)
    status = record["status"] if record else ("reported" if case["started"] else "not_run")
    case["status"] = status
    case["exit_code"] = record["exit_code"] if record else None
    case["selected_result"] = record
    return status


def finalize_group(name, group):
    if name.startswith("libcbench-"):
        command = group["cases"].pop("cmd-01", None)
        if command is not None:
            finalize_case(command)
            group["command_cases"] = {"cmd-01": command}
    ltp_markers = {}
    if name.startswith("ltp-"):
        for marker in group["raw_markers"]:
            ltp_markers.setdefault(marker["case"], []).append(marker)
    counts = Counter(
        finalize_case(case, ltp_markers.get(case_id, ()))
        for case_id, case in group["cases"].items()
    )
    starts = Counter(where["run"] for where in group["start"])
    ends = Counter(where["run"] for where in group["end"])
    group["started"] = bool(starts)
    group["ended"] = bool(ends)
    group["unclosed_runs"] = sorted(run for run in starts if starts[run] > ends[run])
    group["counts"] = {status: counts[status] for status in STATUSES}
    group["reported"] = counts["reported"]
    if "expected_measurements" in group:
        measured = {marker["case"] for marker in group["raw_markers"]}
        group["measurements"] = {
            "reported": [row["id"] for row in group["expected_measurements"] if row["id"] in measured],
            "not_reported": [
                row["id"] for row in group["expected_measurements"] if row["id"] not in measured
            ],
        }


def build_report(libc, directories, inventory=None):
    groups = {
        f"{suite}-{libc}": {
            "start": [], "end": [], "cases": {}, "cleanup": [],
            "shell_exits": [], "raw_markers": [],
        }
        for suite in SUITES
    }
    if inventory is not None:
        data = json.loads(inventory.read_text(encoding="utf-8"))
        if data.get("libc") != libc:
            raise ValueError("inventory libc does not match the requested report")
        for suite, entry in data["suites"].items():
            group = groups[f"{suite}-{libc}"]
            group["entry"] = entry["entry"]
            if "measurements" in entry:
                group["expected_measurements"] = entry["measurements"]
                for measurement in entry["measurements"]:
                    record_case(group, measurement["id"])["inventory"] = measurement
            for case in entry["cases"]:
                record_case(group, case["id"])["inventory"] = case
    runs = [
        collect_run(directory, libc, groups, run_id)
        for run_id, directory in enumerate(directories)
    ]
    if len(runs) > 1:
        for run in runs:
            missing = [field for field, value in run["identity"].items() if value is None]
            if missing:
                raise ValueError(f"{run['directory']}: cannot merge with missing {', '.join(missing)}")
        for run in runs[1:]:
            different = [field for field, value in run["identity"].items()
                         if runs[0]["identity"][field] != value]
            if different:
                raise ValueError(
                    f"{run['directory']}: cannot merge different {', '.join(different)}"
                )
    for name, group in groups.items():
        finalize_group(name, group)
    return {
        "libc": libc,
        "identity": runs[0]["identity"],
        "identity_incomplete": runs[0]["identity_incomplete"],
        "runs": runs,
        "groups": groups,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--libc", required=True, choices=("glibc", "musl"))
    parser.add_argument("--inventory", type=Path)
    parser.add_argument("runs", nargs="+", type=Path)
    args = parser.parse_args()
    try:
        report = build_report(args.libc, args.runs, args.inventory)
    except (OSError, KeyError, TypeError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(report, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
