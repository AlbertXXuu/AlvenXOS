#!/usr/bin/env python3
"""Summarize competition suite serial logs without treating a shell exit as case success.

Use --libc to choose the report. Pass one or more run directories containing
serial.log; context.txt, host-status.txt and SHA-256 ledgers are optional.
Pass --inventory to list expected cases before their group is reached.
Exit zero means the report was written, irrespective of the test verdicts.
"""

import argparse
from collections import Counter
from itertools import islice
import json
import math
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
APPLET = re.compile(r"testcase (busybox|lua) (.+?) (success|fail)\s*$")
LTP = re.compile(r"\b(TPASS|TFAIL|TCONF|TBROK|TWARN|TINFO)\s*:")
LTP_WATCHDOG = "Test timeouted, sending SIGKILL!"
# LTP 20240524: TWARN=4, TCONF=32, and the result flag mask is 0x3f.
LTP_WARNING = 4
LTP_CONFIGURATION = 32
LTP_RESULT_MASK = 0x3f
SUITE_SELECTION = re.compile(
    r'(?:(RV64) )?original disk suite(?: arch=(\S+))? ABI=(glibc|musl) filter=(?:None|Some\("([^"]*)"\))'
)
LOADER_READ = re.compile(r"read_ext4:\s+(\S*/ld-(linux|musl)-\S+)\s")
NOT_STARTED = re.compile(
    r"\[test_runner\]\s+(\S+): (ELF interpreter missing|ELF setup failed); case not started"
)
RUNNER_STOP = re.compile(r"\[test_runner\]\s+(\S+): session cleanup incomplete; stopping")
BUILD_OPTIONS = {
    "ALVENX_TEST_ABI": ("ABI", "abi"),
    "ALVENX_TEST_SUITES": ("SUITES", "suites"),
    "ALVENX_TEST_TRACE": (),
    "ALVENX_LTP_CASES": ("LTP_CASES",),
    "ALVENX_LIBCTEST_PHASE": ("LIBCTEST_PHASE",),
    "ALVENX_LIBCTEST_AFTER": ("LIBCTEST_AFTER",),
    "CARGO_NET_OFFLINE": ("cargo_offline",),
}
IOZONE_COMMAND = re.compile(r"Command line used:\s+(\S.*)")
IOZONE_UNAVAILABLE = "Selected test not available on the version."
IOZONE_COMPLETE = "iozone test complete."
UNIXBENCH = re.compile(r"\bUnixbench ([A-Z0-9_]+) test\(([^)]+)\):\s*(\d+(?:\.\d+)?)\b")
LMBENCH_EXEC_MEASUREMENT = re.compile(r"^Process fork\+execve: (\d+(?:\.\d+)?) microseconds$")
LMBENCH_EXEC_PREFLIGHT = "[test_runner] exec /tmp/hello returned 0"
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


def key_values(lines):
    return dict(line.strip().split("=", 1) for line in lines if "=" in line)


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

    if "kernel" in context:
        kernel = single_digest(entry for entry in entries if entry["path"] == context["kernel"])
    else:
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
    identity = {"source": source.lower() if source else None,
                "kernel_sha256": kernel, "image_sha256": image}
    if context.get("aux_image"):
        identity["aux_image_sha256"] = single_digest(
            entry for entry in entries if entry["path"] == context["aux_image"]
        )
    return identity


def recorded_build_options(fields):
    return {
        name: fields[key]
        for name, aliases in BUILD_OPTIONS.items()
        if (key := next((key for key in (name, *aliases) if key in fields), None)) is not None
    }


def build_evidence(directory, identity):
    """Read options only from a build manifest linked to this boot's kernel."""
    for folder in (directory, directory.parent):
        manifest = folder / "build-context.txt"
        fields = key_values(optional_text(folder, manifest.name).splitlines())
        sources = {
            source.lower() for source in (
                fields.get("source"),
                key_values(optional_text(folder, "source.txt").splitlines()).get("source"),
            ) if source
        }
        if not identity["source"] or sources != {identity["source"]}:
            continue
        kernels = {entry["sha256"] for entry in hashes(folder, "kernel.sha256")}
        kernel = identity["kernel_sha256"]
        declared_kernel = fields.get("kernel_sha256", "").lower()
        if not kernel or (declared_kernel and declared_kernel != kernel) or (kernels and kernel not in kernels):
            continue
        if not declared_kernel and not kernels:
            continue
        direct = recorded_build_options(fields)
        log = folder / "build.log"
        from_log = {}
        if log.is_file():
            with log.open(encoding="utf-8", errors="replace") as stream:
                from_log = recorded_build_options(key_values(islice(stream, 64)))
        if any(from_log[key] != direct[key] for key in from_log.keys() & direct.keys()):
            continue
        if options := from_log | direct:
            paths = [str(path.resolve()) for path, provided in ((manifest, direct), (log, from_log)) if provided]
            return {"options": options, "path": paths[0], "paths": paths}
    return None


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


