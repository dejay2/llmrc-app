#!/usr/bin/env python3
"""Puts the owner's seal on an installer, so that llmrc takes it as an update.

  LLMRC_UPDATE_KEY="$(cat key.pem)" python3 seal.py setup.exe 1.2.3 windows-x64 <public key> sealed.exe

Uses only openssl. src/update/seal.rs says what the seal looks like, and checks it.
"""
import os, struct, subprocess, sys, tempfile

source, version, platform, public, target = sys.argv[1:]
key = os.environ.pop("LLMRC_UPDATE_KEY")

installer = open(source, "rb").read()
if installer[:2] != b"MZ":
    sys.exit(f"{source} is not a Windows program")
if b"llmrc-update-end" in installer[-120:]:
    sys.exit(f"{source} has a seal already")
name = platform.encode()
head = b"llmrc-update-end" + struct.pack(">4I16sQ", 1, *map(int, version.split(".")), name, len(installer))
assert len(head) == 56 and len(name) <= 16
openssl = os.environ.get("OPENSSL", "openssl")

with tempfile.TemporaryDirectory() as d:
    def file(called, what):
        path = os.path.join(d, called)
        with open(path, "wb") as f:
            f.write(what)
        return path

    def run(*args, **more):
        done = subprocess.run([openssl, "pkeyutl", *args, "-rawin"], capture_output=True, **more)
        if done.returncode:
            sys.exit("openssl failed: " + done.stderr.decode(errors="replace"))

    message = file("message", b"llmrc-update-v1\0" + head + installer)
    signature = os.path.join(d, "signature")
    # The key goes through a pipe, never into a file or an argument. Windows has no
    # such name for a pipe, but there only tests make seals, with a key of their own.
    private = file("private", key.encode()) if os.name == "nt" else "/dev/stdin"
    run("-sign", "-inkey", private, "-in", message, "-out", signature, input=key.encode())
    # As the program will, with the key it has: the secret could be another one.
    known = file("public", bytes.fromhex("302a300506032b6570032100" + public))
    run("-verify", "-pubin", "-keyform", "DER", "-inkey", known, "-in", message, "-sigfile", signature)
    sig = open(signature, "rb").read()

assert len(sig) == 64
with open(target, "wb") as f:
    f.write(installer + head + sig)
print(f"{target}: llmrc {version} for {platform}, {len(installer)} bytes and its seal")
