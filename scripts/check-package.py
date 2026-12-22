#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 WittyWilla and contributors
"""Checks what a packed module holds, as a server would install it.

    check-package.py <package.wmod> <llvm-objdump>

Everything its witty.json names is inside (every view with its index.html, the screens, the icon, the
options and contract files, the program of each process for its system, the notices). The package holds
no decryption library (nothing named like dvdcss, aacs, bdplus or keydb), and every
program and library in it loads only what the system has or what is in the package, so nobody has to
install a library. The files are read, never run, so any system can check any platform's package.
"""

import json
import os
import posixpath
import re
import subprocess
import sys
import tempfile
import zipfile

REFUSED = re.compile(r"dvdcss|aacs|bdplus|keydb|libmmbd", re.I)

# A module's own Linux program (bin/) is static and loads nothing. Helpers and bundled programs are
# dynamic, and load glibc's own parts, which every glibc system has.
GLIBC = re.compile(r"(lib(c|m|dl|pthread|rt)\.so\.\d+|libgcc_s\.so\.1|ld-linux[\w-]*\.so\.\d+)")

WINDOWS = {
    f"{n}.dll"
    for n in """advapi32 bcrypt bcryptprimitives cfgmgr32 comctl32 comdlg32 crypt32 d3d11 d3d9 dbghelp dnsapi
    dxgi gdi32 imm32 iphlpapi kernel32 mf mfplat mfreadwrite msvcrt mswsock ncrypt netapi32 ntdll ole32 oleaut32
    powrprof propsys psapi quartz rpcrt4 secur32 setupapi shell32 shlwapi synchronization ucrtbase user32 userenv
    version winhttp winmm ws2_32""".split()
}

# The parts of Java's desktop module that open a window or a sound device. Java runs without a screen
# here and never loads them, so what they link (X11, ALSA) is not needed.
JAVA_UNUSED = {"libawt_xawt.so", "libjawt.so", "libsplashscreen.so", "libjsound.so"}


