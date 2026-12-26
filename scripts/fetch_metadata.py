#!/usr/bin/env python3
"""
Fetch latest Antigravity metadata (CLI, Hub, IDE) and changelogs
from Google's official updater APIs and Markdown changelog.
"""

import gzip
import json
import os
import re
import sys
import urllib.parse
import urllib.request
from pathlib import Path

USER_AGENT = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/128.0.0.0 Safari/537.36"

BASE_DIR = Path(__file__).resolve().parent.parent
GATEWAY_CARGO_TOML = BASE_DIR / "gateway" / "Cargo.toml"
ALL_COMPONENTS = ["cli", "hub", "ide", "language-server", "server"]

CLI_UPDATER_BASE = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests"
HUB_RELEASES_URL = "https://antigravity-hub-auto-updater-974169037036.us-central1.run.app/releases"
HUB_PUBLIC_BASE = "https://storage.googleapis.com/antigravity-public/antigravity-hub"
IDE_UPDATER_BASE = "https://antigravity-ide-auto-updater-974169037036.us-central1.run.app/api/update"
DOWNLOAD_PAGE_URL = "https://antigravity.google/download"
CHANGELOG_MD_URL = "https://antigravity.google/docs/changelog.md"

SECTION_MAP = {
    "antigravity app": "hub",
    "antigravity cli": "cli",
    "antigravity ide": "ide",
}

VERSION_HEADING_RE = re.compile(
    r"^###\s+\[?(v\d+\.\d+(?:\.\d+)*)\]?(?:\([^)]*\))?\s*$",
    re.MULTILINE,
)
DATE_LINE_RE = re.compile(
    r"^(?:January|February|March|April|May|June|July|August|September|October|November|December)\s+\d{1,2},\s+\d{4}$"
)
MD_LINK_RE = re.compile(r"\[([^\]]+)\]\((?:[^()]+|\([^()]*\))*\)")
STANDALONE_LINK_RE = re.compile(r"^\[[^\]]+\]\((?:[^()]+|\([^()]*\))*\)$")
SUBSECTION_LABEL_RE = re.compile(r"^\*\*[A-Za-z][A-Za-z0-9 &/-]*:\*\*$")


def normalize_url(url: str | None) -> str | None:
    if not url:
        return None
    parts = urllib.parse.urlsplit(url.strip())
    path = urllib.parse.quote(parts.path, safe="/%")
    return urllib.parse.urlunsplit((parts.scheme, parts.netloc, path, parts.query, parts.fragment))


def fetch_url(url: str) -> str:
    req = urllib.request.Request(url, headers={
        "User-Agent": USER_AGENT,
        "Accept-Encoding": "gzip, deflate",
    })
    with urllib.request.urlopen(req, timeout=20) as resp:
        raw = resp.read()
        if resp.headers.get("Content-Encoding") == "gzip":
            raw = gzip.decompress(raw)
        return raw.decode("utf-8", errors="replace")


def fetch_json(url: str):
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=20) as resp:
        return json.loads(resp.read().decode("utf-8"))


def parse_version_info(url: str | None) -> tuple[str, str]:
    if not url:
        return "unknown", "unknown"
    m = re.search(r"/(\d+\.\d+\.\d+(?:-\d+)?)/", url)
    if m:
        build = m.group(1)
        ver = build.split("-")[0]
        return ver, build
    return "unknown", "unknown"


def clean_markdown_text(text: str) -> str:
    text = MD_LINK_RE.sub(r"\1", text)
    text = text.replace(r"\_", "_")
    text = re.sub(r"\s+", " ", text).strip()
    return text


def fetch_cli_metadata() -> dict:
    amd64_info = fetch_json(f"{CLI_UPDATER_BASE}/linux_amd64.json")
    arm64_info = fetch_json(f"{CLI_UPDATER_BASE}/linux_arm64.json")

    version = amd64_info.get("version", "unknown")
    return {
        "version": version,
        "x86_64": {
            "url": normalize_url(amd64_info.get("url")),
            "sha512": amd64_info.get("sha512"),
        },
        "aarch64": {
            "url": normalize_url(arm64_info.get("url")),
            "sha512": arm64_info.get("sha512"),
        },
    }


