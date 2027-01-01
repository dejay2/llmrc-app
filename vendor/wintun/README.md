# Wintun

The Windows network card driver, by WireGuard LLC. Version 0.14.1, unchanged, from
<https://www.wintun.net/builds/wintun-0.14.1.zip>. That page gives the SHA-256 of the zip:

    07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51

`SHA256SUMS` has those of the files taken from it. Every change to llmrc is checked against these, and
on Windows also that WireGuard LLC signed the DLLs.

llmrc carries the DLL inside its Windows program, writes it out next to the helper, and uses it
only through the functions in `wintun.h`, which is what the [licence](LICENSE.txt) asks for.