def kind(head):
    if head[:4] == b"\x7fELF":
        return "linux"
    if head[:4] in (b"\xfe\xed\xfa\xce", b"\xfe\xed\xfa\xcf", b"\xce\xfa\xed\xfe", b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe"):
        return "macos"
    if head[:2] == b"MZ":
        return "windows"
    return None


def libraries(objdump, program):
    out = subprocess.run([objdump, "-p", program], check=True, capture_output=True, text=True).stdout
    libs, cmd = [], ""
    for line in out.splitlines():
        w = line.split()
        if not w:
            continue
        if w[0] == "NEEDED":  # ELF
            libs.append(w[1])
        elif line.strip().startswith("DLL Name:"):  # PE
            libs.append(w[-1])
        elif w[0] == "cmd":  # Mach-O: the load command the next lines belong to
            cmd = w[1]
        elif w[0] == "name" and cmd in ("LC_LOAD_DYLIB", "LC_LOAD_WEAK_DYLIB", "LC_REEXPORT_DYLIB"):
            libs.append(w[1])
    return libs


def missing(os_name, name, lib, inside):
    """Whether `lib`, loaded by the package's file `name`, would have to be installed."""
    if os_name == "macos":
        if lib.startswith(("/usr/lib/", "/System/Library/")):
            return False
        return not (lib.startswith("@") and posixpath.basename(lib).lower() in inside)
    low = lib.lower()
    if low in inside:
        return False
    if os_name == "windows":
        return not (low.startswith("api-ms-win-") or low in WINDOWS)
    if name.startswith("bin/"):
        return True
    return not (GLIBC.fullmatch(lib) or posixpath.basename(name) in JAVA_UNUSED)


def platform_of(name):
    """The platform a file of the package is for: the folder under bin/ or bundled/."""
    parts = name.split("/")
    return parts[1] if len(parts) > 2 and parts[0] in ("bin", "bundled") else ""


def pattern(p):
    """A pattern of witty.json (`*` within a folder, `**` through folders) as a regular expression."""
    out = ""
    for part in re.split(r"(\*\*/|\*\*|\*)", p):
        out += {"**/": "(?:.*/)?", "**": ".*", "*": "[^/]*"}.get(part, re.escape(part))
    return re.compile(out)


def absent(manifest, names):
    """What witty.json names, or every package needs, that is not among the package's files."""
    wrong = []
    have = set(names)
    folders = {"/".join(n.split("/")[:i]) for n in names for i in range(1, n.count("/") + 1)}

    def need(path, what):
        if path and path.rstrip("/") not in have:
            wrong.append(f"{path} ({what}) is not in the package")

    for name in ("witty.json", "LICENSE", "THIRD-PARTY-NOTICES.txt", "CREDITS.md", "credits.json"):
        need(name, "every package has it")
    for key in ("description", "icon", "routes", "settings", "native"):
        need(manifest.get(key), key)
    for path in manifest.get("screenshots", []):
        need(path, "screenshots")
    for name, view in manifest.get("views", {}).items():
        need(f"{view['root'].rstrip('/')}/index.html", f"the view {name}")
    for offered in manifest.get("provides", []):
        need(offered.get("contract"), f"provides {offered.get('name')}")
    for event in manifest.get("events", {}).get("emit", []):
        need(event.get("schema"), f"the event {event.get('name')}")
    extends = manifest.get("extends", {})
    diagnose = extends.get("diagnose", [])
    for d in diagnose if isinstance(diagnose, list) else [diagnose]:
        need(d.get("options"), "extends.diagnose.options")
    for key in ("effects", "library", "transitions", "palettes", "guard"):
        path = extends.get("visualizer", {}).get(key)
        if path and path.rstrip("/") not in folders:
            need(path, f"extends.visualizer.{key}")
    if manifest.get("locales") and manifest["locales"].rstrip("/") not in folders:
        wrong.append(f"{manifest['locales']} (locales) is not in the package")
    for p in manifest.get("ui", {}).get("documents", []):
        if not any(pattern(p).fullmatch(n) for n in names):
            wrong.append(f"{p} (ui.documents) is not in the package")
    # The platforms the package is for, and what each needs: the programs and the bundled files.
    platforms = {platform_of(n) for n in names} - {""}
    processes = manifest.get("processes", {})
    if processes and not platforms:
        wrong.append("the package holds no program")
    for platform in sorted(platforms):
        exe = ".exe" if platform.startswith("windows-") else ""
        for name, process in processes.items():
            folder = "bundled" if process.get("helper") else "bin"
            need(f"{folder}/{platform}/{process.get('entry') or name}{exe}", f"the program of {name}")
    for part in manifest.get("bundled", []):
        for key in ("text", "offer"):
            need(part.get(key), f"bundled {part.get('name')}")
        for platform, files in part.get("files", {}).items():
            for f in files if platform in platforms else []:
                if f.rstrip("/") not in (folders if f.endswith("/") else have):
                    wrong.append(f"{f} (bundled {part.get('name')}) is not in the package")
    return wrong


def main():
    package, objdump = sys.argv[1:3]
    wrong = []
    with zipfile.ZipFile(package) as z, tempfile.TemporaryDirectory() as work:
        names = [n for n in z.namelist() if not n.endswith("/")]
        wrong += [f"{n}: a decryption library may never be in a package" for n in names if REFUSED.search(n)]
        if "witty.json" in names:
            wrong += absent(json.loads(z.read("witty.json")), names)
        else:
            wrong.append("witty.json is not in the package")
        inside = {}
        for n in names:
            inside.setdefault(platform_of(n), set()).add(posixpath.basename(n).lower())
        programs = 0
        for n in names:
            with z.open(n) as f:
                os_name = kind(f.read(4))
            if not os_name or n.endswith(".class"):
                continue
            programs += 1
            path = os.path.join(work, str(programs))
            with open(path, "wb") as out:
                out.write(z.read(n))
            for lib in libraries(objdump, path):
                if missing(os_name, n, lib, inside[platform_of(n)]):
                    wrong.append(f"{n} needs {lib}, which is not in the package")
    if wrong:
        sys.exit(f"{os.path.basename(package)}:\n  " + "\n  ".join(wrong))
    print(f"{os.path.basename(package)}: {len(names)} files, {programs} programs and libraries; all there, nothing to install")


if __name__ == "__main__":
    main()
