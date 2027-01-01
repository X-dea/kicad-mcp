#!/usr/bin/env python3
"""Stage @xdea/kicad-mcp and its platform binary packages for npm publishing."""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import stat
import sys
import tomllib
from dataclasses import dataclass

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
SCOPE = "@xdea"
MAIN_DIR_NAME = "kicad-mcp"
MAIN_PKG_NAME = f"{SCOPE}/{MAIN_DIR_NAME}"
REPO_URL = "https://github.com/X-dea/kicad-mcp"
REPO_GIT_URL = f"git+{REPO_URL}.git"
NODE_ENGINE = ">=18"


@dataclass(frozen=True)
class PlatformSpec:
    dir_name: str
    rust_target: str
    os_name: str
    cpu_name: str
    bin_name: str
    libc: tuple[str, ...] | None = None

    @property
    def pkg_name(self) -> str:
        return f"{SCOPE}/{self.dir_name}"

    @property
    def release_asset(self) -> str:
        ext = ".exe" if self.os_name == "win32" else ""
        return f"kicad-mcp-{self.rust_target}{ext}"


PLATFORMS: tuple[PlatformSpec, ...] = (
    PlatformSpec(
        dir_name="kicad-mcp-linux-x64",
        rust_target="x86_64-unknown-linux-gnu",
        os_name="linux",
        cpu_name="x64",
        bin_name="kicad-mcp",
        libc=("glibc",),
    ),
    PlatformSpec(
        dir_name="kicad-mcp-linux-arm64",
        rust_target="aarch64-unknown-linux-gnu",
        os_name="linux",
        cpu_name="arm64",
        bin_name="kicad-mcp",
        libc=("glibc",),
    ),
    PlatformSpec(
        dir_name="kicad-mcp-win32-x64",
        rust_target="x86_64-pc-windows-msvc",
        os_name="win32",
        cpu_name="x64",
        bin_name="kicad-mcp.exe",
    ),
    PlatformSpec(
        dir_name="kicad-mcp-darwin-arm64",
        rust_target="aarch64-apple-darwin",
        os_name="darwin",
        cpu_name="arm64",
        bin_name="kicad-mcp",
    ),
)


def load_workspace_metadata(repo_root: pathlib.Path) -> dict[str, object]:
    with (repo_root / "Cargo.toml").open("rb") as f:
        ws_pkg = tomllib.load(f)["workspace"]["package"]
    with (repo_root / "crates" / "kicad-mcp" / "Cargo.toml").open("rb") as f:
        bin_pkg = tomllib.load(f)["package"]
    return {
        "version": ws_pkg["version"],
        "license": ws_pkg["license"],
        "authors": ws_pkg.get("authors", []),
        "description": bin_pkg["description"],
        "keywords": bin_pkg.get("keywords", []),
    }


def write_text_lf(path: pathlib.Path, content: str, executable: bool = False) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    normalized = content.replace("\r\n", "\n")
    with path.open("w", encoding="utf-8", newline="\n") as f:
        f.write(normalized)
    if executable:
        mark_executable(path)


def write_json(path: pathlib.Path, data: dict[str, object]) -> None:
    write_text_lf(path, json.dumps(data, indent=2) + "\n")


