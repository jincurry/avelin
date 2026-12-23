"""Build, mount and exercise real macOS bundles using a disposable home."""

from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import time


PRODUCT = "org.example.avelin.acceptance"
APP = "Example App.app"
TOOLS = "Example Tools.app"
HDIUTIL = "/usr/bin/hdiutil"
CODESIGN = "/usr/bin/codesign"


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def run(*args, rejection=None, timeout=90, env=None):
    proc = subprocess.run(args, capture_output=True, text=True, timeout=timeout, env=env)
    expected, reason = rejection if rejection is not None else (0, "")
    if proc.returncode != expected or reason not in proc.stderr:
        raise RuntimeError(
            f"{args} unexpectedly exited {proc.returncode}\n{proc.stdout}\n{proc.stderr}"
        )
    return proc.stdout


def digest(path):
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def make_app(folder, name, identifier, version):
    bundle = folder / name
    contents = bundle / "Contents"
    executable = contents / "MacOS" / "demo"
    executable.parent.mkdir(parents=True)
    (contents / "Info.plist").write_bytes(plistlib.dumps({
        "CFBundleIdentifier": identifier,
        "CFBundleShortVersionString": version,
        "CFBundleVersion": "42",
        "CFBundleName": name[:-4],
        "CFBundleExecutable": "demo",
        "CFBundlePackageType": "APPL",
    }, fmt=plistlib.FMT_BINARY))
    source = folder / "demo.c"
    source.write_text(f'#include <stdio.h>\nint main(void) {{ puts("{version}"); }}\n')
    run("/usr/bin/clang", source, "-o", executable)
    resources = contents / "Resources"
    resources.mkdir()
    (resources / "version").write_text(version)
    (resources / "current").symlink_to("version")
    run(CODESIGN, "--force", "--sign", "-", "--timestamp=none", bundle)
    return bundle


def verify_app(bundle, version):
    run(CODESIGN, "--verify", "--strict", bundle)
    contents = bundle / "Contents"
    metadata = plistlib.loads((contents / "Info.plist").read_bytes())
    require(metadata["CFBundleShortVersionString"] == version, "wrong app version")
    link = contents / "Resources/current"
    require(link.is_symlink() and os.readlink(link) == "version", "symlink lost")
    require(link.read_text() == version, "resource mismatch")
    exe = contents / "MacOS/demo"
    require(os.access(exe, os.X_OK), "executable permission lost")
    require(run(exe).strip() == version, "installed executable reported wrong version")


@contextmanager
def mounted(dmg):
    target = dmg.parent / ("mount-" + dmg.stem)
    target.mkdir()
    try:
        run(HDIUTIL, "attach", "-readonly", "-nobrowse", "-noautoopen",
            "-mountpoint", target, dmg)
        require(target.is_mount(), "image did not mount at the requested location")
        yield target
    finally:
        if target.is_mount():
            for attempt in range(5):
                try:
                    run(HDIUTIL, "detach", target)
                    break
                except RuntimeError:
                    if attempt == 4:
                        raise
                    time.sleep(1)


def make_image(cli, root, version, mode):
    folder = root / f"{mode}-{version}"
    main = make_app(folder, APP, PRODUCT, version)
    config = folder / "avelin.toml"
    run(cli, "init", "--target", "macos", "--directory", folder, "--bundle", main,
        "--app-id", PRODUCT, "--name", "Example App", "--app-version", version)
    checked = (cli, "check", "--target", "macos", "--config", config)
    require(json.loads(run(*checked))["app_id"] == PRODUCT, "init/check mismatch")
    bad_link = main / "Contents/Resources/outside"
    bad_link.symlink_to("../../../demo.c")
    run(*checked, rejection=(1, "unsafe link in bundle"))
    bad_link.unlink()
    if mode == "installer":
        make_app(folder, TOOLS, PRODUCT + ".tools", version)
        with config.open("a") as out:
            out.write(f"""
[[macos.components]]
id = "tools"
bundle = "{TOOLS}"
label = "Example Tools"
description = "Additional app"
default_selected = false
[ui]
accent_color = "#176955"
locale = "en-US"
[updates]
feed_url = "https://example.com/stable.json"
""")
    else:
        config.write_text(config.read_text().replace('"installer"', '"drag"'))
    image = folder / "Example.dmg"
    build = (cli, "build", "--target", "macos", "--config", config, "--output", image)
    report = json.loads(run(*build, timeout=300))
    require(report["mode"] == mode and report["sha256"] == digest(image), "DMG mismatch")
    run(*build, rejection=(1, "output already exists"))
    require(report["sha256"] == digest(image), "existing output overwritten")
    verify_app(main, version)
    return image


def installer(volume, version):
    app = volume / "Avelin Installer.app"
    run(CODESIGN, "--verify", "--strict", app)
    resources = app / "Contents/Resources"
    manifest = json.loads((resources / "manifest.json").read_text())
    require(manifest["app_id"] == PRODUCT and manifest["app_version"] == version,
            "wrong installer identity")
    require(manifest["presentation"]["accent_color"] == "#176955", "branding lost")
    verify_app(resources / "core" / APP, version)
    verify_app(resources / "tools" / TOOLS, version)
    return app / "Contents/MacOS/avelin-mac"


