"""Build, mount and exercise real macOS bundles using a disposable home."""

from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import plistlib
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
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


def test_identity(directory):
    """Create a per-run CA. Neither certificate enters the system keychain."""
    directory.mkdir(mode=0o700)
    ca = directory / "ca.pem"
    ca_key = directory / "ca.key"
    cert = directory / "server.pem"
    key = directory / "server.key"
    config = directory / "openssl.cnf"
    request = directory / "localhost.csr"
    config.write_text("""[req]
distinguished_name = dn
[dn]
[ca_cert]
basicConstraints = critical,CA:TRUE,pathlen:0
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
[server_cert]
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost,IP:127.0.0.1
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid,issuer
""")
    openssl = shutil.which("openssl")
    require(openssl, "openssl required for the loopback HTTPS fixture")
    new_key = [openssl, "req", "-config", config, "-new", "-newkey", "rsa:2048",
               "-nodes", "-sha256"]
    run(*new_key, "-x509", "-days", "1", "-extensions", "ca_cert",
        "-subj", "/CN=Avelin acceptance fixture CA", "-keyout", ca_key, "-out", ca)
    run(*new_key, "-subj", "/CN=localhost", "-keyout", key, "-out", request)
    run(openssl, "x509", "-req", "-in", request, "-CA", ca, "-CAkey", ca_key,
        "-set_serial", "1", "-days", "1", "-sha256", "-extfile", config,
        "-extensions", "server_cert", "-out", cert)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    ca_key.unlink()
    key.unlink()
    return ca, context


class UpdateHandler(BaseHTTPRequestHandler):
    def setup(self):
        # Apply timeouts in the request thread. A stalled handshake cannot
        # block acceptance of other connections or shutdown of the listener.
        self.request.settimeout(10)
        self.request = self.server.tls.wrap_socket(self.request, server_side=True)
        super().setup()

    def finish(self):
        try:
            super().finish()
        finally:
            self.request.close()

    def do_GET(self):
        self.server.requests.append(self.path)
        if self.path == "/Example.dmg":
            file = self.server.image
        elif self.path in ("/stable.json", "/redirect", "/slow"):
            file = self.server.feed
        else:
            file = None
        if file is None:
            self.send_error(404)
            return
        try:
            with file.open("rb") as source:
                if self.path == "/redirect":
                    # A valid feed body ensures a client can't reject the
                    # redirect by accident just because the body was empty.
                    self.send_response(302)
                    self.send_header("Location", "/stable.json")
                else:
                    self.send_response(200)
                self.send_header("Content-Length", str(file.stat().st_size))
                self.end_headers()
                if self.path == "/slow":
                    self.wfile.flush()
                    time.sleep(2)
                shutil.copyfileobj(source, self.wfile)
        except (ConnectionError, ssl.SSLError):
            if self.path not in ("/slow", "/redirect"):
                raise

    def log_message(self, fmt, *args):
        # Only log the fixed routes accepted by the fixture.
        if getattr(self, "path", None) in ("/stable.json", "/Example.dmg", "/redirect", "/slow"):
            print(f"Loopback HTTPS {self.command} {self.path}", flush=True)


@contextmanager
def update_server(root):
    ca, tls = test_identity(root / "tls")
    with ThreadingHTTPServer(("127.0.0.1", 0), UpdateHandler) as server:
        server.daemon_threads = False  # server_close waits for handler completion
        server.tls = tls
        server.ca = ca
        server.origin = f"https://127.0.0.1:{server.server_port}"
        server.requests = []
        server.feed = server.image = None
        thread = threading.Thread(target=server.serve_forever, name="avelin-https")
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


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


def make_image(cli, root, version, mode, origin=None):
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
        require(origin, "installer needs the loopback update site")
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
feed_url = "{origin}/stable.json"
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


def verify_download(original_env, base, feed, image, destination, server):
    # Only the test binary sees the temporary CA. Use the normal Cargo home
    # and ensure that loopback requests cannot pass through an external proxy.
    server.feed, server.image = feed, image
    env = dict(original_env, AVELIN_MAC_BASE_FIXTURE=str(base),
               AVELIN_MAC_FEED_FIXTURE=str(feed),
               AVELIN_MAC_SETUP_FIXTURE=str(image),
               AVELIN_MAC_DOWNLOAD_DESTINATION=str(destination),
               AVELIN_MAC_TLS_CA=str(server.ca))
    for name in ("no_proxy", "NO_PROXY"):
        env[name] = ",".join(filter(None, [env.get(name), "127.0.0.1", "localhost"]))
    run("cargo", "test", "--locked", "-p", "avelin-macos", "--lib",
        "update::tests::mounted_download", "--", "--ignored", "--exact",
        env=env, timeout=300)
    require(destination.is_file() and digest(destination) == json.loads(feed.read_text())["sha256"],
            "loopback HTTPS download did not produce the verified image")
    require(sorted(server.requests) == sorted(["/stable.json", "/Example.dmg", "/redirect", "/slow"]),
            f"unexpected loopback HTTPS requests: {server.requests}")