def read_libctest(line, where, group, frame, inflight):
    if match := LIBCTEST.search(line):
        direction, kind, test = match.groups()
        case = f"{kind}-{test}"
        if inflight is not None and case != inflight:
            return None
        group["raw_markers"].append({**where, "case": case, "text": line})
        if direction == "START":
            record_case(group, case)["started"].append(where)
            return {"case": case, "test": test, "pass_seen": False, "failed": False}
        if frame and case == frame["case"] and frame["pass_seen"] and not frame["failed"]:
            add_result(group, case, "pass", 0, where, RAW_OUTCOME)
        return None
    if not frame:
        return None
    if line.strip() == "Pass!":
        frame["pass_seen"] = True
    elif (match := LIBCTEST_FAIL.match(line)) and match[1] == frame["test"]:
        frame["failed"] = True
        reason = match[2]
        status = "timeout" if reason == "timed out" else "fail"
        exit_code = int(reason[7:]) if re.fullmatch(r"status \d+", reason) else None
        add_result(group, frame["case"], status, exit_code, where, RAW_OUTCOME)
        group["raw_markers"].append({**where, "case": frame["case"], "text": line})
    return frame


def collect_run(directory, libc, groups, run_id, multi_abi=False):
    serial = directory / "serial.log"
    host_text = optional_text(directory, "host-status.txt").strip()
    host_exit = int(host_text) if host_text else None
    run = {
        "index": run_id,
        "directory": str(directory.resolve()),
        "serial_log": str(serial.resolve()),
        "host_exit": host_exit,
        "context": key_values(optional_text(directory, "context.txt").splitlines()),
        "input_sha256": hashes(directory, "input.sha256"),
        "output_sha256": hashes(directory, "output.sha256"),
        "checkpoints": [],
        "final_sweep": None,
        "selection": None,
        "runner_stop": None,
        "runner_completed": None,
    }
    run["identity"] = input_identity(run["context"], run["input_sha256"])
    run["identity_incomplete"] = any(value is None for value in run["identity"].values())
    before = {entry["path"]: entry["sha256"] for entry in run["input_sha256"]}
    run["input_changes"] = [
        {"path": entry["path"], "before": before[entry["path"]], "after": entry["sha256"]}
        for entry in run["output_sha256"]
        if entry["path"] in before and before[entry["path"]] != entry["sha256"]
    ]
    run["build"] = build_evidence(directory, run["identity"])
    if run["build"] and run["build"]["options"].get("ALVENX_TEST_ABI", libc) not in ((libc, "both") if multi_abi else (libc,)):
        raise ValueError(f"{directory}: build ABI does not match requested suite directory {libc}")
    active = None
    depth = 0
    inflight = None
    applets = []
    lmbench_exec_ready = False
    lmbench_exec_measurement = None
    iozone_commands = {
        tuple(case["inventory"]["command"].split()): name
        for name, case in groups[f"iozone-{libc}"]["cases"].items()
        if case.get("inventory", {}).get("command")
    }
    iozone_case = None
    iozone_unsupported = False
    libctest_frame = None
    libcbench_case = None
    with serial.open(encoding="utf-8", errors="replace") as stream:
        for number, raw in enumerate(stream, 1):
            line = ANSI.sub("", raw).strip("\0\r\n")
            where = location(run_id, number)
            if selection := SUITE_SELECTION.search(line):
                legacy_rv, arch, actual_libc, suites = selection.groups()
                if actual_libc != libc and not multi_abi:
                    raise ValueError(f"{directory}:{number}: serial suite directory is {actual_libc}, not {libc}")
                if legacy_rv:
                    arch = "riscv64"
                configured_arch = run["context"].get("arch")
                if arch and configured_arch and arch != configured_arch:
                    raise ValueError(f"{directory}:{number}: serial architecture differs from run context")
                if active is not None:
                    raise ValueError(f"{directory}:{number}: suite selection changed inside {active}")
                if actual_libc == libc:
                    run["selection"] = {
                        **where, "arch": arch or configured_arch, "libc": actual_libc,
                        "suites": None if suites is None else suites.split(","),
                    }
            if stopped := RUNNER_STOP.search(line):
                run["runner_stop"] = {**where, "group": stopped[1], "text": line}
            if "[test_runner] all suites completed." in line:
                run["runner_completed"] = where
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
                            libctest_frame = None
                            lmbench_exec_ready = False
                            lmbench_exec_measurement = None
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
                libctest_frame = None
                lmbench_exec_measurement = None
                record_case(group, inflight)["started"].append(where)
            elif group is not None and (match := CASE.match(line)):
                case, status, exit_text = match.groups()
                exit_code = None if exit_text == "-" else int(exit_text)
                add_result(group, case, status, exit_code, where, line)
                if active == f"lmbench-{libc}":
                    if case == inflight == "cmd-13" and status == "reported" and exit_code == 0 and lmbench_exec_measurement:
                        group["raw_markers"].append(lmbench_exec_measurement)
                        result_at = {k: lmbench_exec_measurement[k] for k in ("run", "line")}
                        add_result(group, case, "pass", 0, result_at, RAW_OUTCOME)
                    lmbench_exec_ready = False
                    lmbench_exec_measurement = None
                if case == inflight:
                    inflight = None
                    libctest_frame = None

            if group is not None and inflight is not None:
                if loader := LOADER_READ.search(line):
                    case = record_case(group, inflight)
                    evidence = case.setdefault("loader_reads", [])
                    if not evidence or (evidence[-1]["run"], evidence[-1]["path"]) != (run_id, loader[1]):
                        libc_family = "glibc" if loader[2] == "linux" else "musl"
                        evidence.append({**where, "path": loader[1], "libc": libc_family})
                elif not_started := NOT_STARTED.search(line):
                    if not_started[1] == inflight:
                        case = record_case(group, inflight)
                        case.setdefault("not_run_evidence", []).append(
                            {**where, "reason": not_started[2]}
                        )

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
                        applets.append((where, case, result))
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
                libctest_frame = read_libctest(line, where, group, libctest_frame, inflight)
            elif active == f"unixbench-{libc}" and (match := UNIXBENCH.search(line)):
                case, unit, value = match.groups()
                group["raw_markers"].append({**where, "case": case, "unit": unit, "value": value})
                # The original image lacks sort.src for the three shell cases.
                # Their enclosing loop may still publish a score on that error path.
                incomplete = case in ("SHELL1", "SHELL8", "SHELL16") or float(value) == 0
                status = "reported" if incomplete else "pass"
                add_result(group, case, status, None, where, RAW_OUTCOME)
            elif active == f"lmbench-{libc}":
                if line == LMBENCH_EXEC_PREFLIGHT and inflight is None:
                    lmbench_exec_ready = True
                elif lmbench_exec_ready and inflight == "cmd-13" and (match := LMBENCH_EXEC_MEASUREMENT.fullmatch(line)):
                    value = float(match[1])
                    if value > 0 and math.isfinite(value):
                        lmbench_exec_measurement = {**where, "case": inflight, "value": value, "unit": "microseconds"}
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

    # An applet without a trailing newline can prefix the script's verdict.
    # Match all command names in their original order when inventory is present.
    group = groups[f"busybox-{libc}"]
    expected = []
    for case_id, data in group["cases"].items():
        command = data.get("inventory", {}).get("command")
        if command is not None:
            # The original script uses shell read without -r.
            expected.append((case_id, re.sub(r"\\(.)", r"\1", command)))
    if expected:
        complete = [name for _, name, _ in applets] == [name for _, name in expected]
    else:
        complete = len(applets) == 55
    if complete:
        for index, (where, _, result) in enumerate(applets, 1):
            add_result(group, f"cmd-{index:02}", result, None, where, RAW_OUTCOME)

    # A host timeout can only identify the most recently started unfinished
    # case. Other absent cases stay in the report as not_run or reported.
    unfinished = inflight
    if active == f"iozone-{libc}" and iozone_case:
        unfinished = iozone_case
    elif active == f"libctest-{libc}" and libctest_frame:
        unfinished = libctest_frame["case"]
    elif active == f"libcbench-{libc}" and libcbench_case:
        unfinished = libcbench_case
    if host_exit == 124 and active is not None and unfinished is not None:
        groups[active]["cases"][unfinished]["result_history"].append({
            "run": run_id, "line": None, "status": "timeout", "exit_code": None,
            "evidence": "host exited 124 while this case had no terminal record",
        })
    if multi_abi and run["selection"] is None:
        raise ValueError(f"{directory}: no recorded selection for {libc}")
    sweep = run["final_sweep"]
    run["only_init"] = sweep["pcbs_left_including_init"] == 1 if sweep else None
    return run


