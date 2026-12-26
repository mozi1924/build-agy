#!/usr/bin/env python3
"""
Antigravity Package Builder
Builds .deb and .rpm packages for Antigravity components:
- cli (antigravity-cli, agy)
- hub (antigravity, antigravity-hub)
- ide (antigravity-ide, agy-ide)
- language-server (antigravity-language-server)
- server (agy-server, antigravity-server)
"""

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

BASE_DIR = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = BASE_DIR / "scripts"
TEMPLATES_DIR = BASE_DIR / "templates"
GATEWAY_DIR = BASE_DIR / "gateway"
CACHE_DIR = BASE_DIR / "cache"
DIST_DIR = BASE_DIR / "dist"
DEB_OUT_DIR = DIST_DIR / "deb"
RPM_OUT_DIR = DIST_DIR / "rpm"

sys.path.insert(0, str(SCRIPTS_DIR))
from extract_icons import extract_hub_icon, extract_ide_icon

# Architecture mapping
ARCH_MAP_DEB = {
    "x86_64": "amd64",
    "amd64": "amd64",
    "aarch64": "arm64",
    "arm64": "arm64",
}

ARCH_MAP_RPM = {
    "x86_64": "x86_64",
    "amd64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
}

def log(msg: str):
    print(f"[build_packages] {msg}")

