"""Build an exact Linux CLI QA archive with third-party notices from locked Cargo metadata."""
from __future__ import annotations
import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
import tempfile
import tomllib

REPO = "N1ades/backup-system"
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
RUST_VERSION = "1.85.1"
RUST_COMMIT = "4eb161250e340c8f48f66e2b929ef4a5bed7c181"
OVERRIDES = {
    ("aws-creds", "0.37.0"): "cb0bfca878206c7085d30db82451823ccfa5ca28",
    ("aws-region", "0.25.5"): "4e43c5a8ffcc0725477eb4602aba11cb79e3ade3",
    ("rust-s3", "0.35.1"): "76b54968ec4828f9986795e507095966712377c8",
}
NOTICE_NAME = re.compile(r"^(?:licenses?|licences?|copying|notice|copyright|unlicense)(?:[._-].*|$)", re.I)
SAFE_NAME = re.compile(r"^[A-Za-z0-9_.+-]+$")
HEX40 = re.compile(r"^[0-9a-f]{40}$")
HEX64 = re.compile(r"^[0-9a-f]{64}$")
MAX_NOTICE = 2 * 1024 * 1024
MAX_TOTAL = 64 * 1024 * 1024

def hash_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()

def ordinary_file(path: Path, root: Path) -> Path:
    candidate = path.resolve()
    if path.is_symlink() or not candidate.is_relative_to(root.resolve()) or not candidate.is_file():
        raise ValueError("Invalid license path")
    size = candidate.stat().st_size
    if size <= 0 or size > MAX_NOTICE:
        raise ValueError("Invalid license file size")
    return candidate

def license_files(crate: dict, overrides: Path) -> list[tuple[str, Path]]:
    root = Path(crate["manifest_path"]).parent.resolve()
    files: dict[str, Path] = {}
    declared = crate.get("license_file")
    if declared:
        f = ordinary_file(root / declared, root)
        files[f.relative_to(root).as_posix()] = f
    for current, dirs, names in os.walk(root, followlinks=False):
        dirs[:] = sorted(d for d in dirs if not (Path(current) / d).is_symlink())
        for name in sorted(names):
            path = Path(current) / name
            relative = path.relative_to(root)
            if NOTICE_NAME.match(name) or any(part.lower() in {"licenses", "licences"} for part in relative.parts[:-1]):
                f = ordinary_file(path, root)
                files[relative.as_posix()] = f
    if not files:
        key = (crate["name"], crate["version"])
        expected_commit = OVERRIDES.get(key)
        if not expected_commit or crate.get("license") != "MIT" or crate.get("repository") != "https://github.com/durch/rust-s3":
            raise ValueError(f"Missing license notice for {key[0]} {key[1]}")
        vcs = json.loads((root / ".cargo_vcs_info.json").read_text(encoding="utf-8"))
        if vcs.get("git", {}).get("sha1") != expected_commit:
            raise ValueError("Rust-s3 license override provenance mismatch")
        f = ordinary_file(overrides / "rust-s3-MIT.txt", overrides)
        files["LICENSE.md"] = f
    if len(files) > 100:
        raise ValueError("Unexpectedly large license inventory")
    return sorted(files.items())

def is_linux_x64(data: bytes) -> bool:
    return len(data) >= 64 and data[:6] == b"\x7fELF\x02\x01" and int.from_bytes(data[18:20], "little") == 62