def smoke_window(runtime):
    smoke = subprocess.run([runtime, "--smoke"], capture_output=True, text=True, timeout=30)
    markers = ["AVELIN_UI_EMBEDDED_CHECK_ICON", "AVELIN_UI_WINDOW_CREATED", "AVELIN_UI_VIEW_RENDER_CALLED",
               "AVELIN_UI_SMOKE_TIMEOUT"]
    require(smoke.returncode == 0 and all(m in smoke.stderr for m in markers),
            f"installer window did not render and close successfully: {smoke.stderr}")


def verify_demo(dmg, root):
    # Test precisely the developer artifact, without touching the operator's
    # home. Nimbus is intentionally separate from the loopback HTTPS fixture.
    applications = Path(os.environ["HOME"]) / "Applications"
    main = applications / "Nimbus Demo.app/Contents/MacOS/nimbus"
    extra = applications / "Nimbus Tools.app/Contents/MacOS/nimbus"
    with mounted(dmg) as volume:
        app = volume / "Avelin Installer.app"
        run(CODESIGN, "--verify", "--strict", app)
        manifest = json.loads((app / "Contents/Resources/manifest.json").read_text())
        require(manifest["app_id"] == "dev.avelin.macos.nimbus" and not manifest.get("updates"),
                "demo must be offline and isolated from other products")
        require(bytes(manifest["presentation"]["logo_png"]) ==
                (root / "examples/nimbus/branding/nimbus.png").read_bytes(), "demo logo mismatch")
        runtime = app / "Contents/MacOS/avelin-mac"
        status(runtime, None, ["core"])
        smoke_window(runtime)
        run(runtime, "--silent", "--operation", "install", "--components", "core,tools")
        status(runtime, "1.0.0", ["core", "tools"])
        for path, name in [(main, "Nimbus Demo"), (extra, "Nimbus Tools")]:
            require(run(path, "--version").strip() == name + " 1.0.0", "demo did not start")
        run(runtime, "--silent", "--operation", "modify", "--components", "core")
        require(main.is_file() and not extra.exists(), "demo deselection failed")
        run(runtime, "--silent", "--operation", "uninstall")
        status(runtime, None)
        require(not main.exists() and not extra.exists(), "demo uninstall failed")
    print("PASS offline Nimbus DMG, logo rendering, installed apps, deselection and uninstall")


def accept(cli, root, server):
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

    base = make_image(cli, root, a, "installer", server.origin)
    with mounted(base) as volume:
        runtime = installer(volume, a)
        status(runtime, None)
        smoke_window(runtime)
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

    image = make_image(cli, root, b, "installer", server.origin)
    feed = root / "stable.json"
    setup_url = server.origin + "/Example.dmg"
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
    verify_download(original_env, base, feed, image, downloaded, server)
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
    print("PASS loopback HTTPS feed and DMG, upgrade, selection inheritance, edit protection and uninstall")


if __name__ == "__main__":
    if sys.platform != "darwin" or len(sys.argv) not in (2, 3):
        sys.exit("macOS only: python3 tests/harness/macos-acceptance.py target/debug [Nimbus-macOS.dmg]")
    cli_path = (Path(sys.argv[1]) / "avelin-cli").resolve(strict=True)
    work = Path(tempfile.mkdtemp(prefix="avelin-macos-acceptance-")).resolve()
    try:
        with update_server(work) as site:
            accept(cli_path, work, site)
        if len(sys.argv) == 3:
            demo = work / "Nimbus-macOS.dmg"
            shutil.copyfile(Path(sys.argv[2]).resolve(strict=True), demo)
            verify_demo(demo, Path(__file__).resolve().parents[2])
    finally:
        # Never recurse into a disk image left mounted after a failed detach.
        points = [*work.glob("mount-*"), *work.glob("*/mount-*")]
        if not any(path.is_mount() for path in points):
            shutil.rmtree(work)
