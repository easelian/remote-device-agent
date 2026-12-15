"""Rename the public command, keeping standalone downloads self-contained."""
import argparse
from pathlib import Path
import re
import tomllib

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("name")
parser.add_argument("--server", type=Path, help="also update the Server website checkout")
args = parser.parse_args()
if not re.fullmatch(r"[a-z][a-z0-9]*(?:-[a-z0-9]+)*", args.name):
    parser.error("use lowercase letters, digits and hyphens, starting with a letter")

manifest = root / "Cargo.toml"
source = manifest.read_text()
target, = tomllib.loads(source)["bin"]
old = target["name"]
before, marker, after = source.partition("[[bin]]")
if not marker or not after.startswith(f'\nname = "{old}"'):
    parser.error("expected the command name directly after [[bin]]")
changes = {manifest: before + marker + after.replace(f'"{old}"', f'"{args.name}"', 1)}

# Limit replacements to CLI surfaces. Cargo package selectors and the transport
# header have independent names even when the executable happens to match.
files = """
.github/scripts/test-semantic-browser.sh .github/workflows/ci.yml
packaging/install.sh packaging/install.ps1
packaging/prepare-release.test.cjs
packaging/npm/launcher.test.cjs packaging/npm/smoke-install.cjs packaging/npm/verify-install.sh
src/online_update.rs src/self_update.rs
src/startup/linux/mod.rs tests/installation_cli.rs tests/native_bootstrap.rs
tests/support/initial_binary.rs tests/windows_pairing.rs
README.md README-zhCN.md
""".split()
paths = [root / f for f in files] + list((root / "docs").glob("*.md"))
if args.server:
    web = args.server / "apps/business/web"
    paths += [web / f for f in ("src/StartupSetting.vue", "src/home-copy.ts",
                                "src/rdh-copy.ts", "preview/mock.ts")]
    paths += list((web / "docs").glob("*/*.md"))

token = re.compile(r'(?<!-p )(?<!p.name === \x27)(?<![A-Za-z0-9_-])' +
                   re.escape(old) + r'(?![A-Za-z0-9_])(?!` (?:package|包))')
for path in paths:
    text = path.read_text()
    updated = token.sub(args.name, text)
    updated = updated.replace("CARGO_BIN_EXE_" + old + '"', "CARGO_BIN_EXE_" + args.name + '"')
    if updated != text:
        changes[path] = updated

if args.name != old:
    for path, text in changes.items():
        path.write_text(text)
print(f"{old} -> {args.name}")