def ltp_outcome(observations):
    first = {}
    for marker in observations:
        first.setdefault(marker["flag"], marker)
    if detail := first.get("TIMEOUT"):
        status = "timeout"
    elif detail := first.get("TFAIL") or first.get("TBROK"):
        status = "fail"
    elif detail := first.get("TCONF"):
        status = "skip"
    elif detail := first.get("TWARN"):
        status = "reported"
    elif detail := first.get("TPASS"):
        status = "pass"
    else:
        return None
    return {
        **location(detail["run"], detail["line"]), "status": status,
        "flag": detail["flag"], "evidence": detail["text"],
    }


def attempt_entries(entries, run, first_line):
    return [
        entry for entry in entries if entry["run"] == run
        and (entry["line"] is None or entry["line"] >= first_line)
    ]


def select_ltp_result(process, subtest, start):
    # A host or runner timeout and a launch failure describe the attempt's state.
    if process and process["status"] in ("timeout", "not_run"):
        return process
    code = process["exit_code"] if process else None
    if subtest and subtest["status"] in ("timeout", "fail"):
        return {**subtest, "exit_code": code}
    if subtest and code is not None and 0 <= code <= LTP_RESULT_MASK:
        # Do not treat a crash or a hard LTP exit with only partial evidence as a pass.
        if subtest["status"] == "reported" and code in (0, LTP_WARNING):
            return {**subtest, "exit_code": code}
        if subtest["status"] == "pass" and code == 0:
            return {**subtest, "exit_code": code}
        if subtest["status"] == "skip" and code in (0, LTP_CONFIGURATION, LTP_CONFIGURATION | LTP_WARNING):
            return {**subtest, "exit_code": code}
    if process and process["status"] != "pass":
        return process
    if latest := subtest or process or start:
        return {
            **location(latest["run"], latest["line"]), "status": "reported", "exit_code": code,
            "evidence": "no completed LTP verdict in this attempt",
        }
    return None


