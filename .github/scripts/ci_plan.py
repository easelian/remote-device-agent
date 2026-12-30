"""Route everyday Agent changes to native runners. Release and fallback use every target."""
import os
import re

from ci_base import changes, report

LINUX = "x86_64-unknown-linux-gnu"
WINDOWS = "x86_64-pc-windows-msvc"
MACOS = "aarch64-apple-darwin"
RUNNERS = {
    LINUX: "ubuntu-22.04",
    WINDOWS: "windows-2022",
    MACOS: "macos-15",
    "x86_64-unknown-linux-musl": "ubuntu-24.04",
    "aarch64-unknown-linux-gnu": "ubuntu-22.04-arm",
    "aarch64-unknown-linux-musl": "ubuntu-24.04-arm",
    "aarch64-pc-windows-msvc": "windows-11-arm",
    "x86_64-apple-darwin": "macos-15-intel",
}


def plan(paths):
    full = paths is None
    targets = set()
    browser = archive = False
    for path in paths or ():
        if path in ("README.md", "README-zhCN.md") or (path.startswith("docs/") and path.endswith(".md")):
            continue
        if path.startswith(("src/", "examples/", "tests/", "packaging/")):
            targets.add(LINUX)
            if re.search(r"(^|[/_.-])windows([/_.-]|$)", path) or path.endswith(".ps1"):
                targets.add(WINDOWS)
            if re.search(r"(^|[/_.-])macos([/_.-]|$)", path) or "xattr" in path or "/posix/" in path:
                targets.add(MACOS)
            if path.startswith(("src/startup/", "src/storage/", "src/files/", "src/processes/")) and not any(
                    part in path.split("/") for part in ("windows", "macos", "linux", "posix")):
                targets.update((MACOS, WINDOWS))
            if path.startswith(("packaging/sfx/", "src/self_update")):
                targets.update((MACOS, WINDOWS))
            if path == "packaging/install.sh":
                targets.add(MACOS)
            if path.startswith(("src/browser", "tests/browser", "src/sandbox")):
                browser = True
            if path.startswith(("packaging/", "src/native_install", "src/installation", "src/self_update",
                                "src/online_update", "src/update", "tests/native_bootstrap", "tests/installation")):
                archive = True
        else:
            full = True
    include = [dict(target=t, runner=r) for t, r in RUNNERS.items() if full or t in targets]
    return dict(full=full, native=bool(include), matrix={"include": include},
                archive=full or archive, browser=full or browser)


if __name__ == "__main__":
    report(plan(changes(os.environ)))
