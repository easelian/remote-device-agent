import unittest

from ci_plan import LINUX, MACOS, WINDOWS, plan


class Plan(unittest.TestCase):
    def test_daily_matrix(self):
        self.assertFalse(plan({"README.md"})["native"])
        self.assertFalse(plan({"src/cluster.rs"})["archive"])
        daily = plan({"src/startup/macos/mod.rs", "packaging/install.ps1", "tests/browser_session.rs"})
        self.assertTrue(daily["archive"] and daily["browser"])
        self.assertEqual({m["target"] for m in daily["matrix"]["include"]}, {LINUX, WINDOWS, MACOS})
        self.assertTrue(plan({"src/online_update.rs"})["archive"])

    def test_package_paths(self):
        for path in ("packaging/sfx/build.py", "src/self_update.rs"):
            result = plan({path})
            self.assertTrue(result["archive"])
            self.assertEqual({m["target"] for m in result["matrix"]["include"]}, {LINUX, WINDOWS, MACOS})

    def test_all_build_inputs_and_unknowns(self):
        for paths in [None, {"Cargo.lock"}, {"build.rs"}, {"xtask/src/main.rs"}, {"new", "README.md"}]:
            result = plan(paths)
            self.assertTrue(result["full"] and result["browser"] and result["archive"])
            self.assertEqual(len(result["matrix"]["include"]), 8)