def write_verified_archive(archive: Path, entries: dict[str, tuple[bytes, int]]) -> dict:
    inventory = {}
    total = 0
    with archive.open("xb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed:
        with tarfile.open(fileobj=compressed, mode="w") as tar:
            for name, (data, mode) in sorted(entries.items()):
                posix = PurePosixPath(name)
                if posix.is_absolute() or any(part in {"", ".", ".."} for part in posix.parts) or name != posix.as_posix():
                    raise ValueError("Unsafe archive entry")
                total += len(data)
                if total > MAX_TOTAL:
                    raise ValueError("QA payload exceeds bounded size")
                info = tarfile.TarInfo(name)
                info.size, info.mode, info.mtime = len(data), mode, 0
                tar.addfile(info, io.BytesIO(data))
                inventory[name] = {"bytes": len(data), "sha256": hash_bytes(data)}
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        if len(members) != len(inventory) or set(m.name for m in members) != set(inventory):
            raise ValueError("Archive inventory mismatch")
        for member in members:
            if not member.isfile():
                raise ValueError("Unexpected archive member type")
            read = tar.extractfile(member)
            if read is None or hash_bytes(read.read()) != inventory[member.name]["sha256"]:
                raise ValueError("Archive SHA readback mismatch")
    return inventory

def verify_overrides(root: Path) -> dict:
    data = json.loads((root / "provenance.json").read_text(encoding="utf-8"))
    actual = {p.relative_to(root).as_posix() for p in root.rglob("*") if p.is_file() and p.name != "provenance.json"}
    if actual != set(data):
        raise ValueError("Vendored license provenance inventory mismatch")
    for name, source in data.items():
        path = ordinary_file(root / name, root)
        if hash_bytes(path.read_bytes()) != source["sha256"]:
            raise ValueError("Vendored license SHA mismatch")
        if name.startswith("rust-1.85.1/") and (source["repository"] != "rust-lang/rust" or source["commit"] != RUST_COMMIT):
            raise ValueError("Unexpected Rust toolchain license provenance")
    return data

def reachable(packages: dict, resolve: dict) -> list[dict]:
    nodes = {node["id"]: node for node in resolve["nodes"]}
    pending, seen = [resolve["root"]], set()
    while pending:
        key = pending.pop()
        if key in seen:
            continue
        seen.add(key)
        pending.extend(dependency["pkg"] for dependency in nodes[key]["deps"])
    return sorted((packages[key] for key in seen if key != resolve["root"]), key=lambda p: (p["name"], p["version"]))

def collect_bundle(root: Path, metadata: dict, binary: bytes, rustc: str) -> tuple[dict, list[dict]]:
    if not is_linux_x64(binary):
        raise ValueError("Not a Linux x86_64 ELF")
    overrides = root / "tools" / "release-licenses"
    provenance = verify_overrides(overrides)
    lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
    locked = {(p["name"], p["version"], p.get("source")): p for p in lock["package"]}
    packages = {p["id"]: p for p in metadata["packages"]}
    closure = reachable(packages, metadata["resolve"])
    if not closure:
        raise ValueError("Missing dependency closure")
    entries = {"backup-system-x86_64-linux": (binary, 0o755)}
    details = []
    text = [
        "THIRD-PARTY NOTICES — backup-system QA Linux x86_64",
        "Owner source is N1ades/backup-system; this release does not create a new license grant.",
        "The archive includes notices from the exact locked registry dependency closure, including build-only packages conservatively.",
        "Dependencies are unmodified registry sources; each corresponding source archive is linked below.",
        "For MPL-2.0 components, the exact corresponding source is available under MPL-2.0 at the listed source archive URLs.",
        "Toolchain notices may include components not embedded in the final executable.",
        f"Rust toolchain: {rustc}", "",
    ]
    for crate in closure:
        name, version, source = crate["name"], crate["version"], crate.get("source")
        if not SAFE_NAME.fullmatch(name) or not SAFE_NAME.fullmatch(version) or source != REGISTRY:
            raise ValueError("Unexpected dependency source")
        record = locked.get((name, version, source))
        if not record or not HEX64.fullmatch(record.get("checksum", "")) or not (crate.get("license") or crate.get("license_file")):
            raise ValueError("Unverified locked dependency")
        files = license_files(crate, overrides)
        prefix = f"licenses/{name}-{version}"
        for relative, notice in files:
            entries[f"{prefix}/{relative}"] = (notice.read_bytes(), 0o644)
        url = f"https://crates.io/api/v1/crates/{name}/{version}/download"
        detail = {
            "name": name, "version": version, "license": crate.get("license") or "See license file",
            "source_url": url, "registry_checksum": record["checksum"], "notices": [f"{prefix}/{relative}" for relative, _ in files],
        }
        details.append(detail)
        text.extend([f"{name} {version} — {detail['license']}", f"  Source: {url}", f"  Registry SHA-256: {record['checksum']}", f"  Notices: {', '.join(detail['notices'])}", ""])
    for name in sorted(provenance):
        if name.startswith("rust-1.85.1/"):
            entries[f"licenses/rust-toolchain/{name.removeprefix('rust-1.85.1/')}"] = ((overrides / name).read_bytes(), 0o644)
    text.extend([f"Rust corresponding source: https://github.com/rust-lang/rust/tree/{RUST_COMMIT}", "Rust-s3 family MIT notice was sourced from the exact published crate VCS commits because the registry packages omit the license text. See license provenance JSON.", ""])
    entries["licenses/UPSTREAM-PROVENANCE.json"] = ((overrides / "provenance.json").read_bytes(), 0o644)
    entries["THIRD_PARTY_NOTICES.txt"] = ("\n".join(text).encode("utf-8"), 0o644)
    return entries, details

def main() -> None:
    args = argparse.ArgumentParser()
    args.add_argument("--source", required=True)
    args.add_argument("--tag", required=True)
    args.add_argument("--metadata", type=Path, required=True)
    args.add_argument("--binary", type=Path, required=True)
    args.add_argument("--output", type=Path, required=True)
    opt = args.parse_args()
    root = Path(__file__).resolve().parent.parent
    actual = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    version = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    if not HEX40.fullmatch(opt.source) or opt.source != actual or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("Source/version mismatch")
    expected_tag = f"v{version}-qa.{opt.source[:12]}"
    if opt.tag != expected_tag:
        raise ValueError("QA tag mismatch")
    rustc = subprocess.check_output(["rustc", "+1.85.1", "--version"], text=True).strip()
    if not rustc.startswith(f"rustc {RUST_VERSION} ({RUST_COMMIT[:9]} "):
        raise ValueError("Unexpected Rust toolchain")
    binary = opt.binary.resolve()
    data = binary.read_bytes()
    if not is_linux_x64(data):
        raise ValueError("ELF architecture mismatch")
    # Help exits before Config::load in the actual source; never invoke scan/run/upload/restore.
    with tempfile.TemporaryDirectory(prefix="backup-cli-help-") as work:
        result = subprocess.run([str(binary), "--help"], cwd=work, env={"PATH": os.environ.get("PATH", ""), "LANG": "C"}, capture_output=True, text=True, timeout=15, check=True)
        if not all(command in result.stdout for command in ("scan", "audit", "run", "tree", "tui")):
            raise ValueError("CLI help smoke mismatch")
    metadata = json.loads(opt.metadata.read_text(encoding="utf-8"))
    entries, deps = collect_bundle(root, metadata, data, rustc)
    opt.output.mkdir(parents=True, exist_ok=False)
    name = f"backup-system-v{version}-qa-{opt.source[:12]}-x86_64-linux.tar.gz"
    archive = opt.output / name
    inventory = write_verified_archive(archive, entries)
    archive_sha = hash_bytes(archive.read_bytes())
    manifest = {
        "repository": REPO, "source_commit": opt.source, "tag": expected_tag, "product_version": version,
        "channel": "qa", "stable": False, "platform": "linux-x86_64", "toolchain": rustc, "archive": name,
        "archive_sha256": archive_sha, "archive_bytes": archive.stat().st_size,
        "dependency_count": len(deps), "dependencies": deps, "files": inventory,
        "smoke": {"elf_x64": True, "cli_help": True, "backup_operation_executed": False},
    }
    manifest_file = opt.output / "manifest.json"
    manifest_file.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    manifest_sha = hash_bytes(manifest_file.read_bytes())
    sums = opt.output / "SHA256SUMS.txt"
    sums.write_text(f"{archive_sha}  {name}\n{manifest_sha}  manifest.json\n", encoding="ascii")
    print(json.dumps({"archive": name, "archive_sha": archive_sha, "manifest_sha": manifest_sha, "sums_sha": hash_bytes(sums.read_bytes()), "dependencies": len(deps), "entries": len(inventory)}))

if __name__ == "__main__":
    main()