def _fetch_download_page_fallback() -> dict:
    html = fetch_url(DOWNLOAD_PAGE_URL)

    def find_first(pattern: str) -> str | None:
        matches = re.findall(pattern, html)
        return normalize_url(matches[0]) if matches else None

    hub_x64 = find_first(
        r"https://storage\.googleapis\.com/antigravity-public/antigravity-hub/[^/]+/linux-x64/Antigravity\.tar\.gz"
    )
    hub_arm = find_first(
        r"https://storage\.googleapis\.com/antigravity-public/antigravity-hub/[^/]+/linux-arm/Antigravity\.tar\.gz"
    )
    ide_x64 = find_first(
        r"https://edgedl\.me\.gvt1\.com/edgedl/release2/j0qc3/antigravity/stable/[^/]+/linux-x64/Antigravity(?:%20|\+)IDE\.tar\.gz"
    )
    ide_arm = find_first(
        r"https://edgedl\.me\.gvt1\.com/edgedl/release2/j0qc3/antigravity/stable/[^/]+/linux-arm/Antigravity(?:%20|\+)IDE\.tar\.gz"
    )

    hub_ver, hub_build = parse_version_info(hub_x64)
    ide_ver, ide_build = parse_version_info(ide_x64)

    return {
        "hub": {
            "version": hub_ver,
            "build": hub_build,
            "x86_64": {"url": hub_x64},
            "aarch64": {"url": hub_arm},
        },
        "ide": {
            "version": ide_ver,
            "build": ide_build,
            "x86_64": {"url": ide_x64},
            "aarch64": {"url": ide_arm},
        },
    }


def fetch_hub_metadata() -> dict:
    releases = fetch_json(HUB_RELEASES_URL)
    if not isinstance(releases, list):
        raise ValueError("Unexpected /releases payload: expected a list")

    latest = next(
        (
            r for r in releases
            if isinstance(r, dict) and r.get("version") and r.get("execution_id")
        ),
        None,
    )
    if not latest:
        raise ValueError("No valid release entry found in /releases response")

    version = str(latest["version"]).strip()
    execution_id = str(latest["execution_id"]).strip()
    build = f"{version}-{execution_id}"

    # Hub tarballs use linux-arm (not linux-arm64) in the public GCS bucket.
    return {
        "version": version,
        "build": build,
        "x86_64": {
            "url": f"{HUB_PUBLIC_BASE}/{build}/linux-x64/Antigravity.tar.gz",
        },
        "aarch64": {
            "url": f"{HUB_PUBLIC_BASE}/{build}/linux-arm/Antigravity.tar.gz",
        },
    }


def fetch_ide_metadata() -> dict:
    x64_info = fetch_json(f"{IDE_UPDATER_BASE}/linux-x64/stable/latest")
    arm64_info = fetch_json(f"{IDE_UPDATER_BASE}/linux-arm64/stable/latest")

    x64_url = normalize_url(x64_info.get("url"))
    arm64_url = normalize_url(arm64_info.get("url"))

    # Extract Antigravity IDE version/build from the download URL; JSON's
    # `version` is a git SHA and `productVersion` is the VS Code base version.
    version, build = parse_version_info(x64_url or arm64_url)

    return {
        "version": version,
        "build": build,
        "x86_64": {
            "url": x64_url,
            "sha256": x64_info.get("sha256hash"),
        },
        "aarch64": {
            "url": arm64_url,
            "sha256": arm64_info.get("sha256hash"),
        },
    }


