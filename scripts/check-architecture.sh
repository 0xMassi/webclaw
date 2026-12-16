#!/usr/bin/env bash
# Deterministic architectural invariant checks for the Webclaw workspace.
# Encodes core domain boundaries as executable checks rather than prose alone.
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
  echo "ARCHITECTURE CHECK FAILED: $*" >&2
  exit 1
}

# 1. webclaw-core must stay network-free (no HTTP/runtime crates in [dependencies]).
python3 - <<'PY'
import re, sys

with open("crates/webclaw-core/Cargo.toml", encoding="utf-8") as f:
    text = f.read()

# Extract only the [dependencies] section (ignore [dev-dependencies]).
m = re.search(r'^\[dependencies\]\s*(.*?)(?=^\[|\Z)', text, re.S | re.M)
deps = m.group(1) if m else ""
forbidden = ["reqwest", "wreq", "hyper", "tokio", "axum", "chromey"]
bad = [d for d in forbidden if re.search(rf'^{d}\s*=', deps, re.M)]
if bad:
    sys.exit(f"webclaw-core [dependencies] contains forbidden network/runtime crate(s): {bad}")
print("OK: webclaw-core has zero network dependencies")
PY

# 2. webclaw-cli must route target-site HTTP through webclaw-fetch (no direct reqwest/regex).
python3 - <<'PY'
import re, sys

with open("crates/webclaw-cli/Cargo.toml", encoding="utf-8") as f:
    text = f.read()

m = re.search(r'^\[dependencies\]\s*(.*?)(?=^\[|\Z)', text, re.S | re.M)
deps = m.group(1) if m else ""
bad = [d for d in ["reqwest", "regex"] if re.search(rf'^{d}\s*=', deps, re.M)]
if bad:
    sys.exit(f"webclaw-cli [dependencies] must not pull in {bad}; route through webclaw-fetch")
print("OK: webclaw-cli has zero direct reqwest/regex dependencies")
PY

# 3. Every vertical module under webclaw-fetch/src/extractors/ must be registered in define_verticals!.
python3 - <<'PY'
import glob, os, re, sys

shared_helpers = {"mod", "common", "og", "jsonld_product", "github_common"}
vertical_files = sorted(
    os.path.splitext(os.path.basename(p))[0]
    for p in glob.glob("crates/webclaw-fetch/src/extractors/*.rs")
)
vertical_files = [v for v in vertical_files if v not in shared_helpers]

with open("crates/webclaw-fetch/src/extractors/mod.rs", encoding="utf-8") as f:
    mod_rs = f.read()

m = re.search(r'define_verticals!\s*\{\s*catalog:\s*\[(.*?)\]', mod_rs, re.S)
if not m:
    sys.exit("define_verticals! catalog block not found in extractors/mod.rs")

registered = sorted(re.findall(r'\b([a-z0-9_]+)\b', m.group(1)))
missing = sorted(set(vertical_files) - set(registered))
extra = sorted(set(registered) - set(vertical_files))
if missing or extra:
    sys.exit(f"extractors/mod.rs registry mismatch: missing={missing}, extra={extra}")
print(f"OK: all {len(vertical_files)} vertical extractors registered in define_verticals!")
PY

# 4. No library crate may call std::process::exit in production code.
python3 - <<'PY'
import glob, re, sys

lib_crates = ["webclaw-core", "webclaw-fetch", "webclaw-llm", "webclaw-pdf"]
hits = []
for crate in lib_crates:
    for p in sorted(glob.glob(f"crates/{crate}/src/**/*.rs", recursive=True)):
        with open(p, encoding="utf-8") as f:
            for lineno, line in enumerate(f, 1):
                if re.match(r'\s*#\[cfg\(test\)\]', line):
                    break
                if "process::exit" in line and not line.strip().startswith("//"):
                    hits.append(f"{p}:{lineno}: {line.strip()}")
if hits:
    sys.exit("Library crates must not call process::exit:\n  " + "\n  ".join(hits))
print("OK: zero process::exit calls in library crates")
PY

# 5. Guard against UTF-8 byte-offset panics from slicing original strings with `.to_lowercase().find(...)`.
python3 - <<'PY'
import glob, re, sys

hits = []
for p in sorted(glob.glob("crates/*/src/**/*.rs", recursive=True)):
    with open(p, encoding="utf-8") as f:
        lines = f.readlines()
    for i, line in enumerate(lines, 1):
        if re.match(r'\s*#\[cfg\(test\)\]', line):
            break
        if "to_lowercase()" in line and (".find(" in line or ".rfind(" in line):
            window = "".join(lines[i : min(len(lines), i + 5)])
            if re.search(r'\[\s*\.\.\s*[a-z_]|\[[a-z_][a-z0-9_]*\s*\.\.', window):
                hits.append(f"{p}:{i}: {line.strip()}")
