#!/usr/bin/env python3
"""Select the measured static ONNX runtime for Apple Silicon builds."""

from hashlib import sha256
import lzma
import os
from pathlib import Path
import platform
import shutil
import sys
import tarfile
import tempfile
from urllib.request import urlopen


VERSION = "1.28.0"
ARCHIVE_URL = (
    f"https://cdn.pyke.io/0/pyke:ort-rs/ms@{VERSION}/"
    "aarch64-apple-darwin+coreml.tar.lzma2"
)
ARCHIVE_SHA256 = "6934874e2e953576d9c1db47ff1af39c62c4f4220dbe6f988e131f72879674c7"
LIBRARY_SHA256 = "d68759bf6c644dd5c6cb4e735699fba89e431b49ca588f73c11ee1c48ba838b3"
LIBRARY_NAME = "libonnxruntime.a"
LIBRARY_SIZE = 80_425_592
MAX_ARCHIVE_SIZE = 64 * 1024 * 1024


def digest(path: Path) -> str:
    hasher = sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def stage_library(destination: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="sagascript-ort-", dir=destination.parent) as directory:
        archive = Path(directory) / "onnxruntime.tar.lzma2"
        with urlopen(ARCHIVE_URL, timeout=30) as response:
            payload = response.read(MAX_ARCHIVE_SIZE + 1)
        if len(payload) > MAX_ARCHIVE_SIZE or sha256(payload).hexdigest() != ARCHIVE_SHA256:
            raise ValueError("ONNX Runtime archive checksum mismatch")
        archive.write_bytes(payload)

        library = Path(directory) / LIBRARY_NAME
        filters = [{"id": lzma.FILTER_LZMA2, "dict_size": 1 << 26}]
        with lzma.open(archive, format=lzma.FORMAT_RAW, filters=filters) as uncompressed:
            with tarfile.open(fileobj=uncompressed, mode="r|") as package:
                for member in package:
                    if member.name.removeprefix("./") != LIBRARY_NAME:
                        continue
                    if not member.isfile() or member.size != LIBRARY_SIZE:
                        raise ValueError("Unexpected ONNX Runtime archive member")
                    with package.extractfile(member) as source, library.open("xb") as target:
                        shutil.copyfileobj(source, target)

        if not library.is_file() or digest(library) != LIBRARY_SHA256:
            raise ValueError("ONNX Runtime library checksum mismatch")
        library.replace(destination)


def main() -> None:
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        raise SystemExit("This ONNX Runtime archive is for Apple Silicon macOS builds")

    temporary_root = Path(os.environ.get("RUNNER_TEMP") or tempfile.gettempdir()).resolve()
    directory = temporary_root / f"sagascript-onnxruntime-{VERSION}-{LIBRARY_SHA256[:12]}"
    if directory.is_symlink() or any(ch in str(directory) for ch in "\r\n"):
        raise SystemExit("Invalid ONNX Runtime build directory")
    directory.mkdir(exist_ok=True)
    library = directory / LIBRARY_NAME
    if library.is_symlink():
        raise SystemExit("ONNX Runtime library must be a regular file")
    if not library.is_file() or digest(library) != LIBRARY_SHA256:
        stage_library(library)

    if github_env := os.environ.get("GITHUB_ENV"):
        with Path(github_env).open("a", encoding="utf-8") as environment:
            environment.write(f"ORT_LIB_PATH={directory}\nORT_PREFER_DYNAMIC_LINK=0\n")
    print(f"Verified static ONNX Runtime {VERSION} ({LIBRARY_SHA256})", file=sys.stderr)
    print(directory)


if __name__ == "__main__":
    main()