def finalize_case(case, ltp_markers=None, *, libctest=False):
    history = case["result_history"]
    start = case["started"][-1] if case["started"] else None
    last_run = max((result["run"] for result in history), default=-1)
    first_line = 0
    if start and start["run"] >= last_run:
        last_run, first_line = start["run"], start["line"]
    recent = attempt_entries(history, last_run, first_line)
    record = None
    if recent:
        # A structured terminal result supersedes the original script
        # marker in the same run. A generic reported marker carries no verdict.
        terminal = [result for result in recent if result["status"] != "reported"]
        structured = [result for result in terminal if result["evidence"] != RAW_OUTCOME]
        record = (structured or terminal or recent)[-1]
    if ltp_markers is not None:
        case["process_result"] = record
        case["ltp_result"] = ltp_outcome(attempt_entries(ltp_markers, last_run, first_line))
        record = select_ltp_result(record, case["ltp_result"], start)
    elif libctest:
        # The distributed runtest.exe returns 1 even after its child passes.
        # Preserve both verdicts. A timeout or abnormal wrapper exit is terminal.
        process = next((entry for entry in reversed(recent) if entry["evidence"] != RAW_OUTCOME), None)
        body = next((entry for entry in reversed(recent) if entry["evidence"] == RAW_OUTCOME), None)
        case["process_result"] = process
        case["libctest_result"] = body
        if process and process["status"] in ("timeout", "not_run", "skip"):
            record = process
        elif process and process["exit_code"] not in (None, 0, 1):
            record = {**process, "status": "fail"}
        elif body:
            record = body
        elif process and process["status"] in ("pass", "fail") and process["exit_code"] in (0, 1):
            record = {**process, "status": "reported", "evidence": "wrapper exited without a libctest verdict"}
        else:
            record = process
    if not record and start:
        record = {**start, "status": "reported", "exit_code": None,
                  "evidence": "case started without a terminal record"}
    status = record["status"] if record else "not_run"
    case["status"] = status
    case["exit_code"] = record["exit_code"] if record else None
    case["selected_result"] = record
    return status


