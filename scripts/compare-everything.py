"""Compare filename searches against isolated NTFS folder indexes."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


def compare(base, directories, files_per_directory, everything, es, rseek):
    base.mkdir()
    root = base / "files"
    root.mkdir()
    paths = []
    for directory in range(directories):
        folder = root / str(directory)
        folder.mkdir()
        for number in range(files_per_directory):
            path = folder / f"report-{number}.txt"
            path.touch()
            paths.append(path)

    instance = "RSeekBench" + uuid.uuid4().hex[:12]
    ini = base / "bench.ini"
    everything_db = base / "bench.db"
    ini.write_text(
        "[Everything]\n"
        "app_data=0\nrun_as_admin=0\n"
        "auto_include_fixed_volumes=0\nauto_include_removable_volumes=0\n"
        "auto_include_fixed_refs_volumes=0\nauto_include_removable_refs_volumes=0\n"
        "index_size=1\nindex_date_created=1\nindex_date_modified=1\nindex_attributes=1\n"
        f"folders={root}\n"
        "folder_monitor_changes=1\nshow_tray_icon=0\n"
        "allow_http_server=0\nallow_etp_server=0\n",
        encoding="utf-8",
    )
    es_command = [es, "-instance", instance]
    rseek_profile = ["--data-dir", base / "profile"]
    everything_command = [everything, "-instance", instance, "-config", ini, "-db", everything_db]
    process = subprocess.Popen([*everything_command, "-startup"], cwd=base)
    try:
        for _ in range(30):
            result = subprocess.run(
                [*es_command, "-timeout", "2000", "-no-digit-grouping", "-get-result-count", "file:"],
                capture_output=True, timeout=6,
            )
            if result.returncode == 0 and result.stdout.strip() == str(len(paths)).encode():
                break
            time.sleep(0.2)
        else:
            raise RuntimeError(f"Everything did not index the expected scope: {result!r}")

        indexed = json.loads(subprocess.check_output(
            [rseek, "--reindex", "--root", root, *rseek_profile], timeout=60,
        ))
        if indexed["indexed"] != len(paths) + directories + 1:
            raise RuntimeError(f"RSeekLite did not index the expected scope: {indexed!r}")

        for query in ("report-5", "report"):
            expected = sorted(str(path).encode("utf-8") for path in paths if query in path.name)
            commands = [
                ("Everything", [*es_command, "-full-path-and-name", "-sort", "name-ascending", query]),
                ("RSeekLite", [rseek, "--search", query, "--sort", "name", *rseek_profile]),
            ]
            for run in range(10):
                order = commands if run % 2 else reversed(commands)
                for tool, command in order:
                    start = time.perf_counter()
                    result = subprocess.run(command, timeout=60, stdout=subprocess.PIPE)
                    if tool != "RSeekLite" or expected or result.returncode != 1:
                        result.check_returncode()
                    output = result.stdout
                    elapsed = (time.perf_counter() - start) * 1000
                    if sorted(output.splitlines()) != expected:
                        raise RuntimeError(f"{tool} returned unexpected paths for {query!r}")
                    if run:
                        yield dict(stage="search", tool=tool, query=query, run=run,
                                   cli_wall_ms=elapsed, returned_paths=len(expected), files=len(paths))

        subprocess.run([*es_command, "-save-db"], check=True, timeout=30)
        for tool, database in [
            ("Everything", everything_db), ("RSeekLite", Path(indexed["database"])),
        ]:
            yield dict(stage="database", tool=tool, files=len(paths), index_bytes=database.stat().st_size)
        yield dict(
            stage="versions", files=len(paths),
            everything=subprocess.check_output([*es_command, "-get-everything-version"], timeout=10).decode().strip(),
            es=subprocess.check_output([es, "-version"], timeout=10).decode().strip(),
            rseeklite=subprocess.check_output([rseek, "--version"], timeout=10).decode().strip(),
        )
    finally:
        try:
            subprocess.run([*everything_command, "-exit"], cwd=base, timeout=10)
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--everything", type=Path, required=True)
    parser.add_argument("--es", type=Path, required=True)
    parser.add_argument("--rseek", type=Path, default=Path("target/x86_64-pc-windows-msvc/release/RSeekLite.exe"))
    parser.add_argument("--out", type=Path, default=Path("benchmarks/everything.jsonl"))
    args = parser.parse_args()
    tools = [path.resolve(strict=True) for path in (args.everything, args.es, args.rseek)]
    with tempfile.TemporaryDirectory(prefix="rseek-compare-") as temp:
        rows = []
        for directories, files_per_directory in ((16, 64), (250, 200)):
            base = Path(temp) / str(directories * files_per_directory)
            rows.extend(compare(base, directories, files_per_directory, *tools))
        args.out.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")


if __name__ == "__main__":
    main()
