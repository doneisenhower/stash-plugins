"""Runs tests/harness.html in headless Chrome. Skipped if no Chrome is installed."""

import html
import re
import shutil
import subprocess
import unittest
from pathlib import Path
from typing import Optional

HERE = Path(__file__).resolve().parent
BROWSERS = ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser")


def find_browser() -> Optional[str]:
    for name in BROWSERS:
        path = shutil.which(name)
        if path:
            return path
    return None


class HarnessTest(unittest.TestCase):
    def test_controller_scenarios(self) -> None:
        self.run_page("harness.html")

    def test_wiring_neutralises_mobile_ui(self) -> None:
        self.run_page("wiring.html")

    def run_page(self, name: str) -> None:
        browser = find_browser()
        if browser is None:
            self.skipTest("no Chrome or Chromium installed")
        out = subprocess.run(
            [browser, "--headless=new", "--disable-gpu", "--no-sandbox",
             "--virtual-time-budget=5000", "--dump-dom", (HERE / name).as_uri()],
            capture_output=True, text=True, timeout=120, check=False,
        ).stdout
        match = re.search(r'<pre id="out">(.*?)</pre>', out, re.S)
        self.assertIsNotNone(match, f"harness produced no output:\n{out[-2000:]}")
        assert match is not None
        result = html.unescape(match.group(1))
        print(result)
        self.assertIn("ALL PASSED", result, result)
        self.assertNotIn("FAIL", result.replace("FAILED", ""), result)


if __name__ == "__main__":
    unittest.main()
