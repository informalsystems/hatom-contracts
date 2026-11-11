#!/usr/bin/env bash
# The static checks the Hub's wasmvm makes at MsgStoreCode, with our margins, on the built
# artifact (scripts/build.sh runs it; it fails the build):
# - locals per function ≤ MAX_LOCALS (64, our margin; wasmvm refuses > 100 on the Hub) and
#   ≤ MAX_TOTAL_LOCALS in all (10,000: the same check);
# - functions ≤ 20,000, params ≤ 100 (the same check's other limits);
# - size ≤ MAX_BYTES (the Hub's 1,677,722 B since gaia v27.6, less one: the gzip reader's
#   off-by-one).
# With a name section (a debug build), it names the worst functions.
#   scripts/check-wasm.sh [file.wasm ...]     (default: artifacts/hatom.wasm artifacts/liquid_gate.wasm)
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $# -gt 0 ]] || set -- artifacts/hatom.wasm artifacts/liquid_gate.wasm
MAX_LOCALS=${MAX_LOCALS:-64} MAX_TOTAL_LOCALS=${MAX_TOTAL_LOCALS:-10000} MAX_BYTES=${MAX_BYTES:-1677721} python3 - "$@" <<'PY'
import os, sys

MAX_LOCALS, MAX_TOTAL = int(os.environ["MAX_LOCALS"]), int(os.environ["MAX_TOTAL_LOCALS"])
MAX_BYTES = int(os.environ["MAX_BYTES"])

def leb(b, i):
    r = s = 0
    while True:
        x = b[i]; i += 1; r |= (x & 0x7F) << s; s += 7
        if x < 0x80:
            return r, i

def name(b, i):
    n, i = leb(b, i)
    return b[i:i + n].decode("utf-8", "replace"), i + n

def skip_limits(b, i):
    flags, i = leb(b, i); _, i = leb(b, i)
    if flags & 1:
        _, i = leb(b, i)
    return i

def scan(path):
    b = open(path, "rb").read()
    assert b[:4] == b"\0asm", f"{path}: not a wasm module"
    i, imported, types, funcs, locals_, names, exports = 8, 0, [], [], [], {}, []
    while i < len(b):
        sid = b[i]; i += 1
        size, i = leb(b, i); end = i + size
        if sid == 1:  # types: the params per type
            n, j = leb(b, i)
            for _ in range(n):
                j += 1; np, j = leb(b, j); j += np; nr, j = leb(b, j); j += nr
                types.append(np)
        elif sid == 2:  # imports: function indexes start after the imported ones
            n, j = leb(b, i)
            for _ in range(n):
                _, j = name(b, j); _, j = name(b, j); kind = b[j]; j += 1
                if kind == 0:
                    _, j = leb(b, j); imported += 1
                elif kind == 1:
                    j = skip_limits(b, j + 1)
                elif kind == 2:
                    j = skip_limits(b, j)
                else:
                    j += 2
        elif sid == 3:  # the defined functions' types
            n, j = leb(b, i)
            for _ in range(n):
                t, j = leb(b, j); funcs.append(t)
        elif sid == 7:  # exports: their names
            n, j = leb(b, i)
            for _ in range(n):
                nm, j = name(b, j); j += 1; _, j = leb(b, j); exports.append(nm)
        elif sid == 10:  # code: each body's declared locals (params don't count)
            n, j = leb(b, i)
            for _ in range(n):
                fs, j = leb(b, j); fend = j + fs
                nd, k = leb(b, j); tot = 0
                for _ in range(nd):
                    c, k = leb(b, k); k += 1; tot += c
                locals_.append(tot); j = fend
        elif sid == 0:  # custom: the name section's function names, if any
            sec, j = name(b, i)
            if sec == "name":
                while j < end:
                    sub = b[j]; j += 1
                    ssize, j = leb(b, j); send = j + ssize
                    if sub == 1:
                        n, k = leb(b, j)
                        for _ in range(n):
                            idx, k = leb(b, k); nm, k = name(b, k); names[idx] = nm
                    j = send
        i = end
    return len(b), imported, [types[t] for t in funcs], locals_, names, exports

bad = []
for p in sys.argv[1:]:
    base = os.path.basename(p)
    size, imported, params, locals_, names, exports = scan(p)
    order = sorted(range(len(locals_)), key=lambda f: -locals_[f])
    worst, total = (locals_[order[0]] if order else 0), sum(locals_)
    limit = MAX_BYTES
    errs = []
    if worst > MAX_LOCALS: errs.append(f"a function with {worst} locals (max {MAX_LOCALS})")
    if total > MAX_TOTAL: errs.append(f"{total} locals in all (max {MAX_TOTAL})")
    if len(locals_) > 20000: errs.append(f"{len(locals_)} functions (max 20000)")
    if params and max(params) > 100: errs.append(f"a function with {max(params)} params (max 100)")
    if size > limit: errs.append(f"{size} bytes (max {limit})")
    if not {"instantiate", "execute", "query", "migrate", "reply"} <= set(exports):
        errs.append(f"missing entry points: exports {sorted(exports)}")
    top = [f"{locals_[f]}" + (f" {names[f + imported][:60]}" if f + imported in names else "") for f in order[:5]]
    print(f"{'FAIL' if errs else 'ok  '} {base:28s} {size:>9,} B  worst locals {worst:>3}  total {total:>5}  top [{', '.join(top)}]")
    bad += [f"{base}: {e}" for e in errs]
if bad:
    print("\n".join(["check-wasm: the Hub would refuse these (or they're past our margin):"] + bad), file=sys.stderr)
    sys.exit(1)
PY
