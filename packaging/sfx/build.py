"""Build a native stdout-only extractor in CI. No decoder is linked into the Agent."""
import hashlib
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

HERE = Path(__file__).resolve().parent
SOURCE = "zstd-1.5.7"
SHA256 = "eb33e51f49a15e023950cd7825ca74a4a2b43db8354825ac24fc1b7ee09e6fa3"
LIMIT = 5_000_000

# Node is already pinned on native CI runners. Only the build needs a compressor.
COMPRESS = """
const fs = require('node:fs'), z = require('node:zlib');
const input = fs.readFileSync(process.argv[1]);
fs.writeFileSync('payload.zst', z.zstdCompressSync(input, {params: {
  [z.constants.ZSTD_c_compressionLevel]: 21,
  [z.constants.ZSTD_c_windowLog]: 24,
  [z.constants.ZSTD_c_checksumFlag]: 1,
}}));
"""


def prepare(archive, work):
    if hashlib.sha256(archive.read_bytes()).hexdigest() != SHA256:
        raise ValueError("Unexpected Zstandard source digest")
    with tarfile.open(archive) as tar:
        # Only regular files of the verified source release are used.
        for member in tar:
            if member.isfile() and member.name.startswith(SOURCE + "/"):
                dest = (work / member.name).resolve()
                dest.relative_to(work)
                dest.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(member) as src, dest.open("wb") as out:
                    shutil.copyfileobj(src, out)
    root = work / SOURCE
    subprocess.run([sys.executable, "combine.py", "-r", "../../lib", "-x",
                    "legacy/zstd_legacy.h", "-o", str(work / "decoder.c"), "zstddeclib-in.c"],
                   cwd=root / "build/single_file_libs", check=True)
    shutil.copy(root / "lib/zstd.h", work)
    shutil.copy(root / "lib/zstd_errors.h", work)
    shutil.copy(HERE / "unpack.c", work)
    return (root / "LICENSE").read_bytes()


def compile_native(work, binary, output, notices):
    size = binary.stat().st_size
    if not 0 < size <= 128 * 1024 * 1024:
        raise ValueError("Invalid native binary size")
    subprocess.run(["node", "-e", COMPRESS, str(binary)], cwd=work, check=True)
    data = (work / "payload.zst").read_bytes()
    if len(data) >= LIMIT:
        raise ValueError("Compressed payload alone exceeds download budget")
    if "-linux-" in binary.name:
        notices += b"\n" + (HERE / "LICENSE-musl").read_bytes()
    # Fixed-width rows avoid compiler literal length limits and interior NUL padding.
    escaped = [f"\\x{i:02x}" for i in range(256)]
    with (work / "payload.h").open("w", encoding="ascii") as f:
        f.write(f"#define RAW_BYTES {size}u\n#define PACKED_BYTES {len(data)}u\n")
        f.write("static const char notices[] = {")
        f.write(",".join(map(str, notices)) + ",0};\n")
        f.write("static const unsigned char payload[][512] = {\n")
        for i in range(0, len(data), 512):
            f.write('"' + ''.join(map(escaped.__getitem__, data[i:i+512])) + '",\n')
        f.write("};\n")
    if os.name == "nt":
        arch = "arm64" if binary.name.endswith("-arm64.exe") else "x64"
        vswhere = Path(os.environ["ProgramFiles(x86)"]) / "Microsoft Visual Studio/Installer/vswhere.exe"
        vs = subprocess.check_output([vswhere, "-latest", "-products", "*", "-property",
                                      "installationPath"], text=True).strip()
        vcvars = Path(vs) / "VC/Auxiliary/Build/vcvarsall.bat"
        (work / "build.cmd").write_text(
            f'@call "{vcvars}" {arch} || exit /b 1\n'
            'cl /nologo /O1 /MT /TC unpack.c decoder.c /Fe:extract.exe /link /OPT:REF '
            '/SUBSYSTEM:WINDOWS /ENTRY:mainCRTStartup /MANIFEST:EMBED '
            "/MANIFESTUAC:\"level='asInvoker' uiAccess='false'\"\n")
        subprocess.run(["cmd.exe", "/d", "/c", "build.cmd"], check=True, cwd=work)
        product = work / "extract.exe"
    else:
        linux = "-linux-" in binary.name
        compiler = shlex.split(os.environ.get("CC", "musl-gcc" if linux else "cc"))
        flags = ["-static", "-s", "-Wl,--gc-sections"] if linux else ["-Wl,-dead_strip"]
        subprocess.run(compiler + ["-Os", "-ffunction-sections", "-fdata-sections",
                                   *flags, "unpack.c", "decoder.c", "-o", "extract"],
                       cwd=work, check=True)
        product = work / "extract"
    if product.stat().st_size > LIMIT:
        raise ValueError(f"Self-extracting package exceeds {LIMIT} bytes")
    if os.name == "nt":
        # IMAGE_OPTIONAL_HEADER.Subsystem must be WINDOWS_GUI (2) for both
        # target architectures, even if a parent forgets CREATE_NO_WINDOW.
        with product.open("rb") as image:
            image.seek(0x3c)
            header = int.from_bytes(image.read(4), "little")
            image.seek(header + 24 + 68)
            if int.from_bytes(image.read(2), "little") != 2:
                raise ValueError("Windows extractor would allocate a console")
    shutil.copy2(product, output)


def cleanup_build_dir(work):
    # MSVC helpers can briefly hold the build directory after cl.exe exits.
    # Retry cleanup only, without rerunning the compiler or the extractor.
    for delay in (0.05, 0.15, 0.4, 1, 2, 4):
        try:
            shutil.rmtree(work)
            return
        except PermissionError as exc:
            if getattr(exc, "winerror", None) not in (5, 32):
                raise
            time.sleep(delay)
    shutil.rmtree(work)


def build(binary, archive):
    suffix = ".sfx.exe" if binary.name.endswith(".exe") else ".sfx"
    output = binary.with_suffix(suffix) if suffix.endswith(".exe") else Path(str(binary) + suffix)
    if output.exists():
        raise FileExistsError(output)
    work = Path(tempfile.mkdtemp()).resolve()
    try:
        notices = prepare(archive, work)
        compile_native(work, binary, output, notices)
        # Exercise the exact shipped decoder without PATH or a client-side archiver.
        env = dict(os.environ, PATH="")
        restored = subprocess.check_output([output, "--extract"], env=env, timeout=30)
        if restored != binary.read_bytes():
            raise ValueError("Self-extraction changed the Agent")
    finally:
        cleanup_build_dir(work)
    digest = hashlib.sha256(output.read_bytes()).hexdigest()
    Path(str(output) + ".sha256").write_bytes(f"{digest}  {output.name}\n".encode())
    print(f"{output.name}: {output.stat().st_size} bytes, exact native image verified")


if __name__ == "__main__":
    build(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]).resolve(strict=True))
