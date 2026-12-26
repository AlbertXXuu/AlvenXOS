"""Negative controls for the historical 4528038 archive and D LoongArch LTP. No guest or network required."""
import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import runpy
from tempfile import TemporaryDirectory
import unittest

ROOT = Path(__file__).resolve().parent
check_la_ltp = runpy.run_path(str(ROOT / "verify_evidence.py"))["check_la_ltp"]
# Small fixtures exercise the byte checks without requiring the original disk.
INPUTS = {"kernel-la": b"kernel fixture", "image.raw": b"disk fixture"}
EXPECTED = [hashlib.sha256(data).hexdigest() for data in INPUTS.values()]
LA = (ROOT / "evidence/la-ltp.txt").read_text(encoding="utf-8")
RV = (ROOT / "evidence/rv-ltp-net.txt").read_text(encoding="utf-8")


class FrozenLtp(unittest.TestCase):
    def replay(self, text, status=0, damage=None, file_change=None):
        with TemporaryDirectory() as tmp:
            path = Path(tmp)
            (path / "serial.log").write_bytes(text.encode())
            (path / "host-status.txt").write_text(str(status))
            for name, data in INPUTS.items():
                # The recorded paths always point to intact copies, even on failure.
                (path / ("listed-" + name)).write_bytes(data)
                if file_change != (name, "missing"):
                    (path / name).write_bytes(b"other" if file_change == (name, "replaced") else data)
            for phase in ("input", "output"):
                values = EXPECTED.copy()
                if phase == damage:
                    values[int(phase == "output")] = "0" * 64
                lines = [f"{digest}  {path / ('listed-' + name)}\n" for digest, name in zip(values, INPUTS)]
                (path / f"{phase}.sha256").write_text("".join(lines), encoding="utf-8")
            check_la_ltp(path, path / "image.raw", EXPECTED)

    def test_bad_files_with_good_records(self):
        for name in INPUTS:
            for change in ("missing", "replaced"):
                with self.subTest(name=name, change=change), self.assertRaisesRegex(ValueError, name):
                    self.replay(LA, file_change=(name, change))

    def test_options_required_together(self):
        for option in ("--disk", "--la-ltp"):
            with self.subTest(option=option):
                cmd = [sys.executable, "-B", str(ROOT / "verify_evidence.py"), option, "."]
                result = subprocess.run(cmd, capture_output=True)
                self.assertEqual(result.returncode, 2)
                self.assertIn(b"--la-ltp and --disk", result.stderr)

    def test_rebuild_requires_explicit_digest(self):
        cmd = [sys.executable, "-B", str(ROOT / "verify_evidence.py"), "--rebuilt-kernel"]
        self.assertEqual(subprocess.run(cmd + [EXPECTED[0]], capture_output=True).returncode, 2)
        for digest in ["", "bad digest", "f" * 63]:
            with self.subTest(digest=digest):
                result = subprocess.run(cmd + [digest, "--la-ltp", ".", "--disk", "."],
                                        capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"invalid pre-boot", result.stderr)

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
            for name in ("verify_evidence.py", "review-4528038.md", "appendix.md"):
                shutil.copy2(ROOT / name, doc / name)
            cmd = [sys.executable, "-B", str(doc / "verify_evidence.py")]
            subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
            manifest = doc / "evidence/integration/runs.json"
            original_manifest = manifest.read_bytes()
            try:
                manifest.unlink()
                result = subprocess.run(cmd, capture_output=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"runs.json", result.stderr)
            finally:
                manifest.write_bytes(original_manifest)
            for name, old, new in (
                ("evidence/integration/runs.json", "8c7db195", "ec337ec6"),
                ("evidence/applications.txt", "Git", "Foo"),
                ("evidence/vm-wait.txt", "baseline", "baseline!"),
                ("evidence/timer-stop.txt", "a0d0", "a0d1"),
                ("review-4528038.md", "44.11 / 31.95", "31.95 / 44.11"),
                ("review-4528038.md", "470.99 | 次/秒", "470.99 | Mbit/s"),
                ("review-4528038.md", "+7.55%", "+7.56%"),
                ("review-4528038.md", "-1.36%", "+1.36%"),
                ("review-4528038.md", "| 1.147 |", "| 1.247 |"),
                ("review-4528038.md", "| TFAIL | TPASS |", "| TPASS | TPASS |"),
                ("evidence/runs.tsv", "la-first\tC\t124", "la-first\tC\t0"),
                ("evidence/runs.tsv", "la-net\tD\t124", "la-net\tD\t0"),
                ("evidence/runs.tsv", "la-rebuilt\tD\t0", "la-rebuilt\tB\t0"),
                ("evidence/la-rebuilt.txt", "RUN LTP CASE fork01", "RUN LTP CASE fork02"),
                ("evidence/runs.tsv", "la-rebuilt-2\tD\t0", "la-rebuilt-2\tB\t0"),
                ("review-4528038.md", "1.179 | 1.180 | 1.200", "1.180 | 1.179 | 1.200"),
                ("review-4528038.md", "1.188 | 1.170 | 1.168", "1.188 | 1.170 | 1.681"),
                ("evidence/runs.tsv", "312e592d22ac81dd20f2439d621989e1fb2279d83995867494a90cad1bf2a4cc",
                 "61ec6bc0c271fd80449b2caa04b680f68b3c542417457bbc9a11cb0eb0cacab1"),
                ("review-4528038.md", "glibc 1 | glibc 2", "glibc 2 | glibc 1"),
                ("review-4528038.md", "glibc | musl | 单位", "musl | glibc | 单位"),
                ("review-4528038.md", "B RV64 中位数 ms", "B 龙芯中位数 ms"),
                ("evidence/runs.tsv", "312e592d22ac81dd20f2439d621989e1fb2279d83995867494a90cad1bf2a4cc", ""),
                ("evidence/runs.tsv", "66c54c6e9c21388c", "invalid-raw-hash"),
                ("evidence/runs.tsv", "la-ltp\tD\t0", "la-ltp\tA\t0"),
                ("evidence/runs.tsv", "rv-period\tB\t0", "rv-period\tD\t0"),
                ("evidence/runs.tsv", "io-baseline-1\te4dbb43", "io-baseline-1\t0efbdc4"),
                ("appendix.md", "| D · 龙芯五项 |", "| A · 龙芯五项 |"),
                ("appendix.md", "| LA | 龙芯竞赛复合盘 | `9b6ad", "| LA | 龙芯竞赛复合盘 | `ab6ad"),
                ("appendix.md", "| LA | `bc3c5856", "| LA | `cc3c5856"),
                ("appendix.md", "| 批次 | 优化前 e4dbb43 |", "| 批次 | 优化前 0efbdc4 |"),
                ("appendix.md", "| iozone | `be23147", "| iozone | `ce23147"),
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
