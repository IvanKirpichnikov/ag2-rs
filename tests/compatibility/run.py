"""Run every offline AG2 comparison in its own Python interpreter."""

import argparse
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--list", action="store_true", help="show the discovered scripts and exit")
    args = parser.parse_args()
    scripts = sorted(p for p in HERE.glob("compare*.py")
                     if p.name == "compare.py" or p.name.startswith("compare_"))
    if not scripts:
        parser.error("no AG2 comparisons found")
    if args.list:
        for script in scripts:
            print(script.name)
        return 0

    actions = os.environ.get("GITHUB_ACTIONS") == "true"
    failures = []
    for script in scripts:
        print(f"::group::{script.name}" if actions else f"== {script.name} ==", flush=True)
        result = subprocess.run([sys.executable, "-u", str(script)], cwd=HERE.parents[1])
        if actions:
            print("::endgroup::", flush=True)
        if result.returncode:
            failures.append(script.name)

    print(f"AG2 comparisons passed: {len(scripts) - len(failures)}/{len(scripts)}")
    if failures:
        print("Failed: " + ", ".join(failures), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
