"""Rebuild the Linux v7.3 IPv4 reader fixture locally and run the original Rust tests.

Pass the unmodified linux-7.3.tar.xz from kernel.org and a CBM binary from the
release. No downloads, kernel build, or pre-existing index are needed.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import tarfile
import tempfile


ROOT = Path(__file__).resolve().parents[1]
# https://cdn.kernel.org/pub/linux/kernel/v7.x/sha256sums.asc
ARCHIVE_SHA256 = "87363c24f10e06321eb362765521094e94471f6bff8bce2d6b3e40f39f004953"
CASES = [
    "facts::entity_tests::replay_ipv4_drill_ranges_and_calls",
    "facts::c_family::tests::fingerprints_are_the_bytes_they_were_on_a_real_tree",
    "change_diff::reader_tests::measure_c_readers_on_a_real_tree",
]


def sources(archive, root):
    files = []
    with archive.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != ARCHIVE_SHA256:
            raise ValueError("Expected the official, unmodified Linux 7.3 source archive")
        stream.seek(0)
        with tarfile.open(fileobj=stream, mode="r|xz") as tar:
            for member in tar:
                path = PurePosixPath(member.name)
                if path.parts[:3] != ("linux-7.3", "net", "ipv4") or path.suffix not in (".c", ".h"):
                    continue
                destination = root.joinpath(*path.parts[1:])
                if not member.isfile() or not destination.resolve().is_relative_to(root):
                    raise ValueError(f"Unexpected source entry {path}")
                destination.parent.mkdir(exist_ok=True, parents=True)
                with tar.extractfile(member) as source, destination.open("xb") as out:
                    shutil.copyfileobj(source, out)
                files.append(destination.relative_to(root).as_posix())
    if len(files) != 130:
        raise ValueError(f"Expected 130 IPv4 inputs, got {len(files)}")
    return sorted(files)


def snapshot(work, binary, root):
    cache = work / "cache"
    cache.mkdir()
    directory = work / "cbm"
    directory.mkdir()
    env = dict(os.environ, CBM_CACHE_DIR=str(cache), CBM_INDEX_SUPERVISOR="0")

    def call(method, **params):
        request = directory / "request.json"
        request.write_text(json.dumps(params), encoding="utf8")
        result = subprocess.check_output(
            [binary, "cli", method, "--args-file", request.name, "--format", "json"],
            stdin=subprocess.DEVNULL, cwd=directory, env=env, timeout=180,
        )
        reply = json.loads(result)
        if reply.get("error") or reply.get("isError") or reply.get("status") == "error":
            raise ValueError(f"Reader rejected {method}")
        return reply

    call("index_repository", repo_path=str(root), name="linux", persistence=False)
    # Preserve the captured six-column layout. The call endpoints use columns 0 and 3.
    for name, pattern, fields in [
        ("nodes", "MATCH (n)", "n.qualified_name, n.name, n.file_path, n.start_line, n.end_line, labels(n)"),
        ("calls", "MATCH (a)-[:CALLS]->(b)", "a.qualified_name, a.name, a.file_path, b.qualified_name, b.name, b.file_path"),
    ]:
        data = call("query_graph", project="linux", query=f"{pattern} RETURN {fields}", max_rows=100000)
        rows = data["rows"]
        if (data.get("truncated") or not 0 < len(rows) < 100000
                or data["columns"] != fields.split(", ") or any(len(row) != 6 for row in rows)):
            raise ValueError(f"Incomplete or incompatible {name} snapshot")
        (directory / f"{name}.json").write_text(json.dumps(data), encoding="utf8")
        print(f"{len(rows)} {name}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--reader", type=Path, required=True)
    args = parser.parse_args()
    pins = json.loads((ROOT / "packaging/cbm-0.9.0.json").read_bytes())["platforms"]
    with tempfile.TemporaryDirectory(prefix="coevon-ipv4-") as scratch:
        work = Path(scratch).resolve()
        reader = work / ("codebase-memory-mcp.exe" if os.name == "nt" else "codebase-memory-mcp")
        shutil.copyfile(args.reader, reader)
        with reader.open("rb") as handle:
            if hashlib.file_digest(handle, "sha256").hexdigest() not in {p["binary_sha256"] for p in pins.values()}:
                raise ValueError("Expected a pinned CBM 0.9.0 executable")
        reader.chmod(0o700)
        root = work / "linux"
        files = work / "files.txt"
        files.write_text("\n".join(sources(args.archive, root)) + "\n", encoding="utf8", newline="\n")
        snapshot(work, reader, root)
        results = work / "ranges.jsonl"
        env = dict(os.environ, ARCHMAP_C_ROOT=str(root), ARCHMAP_C_FILES=str(files),
                   ARCHMAP_C_REPLAY=str(work), ARCHMAP_C_RESULTS=str(results),
                   ARCHMAP_C_MEASURE_DIFF="1", ARCHMAP_FINGERPRINT_TREE=str(root))
        run = subprocess.run(
            ["cargo", "test", "--locked", "--offline", "-p", "archmap-infra", "--lib",
             "--", "--ignored", "--exact", "--test-threads=1", *CASES],
            cwd=ROOT, env=env, timeout=900, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )
        print(run.stdout.decode("utf8", errors="replace"))
        run.check_returncode()
        if not all(f"test {case} ... ok".encode() in run.stdout for case in CASES):
            raise RuntimeError("The expected regression tests did not all run")
        records = [json.loads(row) for row in results.read_bytes().splitlines()]
        if sorted(row["file"] for row in records) != files.read_text(encoding="utf8").splitlines():
            raise RuntimeError("The reader did not measure the entire input")
        print(f"Verified all {len(records)} files, {sum(row['trusted'] for row in records)} using precise ranges")


if __name__ == "__main__":
    main()
