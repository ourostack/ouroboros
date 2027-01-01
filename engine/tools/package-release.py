#!/usr/bin/env python3
"""Deterministic cross-platform release packager and verifier for ouro-v2 and sense binaries.

Creates bit-for-bit reproducible `.tar.gz` (Unix) and `.zip` (Windows) archives
with normalized timestamps, ownership, sorting, and permissions, plus GNU
`sha256sum`-compatible `SHA256SUMS.txt` files. Uses Python 3 stdlib only so it
behaves identically on Linux, macOS, and Windows runners.

Usage:
  package-release.py package --binary <path> [--binary <path>...] --target <triple> --version <ver> --format <tar.gz|zip> --out-dir <dir> [--license <path>]
  package-release.py checksums --dir <dir> --output <path>
  package-release.py verify --dir <dir> --checksums <path> [--expect-binary <name>...]
  package-release.py verify-binaries --bin-dir <dir> --version <ver> --commit <sha>
  package-release.py self-test --binary <path> [--binary <path>...] [--license <path>]
"""

import argparse
import gzip
import hashlib
import io
import os
import pathlib
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile

SAFE_VERSION_RE = re.compile(r"^[0-9A-Za-z._-]+$")
SAFE_TARGET_RE = re.compile(r"^[0-9A-Za-z_-]+$")
SAFE_BINARY_RE = re.compile(r"^[0-9A-Za-z._-]+$")
CHECKSUM_LINE_RE = re.compile(r"^([0-9a-f]{64})  ([^\s/\\]+)$")

# Reproducible archive timestamps (Unix epoch for tar/gzip, DOS epoch for zip).
FIXED_TAR_MTIME = 0
FIXED_ZIP_DATE_TIME = (1980, 1, 1, 0, 0, 0)

# Release smoke check, #6031, 31 December 2026: --version should exit immediately;
# 30 seconds leaves startup headroom on busy runners while bounding a hung binary.
VERSION_TIMEOUT_SECONDS = 30


