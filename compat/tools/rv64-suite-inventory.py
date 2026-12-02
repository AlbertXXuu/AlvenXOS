#!/usr/bin/env python3
"""Inventory the twelve RV64 competition suites from an original EXT4 image.

Print JSON for result accounting. The optional TSV includes only selected
ordinary LTP conformance cases, ordered with the baseline cases first.
"""
import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import subprocess


SUITES = (
    "busybox", "basic", "lua", "libctest", "iozone", "unixbench",
    "iperf", "libcbench", "lmbench", "cyclictest", "ltp", "netperf",
)
LTP_BASELINE = ("fork01", "getpid01", "getpid02", "stat01", "stat02", "stat03")
# These syscall families cover file I/O, directory operations, and process
# identity. Select canonical tests whose source is from that same family.
LTP_FAMILIES = {
    "chdir", "close", "dup", "dup2", "dup3", "fstat", "getegid", "geteuid",
    "getgid", "getpid", "getppid", "getuid", "mkdir", "open", "pipe", "pipe2",
    "preadv", "preadv2", "pwritev", "pwritev2", "read", "stat", "times",
    "umask", "uname", "unlink", "write",
}


def read_image(image, command):
    result = subprocess.run(
        ["debugfs", "-R", command, str(image)],
        check=True, capture_output=True,
    )
    errors = [
        line for line in result.stderr.decode(errors="replace").splitlines()
        if not line.startswith("debugfs ")
    ]
    if errors:
        raise ValueError(f"{command}: {'; '.join(errors)}")
    return result.stdout


def read_text(image, path):
    return read_image(image, f"cat {path}").decode()


def commands(script, program):
    return [
        line.strip() for line in script.splitlines()
        if line.strip().startswith(f"./{program} ")
    ]


def numbered(lines):
    return [
        {"id": f"cmd-{index:02}", "command": line}
        for index, line in enumerate(lines, 1)
    ]


def ltp_cases(image, prefix, selection):
    metadata = json.loads(read_text(image, f"{prefix}/metadata/ltp.json"))
    tests = metadata["tests"]
    exclusions = {
        name for name, test in tests.items()
        if any(tag[0].upper() == "CVE" for tag in test.get("tags", []))
    }
    for line in read_text(image, f"{prefix}/runtest/cve").splitlines():
        fields = line.split()
        if fields and not fields[0].startswith("#"):
            exclusions.update(PurePosixPath(word).name for word in fields[:2])

    entries = read_image(image, f"ls -p {prefix}/testcases/bin").decode()
    names = sorted(
        match[1] for match in re.finditer(
            r"^/[^/]+/100[0-7]+/[^/]+/[^/]+/([^/]+)/", entries, re.M,
        )
    )
    if not names:
        raise ValueError(f"{prefix}/testcases/bin contains no regular files")

    def order(name):
        if name in LTP_BASELINE:
            return (0, LTP_BASELINE.index(name))
        return (1, name)

    cases = []
    for name in sorted(names, key=order):
        case = {"id": name, "path": f"{prefix}/testcases/bin/{name}"}
        test = tests.get(name, {})
        source = test.get("fname", "")
        family = PurePosixPath(source).parent.name
        numbered_source = re.fullmatch(rf"{re.escape(family)}_?[0-9]+\.c", PurePosixPath(source).name)
        ordinary = (
            source.startswith("testcases/kernel/syscalls/")
            and family in LTP_FAMILIES and numbered_source is not None
        )
        needs = {key: value for key, value in test.items() if key.startswith("needs_")}
        device = {
            key: test[key]
            for key in ("needs_device", "mount_device", "format_device", "all_filesystems")
            if test.get(key) == "1"
        }
        case["requirements"] = needs | device
        if name in exclusions or re.match(r"cve[-_]", name, re.I):
            case.update(decision="not_run", reason="vulnerability regression")
        elif ordinary and device:
            case.update(decision="not_run", reason="requires a dedicated LTP test block device")
        elif name in LTP_BASELINE or (selection == "functional" and ordinary):
            default = int(metadata["defaults"]["timeout"])
            timeout = test.get("timeout", default)
            runtime = test.get("max_runtime", 0)
            timeout = int(timeout) if str(timeout).isdigit() else default
            runtime = int(runtime) if str(runtime).isdigit() else 0
            case.update(
                decision="run", timeout_seconds=max(60, timeout + runtime + 15),
                upstream_source=source,
            )
        else:
            case.update(decision="not_run", reason="outside the selected ordinary syscall cases")
        cases.append(case)
    return cases