if hits:
    sys.exit("Potential UTF-8 byte-offset slice after .to_lowercase().find():\n  " + "\n  ".join(hits))
print("OK: zero to_lowercase().find() byte-offset slice hazards")
PY

# 6. Only cloud.rs in webclaw-fetch may use reqwest:: (all target-site fetches go through wreq).
python3 - <<'PY'
import glob, re, sys

hits = []
for p in sorted(glob.glob("crates/webclaw-fetch/src/**/*.rs", recursive=True)):
    if p == "crates/webclaw-fetch/src/cloud.rs":
        continue
    with open(p, encoding="utf-8") as f:
        for lineno, line in enumerate(f, 1):
            if re.match(r'\s*#\[cfg\(test\)\]', line):
                break
            stripped = line.strip()
            if stripped.startswith("//"):
                continue
            if re.search(r'\breqwest::', stripped):
                hits.append(f"{p}:{lineno}: {stripped}")
if hits:
    sys.exit("Only crates/webclaw-fetch/src/cloud.rs may use reqwest::\n  " + "\n  ".join(hits))
print("OK: reqwest:: in webclaw-fetch is isolated to cloud.rs")
PY

# 7. Prevent bypassing crate-wide panic/unwrap_used/expect_used denials outside literal-only macros.rs.
python3 - <<'PY'
import glob, re, sys

hits = []
allow_re = re.compile(r'#\[allow\([^)]*clippy::(unwrap_used|expect_used|panic)\b')
for p in sorted(glob.glob("crates/*/src/**/*.rs", recursive=True)):
    if p.endswith("/macros.rs"):
        continue
    with open(p, encoding="utf-8") as f:
        for lineno, line in enumerate(f, 1):
            if re.match(r'\s*#\[cfg\(test\)\]', line):
                break
            if allow_re.search(line):
                hits.append(f"{p}:{lineno}: {line.strip()}")
if hits:
    sys.exit("Do not bypass clippy::panic/unwrap_used/expect_used outside macros.rs:\n  " + "\n  ".join(hits))
print("OK: zero bypasses of panic/unwrap_used/expect_used denials in production code")
PY

# 8. Close Clippy's macro-body blind spot: no .unwrap()/.expect( inside macro_rules! outside macros.rs.
python3 - <<'PY'
import glob, re, sys

hits = []
for p in sorted(glob.glob("crates/*/src/**/*.rs", recursive=True)):
    if p.endswith("/macros.rs"):
        continue
    with open(p, encoding="utf-8") as f:
        text = f.read()
    m_test = re.search(r'^\s*#\[cfg\(test\)\]', text, re.M)
    prod = text[:m_test.start()] if m_test else text
    for m in re.finditer(r'macro_rules!\s+(\w+)\s*\{', prod):
        start = m.start()
        depth = 0
        pos = m.end() - 1
        while pos < len(prod):
            ch = prod[pos]
            if ch == '{':
                depth += 1
            elif ch == '}':
                depth -= 1
                if depth == 0:
                    break
            pos += 1
        body = prod[start:pos + 1]
        if ".unwrap()" in body or ".expect(" in body:
            lineno = prod[:start].count("\n") + 1
            hits.append(f"{p}:{lineno}: macro_rules! {m.group(1)} contains .unwrap()/.expect(")
if hits:
    sys.exit("Macro definitions outside macros.rs must not hide .unwrap()/.expect(:\n  " + "\n  ".join(hits))
print("OK: zero .unwrap()/.expect( hidden inside macro_rules! outside macros.rs")
PY

# 9. Prevent heap-allocating push_str(&format!(...)) in production code (use write!/writeln!).
python3 - <<'PY'
import glob, re, sys

hits = []
for p in sorted(glob.glob("crates/*/src/**/*.rs", recursive=True)):
    with open(p, encoding="utf-8") as f:
        for lineno, line in enumerate(f, 1):
            if re.match(r'\s*#\[cfg\(test\)\]', line):
                break
            stripped = line.strip()
            if stripped.startswith("//"):
                continue
            if "push_str(&format!" in stripped:
                hits.append(f"{p}:{lineno}: {stripped}")
if hits:
    sys.exit("Use write!/writeln! instead of push_str(&format!(...)):\n  " + "\n  ".join(hits))
print("OK: zero push_str(&format!(...)) allocations in production code")
PY

echo "All architecture invariants verified."