def status(runtime, version, selected=None):
    current = json.loads(run(runtime, "--inspect"))
    require(current["installed_version"] == version, f"unexpected version: {current}")
    require(current["pending"] is False, f"unexpected pending transaction: {current}")
    if selected is not None:
        require(set(current["selected"]) == set(selected), f"wrong selection: {current}")


def verify_download(original_env, base, feed, image, destination):
    # Only the unit-test binary substitutes local input for HTTPS. Give Cargo
    # its normal cache directories, never the temporary installer HOME.
    env = dict(original_env, AVELIN_MAC_BASE_FIXTURE=str(base),
               AVELIN_MAC_FEED_FIXTURE=str(feed),
               AVELIN_MAC_SETUP_FIXTURE=str(image),
               AVELIN_MAC_DOWNLOAD_DESTINATION=str(destination))
    run("cargo", "test", "--locked", "-p", "avelin-macos", "--lib",
        "update::tests::mounted_download", "--", "--ignored", "--exact",
        env=env, timeout=300)
    require(destination.is_file() and digest(destination) == json.loads(feed.read_text())["sha256"],
            "controlled download did not produce the verified image")


def accept(cli, root):
    original_env = os.environ.copy()
    home = root / "home"
    home.mkdir(mode=0o700)
    os.environ["HOME"] = str(home)
    applications = home / "Applications"
    main = applications / APP
    tools = applications / TOOLS
    receipt = home / "Library/Application Support/Avelin" / PRODUCT / "receipt.json"
    a, b = "1.0.0", "2.0.0"
    with mounted(make_image(cli, root, a, "drag")) as volume:
        verify_app(volume / APP, a)
        require(os.readlink(volume / "Applications") == "/Applications",
                "drag installation link missing")
    print("PASS drag image, bundle signature, links and executable", flush=True)

    base = make_image(cli, root, a, "installer")
    with mounted(base) as volume:
        runtime = installer(volume, a)
        status(runtime, None)
        smoke = subprocess.run([runtime, "--smoke"], capture_output=True, text=True, timeout=30)
        markers = ["AVELIN_UI_WINDOW_CREATED", "AVELIN_UI_VIEW_RENDER_CALLED",
                   "AVELIN_UI_SMOKE_TIMEOUT"]
        require(smoke.returncode == 0 and all(m in smoke.stderr for m in markers),
                f"installer window did not render and close successfully: {smoke.stderr}")
        status(runtime, None)
        run(runtime, "--silent", "--operation", "install")
        status(runtime, a, ["core"])
        verify_app(main, a)
        require(not tools.exists() and receipt.is_file(), "unexpected initial install")
        run(runtime, "--silent", "--operation", "modify", "--components", "core,tools")
        status(runtime, a, ["core", "tools"])
        verify_app(tools, a)
        tools.rename(root / "removed.app")
        run(runtime, "--silent", "--operation", "repair")
        verify_app(tools, a)
    print("PASS installer GUI smoke, default selection, modify and repair", flush=True)

    image = make_image(cli, root, b, "installer")
    feed = root / "stable.json"
    setup_url = "https://example.com/Example.dmg"
    run(cli, "update-feed", "--target", "macos", "--setup", image, "--setup-url",
        setup_url, "--output", feed)
    release = json.loads(feed.read_text())
    require(release["sha256"] == digest(image) and release["size"] == image.stat().st_size,
            "feed is not bound to the actual DMG")
    require(release["app_id"] == PRODUCT and release["version"] == b, "wrong feed identity")
    require(release["schema_version"] == 1 and release["platform"] == "macos"
            and release["channel"] == "stable" and release["setup_url"] == setup_url
            and release["architectures"] == [os.uname().machine], "wrong feed target")
    downloaded = root / "downloaded.dmg"
    verify_download(original_env, base, feed, image, downloaded)
    with mounted(downloaded) as volume:
        runtime = installer(volume, b)
        run(runtime, "--silent", "--operation", "upgrade")
        status(runtime, b, ["core", "tools"])
        verify_app(main, b)
        verify_app(tools, b)
        existing = receipt.read_bytes()
        modified = main / "Contents/Resources/version"
        modified.write_text("user edit")
        run(runtime, "--silent", "--operation", "uninstall",
            rejection=(3, "application changed, preserving"))
        require(modified.read_text() == "user edit" and receipt.read_bytes() == existing,
                "conflicting uninstall changed the original app or receipt")
        verify_app(tools, b)
        modified.write_text(b)
        run(runtime, "--silent", "--operation", "uninstall")
        status(runtime, None)
        require(not any(p.exists() for p in [main, tools, receipt]), "uninstall left resources")
    print("PASS feed, controlled download, upgrade, selection inheritance, edit protection and uninstall")


if __name__ == "__main__":
    if sys.platform != "darwin" or len(sys.argv) != 2:
        sys.exit("macOS only: python3 tests/harness/macos-acceptance.py target/debug")
    cli_path = (Path(sys.argv[1]) / "avelin-cli").resolve(strict=True)
    work = Path(tempfile.mkdtemp(prefix="avelin-macos-acceptance-")).resolve()
    try:
        accept(cli_path, work)
    finally:
        # Never recurse into a disk image left mounted after a failed detach.
        points = [*work.glob("mount-*"), *work.glob("*/mount-*")]
        if not any(path.is_mount() for path in points):
            shutil.rmtree(work)