def verify_binaries(directory: pathlib.Path, version: str, commit: str) -> None:
    """Start every shipped program, without starting its service or using credentials."""
    inventory = pathlib.Path(__file__).resolve().parents[1] / "crates/ouro-core/release-binaries.txt"
    names = inventory.read_text(encoding="utf-8").split()
    if not names:
        raise RuntimeError(f"{inventory}: empty release binary inventory")
    for name in names:
        binary = directory.resolve() / normalize_binary_name(name, os.name == "nt")
        expected = f"{name} {version} ({commit})"
        command = [str(binary), "--version"]
        try:
            result = subprocess.run(
                command, check=True, capture_output=True, text=True,
                timeout=VERSION_TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired as exc:
            raise RuntimeError(
                f"{binary}: --version timed out after {VERSION_TIMEOUT_SECONDS} seconds; "
                f"run {command!r} to diagnose startup"
            ) from exc
        except subprocess.CalledProcessError as exc:
            raise RuntimeError(
                f"{binary}: --version exited {exc.returncode}; stdout={exc.stdout!r}, "
                f"stderr={exc.stderr!r}; run {command!r} to diagnose startup"
            ) from exc
        except OSError as exc:
            raise RuntimeError(
                f"{binary}: cannot start --version: {exc}; rebuild this program and run {command!r}"
            ) from exc
        actual = result.stdout.removesuffix("\n")
        if actual != expected:
            raise RuntimeError(
                f"{binary}: expected {expected!r}, got {actual!r}; stderr={result.stderr!r}; "
                f"rebuild with version {version!r} at commit {commit!r} and run {command!r}"
            )
        print(actual)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def validate_token(value: str, pattern: re.Pattern[str], label: str) -> str:
    if not value or not pattern.match(value) or ".." in value:
        raise ValueError(f"invalid {label}: {value!r}")
    return value


def strip_exe_suffix(name: str) -> str:
    return name[:-4] if name.lower().endswith(".exe") else name


def normalize_binary_name(name: str, is_windows: bool) -> str:
    base = strip_exe_suffix(name)
    validate_token(base, SAFE_BINARY_RE, "binary name")
    return f"{base}.exe" if is_windows else base


def as_binary_list(binaries: pathlib.Path | list[pathlib.Path]) -> list[pathlib.Path]:
    if isinstance(binaries, pathlib.Path):
        return [binaries]
    return list(binaries)


def build_entries(
    binaries: pathlib.Path | list[pathlib.Path],
    target: str,
    version: str,
    license_path: pathlib.Path | None,
) -> tuple[str, list[tuple[str, bytes, int]]]:
    validate_token(version, SAFE_VERSION_RE, "version")
    validate_token(target, SAFE_TARGET_RE, "target")
    bin_list = as_binary_list(binaries)
    if not bin_list:
        raise ValueError("at least one --binary path is required")

    stem = f"ouro-v2-{version}-{target}"
    is_windows = "windows" in target.lower() or any(
        b.name.lower().endswith(".exe") for b in bin_list
    )

    entries: list[tuple[str, bytes, int]] = []
    seen_names: set[str] = set()
    for binary in bin_list:
        if not binary.is_file():
            raise FileNotFoundError(f"binary not found: {binary}")
        bin_name = normalize_binary_name(binary.name, is_windows)
        if bin_name in seen_names:
            raise ValueError(f"duplicate binary name in archive: {bin_name}")
        seen_names.add(bin_name)
        entries.append((f"{stem}/{bin_name}", binary.read_bytes(), 0o755))

    if license_path is not None:
        if not license_path.is_file():
            raise FileNotFoundError(f"license file not found: {license_path}")
        entries.append((f"{stem}/LICENSE", license_path.read_bytes(), 0o644))

    entries.sort(key=lambda item: item[0].encode("utf-8"))
    return stem, entries


def write_deterministic_tar_gz(
    dest: pathlib.Path, entries: list[tuple[str, bytes, int]]
) -> None:
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w", format=tarfile.GNU_FORMAT) as tf:
        for arcname, data, mode in entries:
            info = tarfile.TarInfo(name=arcname)
            info.size = len(data)
            info.mode = mode
            info.mtime = FIXED_TAR_MTIME
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            info.type = tarfile.REGTYPE
            tf.addfile(info, io.BytesIO(data))

    gz_buf = io.BytesIO()
    with gzip.GzipFile(
        filename="",
        mode="wb",
        fileobj=gz_buf,
        compresslevel=9,
        mtime=FIXED_TAR_MTIME,
    ) as gz:
        gz.write(tar_buf.getvalue())

    dest.write_bytes(gz_buf.getvalue())


def write_deterministic_zip(
    dest: pathlib.Path, entries: list[tuple[str, bytes, int]]
) -> None:
    zip_buf = io.BytesIO()
    with zipfile.ZipFile(zip_buf, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
        for arcname, data, mode in entries:
            zi = zipfile.ZipInfo(filename=arcname, date_time=FIXED_ZIP_DATE_TIME)
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.create_system = 3  # Unix external_attr permission encoding
            zi.external_attr = (mode & 0xFFFF) << 16
            zf.writestr(zi, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=9)

    dest.write_bytes(zip_buf.getvalue())


def package_archive(
    binaries: pathlib.Path | list[pathlib.Path],
    target: str,
    version: str,
    fmt: str,
    out_dir: pathlib.Path,
    license_path: pathlib.Path | None,
) -> tuple[pathlib.Path, str]:
    stem, entries = build_entries(binaries, target, version, license_path)
    out_dir.mkdir(parents=True, exist_ok=True)
    if fmt == "tar.gz":
        archive = out_dir / f"{stem}.tar.gz"
        write_deterministic_tar_gz(archive, entries)
    elif fmt == "zip":
        archive = out_dir / f"{stem}.zip"
        write_deterministic_zip(archive, entries)
    else:
        raise ValueError(f"unsupported archive format: {fmt}")
    return archive, sha256_file(archive)


def generate_checksums(directory: pathlib.Path, output: pathlib.Path) -> list[tuple[str, str]]:
    if not directory.is_dir():
        raise FileNotFoundError(f"artifact directory not found: {directory}")

    archives = sorted(
        (
            entry
            for entry in directory.iterdir()
            if entry.is_file()
            and entry.name.startswith("ouro-v2-")
            and (entry.name.endswith(".tar.gz") or entry.name.endswith(".zip"))
        ),
        key=lambda p: p.name.encode("utf-8"),
    )
    if not archives:
        raise RuntimeError(f"no ouro-v2 release archives found in {directory}")

    rows = [(sha256_file(archive), archive.name) for archive in archives]
    output.parent.mkdir(parents=True, exist_ok=True)
    content = "".join(f"{digest}  {name}\n" for digest, name in rows)
    output.write_bytes(content.encode("utf-8"))
    return rows


def assert_safe_member(name: str, archive_name: str) -> None:
    if not name or name.startswith("/") or name.startswith("\\"):
        raise RuntimeError(f"{archive_name}: unsafe absolute member {name!r}")
    parts = name.replace("\\", "/").split("/")
    if ".." in parts:
        raise RuntimeError(f"{archive_name}: path traversal in member {name!r}")


def inspect_archive(
    archive: pathlib.Path, expected_binaries: list[str] | None = None
) -> None:
    is_windows = archive.name.endswith(".zip")
    raw_expected = expected_binaries if expected_binaries else ["ouro-v2"]
    expected = {normalize_binary_name(name, is_windows) for name in raw_expected}
    found: set[str] = set()

    if archive.name.endswith(".tar.gz"):
        with tarfile.open(archive, mode="r:gz") as tf:
            for member in tf.getmembers():
                assert_safe_member(member.name, archive.name)
                if member.mtime != FIXED_TAR_MTIME:
                    raise RuntimeError(
                        f"{archive.name}: non-deterministic mtime {member.mtime} on {member.name}"
                    )
                leaf = member.name.rsplit("/", 1)[-1]
                if leaf in expected:
                    if member.size == 0:
                        raise RuntimeError(f"{archive.name}: binary {member.name} is empty")
                    if (member.mode & 0o111) == 0:
                        raise RuntimeError(
                            f"{archive.name}: binary {member.name} is not executable (mode {oct(member.mode)})"
                        )
                    found.add(leaf)
    elif archive.name.endswith(".zip"):
        with zipfile.ZipFile(archive, mode="r") as zf:
            for info in zf.infolist():
                assert_safe_member(info.filename, archive.name)
                if info.date_time != FIXED_ZIP_DATE_TIME:
                    raise RuntimeError(
                        f"{archive.name}: non-deterministic date_time {info.date_time} on {info.filename}"
                    )
                leaf = info.filename.rsplit("/", 1)[-1]
                if leaf in expected:
                    if info.file_size == 0:
                        raise RuntimeError(f"{archive.name}: binary {info.filename} is empty")
                    found.add(leaf)
    else:
        raise RuntimeError(f"unsupported archive extension: {archive.name}")

    missing = sorted(expected - found)
    if missing:
        raise RuntimeError(
            f"{archive.name}: missing expected binary(s): {', '.join(missing)}"
        )


def verify_checksums(
    directory: pathlib.Path,
    checksums_path: pathlib.Path,
    expected_binaries: list[str] | None = None,
) -> int:
    lines = checksums_path.read_text(encoding="utf-8").splitlines()
    if not lines:
        raise RuntimeError(f"{checksums_path}: empty checksum file")

    seen: set[str] = set()
    for idx, line in enumerate(lines, start=1):
        match = CHECKSUM_LINE_RE.match(line)
        if not match:
            raise RuntimeError(f"{checksums_path}:{idx}: malformed checksum line: {line!r}")
        expected_hash, filename = match.groups()
        if filename in seen:
            raise RuntimeError(f"{checksums_path}:{idx}: duplicate entry for {filename}")
        seen.add(filename)
        archive = directory / filename
        if not archive.is_file():
            raise RuntimeError(f"{checksums_path}:{idx}: missing archive {archive}")
        actual_hash = sha256_file(archive)
        if actual_hash != expected_hash:
            raise RuntimeError(
                f"{filename}: SHA-256 mismatch (expected {expected_hash}, actual {actual_hash})"
            )
        inspect_archive(archive, expected_binaries=expected_binaries)

    return len(seen)


def run_self_test(
    binaries: pathlib.Path | list[pathlib.Path], license_path: pathlib.Path | None
) -> None:
    bin_list = as_binary_list(binaries)
    expected_names = [strip_exe_suffix(b.name) for b in bin_list]

    with tempfile.TemporaryDirectory(prefix="ouro-v2-pkg-selftest-") as tmp:
        root = pathlib.Path(tmp)
        run_a = root / "run-a"
        run_b = root / "run-b"

        # Verify bit-for-bit determinism across repeated packaging of .tar.gz and .zip,
        # including reversed input order for multi-binary archives.
        tar_a, tar_hash_a = package_archive(
            bin_list, "x86_64-unknown-linux-gnu", "v2-0.0.0-dryrun", "tar.gz", run_a, license_path
        )
        tar_b, tar_hash_b = package_archive(
            list(reversed(bin_list)),
            "x86_64-unknown-linux-gnu",
            "v2-0.0.0-dryrun",
            "tar.gz",
            run_b,
            license_path,
        )
        if tar_hash_a != tar_hash_b or tar_a.read_bytes() != tar_b.read_bytes():
            raise RuntimeError("tar.gz packaging is not bit-for-bit deterministic")

        zip_a, zip_hash_a = package_archive(
            bin_list, "x86_64-pc-windows-msvc", "v2-0.0.0-dryrun", "zip", run_a, license_path
        )
        zip_b, zip_hash_b = package_archive(
            list(reversed(bin_list)),
            "x86_64-pc-windows-msvc",
            "v2-0.0.0-dryrun",
            "zip",
            run_b,
            license_path,
        )
        if zip_hash_a != zip_hash_b or zip_a.read_bytes() != zip_b.read_bytes():
            raise RuntimeError("zip packaging is not bit-for-bit deterministic")

        sums = run_a / "SHA256SUMS.txt"
        rows = generate_checksums(run_a, sums)
        if len(rows) != 2:
            raise RuntimeError(f"expected 2 checksum rows, got {len(rows)}")

        verified = verify_checksums(run_a, sums, expected_binaries=expected_names)
        if verified != 2:
            raise RuntimeError(f"expected 2 verified archives, got {verified}")

        # Negative test: single-byte tamper must be caught
        raw = bytearray(tar_a.read_bytes())
        raw[-1] ^= 0xFF
        tar_a.write_bytes(bytes(raw))
        try:
            verify_checksums(run_a, sums, expected_binaries=expected_names)
        except RuntimeError as err:
            if "SHA-256 mismatch" not in str(err):
                raise RuntimeError(f"unexpected tamper error: {err}") from err
        else:
            raise RuntimeError("verify_checksums failed to detect archive tampering")

        print(
            f"package-release self-test: PASS (binaries={len(bin_list)} tar.gz={tar_hash_a[:16]}... zip={zip_hash_a[:16]}... tamper-check=ok)"
        )


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Deterministic ouro-v2 release packager")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_pkg = sub.add_parser("package", help="Build one deterministic release archive")
    p_pkg.add_argument("--binary", action="append", type=pathlib.Path, required=True)
    p_pkg.add_argument("--target", required=True)
    p_pkg.add_argument("--version", required=True)
    p_pkg.add_argument("--format", choices=["tar.gz", "zip"], required=True)
    p_pkg.add_argument("--out-dir", type=pathlib.Path, required=True)
    p_pkg.add_argument("--license", type=pathlib.Path, default=None)

    p_sum = sub.add_parser("checksums", help="Generate SHA256SUMS.txt for archives in a directory")
    p_sum.add_argument("--dir", type=pathlib.Path, required=True)
    p_sum.add_argument("--output", type=pathlib.Path, required=True)

    p_ver = sub.add_parser("verify", help="Verify SHA256SUMS.txt and archive structure")
    p_ver.add_argument("--dir", type=pathlib.Path, required=True)
    p_ver.add_argument("--checksums", type=pathlib.Path, required=True)
    p_ver.add_argument("--expect-binary", action="append", default=None)

    p_self = sub.add_parser("self-test", help="Verify deterministic packaging and tamper detection")
    p_self.add_argument("--binary", action="append", type=pathlib.Path, required=True)
    p_self.add_argument("--license", type=pathlib.Path, default=None)

    p_bins = sub.add_parser("verify-binaries", help="Start every shipped program and check its exact build identity")
    p_bins.add_argument("--bin-dir", type=pathlib.Path, required=True)
    p_bins.add_argument("--version", required=True)
    p_bins.add_argument("--commit", required=True)

    args = parser.parse_args(argv)
    if args.cmd == "package":
        archive, digest = package_archive(
            args.binary, args.target, args.version, args.format, args.out_dir, args.license
        )
        print(f"{digest}  {archive.name}")
    elif args.cmd == "checksums":
        rows = generate_checksums(args.dir, args.output)
        for digest, name in rows:
            print(f"{digest}  {name}")
    elif args.cmd == "verify":
        count = verify_checksums(args.dir, args.checksums, expected_binaries=args.expect_binary)
        print(f"verified {count} archive(s) against {args.checksums.name}")
    elif args.cmd == "self-test":
        run_self_test(args.binary, args.license)
    elif args.cmd == "verify-binaries":
        verify_binaries(args.bin_dir, args.version, args.commit)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except Exception as exc:
        print(f"package-release error: {exc}", file=sys.stderr)
        sys.exit(1)
