#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 WittyWilla and contributors
"""Checks what a packed module holds, as a server would install it.

    check-package.py <package.wmod> <llvm-objdump>

The package holds no decryption library (nothing named like dvdcss, aacs, bdplus or keydb), and every
program and library in it loads only what the system has or what is in the package, so nobody has to
install a library. The files are read, never run, so any system can check any platform's package.
"""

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


def main():
    package, objdump = sys.argv[1:3]
    wrong = []
    with zipfile.ZipFile(package) as z, tempfile.TemporaryDirectory() as work:
        names = [n for n in z.namelist() if not n.endswith("/")]
        wrong += [f"{n}: a decryption library may never be in a package" for n in names if REFUSED.search(n)]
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
    print(f"{os.path.basename(package)}: {len(names)} files, {programs} programs and libraries; nothing to install")


if __name__ == "__main__":
    main()