def mark_executable(path: pathlib.Path) -> None:
    if os.name != "nt":
        current = path.stat().st_mode
        path.chmod(current | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def base_package_fields(
    *,
    name: str,
    version: str,
    description: str,
    license_id: str,
    author: str | None,
) -> dict[str, object]:
    pkg: dict[str, object] = {
        "name": name,
        "version": version,
        "description": description,
        "license": license_id,
        "repository": {
            "type": "git",
            "url": REPO_GIT_URL,
        },
        "homepage": f"{REPO_URL}#readme",
        "bugs": {
            "url": f"{REPO_URL}/issues",
        },
        "publishConfig": {
            "access": "public",
        },
    }
    if author:
        pkg["author"] = author
    return pkg


def platform_readme(spec: PlatformSpec) -> str:
    return (
        f"# {spec.pkg_name}\n\n"
        f"Prebuilt `{spec.rust_target}` binary for [`{MAIN_PKG_NAME}`]({REPO_URL}).\n"
        "Install the main package instead of depending on this package directly:\n\n"
        "```bash\n"
        f"npx -y {MAIN_PKG_NAME}\n"
        "```\n"
    )


def stage_packages(
    *,
    repo_root: pathlib.Path,
    out_dir: pathlib.Path,
    binaries_dir: pathlib.Path,
    version_override: str | None,
) -> list[dict[str, str]]:
    meta = load_workspace_metadata(repo_root)
    ws_version = str(meta["version"])
    license_id = str(meta["license"])
    authors = list(meta["authors"])  # type: ignore[arg-type]
    author = str(authors[0]) if authors else None
    description = str(meta["description"])
    keywords = list(meta["keywords"])  # type: ignore[arg-type]

    if version_override is not None and version_override != ws_version:
        raise ValueError(
            f"Version '{version_override}' does not match Cargo.toml workspace version '{ws_version}'"
        )
    version = ws_version

    license_src = repo_root / "LICENSE"
    readme_src = repo_root / "README.md"
    launcher_src = repo_root / "npm" / "kicad-mcp" / "bin" / "kicad-mcp.js"

    # Validate all required inputs before creating or writing to out_dir.
    for src in (license_src, readme_src, launcher_src):
        if not src.is_file():
            raise FileNotFoundError(f"Missing required source file '{src}'")

    resolved_binaries: dict[PlatformSpec, pathlib.Path] = {}
    for spec in PLATFORMS:
        src_bin = binaries_dir / spec.release_asset
        if not src_bin.is_file():
            raise FileNotFoundError(
                f"Missing release binary '{src_bin}' required for {spec.pkg_name}"
            )
        resolved_binaries[spec] = src_bin

    # Fail closed on non-empty or non-directory output targets to avoid deleting user data.
    if out_dir.exists() or out_dir.is_symlink():
        if not out_dir.is_dir():
            raise ValueError(
                f"Output path '{out_dir}' already exists and is not a directory"
            )
        if any(out_dir.iterdir()):
            raise ValueError(
                f"Output directory '{out_dir}' is not empty; pass a fresh path or remove it first"
            )
    if out_dir.resolve() == binaries_dir.resolve():
        raise ValueError("--out-dir must not be the same path as --binaries-dir")

    out_dir.mkdir(parents=True, exist_ok=True)

    publish_order: list[dict[str, str]] = []

    for spec in PLATFORMS:
        pkg_dir = out_dir / spec.dir_name
        pkg_dir.mkdir(parents=True, exist_ok=True)

        dst_bin = pkg_dir / "bin" / spec.bin_name
        dst_bin.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(resolved_binaries[spec], dst_bin)
        if spec.os_name != "win32":
            mark_executable(dst_bin)

        pkg_json = base_package_fields(
            name=spec.pkg_name,
            version=version,
            description=f"Prebuilt {spec.rust_target} binary for {MAIN_PKG_NAME}.",
            license_id=license_id,
            author=author,
        )
        pkg_json["os"] = [spec.os_name]
        pkg_json["cpu"] = [spec.cpu_name]
        if spec.libc is not None:
            pkg_json["libc"] = list(spec.libc)
        pkg_json["files"] = ["bin/", "README.md", "LICENSE"]

        write_json(pkg_dir / "package.json", pkg_json)
        write_text_lf(pkg_dir / "README.md", platform_readme(spec))
        write_text_lf(pkg_dir / "LICENSE", license_src.read_text(encoding="utf-8"))

        publish_order.append({"name": spec.pkg_name, "dir": spec.dir_name})

    main_dir = out_dir / MAIN_DIR_NAME
    main_dir.mkdir(parents=True, exist_ok=True)

    write_text_lf(
        main_dir / "bin" / "kicad-mcp.js",
        launcher_src.read_text(encoding="utf-8"),
        executable=True,
    )
    write_text_lf(main_dir / "README.md", readme_src.read_text(encoding="utf-8"))
    write_text_lf(main_dir / "LICENSE", license_src.read_text(encoding="utf-8"))

    main_pkg = base_package_fields(
        name=MAIN_PKG_NAME,
        version=version,
        description=description,
        license_id=license_id,
        author=author,
    )
    main_pkg["keywords"] = keywords
    main_pkg["engines"] = {"node": NODE_ENGINE}
    main_pkg["bin"] = {"kicad-mcp": "bin/kicad-mcp.js"}
    main_pkg["files"] = ["bin/", "README.md", "LICENSE"]
    main_pkg["optionalDependencies"] = {spec.pkg_name: version for spec in PLATFORMS}

    write_json(main_dir / "package.json", main_pkg)
    publish_order.append({"name": MAIN_PKG_NAME, "dir": MAIN_DIR_NAME})

    write_json(
        out_dir / "publish-order.json",
        {"version": version, "packages": publish_order},
    )
    return publish_order


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Stage @xdea/kicad-mcp npm packages from built release binaries."
    )
    parser.add_argument(
        "--binaries-dir",
        type=pathlib.Path,
        required=True,
        help="Directory containing kicad-mcp-<target>[.exe] release binaries.",
    )
    parser.add_argument(
        "--out-dir",
        type=pathlib.Path,
        required=True,
        help="Output directory for staged npm packages (must not be non-empty).",
    )
    parser.add_argument(
        "--version",
        help="Expected package version (validated against Cargo.toml).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        packages = stage_packages(
            repo_root=REPO_ROOT,
            out_dir=args.out_dir,
            binaries_dir=args.binaries_dir,
            version_override=args.version,
        )
    except (FileNotFoundError, ValueError) as err:
        print(f"error: {err}", file=sys.stderr)
        return 1

    for entry in packages:
        print(f"staged {entry['name']} -> {args.out_dir / entry['dir']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