def fetch_changelogs() -> dict:
    md_text = fetch_url(CHANGELOG_MD_URL)
    changelogs: dict[str, dict] = {}

    sections = re.split(r"^## (.+)$", md_text, flags=re.MULTILINE)
    # sections = [preamble, heading1, body1, heading2, body2, ...]
    for i in range(1, len(sections) - 1, 2):
        raw_heading = sections[i].strip().lower()
        comp_key = SECTION_MAP.get(raw_heading)
        if not comp_key:
            continue

        body = sections[i + 1]
        comp_entries: dict[str, dict] = changelogs.setdefault(comp_key, {})

        for block in re.split(r"^\s*---+\s*$", body, flags=re.MULTILINE):
            ver_match = VERSION_HEADING_RE.search(block)
            if not ver_match:
                # Skip non-version blocks (e.g. "Model launch" announcements).
                continue

            raw_version = ver_match.group(1)
            version = raw_version.lstrip("v")
            after_ver = block[ver_match.end():]

            date_str = ""
            title = ""
            items: list[str] = []

            for raw_line in after_ver.splitlines():
                line = raw_line.strip()
                if not line or line == "Latest":
                    continue
                if DATE_LINE_RE.match(line):
                    if not date_str:
                        date_str = line
                    continue
                if SUBSECTION_LABEL_RE.match(line):
                    continue
                if STANDALONE_LINK_RE.match(line):
                    continue
                if line.startswith("### "):
                    if not title:
                        title = clean_markdown_text(line[4:])
                    continue
                bullet_match = re.match(r"^[\*\-]\s+(.+)$", line)
                if bullet_match:
                    item_text = clean_markdown_text(bullet_match.group(1))
                    if item_text:
                        items.append(item_text)
                    continue
                para_text = clean_markdown_text(line)
                if para_text and not para_text.startswith("Track new features"):
                    items.append(para_text)

            comp_entries[version] = {
                "raw_version": raw_version,
                "documented_version": version,
                "date": date_str,
                "title": title,
                "items": items,
            }

    return changelogs


def get_comp_changelog(changelogs: dict, comp_name: str, version: str) -> dict:
    sec = changelogs.get(comp_name, {})
    if not sec:
        return {}
    if version in sec:
        return dict(sec[version])

    target_mm = version.split(".")[:2]
    if version != "unknown" and len(target_mm) == 2:
        for k, entry in sec.items():
            if k.split(".")[:2] == target_mm:
                matched = dict(entry)
                matched["note"] = f"Showing latest documented changes (v{k})"
                return matched

    latest_k = next(iter(sec))
    fallback = dict(sec[latest_k])
    fallback["note"] = f"Showing latest documented changes (v{latest_k})"
    return fallback


def fetch_language_server_metadata(hub_meta: dict) -> dict:
    version = hub_meta.get("version", "unknown")
    build = hub_meta.get("build", "unknown")
    if build == "unknown":
        return {
            "version": "unknown",
            "build": "unknown",
            "x86_64": {"url": None},
            "aarch64": {"url": None},
        }
    return {
        "version": version,
        "build": build,
        "x86_64": {
            "url": f"{HUB_PUBLIC_BASE}/{build}/unsigned/language_server-linux-x64",
        },
        "aarch64": {
            "url": f"{HUB_PUBLIC_BASE}/{build}/unsigned/language_server-linux-arm64",
        },
    }


def fetch_server_metadata() -> dict:
    version = "unknown"
    if GATEWAY_CARGO_TOML.exists():
        text = GATEWAY_CARGO_TOML.read_text(encoding="utf-8")
        m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
        if m:
            version = m.group(1).strip()
    return {
        "version": version,
        "changelog": {
            "documented_version": version,
            "title": "Headless Gateway & systemd Launcher for Antigravity",
            "items": [
                "Lightweight Rust reverse proxy with Argon2id password or trusted-header auth.",
                "Transparent POST /auth/mint -> /#t= bootstrap bridge and X-Codeium-UI-Token lock.",
                "Supports antigravity-language-server, Hub App, and agy CLI (--hub) backends with binary capability probing.",
                "Ships systemd --user and system@.service unit templates plus TOML config (/etc/agy-server/config.toml).",
            ],
        },
    }