def suite_inventory(image, libc, selection):
    base = f"/{libc}"
    suites = {}
    for name in SUITES:
        entry = f"{base}/{name}_testcode.sh"
        raw_script = read_image(image, f"cat {entry}")
        script = raw_script.decode()
        suites[name] = {"entry": entry, "script_sha256": hashlib.sha256(raw_script).hexdigest()}

        if name == "basic":
            script_cases = read_text(image, f"{base}/basic/run-all.sh")
            block = re.search(r'^tests="([^"]+)"', script_cases, re.M)
            if block is None:
                raise ValueError(f"{base}/basic/run-all.sh has no tests block")
            cases = [{"id": item} for item in block[1].split()]
        elif name == "busybox":
            rows = read_text(image, f"{base}/busybox_cmd.txt").splitlines()
            cases = numbered([line.strip() for line in rows if line.strip()])
        elif name == "lua":
            cases = [{"id": row.split()[1], "command": row} for row in commands(script, "test.sh")]
        elif name == "libctest":
            cases = []
            for linkage in ("static", "dynamic"):
                recipe = read_text(image, f"{base}/run-{linkage}.sh")
                for row in commands(recipe, "runtest.exe"):
                    cases.append({"id": f"{linkage}-{row.split()[-1]}", "command": row})
        elif name == "iozone":
            cases = numbered(commands(script, "iozone"))
        elif name == "lmbench":
            cases = numbered(commands(script, "lmbench_all"))
        elif name in ("iperf", "cyclictest", "netperf"):
            cases = [
                {"id": match[1]}
                for match in re.finditer(rf'^run_{name} "?([A-Z][A-Z_0-9]+)"? ', script, re.M)
            ]
        elif name == "unixbench":
            cases = [
                {"id": match[1], "command": line}
                for line in script.splitlines() if not line.lstrip().startswith("#")
                if (match := re.search(r"Unixbench ([A-Z][A-Z_0-9]+) test", line))
            ]
        elif name == "libcbench":
            cases = numbered([line for line in script.splitlines() if line.strip() == "./libc-bench"])
            binary = read_image(image, f"cat {base}/libc-bench")
            labels = re.findall(rb"(?<![A-Za-z0-9_])(b_[a-z0-9_]+ \([^\x00\r\n]{1,80}\))\x00", binary)
            suites[name]["measurements"] = [
                {"id": label.replace(" (", "(", 1), "label": label}
                for label in dict.fromkeys(raw.decode() for raw in labels)
            ]
        elif name == "ltp":
            cases = ltp_cases(image, f"{base}/ltp", selection)

        ids = {case["id"] for case in cases}
        if not ids or len(ids) != len(cases):
            raise ValueError(f"empty or duplicate case IDs for {entry}")
        suites[name]["cases"] = cases

    return {"libc": libc, "source": str(image.resolve()), "suites": suites}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image", type=Path, help="original raw competition EXT4 image")
    parser.add_argument("--libc", required=True, choices=("glibc", "musl"))
    parser.add_argument("--ltp-selection", choices=("baseline", "functional"), default="functional")
    parser.add_argument("--ltp-tsv", type=Path, help="write selected case name and timeout TSV")
    args = parser.parse_args()

    try:
        inventory = suite_inventory(args.image, args.libc, args.ltp_selection)
        if args.ltp_tsv is not None:
            rows = (
                f"{case['id']}\t{case['timeout_seconds']}\n"
                for case in inventory["suites"]["ltp"]["cases"] if case["decision"] == "run"
            )
            args.ltp_tsv.write_text("".join(rows), encoding="utf-8")
        print(json.dumps(inventory, ensure_ascii=False, indent=2))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
