"""Simulate validate_all commands to inspect guest prerequisites without hardware."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[2] / "tools/validate_all.sh"

STUBS = r"""
cargo() { return 0; }
make() { return 0; }
sh() {
    case "$1" in
        tools/vm/build_guest_test.sh) [ "$FAILED_STEP" != guest_build ] ;;
        tools/vm/build_initramfs.sh) [ "$FAILED_STEP" != initramfs ] ;;
        *) return 0 ;;
    esac
}
bash() {
    case "$*" in
        "tools/gp106/check.sh all") return "${GP106_STATUS:-0}" ;;
        *) return 0 ;;
    esac
}
python3() {
    case "$*" in
        tools/vm/run_guest.py) [ "$FAILED_STEP" != guest ] ;;
        *) return 0 ;;
    esac
}
sudo() { return 0; }
modinfo() { return 0; }
sha256sum() { return 0; }
"""


class GuestStepTests(unittest.TestCase):
    def simulate(self, failed_step, extra_args=(), extra_env=None):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        root = Path(work.name)
        script = root / "tools/validate_all.sh"
        script.parent.mkdir()
        shutil.copyfile(SCRIPT, script)
        functions = root / "simulated_commands.sh"
        functions.write_text(STUBS, encoding="utf-8")
        env = dict(os.environ, BASH_ENV="", FAILED_STEP=failed_step)
        env.pop("NV_RS_SKIP_LIVE", None)
        if extra_env:
            env.update(extra_env)
        run = subprocess.run(
            [
                "/bin/bash",
                "-c",
                'source "$1" && shift && declare -F sudo sh python3 >/dev/null && source "$0"',
                str(script),
                str(functions),
                *extra_args,
            ],
            env=env,
            capture_output=True,
            text=True,
        )
        return run, root

    def test_failed_guest_build_skips_archive_and_both_guests(self):
        result, root = self.simulate("guest_build")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL guest_build ", result.stdout)
        for step in ("initramfs", "guest", "guest_iommu"):
            self.assertIn(f"SKIP {step} (guest build failed)", result.stdout)
            self.assertEqual((root / f"target/validate-logs/{step}.log").read_text(), "guest build failed\n")

    def test_failed_archive_skips_both_guests(self):
        result, _ = self.simulate("initramfs")
        self.assertEqual(result.returncode, 1)
        self.assertIn("PASS guest_build\n", result.stdout)
        self.assertIn("FAIL initramfs ", result.stdout)
        self.assertIn("SKIP guest (initramfs build failed)", result.stdout)
        self.assertIn("SKIP guest_iommu (initramfs build failed)", result.stdout)

    def test_direct_guest_failure_does_not_suppress_iommu_result(self):
        result, _ = self.simulate("guest")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL guest ", result.stdout)
        self.assertIn("PASS guest_iommu\n", result.stdout)

    def test_offline_flag_skips_live_step(self):
        result, _ = self.simulate("", extra_args=("--offline",))
        self.assertEqual(result.returncode, 0)
        self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)\n", result.stdout)
        self.assertNotIn("PASS live\n", result.stdout)

    def test_env_skip_live_skips_live_step(self):
        result, _ = self.simulate("", extra_env={"NV_RS_SKIP_LIVE": "1"})
        self.assertEqual(result.returncode, 0)
        self.assertIn("SKIP live (--offline / NV_RS_SKIP_LIVE=1)\n", result.stdout)
        self.assertNotIn("PASS live\n", result.stdout)

    def test_default_runs_live_step(self):
        result, _ = self.simulate("")
        self.assertEqual(result.returncode, 0)
        self.assertIn("PASS live\n", result.stdout)

    def test_gp106_oracles_pass(self):
        result, _ = self.simulate("", extra_args=("--offline",))
        self.assertEqual(result.returncode, 0)
        self.assertIn("PASS gp106_oracles\n", result.stdout)

    def test_gp106_oracles_without_prerequisites_skip(self):
        result, _ = self.simulate("", extra_args=("--offline",), extra_env={"GP106_STATUS": "2"})
        self.assertEqual(result.returncode, 0)
        self.assertIn("SKIP gp106_oracles ", result.stdout)

    def test_gp106_oracles_failure_fails_the_run(self):
        result, _ = self.simulate("", extra_args=("--offline",), extra_env={"GP106_STATUS": "1"})
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL gp106_oracles ", result.stdout)

    def test_unknown_option_fails_with_code_2(self):
        result, _ = self.simulate("", extra_args=("--bogus-option",))
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown option: --bogus-option", result.stderr)


if __name__ == "__main__":
    unittest.main()
