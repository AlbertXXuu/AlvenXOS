"""Negative controls for the D LoongArch LTP verifier. No guest or network required."""
import csv
from pathlib import Path
import shutil
import subprocess
import sys
import runpy
from tempfile import TemporaryDirectory
import unittest

ROOT = Path(__file__).resolve().parent
check_la_ltp = runpy.run_path(str(ROOT / "verify_evidence.py"))["check_la_ltp"]
with (ROOT / "evidence/runs.tsv").open(encoding="utf-8") as manifest:
    row = next(r for r in csv.DictReader(manifest, delimiter="\t") if r["id"] == "la-ltp")
    EXPECTED = [row["kernel_in"], row["disk_in"]]
LA = (ROOT / "evidence/la-ltp.txt").read_text(encoding="utf-8")
RV = (ROOT / "evidence/rv-ltp-net.txt").read_text(encoding="utf-8")


class FrozenLtp(unittest.TestCase):
    def replay(self, text, status=0, damage=None):
        with TemporaryDirectory() as tmp:
            path = Path(tmp)
            (path / "serial.log").write_bytes(text.encode())
            (path / "host-status.txt").write_text(str(status))
            for phase in ("input", "output"):
                values = EXPECTED.copy()
                if phase == damage:
                    values[int(phase == "output")] = "0" * 64
                lines = [f"{digest}  {name}\n" for digest, name in zip(values, ("kernel-la", "disk"))]
                (path / f"{phase}.sha256").write_text("".join(lines))
            check_la_ltp(path, EXPECTED)

    def test_wrong_identity(self):
        for phase in ("input", "output"):
            with self.subTest(phase=phase), self.assertRaises(ValueError):
                self.replay(LA, damage=phase)

    def test_original(self):
        self.replay(LA)

    def test_timeout(self):
        with self.assertRaises(ValueError):
            self.replay(LA, 124)

    def test_other_arch_with_same_five_cases(self):
        text = RV
        for abi in ("glibc", "musl"):
            start = text.index(f"#### OS COMP TEST GROUP START netperf-{abi}")
            end = text.index("\n", text.rindex(f"#### OS COMP TEST GROUP END netperf-{abi}"))
            text = text[:start] + text[end+1:]
        self.assertEqual(text.count("RUN LTP CASE "), 10)
        with self.assertRaises(ValueError):
            self.replay(text)

    def test_mutations(self):
        declaration = next(x for x in LA.splitlines(keepends=True) if "suite ABI=glibc" in x)
        group = "#### OS COMP TEST GROUP START ltp-glibc ####\n"
        changes = {
            "missing ABI": (declaration, ""),
            "repeated ABI": (declaration, declaration * 2),
            "late ABI": (declaration + group, group + declaration),
            "missing case start": ("[SUITE-CASE-START] waitid10", ""),
            "missing plan": ("[SUITE-PLAN] nanosleep01", ""),
            "failed subtest": ("TPASS:", "TFAIL:"),
            "wrong wait status": ("si_status == SIGFPE (8)", "si_code == CLD_DUMPED (3)"),
            "clock": ("passed for clock CLOCK_REALTIME", "passed for clock CLOCK_MONOTONIC"),
            "case exit": ("status=pass exit=0", "status=pass exit=1"),
            "cleanup": (" remaining=0", " remaining=1"),
            "filter": ('filter=Some("ltp")', 'filter=Some("ltp,netperf")'),
            "architecture": ("arch = loongarch64", "arch = riscv64"),
            "missing RUN": ("RUN LTP CASE fork01\n", ""),
            "wrong RUN": ("RUN LTP CASE fork01", "RUN LTP CASE waitid10"),
            "additional RUN": ("RUN LTP CASE fork01", "RUN LTP CASE fork01\nRUN LTP CASE fork01"),
            "missing summary": ("Summary:\n", ""),
            "split summary": ("Summary:\n", "Summary:\n\n"),
            "repeated summary": ("Summary:\n", "Summary:\nSummary:\n"),
            "split counts": ("failed   0\n", "failed   0\n\n"),
            "lost assertion": ("child_pid == pid (4)", "correct child status returned 42"),
            "wrong timer": ("signal: SIGALRM", "signal: SIGPROF"),
            "duplicate duration": ("2000us 500 iterations", "1000us 500 iterations"),
            "partial": ("passed   18", "passed   17"),
            "warning": ("warnings 0", "warnings 1"),
            "exit": ("FAIL LTP CASE fork01 : 0", "FAIL LTP CASE fork01 : 1"),
            "session": ("fork01 session=2 remaining", "fork01 session=5 remaining"),
            "residual": ("remaining_pcbs=0", "remaining_pcbs=2"),
            "group": ("#### OS COMP TEST GROUP END ltp-musl ####", ""),
            "process table": ("1 pcb(s) left", "2 pcb(s) left"),
        }
        for key, (old, new) in changes.items():
            with self.subTest(change=key):
                self.assertIn(old, LA)
                with self.assertRaises(ValueError):
                    self.replay(LA.replace(old, new, 1))


class Archive(unittest.TestCase):
    def test_changed_documents_and_evidence(self):
        # Keep the working tree and every original input untouched.
        with TemporaryDirectory() as tmp:
            doc = Path(tmp) / "docs/contest"
            tools = Path(tmp) / "compat/tools"
            tools.mkdir(parents=True)
            for name in ("arch-baseline.tsv", "rv64-suite-report.py"):
                shutil.copy2(ROOT.parents[1] / "compat/tools" / name, tools)
            shutil.copytree(ROOT / "evidence", doc / "evidence")
            for name in ("verify_evidence.py", "design-report.md"):
                shutil.copy2(ROOT / name, doc / name)
            cmd = [sys.executable, "-B", str(doc / "verify_evidence.py")]
            subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
            for name, old, new in (
                ("evidence/applications.txt", "Git", "Foo"),
                ("evidence/vm-wait.txt", "baseline", "baseline!"),
                ("evidence/timer-stop.txt", "a0d0", "a0d1"),
                ("design-report.md", "+7.55%", "+7.56%"),
                ("design-report.md", "-1.36%", "+1.36%"),
                ("design-report.md", "| 1.147 |", "| 1.247 |"),
                ("design-report.md", "| TFAIL | TPASS |", "| TPASS | TPASS |"),
                ("evidence/runs.tsv", "la-first\tC\t124", "la-first\tC\t0"),
                ("evidence/runs.tsv", "la-net\tD\t124", "la-net\tD\t0"),
            ):
                with self.subTest(file=name, change=old):
                    path = doc / name
                    original = path.read_bytes()
                    self.assertIn(old.encode(), original)
                    try:
                        path.write_bytes(original.replace(old.encode(), new.encode(), 1))
                        result = subprocess.run(cmd, capture_output=True)
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn(b"Verification failed:", result.stderr)
                    finally:
                        path.write_bytes(original)


if __name__ == "__main__":
    unittest.main()