def collect_all_metadata() -> dict:
    print("[*] Querying Antigravity CLI updater API...")
    cli_meta = fetch_cli_metadata()

    fallback_cache = None

    def get_fallback() -> dict:
        nonlocal fallback_cache
        if fallback_cache is None:
            print("[*] Falling back to Antigravity official download page...")
            fallback_cache = _fetch_download_page_fallback()
        return fallback_cache

    print("[*] Querying Antigravity Hub releases API...")
    try:
        hub_meta = fetch_hub_metadata()
    except Exception as exc:
        print(f"[!] Hub releases API failed ({exc}); using download page fallback.")
        hub_meta = get_fallback()["hub"]

    print("[*] Querying Antigravity IDE updater API...")
    try:
        ide_meta = fetch_ide_metadata()
    except Exception as exc:
        print(f"[!] IDE updater API failed ({exc}); using download page fallback.")
        ide_meta = get_fallback()["ide"]

    print("[*] Resolving standalone language_server URLs from Hub release...")
    ls_meta = fetch_language_server_metadata(hub_meta)

    print("[*] Reading agy-server version from gateway/Cargo.toml...")
    server_meta = fetch_server_metadata()

    print("[*] Fetching Antigravity official Markdown changelog...")
    changelogs = fetch_changelogs()
    hub_changelog = get_comp_changelog(changelogs, "hub", hub_meta["version"])

    return {
        "cli": {
            **cli_meta,
            "changelog": get_comp_changelog(changelogs, "cli", cli_meta["version"]),
        },
        "hub": {
            **hub_meta,
            "changelog": hub_changelog,
        },
        "ide": {
            **ide_meta,
            "changelog": get_comp_changelog(changelogs, "ide", ide_meta["version"]),
        },
        "language-server": {
            **ls_meta,
            "changelog": dict(hub_changelog),
        },
        "server": server_meta,
        "all_changelogs": changelogs,
    }


def main():
    metadata = collect_all_metadata()
    out_file = "metadata.json"
    with open(out_file, "w", encoding="utf-8") as f:
        json.dump(metadata, f, indent=2, ensure_ascii=False)
    print(f"[✓] Metadata successfully written to {out_file}")

    print("\n[Summary of Latest Releases]")
    print(f"  • CLI Version             : {metadata['cli']['version']}")
    print(f"  • Hub Version             : {metadata['hub']['version']} ({metadata['hub']['build']})")
    print(f"  • IDE Version             : {metadata['ide']['version']} ({metadata['ide']['build']})")
    print(f"  • Language Server Version : {metadata['language-server']['version']} ({metadata['language-server']['build']})")
    print(f"  • agy-server Version      : {metadata['server']['version']}")

    versions_file = "versions.json"
    to_build = []
    force_build = "--force" in sys.argv

    if force_build:
        to_build = [c for c in ALL_COMPONENTS if metadata[c]["version"] != "unknown"]
        print("  -> Force build enabled (--force). Resolved components scheduled for build.")
    elif os.path.exists(versions_file):
        with open(versions_file, "r", encoding="utf-8") as f:
            old_versions = json.load(f)
        for comp in ALL_COMPONENTS:
            old_ver = old_versions.get(comp, {}).get("version")
            new_ver = metadata[comp]["version"]
            if new_ver == "unknown":
                print(f"  -> Skipping {comp}: failed to resolve version (unknown)")
            elif old_ver != new_ver:
                to_build.append(comp)
                print(f"  -> Update detected for {comp}: {old_ver} -> {new_ver}")
            else:
                print(f"  -> {comp} is up-to-date ({new_ver})")
    else:
        to_build = [c for c in ALL_COMPONENTS if metadata[c]["version"] != "unknown"]
        print("  -> No existing versions.json found. Resolved components scheduled for build.")

    github_output = os.environ.get("GITHUB_OUTPUT")
    if github_output:
        should_build_str = "true" if to_build else "false"
        components_json_str = json.dumps(to_build if to_build else ["none"])
        to_build_str = ",".join(to_build)
        with open(github_output, "a", encoding="utf-8") as f:
            f.write(f"should_build={should_build_str}\n")
            f.write(f"components_json={components_json_str}\n")
            f.write(f"to_build={to_build_str}\n")
        print("\n[CI Output Exported]")
        print(f"  should_build={should_build_str}")
        print(f"  components_json={components_json_str}")
        print(f"  to_build={to_build_str}")

    if "--check-new" in sys.argv:
        if to_build:
            print("TO_BUILD=" + ",".join(to_build))
        else:
            print("NO_UPDATES")


if __name__ == "__main__":
    main()
