"""Create the branded, offline Nimbus demo from source on a Mac (Python 3.11+)."""
import argparse
import hashlib
import json
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tomllib


HERE = Path(__file__).resolve().parent


def build(cli, output):
    config = HERE / "nimbus.toml"
    model = tomllib.loads(config.read_text(encoding="utf-8"))
    product, platform = model["app"], model["macos"]
    version = product["version"]
    logo = HERE / model["ui"]["logo"]
    if not logo.exists():
        logo = HERE.parent / "nimbus/branding/nimbus.png"
    output.mkdir(parents=True, exist_ok=False)
    shutil.copyfile(logo, output / "nimbus.png")
    config = Path(shutil.copyfile(config, output / config.name))
    binary = output / "nimbus"
    subprocess.run(["/usr/bin/clang", "-fobjc-arc", "-framework", "AppKit",
                    HERE / "nimbus.m", "-o", binary], check=True)
    components = [(platform["bundle"], product["id"])]
    components.extend((c["bundle"], product["id"] + "." + c["id"])
                      for c in platform["components"])
    for filename, identifier in components:
        bundle = output / filename
        contents = bundle / "Contents"
        (contents / "MacOS").mkdir(parents=True)
        (contents / "Resources").mkdir()
        executable = contents / "MacOS/nimbus"
        shutil.copy(binary, executable)
        shutil.copyfile(logo, contents / "Resources/nimbus.png")
        (contents / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleIdentifier": identifier,
            "CFBundleExecutable": "nimbus",
            "CFBundlePackageType": "APPL",
            "CFBundleName": bundle.stem,
            "CFBundleShortVersionString": version,
            "CFBundleVersion": "1",
            "NSHighResolutionCapable": True,
        }))
        subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-",
                        "--timestamp=none", bundle], check=True)
        actual = subprocess.check_output([executable, "--version"], text=True).strip()
        if actual != f"{bundle.stem} {version}":
            raise RuntimeError(f"Unexpected sample identity: {actual}")

    dmg = output / "Nimbus-macOS.dmg"
    report = json.loads(subprocess.check_output([
        cli, "build", "--target", "macos", "--config", config, "--output", dmg,
    ]))
    with dmg.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if report["sha256"] != digest or report["mode"] != "installer":
        raise RuntimeError("The example disk image did not match the build report")
    print(f"{digest}  {dmg}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path, help="New directory")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("The Nimbus demo needs a Mac with Xcode Command Line Tools")
    build(args.cli.resolve(strict=True), args.output.absolute())
