"""Build and open the native macOS app. No installation, update feed or archive."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import shutil
import subprocess
import tempfile

import storage

ROOT = storage.ROOT
UI = ROOT / "apps/native/shell-ui"
OUT = storage.BUILD_ROOT / "native"
NAME = "AxioSozo Main"
FULL_ID = "nl.axiosozo.browser.main"
WEBKIT_ID = "nl.axiosozo.browser.webkitdev"
KIT_HASH = "642b998eca6dec4720c99adadeca8a36e5f3b163"
PIN = "c6178691613e03d4cb2dee76285c0850eab04a2f1a9c776dc3d1e17ea2b8b3de"
CS = "/usr/bin/codesign"


def require(ok, message):
    if not ok:
        raise SystemExit(message)


def run(*args, **kw):
    return subprocess.run(args, check=True, **kw)


def output(*args):
    return run(*args, capture_output=True, text=True).stdout.strip()


def signature(app):
    run(CS, "--verify", "--deep", "--strict", app, timeout=100)
    info = run(CS, "-dvvv", app, capture_output=True, text=True).stderr
    # Executable is the location of this copy, outside the signature.
    return dict(line.split("=", 1) for line in reversed(info.splitlines())
                if "=" in line and not line.startswith("Executable="))


def verified_kit(path):
    require(path.is_absolute() and path.resolve(strict=True) == path, "Need an absolute, unaliased engine kit")
    sig = signature(path)
    require(sig.get("CDHash") == KIT_HASH and sig.get("Authority", "").startswith("Developer ID Application: ")
            and "runtime" in sig.get("CodeDirectory v", ""), "Unexpected engine kit signature")
    c = path / "Contents"
    info = plistlib.loads((c / "Info.plist").read_bytes())
    require(info["CFBundleIdentifier"] not in (FULL_ID, WEBKIT_ID)
            and info["CFBundleVersion"] == "776" and "CFBundleURLTypes" not in info
            and "CFBundleDocumentTypes" not in info and not any(k.startswith("SU") for k in info),
            "Unexpected kit identity, registration or updater")
    require(hashlib.sha256((c / "Resources/gecko-pin.json").read_bytes()).hexdigest() == PIN,
            "Unexpected Gecko pin")
    require((c / "Resources/gecko-controller/modules/GeckoHost.sys.mjs").read_bytes() ==
            (ROOT / "native/gecko-host/app/modules/GeckoHost.sys.mjs").read_bytes(), "Controller mismatch")
    return sig


def build_webkit(contents, revision):
    src = ROOT / "native/webkit-host/mac-remote/src"
    host = contents / "Helpers/webkit-host/product/axio_wk_host"
    host.parent.mkdir(parents=True)
    tag = "webkit-mac-" + revision[:12]
    run("xcrun", "clang", "-fobjc-arc", "-O2", "-arch", "arm64", "-mmacosx-version-min=14.5",
        "-Wno-deprecated-declarations", f'-DAXIO_BUILD_ID="{tag}"',
        src / "wk_host.m", src / "wk_engine.m", src / "surface_channel.m",
        "-framework", "Cocoa", "-framework", "WebKit", "-framework", "QuartzCore", "-framework", "IOSurface",
        "-Wl,-sectcreate,__TEXT,__info_plist," + str(src / "host-Info.plist"), "-o", host)
    run(CS, "--force", "--sign", "-", host)
    (contents / "Resources/webkit-host-build-id").write_text(tag + "\n")
    return {"CFBundlePackageType": "APPL", "CFBundleShortVersionString": "0.3.6",
            "NSPrincipalClass": "NSApplication", "LSMinimumSystemVersion": "14.5",
            "NSHighResolutionCapable": True, "AxioEngineHostBuildId": tag}


def build_shell(full):
    env = dict(os.environ, RUSTC_BOOTSTRAP="1")
    env.pop("RUSTFLAGS", None)
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join([
        "-Zcrate-attr=feature(drop_guard)", "-Zcrate-attr=feature(trim_prefix_suffix)", "-Aunused_features",
        f"--remap-path-prefix={ROOT}=axiosozo", f"--remap-path-prefix={Path.home()}=~"])
    features = []
    if full:
        env["AXIO_PREVIEW_GECKO_DIGEST"] = PIN
        features = ["--features", "preview-gecko"]
    run("cargo", "build", "--locked", "--release", "-j", "3", "--bin", "axio-shell-ui",
        *features, *(["--offline"] if full else []), cwd=UI, env=env)
    return Path(os.environ["CARGO_TARGET_DIR"]) / "release/axio-shell-ui"


def verify(app, revision, bundle_id, cdhash):
    require(app.resolve(strict=True) == app and app.parent.parent == OUT, "Unexpected output path")
    c = app / "Contents"
    info = plistlib.loads((c / "Info.plist").read_bytes())
    sig = signature(app)
    require(bundle_id in (FULL_ID, WEBKIT_ID) and info["CFBundleIdentifier"] == sig["Identifier"] == bundle_id
            and info["CFBundleExecutable"] == NAME and info["AxioBuildCommit"] == revision
            and (c / "Resources/profile-id").read_text().strip() == bundle_id and sig["CDHash"] == cdhash,
            "Unexpected application identity or revision")
    if bundle_id == FULL_ID:
        require("runtime" in sig.get("CodeDirectory v", ""), "Missing hardened runtime")
        require(output(c / "MacOS" / NAME, "--verify-gecko-package") == PIN, "Gecko package rejected")


def build(revision, webkit_only):
    require(output("git", "status", "--porcelain") == "", "Build from a clean checkout")
    kit = None
    if not webkit_only:
        require(os.environ.get("AXIO_ENGINE_KIT"), "Set AXIO_ENGINE_KIT to the verified 776 app or use setup --webkit-only")
        kit = Path(os.environ["AXIO_ENGINE_KIT"])
        source = verified_kit(kit)
    binary = build_shell(bool(kit))
    OUT.mkdir(exist_ok=True)
    require(OUT.resolve() == OUT, "Refusing linked output")
    folder = Path(tempfile.mkdtemp(prefix=revision[:12] + "-", dir=OUT))
    app = folder / (NAME + ".app")
    c = app / "Contents"
    resources = c / "Resources"
    bundle_id = FULL_ID if kit else WEBKIT_ID
    if kit:
        run("/bin/cp", "-cpR", kit, app)
        require(verified_kit(app) == source, "Kit changed during staging")
        info = plistlib.loads((c / "Info.plist").read_bytes())
        # Only the disposable copy is modified. Keep every nested signature.
        (c / "MacOS" / info["CFBundleExecutable"]).unlink()
        engines = "WebKit, Chromium (CEF 156), Gecko (161.0.1)"
    else:
        resources.mkdir(parents=True)
        (c / "MacOS").mkdir()
        info = build_webkit(c, revision)
        engines = "WebKit (system)"
    shutil.copy(binary, c / "MacOS" / NAME)
    info.update(CFBundleName=NAME, CFBundleDisplayName=NAME, CFBundleExecutable=NAME,
                CFBundleIdentifier=bundle_id, CFBundleVersion="776", AxioBuildCommit=revision, AxioBuildDirty=False)
    (c / "Info.plist").write_bytes(plistlib.dumps(info))
    (resources / "profile-id").write_text(bundle_id + "\n")
    (resources / "build-info.txt").write_text(
        f"Build: Main {revision[:12]} (776 base)\nEngines: {engines}\nSignature: local, unnotarized\n")
    require(output("git", "rev-parse", "HEAD") == revision and not output("git", "status", "--porcelain"),
            "Source changed during build")
    result = subprocess.run([CS, "--force", "--options", "runtime", "--timestamp=none",
                             "--sign", source["Authority"] if kit else "-", app], capture_output=True)
    require(result.returncode == 0, "Local signing failed")
    sig = signature(app)
    if kit:
        require(sig["TeamIdentifier"] == source["TeamIdentifier"], "Signing team mismatch")
    verify(app, revision, bundle_id, sig["CDHash"])
    record = dict(app=str(app), revision=revision, bundle=bundle_id, cdhash=sig["CDHash"])
    receipt = folder / "verification.json"
    receipt.write_text(json.dumps(record, indent=2) + "\n")
    # Each successful build gets an immutable directory. Switch just the launch pointer.
    pointer = folder / "pointer"
    pointer.write_bytes(receipt.read_bytes())
    pointer.replace(OUT / "current.json")
    print(receipt.read_text())


def current(revision):
    receipt = OUT / "current.json"
    require(receipt.is_file(), "No Main package here. Run ./dev setup")
    record = json.loads(receipt.read_text())
    require(record["revision"] == revision, "Revision changed. Run ./dev setup")
    app = Path(record["app"])
    verify(app, revision, record["bundle"], record["cdhash"])
    return app


def smoke(app):
    # LaunchServices can reject redirected streams on a removable volume.
    folder = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="axio-smoke-"))
    (folder / "stderr.log").touch(mode=0o600)
    work = folder / "empty"
    work.mkdir()
    drive, metrics = folder / "drive", folder / "metrics.json"
    drive.write_text("1200 type:http://whoami.localhost:18080/page enter\n9200 sample\n900 cmd-q\n")
    print("Isolated smoke run", folder, flush=True)
    run("/usr/bin/open", "-n", "-W", "--stderr", folder / "stderr.log", app, "--args",
        f"--work={work}", f"--drive={drive}", f"--metrics={metrics}", "--fixture-port=18080", timeout=90)
    state = json.loads(metrics.read_text())
    tab, = state["tabs"]
    require(state["ui"][-1:] == ["quit"] and tab["engine"] == "webkit"
            and tab["title"] == "whoami webkit · js webkit" and state["navigation"]["bound"]
            and not state["navigation"]["failure"] and not state["navigation"]["error"], "Startup check failed")
    requests = [json.loads(line) for line in (work / "fixtures.log").read_text().splitlines()]
    require([r["engine"] for r in requests if r["path"] == "/page"] == ["webkit"], "Unexpected local request")
    print(tab["title"], state["engines"], "clean exit")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", nargs="?", default="run", choices=["setup", "run", "doctor", "check", "test", "smoke"])
    parser.add_argument("--webkit-only", action="store_true", help="Build just the system engine from source")
    parser.add_argument("--fresh", action="store_true", help="Open with a new isolated profile")
    args = parser.parse_args()
    require(platform.system() == "Darwin" and platform.machine() == "arm64", "Native packaging requires Apple Silicon")
    require(storage.mounted() and storage.BUILD_ROOT != storage.VOLUME, "Use a dedicated root on the build volume")
    revision = output("git", "rev-parse", "HEAD")
    if args.command == "setup":
        build(revision, args.webkit_only)
    elif args.command in ("check", "test"):
        run("node", "--test", "--test-concurrency=1", *sorted((ROOT / "native/gecko-host/tests").glob("*.mjs")))
        run("cargo", "build", "--locked", "--bin", "axio-fake-host")
        run("cargo", "test", "--locked", "-p", "native-shell")
        run("cargo", "test", "--locked", "--features", "test-support,preview-gecko", "--lib", "--test", "engine",
            "--test", "ui", "--", "--test-threads=1", cwd=UI, env=dict(os.environ, RUSTC_BOOTSTRAP="1"))
    else:
        app = current(revision)
        if args.command == "doctor":
            print(app, revision)
        elif args.command == "smoke":
            smoke(app)
        elif args.fresh:
            work = tempfile.mkdtemp(dir="/private/tmp", prefix="axio-fresh-")
            print("Isolated profile", work)
            run("/usr/bin/open", "-n", app, "--args", "--work=" + work)
        else:
            run("/usr/bin/open", app)


if __name__ == "__main__":
    main()
