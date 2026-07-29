#!/usr/bin/env python3

import argparse
import datetime
import json
import pathlib
import subprocess
import sys


PROJECT_ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_CONFIG = PROJECT_ROOT / "benchmarks" / "scenarios.json"
DEFAULT_OUTPUT = PROJECT_ROOT / "benchmarks" / "results"


def parse_arguments() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Build once and run isolated Scratchpad benchmark scenarios."
    )
    parser.add_argument("--config", type=pathlib.Path, default=DEFAULT_CONFIG)
    parser.add_argument("--output-dir", type=pathlib.Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--scenario", action="append", help="Scenario to run; repeatable.")
    parser.add_argument("--repeat", type=int, default=1)
    return parser.parse_args()


def main() -> int:
    arguments = parse_arguments()
    if arguments.repeat < 1:
        raise ValueError("--repeat must be greater than zero")

    config_path = arguments.config.resolve()
    config = json.loads(config_path.read_text(encoding="utf-8"))
    available = [scenario["name"] for scenario in config["scenarios"]]
    selected = arguments.scenario or available
    unknown = sorted(set(selected) - set(available))
    if unknown:
        raise ValueError(f"unknown scenarios: {', '.join(unknown)}")

    subprocess.run(
        ["cargo", "build", "--release", "--locked"],
        cwd=PROJECT_ROOT,
        check=True,
    )
    binary = PROJECT_ROOT / "target" / "release" / "scratchpad"
    output_directory = arguments.output_dir.resolve()
    output_directory.mkdir(parents=True, exist_ok=True)

    for repeat_index in range(1, arguments.repeat + 1):
        for scenario_name in selected:
            timestamp = datetime.datetime.now(datetime.UTC).strftime(
                "%Y%m%dT%H%M%S.%fZ"
            )
            output = output_directory / (
                f"{timestamp}-{scenario_name}-{repeat_index:02d}.json"
            )
            subprocess.run(
                [
                    binary,
                    "benchmark",
                    "--config",
                    config_path,
                    "--scenario",
                    scenario_name,
                    "--output",
                    output,
                ],
                cwd=PROJECT_ROOT,
                check=True,
            )
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError) as error:
        print(f"benchmark runner failed: {error}", file=sys.stderr)
        sys.exit(1)