RPM_WEEKDAYS = ("Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun")
RPM_MONTHS = ("", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec")


def format_rpm_changelog_date(dt: datetime | None = None) -> str:
    """Format a UTC datetime in locale-independent English for RPM %changelog."""
    now = (dt or datetime.now(timezone.utc)).astimezone(timezone.utc)
    return f"{RPM_WEEKDAYS[now.weekday()]} {RPM_MONTHS[now.month]} {now.day:02d} {now.year}"


def format_rpm_changelog_entry(items: list[str], fallback: str) -> str:
    """Escape RPM macros (%) and ensure each changelog line begins with '- '."""
    raw_lines = [str(item).strip() for item in items[:5] if str(item).strip()] or [fallback]
    formatted = []
    for line in raw_lines:
        # Collapse embedded newlines and escape '%' so rpmbuild does not expand macros.
        clean = " ".join(line.splitlines()).replace("%", "%%")
        if not clean.startswith("- "):
            clean = f"- {clean}"
        formatted.append(clean)
    return "\n".join(formatted)


def _verify_hash(path: Path, expected_sha512: str = None, expected_sha256: str = None) -> tuple[bool, str]:
    data = path.read_bytes()
    if expected_sha512:
        if hashlib.sha512(data).hexdigest() != expected_sha512:
            return False, "SHA512"
    if expected_sha256:
        if hashlib.sha256(data).hexdigest() != expected_sha256:
            return False, "SHA256"
    return True, ""


def download_file(url: str, dest_path: Path, expected_sha512: str = None, expected_sha256: str = None) -> bool:
    dest_path.parent.mkdir(parents=True, exist_ok=True)
    if dest_path.exists():
        if expected_sha512 or expected_sha256:
            ok, algo = _verify_hash(dest_path, expected_sha512, expected_sha256)
            if ok:
                log(f"Cached archive matches expected checksum: {dest_path.name}")
                return True
            log(f"Cached file {algo} mismatch, re-downloading {dest_path.name}")
        else:
            log(f"Using cached file: {dest_path.name}")
            return True

    log(f"Downloading {url} -> {dest_path}...")
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    with urllib.request.urlopen(req) as resp, open(dest_path, "wb") as out:
        shutil.copyfileobj(resp, out)

    if expected_sha512 or expected_sha256:
        ok, algo = _verify_hash(dest_path, expected_sha512, expected_sha256)
        if not ok:
            log(f"Error: Downloaded {algo} checksum mismatch for {dest_path.name}!")
            return False

    return True

def run_cmd(cmd, cwd=None):
    res = subprocess.run(cmd, shell=True, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if res.returncode != 0:
        log(f"Command failed: {cmd}\nOutput: {res.stdout}\nError: {res.stderr}")
        raise RuntimeError(f"Command failed: {cmd}")
    return res.stdout

def create_deb_package(
    pkg_name: str,
    version: str,
    deb_arch: str,
    staging_dir: Path,
    description: str,
    provides: list,
    depends: list,
    postinst_lines: list = None,
    *,
    conffiles: list[str] | None = None,
    replaces: list[str] | None = None,
    postrm_lines: list[str] | None = None,
    extended_description: str = " Repackaged from official Google Antigravity Linux binaries.",
) -> Path:
    deb_dir = staging_dir / "DEBIAN"
    deb_dir.mkdir(parents=True, exist_ok=True)
    
    # Calculate installed size in KB
    total_size = sum(f.stat().st_size for f in staging_dir.rglob('*') if f.is_file())
    installed_size = max(1, total_size // 1024)
    replaces_list = replaces if replaces is not None else provides

    control_content = f"""Package: {pkg_name}
Version: {version}-1
Section: devel
Priority: optional
Architecture: {deb_arch}
Maintainer: Antigravity Community Maintainers <https://github.com/mozi1924/build-agy>
Installed-Size: {installed_size}
Depends: {', '.join(depends)}
Provides: {', '.join(provides)}
Replaces: {', '.join(replaces_list)}
Description: {description}
{extended_description}
"""
    (deb_dir / "control").write_text(control_content.strip() + "\n", encoding="utf-8")
    os.chmod(deb_dir / "control", 0o644)

    if conffiles:
        (deb_dir / "conffiles").write_text("\n".join(conffiles) + "\n", encoding="utf-8")
        os.chmod(deb_dir / "conffiles", 0o644)

    # Postinst
    postinst_script = ["#!/bin/sh", "set -e"]
    if postinst_lines:
        postinst_script.extend(postinst_lines)
    postinst_script.append("exit 0\n")
    (deb_dir / "postinst").write_text("\n".join(postinst_script), encoding="utf-8")
    os.chmod(deb_dir / "postinst", 0o755)

    # Postrm
    if postrm_lines is None:
        postrm_script = """#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database /usr/share/applications >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
exit 0
"""
    else:
        body = ["#!/bin/sh", "set -e", *postrm_lines, "exit 0\n"]
        postrm_script = "\n".join(body)
    (deb_dir / "postrm").write_text(postrm_script, encoding="utf-8")
    os.chmod(deb_dir / "postrm", 0o755)

    DEB_OUT_DIR.mkdir(parents=True, exist_ok=True)
    deb_filename = f"{pkg_name}_{version}-1_{deb_arch}.deb"
    deb_path = DEB_OUT_DIR / deb_filename
    
    log(f"Building DEB: {deb_filename}...")
    run_cmd(f"dpkg-deb --build --root-owner-group '{staging_dir}' '{deb_path}'")
    log(f"[✓] Created DEB: {deb_path}")
    return deb_path


def render_rpm_spec(
    pkg_name: str,
    version: str,
    staging_dir: Path,
    description: str,
    provides: list,
    changelog_entry: str | None = None,
    files_list: list | None = None,
    *,
    requires: list[str] | None = None,
    suggests: list[str] | None = None,
    license_str: str = "Proprietary (Google Terms of Service)",
    url_str: str = "https://antigravity.google",
    post_lines: list[str] | None = None,
    postun_lines: list[str] | None = None,
    extra_description: str | None = None,
    rpm_date: str | None = None,
) -> str:
    header_directives = [f"Provides: {p} = {version}-1" for p in provides]
    if requires:
        header_directives.extend(f"Requires: {r}" for r in requires)
    if suggests:
        header_directives.extend(f"Suggests: {s}" for s in suggests)
    directives_block = "\n".join(header_directives)

    if not changelog_entry:
        changelog_entry = "- Update to official release version"
    date_str = rpm_date or format_rpm_changelog_date()
    files_section = "\n".join(files_list) if files_list else "/*"
    desc_body = extra_description or f"{description}. Repackaged from official Google Linux binaries."

    default_desktop_scriptlet = [
        "if [ -x /usr/bin/update-desktop-database ]; then",
        "    /usr/bin/update-desktop-database %{_datadir}/applications &> /dev/null || :",
        "fi",
        "if [ -x /usr/bin/gtk-update-icon-cache ]; then",
        "    /usr/bin/gtk-update-icon-cache %{_datadir}/icons/hicolor &> /dev/null || :",
        "fi",
    ]
    post_block = "\n".join(default_desktop_scriptlet if post_lines is None else post_lines)
    postun_block = "\n".join(default_desktop_scriptlet if postun_lines is None else postun_lines)

    return f"""%global debug_package %{{nil}}
%global __os_install_post %{{nil}}
%global __strip /bin/true
%undefine __brp_check_rpaths
%undefine __brp_strip
%undefine __brp_strip_comment_note
%undefine __brp_strip_static_archive
%global __provides_exclude_from ^/opt/.*\\.so.*$
%global __requires_exclude_from ^/opt/.*\\.so.*$
%global __requires_exclude ^(libffmpeg\\.so|libmsalruntime\\.so|/usr/bin/node|/usr/bin/perl|/usr/bin/python3)

Name:           {pkg_name}
Version:        {version}
Release:        1%{{?dist}}
Summary:        {description}
License:        {license_str}
URL:            {url_str}
{directives_block}

%description
{desc_body}

%install
cp -a {staging_dir}/* %{{buildroot}}/
rm -rf %{{buildroot}}/DEBIAN

%post
{post_block}

%postun
{postun_block}

%files
{files_section}

%changelog
* {date_str} Antigravity Maintainers <https://github.com/mozi1924/build-agy> - {version}-1
{changelog_entry}
"""


def create_rpm_package(
    pkg_name: str,
    version: str,
    rpm_arch: str,
    staging_dir: Path,
    description: str,
    provides: list,
    changelog_entry: str = None,
    files_list: list = None,
    **kwargs,
) -> Path:
    rpmbuild_root = staging_dir.parent / "rpmbuild"
    shutil.rmtree(rpmbuild_root, ignore_errors=True)
    for sub in ["BUILD", "RPMS", "SOURCES", "SPECS", "SRPMS"]:
        (rpmbuild_root / sub).mkdir(parents=True, exist_ok=True)

    spec_content = render_rpm_spec(
        pkg_name,
        version,
        staging_dir,
        description,
        provides,
        changelog_entry,
        files_list,
        **kwargs,
    )
    spec_file = rpmbuild_root / "SPECS" / f"{pkg_name}.spec"
    spec_file.write_text(spec_content, encoding="utf-8")

    RPM_OUT_DIR.mkdir(parents=True, exist_ok=True)
    log(f"Building RPM for {pkg_name} {version} ({rpm_arch})...")
    run_cmd(f"rpmbuild --target '{rpm_arch}' --define '_topdir {rpmbuild_root}' -bb '{spec_file}'")

    generated_rpms = list((rpmbuild_root / "RPMS" / rpm_arch).glob("*.rpm"))
    if not generated_rpms:
        raise RuntimeError(f"No RPM generated in {rpmbuild_root / 'RPMS' / rpm_arch}")
    
    target_rpm = RPM_OUT_DIR / generated_rpms[0].name
    shutil.copy2(generated_rpms[0], target_rpm)
    log(f"[✓] Created RPM: {target_rpm}")
    return target_rpm

def build_cli(meta: dict, arch_key: str):
    version = meta["version"]
    arch_info = meta[arch_key]
    url = arch_info["url"]
    sha512 = arch_info.get("sha512")
    deb_arch = ARCH_MAP_DEB[arch_key]
    rpm_arch = ARCH_MAP_RPM[arch_key]

    log(f"=== Building CLI ({version}, {arch_key}) ===")
    archive_name = f"cli_{version}_{arch_key}.tar.gz"
    archive_path = CACHE_DIR / archive_name
    if not download_file(url, archive_path, sha512):
        return False

    staging_dir = CACHE_DIR / f"staging_cli_{version}_{arch_key}"
    shutil.rmtree(staging_dir, ignore_errors=True)
    bin_dir = staging_dir / "usr" / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)

    # Extract binary
    with tarfile.open(archive_path, "r:*") as tar:
        for member in tar.getmembers():
            if member.name.endswith("antigravity") or member.name.endswith("agy"):
                f = tar.extractfile(member)
                dest_bin = bin_dir / "agy"
                dest_bin.write_bytes(f.read())
                os.chmod(dest_bin, 0o755)
                break
    
    if not (bin_dir / "agy").exists():
        raise RuntimeError("Failed to extract CLI binary 'agy'/'antigravity'")

    # Symlink /usr/bin/antigravity-cli -> agy
    (bin_dir / "antigravity-cli").symlink_to("agy")

    desc = "Google Antigravity CLI (agy)"
    provides = ["antigravity-cli", "agy"]
    depends = ["libc6"]
    
    changelog_items = meta.get("changelog", {}).get("items", [])
    changelog_str = format_rpm_changelog_entry(changelog_items, "CLI release update")

    files_list = [
        "/usr/bin/agy",
        "/usr/bin/antigravity-cli",
    ]

    create_deb_package("antigravity-cli", version, deb_arch, staging_dir, desc, provides, depends)
    create_rpm_package("antigravity-cli", version, rpm_arch, staging_dir, desc, provides, changelog_str, files_list)
    return True

def build_hub(meta: dict, arch_key: str):
    version = meta["version"]
    arch_info = meta[arch_key]
    url = arch_info["url"]
    deb_arch = ARCH_MAP_DEB[arch_key]
    rpm_arch = ARCH_MAP_RPM[arch_key]

    log(f"=== Building Hub ({version}, {arch_key}) ===")
    archive_name = f"hub_{version}_{arch_key}.tar.gz"
    archive_path = CACHE_DIR / archive_name
    if not download_file(url, archive_path):
        return False

    staging_dir = CACHE_DIR / f"staging_hub_{version}_{arch_key}"
    shutil.rmtree(staging_dir, ignore_errors=True)
    
    opt_dest = staging_dir / "opt" / "antigravity"
    opt_dest.mkdir(parents=True, exist_ok=True)

    extracted_root = CACHE_DIR / f"extract_hub_{version}_{arch_key}"
    shutil.rmtree(extracted_root, ignore_errors=True)
    extracted_root.mkdir(parents=True, exist_ok=True)

    log("Extracting Hub tarball with system tar...")
    run_cmd(f"tar -xzf '{archive_path}' -C '{extracted_root}'")
    top_dirs = [d for d in extracted_root.iterdir() if d.is_dir()]
    source_dir = top_dirs[0] if top_dirs else extracted_root

    # Move to /opt/antigravity
    for item in source_dir.iterdir():
        shutil.move(str(item), str(opt_dest / item.name))

    # Icon
    icon_dest = staging_dir / "usr" / "share" / "icons" / "hicolor" / "512x512" / "apps" / "antigravity.png"
    extract_hub_icon(opt_dest, icon_dest)

    # Desktop file
    apps_dir = staging_dir / "usr" / "share" / "applications"
    apps_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(TEMPLATES_DIR / "antigravity.desktop", apps_dir / "antigravity.desktop")

    # Symlinks: /usr/bin/antigravity and /usr/bin/agy-hub
    bin_dir = staging_dir / "usr" / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    (bin_dir / "antigravity").symlink_to("/opt/antigravity/antigravity")
    (bin_dir / "agy-hub").symlink_to("/opt/antigravity/antigravity")

    # Permissions
    if (opt_dest / "chrome-sandbox").exists():
        os.chmod(opt_dest / "chrome-sandbox", 0o4755)

    desc = "Google Antigravity 2.0 Agent Platform"
    provides = ["antigravity", "antigravity-hub", "antigravity2"]
    depends = ["ca-certificates", "libasound2 | libasound2t64", "libnss3", "libatk-bridge2.0-0", "libgtk-3-0", "xdg-utils"]
    postinst_lines = [
        "if [ -f /opt/antigravity/chrome-sandbox ]; then chmod 4755 /opt/antigravity/chrome-sandbox || true; fi",
        "update-desktop-database /usr/share/applications || true",
        "gtk-update-icon-cache /usr/share/icons/hicolor || true",
    ]
    
    changelog_items = meta.get("changelog", {}).get("items", [])
    changelog_str = format_rpm_changelog_entry(changelog_items, "Antigravity 2.0 Hub update")

    files_list = [
        "/opt/antigravity",
        "/usr/bin/antigravity",
        "/usr/bin/agy-hub",
        "/usr/share/applications/antigravity.desktop",
        "/usr/share/icons/hicolor/512x512/apps/antigravity.png",
    ]

    create_deb_package("antigravity", version, deb_arch, staging_dir, desc, provides, depends, postinst_lines)
    create_rpm_package("antigravity", version, rpm_arch, staging_dir, desc, provides, changelog_str, files_list)
    return True

def build_ide(meta: dict, arch_key: str):
    version = meta["version"]
    arch_info = meta[arch_key]
    url = arch_info["url"]
    sha256 = arch_info.get("sha256")
    deb_arch = ARCH_MAP_DEB[arch_key]
    rpm_arch = ARCH_MAP_RPM[arch_key]

    log(f"=== Building IDE ({version}, {arch_key}) ===")
    archive_name = f"ide_{version}_{arch_key}.tar.gz"
    archive_path = CACHE_DIR / archive_name
    if not download_file(url, archive_path, expected_sha256=sha256):
        return False

    staging_dir = CACHE_DIR / f"staging_ide_{version}_{arch_key}"
    shutil.rmtree(staging_dir, ignore_errors=True)
    
    opt_dest = staging_dir / "opt" / "antigravity-ide"
    opt_dest.mkdir(parents=True, exist_ok=True)

    extracted_root = CACHE_DIR / f"extract_ide_{version}_{arch_key}"
    shutil.rmtree(extracted_root, ignore_errors=True)
    extracted_root.mkdir(parents=True, exist_ok=True)

    log("Extracting IDE tarball with system tar...")
    run_cmd(f"tar -xzf '{archive_path}' -C '{extracted_root}'")
    top_dirs = [d for d in extracted_root.iterdir() if d.is_dir()]
    source_dir = top_dirs[0] if top_dirs else extracted_root

    # Move to /opt/antigravity-ide
    for item in source_dir.iterdir():
        shutil.move(str(item), str(opt_dest / item.name))

    # Icon
    icon_dest = staging_dir / "usr" / "share" / "icons" / "hicolor" / "512x512" / "apps" / "antigravity-ide.png"
    extract_ide_icon(opt_dest, icon_dest)

    # Desktop files (both main and URL handler)
    apps_dir = staging_dir / "usr" / "share" / "applications"
    apps_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(TEMPLATES_DIR / "antigravity-ide.desktop", apps_dir / "antigravity-ide.desktop")
    shutil.copy2(TEMPLATES_DIR / "antigravity-ide-url-handler.desktop", apps_dir / "antigravity-ide-url-handler.desktop")

    # Symlinks: /usr/bin/antigravity-ide AND /usr/bin/agy-ide -> /opt/antigravity-ide/bin/antigravity-ide
    # This uses Google's built-in cli.js wrapper, releasing the terminal immediately without chromium log spam!
    bin_dir = staging_dir / "usr" / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    (bin_dir / "antigravity-ide").symlink_to("/opt/antigravity-ide/bin/antigravity-ide")
    (bin_dir / "agy-ide").symlink_to("/opt/antigravity-ide/bin/antigravity-ide")

    # Permissions
    if (opt_dest / "chrome-sandbox").exists():
        os.chmod(opt_dest / "chrome-sandbox", 0o4755)

    desc = "Google Antigravity IDE"
    provides = ["antigravity-ide", "agy-ide"]
    depends = ["ca-certificates", "libasound2 | libasound2t64", "libnss3", "libatk-bridge2.0-0", "libgtk-3-0", "xdg-utils"]
    postinst_lines = [
        "if [ -f /opt/antigravity-ide/chrome-sandbox ]; then chmod 4755 /opt/antigravity-ide/chrome-sandbox || true; fi",
        "update-desktop-database /usr/share/applications || true",
        "gtk-update-icon-cache /usr/share/icons/hicolor || true",
    ]
    
    changelog_items = meta.get("changelog", {}).get("items", [])
    changelog_str = format_rpm_changelog_entry(changelog_items, "Antigravity IDE update")

    files_list_ide = [
        "/opt/antigravity-ide",
        "/usr/bin/antigravity-ide",
        "/usr/bin/agy-ide",
        "/usr/share/applications/antigravity-ide.desktop",
        "/usr/share/applications/antigravity-ide-url-handler.desktop",
        "/usr/share/icons/hicolor/512x512/apps/antigravity-ide.png",
    ]

    create_deb_package("antigravity-ide", version, deb_arch, staging_dir, desc, provides, depends, postinst_lines)
    create_rpm_package("antigravity-ide", version, rpm_arch, staging_dir, desc, provides, changelog_str, files_list_ide)
    return True

def build_language_server(meta: dict, arch_key: str):
    version = meta["version"]
    arch_info = meta[arch_key]
    url = arch_info["url"]
    deb_arch = ARCH_MAP_DEB[arch_key]
    rpm_arch = ARCH_MAP_RPM[arch_key]

    log(f"=== Building Language Server ({version}, {arch_key}) ===")
    bin_cache = CACHE_DIR / f"language_server_{version}_{arch_key}"
    if not download_file(url, bin_cache):
        return False

    with open(bin_cache, "rb") as f:
        magic = f.read(4)
    if magic != b"\x7fELF":
        raise RuntimeError(
            f"Downloaded language_server is not a valid ELF binary (magic={magic!r})"
        )

    staging_dir = CACHE_DIR / f"staging_ls_{version}_{arch_key}"
    shutil.rmtree(staging_dir, ignore_errors=True)
    opt_dir = staging_dir / "opt" / "antigravity-language-server"
    opt_dir.mkdir(parents=True, exist_ok=True)
    dest_bin = opt_dir / "language_server"
    shutil.copy2(bin_cache, dest_bin)
    os.chmod(dest_bin, 0o755)

    bin_dir = staging_dir / "usr" / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    (bin_dir / "antigravity-language-server").symlink_to(
        "/opt/antigravity-language-server/language_server"
    )

    desc = "Google Antigravity standalone language_server (no Electron)"
    provides = ["antigravity-language-server"]
    depends = ["ca-certificates", "libc6"]
    changelog_items = meta.get("changelog", {}).get("items", [])
    changelog_str = format_rpm_changelog_entry(
        changelog_items, "Antigravity language_server update"
    )
    files_list = [
        "/opt/antigravity-language-server",
        "/usr/bin/antigravity-language-server",
    ]

    create_deb_package(
        "antigravity-language-server",
        version,
        deb_arch,
        staging_dir,
        desc,
        provides,
        depends,
        postinst_lines=[],
        postrm_lines=[],
    )
    create_rpm_package(
        "antigravity-language-server",
        version,
        rpm_arch,
        staging_dir,
        desc,
        provides,
        changelog_str,
        files_list,
        requires=["ca-certificates"],
        post_lines=[],
        postun_lines=[],
    )
    return True


def build_server(meta: dict, arch_key: str):
    version = meta["version"]
    deb_arch = ARCH_MAP_DEB[arch_key]
    rpm_arch = ARCH_MAP_RPM[arch_key]

    log(f"=== Building agy-server ({version}, {arch_key}) ===")
    prebuilt = os.environ.get("AGY_SERVER_BIN")
    if prebuilt:
        built_bin = Path(prebuilt)
        if not built_bin.is_file():
            raise RuntimeError(f"AGY_SERVER_BIN does not exist: {built_bin}")
    else:
        rust_target = (
            "aarch64-unknown-linux-gnu"
            if arch_key in ("aarch64", "arm64")
            else "x86_64-unknown-linux-gnu"
        )
        env = os.environ.copy()
        host_machine = platform.machine().lower()
        if rust_target == "aarch64-unknown-linux-gnu" and host_machine not in ("aarch64", "arm64"):
            env["CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER"] = "aarch64-linux-gnu-gcc"
        cmd = ["cargo", "build", "--release", "--target", rust_target]
        log(f"Running: {' '.join(cmd)} (cwd={GATEWAY_DIR})")
        res = subprocess.run(cmd, cwd=GATEWAY_DIR, env=env)
        if res.returncode != 0:
            raise RuntimeError(f"cargo build failed for target {rust_target}")
        built_bin = GATEWAY_DIR / "target" / rust_target / "release" / "agy-server"
        if not built_bin.is_file():
            raise RuntimeError(f"Expected built binary missing: {built_bin}")

    staging_dir = CACHE_DIR / f"staging_server_{version}_{arch_key}"
    shutil.rmtree(staging_dir, ignore_errors=True)

    bin_dir = staging_dir / "usr" / "bin"
    etc_dir = staging_dir / "etc" / "agy-server"
    doc_dir = staging_dir / "usr" / "share" / "doc" / "agy-server"
    user_unit_dir = staging_dir / "usr" / "lib" / "systemd" / "user"
    sys_unit_dir = staging_dir / "usr" / "lib" / "systemd" / "system"
    for d in (bin_dir, etc_dir, doc_dir, user_unit_dir, sys_unit_dir):
        d.mkdir(parents=True, exist_ok=True)

    dest_bin = bin_dir / "agy-server"
    shutil.copy2(built_bin, dest_bin)
    os.chmod(dest_bin, 0o755)

    shutil.copy2(TEMPLATES_DIR / "agy-server-config.toml", etc_dir / "config.toml")
    os.chmod(etc_dir / "config.toml", 0o644)

    shutil.copy2(GATEWAY_DIR / "config.example.toml", doc_dir / "config.example.toml")
    os.chmod(doc_dir / "config.example.toml", 0o644)

    systemd_src = TEMPLATES_DIR / "systemd"
    for unit_name in ("agy-backend.service", "agy-server.service"):
        shutil.copy2(systemd_src / unit_name, user_unit_dir / unit_name)
        os.chmod(user_unit_dir / unit_name, 0o644)
    for unit_name in ("agy-backend@.service", "agy-server@.service"):
        shutil.copy2(systemd_src / unit_name, sys_unit_dir / unit_name)
        os.chmod(sys_unit_dir / unit_name, 0o644)

    desc = "Lightweight headless gateway, launcher, and systemd units for Antigravity"
    provides = ["agy-server", "antigravity-server"]
    deb_depends = ["libc6", "antigravity-language-server | antigravity | antigravity-cli"]
    reload_cmd_deb = [
        "if command -v systemctl >/dev/null 2>&1; then systemctl daemon-reload >/dev/null 2>&1 || true; fi"
    ]
    reload_cmd_rpm = [
        "if [ -x /usr/bin/systemctl ]; then /usr/bin/systemctl daemon-reload &> /dev/null || :; fi"
    ]
    changelog_items = meta.get("changelog", {}).get("items", [])
    changelog_str = format_rpm_changelog_entry(changelog_items, "agy-server release")
    files_list = [
        "/usr/bin/agy-server",
        "%dir /etc/agy-server",
        "%config(noreplace) /etc/agy-server/config.toml",
        "/usr/share/doc/agy-server/config.example.toml",
        "/usr/lib/systemd/user/agy-backend.service",
        "/usr/lib/systemd/user/agy-server.service",
        "/usr/lib/systemd/system/agy-backend@.service",
        "/usr/lib/systemd/system/agy-server@.service",
    ]

    create_deb_package(
        "agy-server",
        version,
        deb_arch,
        staging_dir,
        desc,
        provides,
        deb_depends,
        postinst_lines=reload_cmd_deb,
        conffiles=["/etc/agy-server/config.toml"],
        postrm_lines=reload_cmd_deb,
        extended_description=(
            " Bridges Antigravity language_server or agy CLI (--hub) with human-friendly\n"
            " authentication, loopback double-lock, capability probing, and systemd units."
        ),
    )
    create_rpm_package(
        "agy-server",
        version,
        rpm_arch,
        staging_dir,
        desc,
        provides,
        changelog_str,
        files_list,
        requires=["(antigravity-language-server or antigravity or antigravity-cli)"],
        suggests=["antigravity-language-server"],
        license_str="GPL-3.0-or-later",
        url_str="https://github.com/mozi1924/build-agy",
        post_lines=reload_cmd_rpm,
        postun_lines=reload_cmd_rpm,
        extra_description=(
            "Lightweight Rust gateway, launcher, and systemd unit templates for running\n"
            "Google Antigravity headlessly with antigravity-language-server, Hub App, or agy CLI."
        ),
    )
    return True


def main():
    parser = argparse.ArgumentParser(description="Antigravity Package Builder")
    parser.add_argument(
        "-c",
        "--component",
        choices=["cli", "hub", "ide", "language-server", "server", "all"],
        default="all",
        help="Component to build",
    )
    parser.add_argument("-a", "--arch", choices=["x86_64", "aarch64", "all"], default="x86_64", help="Architecture to build")
    args = parser.parse_args()

    meta_file = BASE_DIR / "metadata.json"
    if not meta_file.exists():
        log("metadata.json not found, running fetch_metadata.py...")
        run_cmd("python3 scripts/fetch_metadata.py", cwd=BASE_DIR)

    with open(meta_file, "r", encoding="utf-8") as f:
        meta = json.load(f)

    components = (
        ["cli", "hub", "ide", "language-server", "server"]
        if args.component == "all"
        else [args.component]
    )
    arches = ["x86_64", "aarch64"] if args.arch == "all" else [args.arch]

    for comp in components:
        for arch in arches:
            if comp == "cli":
                build_cli(meta["cli"], arch)
            elif comp == "hub":
                build_hub(meta["hub"], arch)
            elif comp == "ide":
                build_ide(meta["ide"], arch)
            elif comp == "language-server":
                build_language_server(meta["language-server"], arch)
            elif comp == "server":
                build_server(meta["server"], arch)

    log("[✓] All requested packages successfully built!")

if __name__ == "__main__":
    main()