def not_run_reason(case_id, case, suite, runs):
    if selected := case["selected_result"]:
        line = selected["line"]
        first_line = max((start["line"] for start in case["started"]
                          if start["run"] == selected["run"]), default=0)
        reasons = [
            item for item in case.get("not_run_evidence", ())
            if item["run"] == selected["run"] and line is not None and first_line <= item["line"] <= line
        ]
        if reasons:
            return reasons[-1]
    if case.get("inventory", {}).get("decision") == "not_run":
        return {"reason": case["inventory"]["reason"], "source": "inventory"}
    eligible = [
        run for run in runs if not run["selection"] or run["selection"]["suites"] is None
        or suite in run["selection"]["suites"]
    ]
    if not eligible:
        return {"reason": "suite excluded by the recorded filter", "runs": [run["index"] for run in runs]}
    if suite == "libctest":
        phase = case_id.partition("-")[0]
        other_phases = {"static", "dynamic"} - {phase}
        if all(
            run["build"] and run["build"]["options"].get("ALVENX_LIBCTEST_PHASE") in other_phases
            for run in eligible
        ):
            return {"reason": "libctest phase excluded by build options",
                    "runs": [run["index"] for run in eligible]}
    if suite == "ltp":
        matching_runs = []
        for run in eligible:
            options = run["build"]["options"] if run["build"] else {}
            cases = options.get("ALVENX_LTP_CASES", "").split(",")
            if not all(":" in case for case in cases) or any(case.partition(":")[0] == case_id for case in cases):
                matching_runs.append(run)
        if not matching_runs:
            return {"reason": "LTP case excluded by recorded build options",
                    "runs": [run["index"] for run in eligible]}
        eligible = matching_runs
    if all(run["runner_stop"] for run in eligible):
        return {"reason": "no case result before the runner stopped on incomplete cleanup",
                "stops": [run["runner_stop"] for run in eligible]}
    reason = "planned but no case start recorded" if case["planned"] else "no case execution in the supplied runs"
    return {"reason": reason, "runs": [run["index"] for run in eligible]}


def finalize_group(name, group, runs):
    if name.startswith("libcbench-"):
        command = group["cases"].pop("cmd-01", None)
        if command is not None:
            finalize_case(command)
            group["command_cases"] = {"cmd-01": command}
    ltp_markers = {} if name.startswith("ltp-") else None
    if ltp_markers is not None:
        for marker in group["raw_markers"]:
            ltp_markers.setdefault(marker["case"], []).append(marker)
    counts = Counter()
    for case_id, case in group["cases"].items():
        status = finalize_case(case, None if ltp_markers is None else ltp_markers.get(case_id, ()),
                               libctest=name.startswith("libctest-"))
        counts[status] += 1
        if status == "not_run":
            case["not_run_reason"] = not_run_reason(case_id, case, name.rsplit("-", 1)[0], runs)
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


def build_report(libc, directories, inventory=None, multi_abi=False):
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
        collect_run(directory, libc, groups, run_id, multi_abi)
        for run_id, directory in enumerate(directories)
    ]
    if len(runs) > 1:
        for run in runs:
            missing = [field for field, value in run["identity"].items() if value is None]
            if missing:
                raise ValueError(f"{run['directory']}: cannot merge with missing {', '.join(missing)}")
        for run in runs[1:]:
            baseline = runs[0]["identity"]
            different = [
                field for field in sorted(baseline.keys() | run["identity"].keys())
                if baseline.get(field) != run["identity"].get(field)
            ]
            if different:
                raise ValueError(
                    f"{run['directory']}: cannot merge different {', '.join(different)}"
                )
        known_options = [run["build"]["options"] for run in runs if run["build"]]
        if any(options != known_options[0] for options in known_options[1:]):
            raise ValueError("cannot merge different recorded build options")
        selections = [run["selection"] for run in runs if run["selection"]]
        arches = {selection["arch"] for selection in selections if selection["arch"]}
        arches.update(run["context"]["arch"] for run in runs if run["context"].get("arch"))
        if len(arches) > 1:
            raise ValueError("cannot merge different guest architectures")
        if len({tuple(sorted(selection["suites"] or ())) for selection in selections}) > 1:
            raise ValueError("cannot merge different recorded guest suite filters")
    for name, group in groups.items():
        finalize_group(name, group, runs)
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
    parser.add_argument("--multi-abi", action="store_true", help="select one libc directory within a shared guest boot")
    parser.add_argument("runs", nargs="+", type=Path)
    args = parser.parse_args()
    try:
        report = build_report(args.libc, args.runs, args.inventory, args.multi_abi)
    except (OSError, KeyError, TypeError, ValueError) as error:
        parser.error(str(error))
    print(json.dumps(report, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
