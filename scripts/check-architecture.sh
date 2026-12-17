#!/usr/bin/env bash
# Deterministic architectural invariant checks for the Webclaw workspace.
# Encodes core domain boundaries as executable checks rather than prose alone.
set -euo pipefail

cd "$(dirname "$0")/.."

python3 - <<'PY'
import glob, os, re, sys, tomllib

def collect_runtime_dep_packages(cargo_toml_path: str) -> set[str]:
    """Return all package names declared in [dependencies] and [target.*.dependencies]."""
    with open(cargo_toml_path, "rb") as f:
        data = tomllib.load(f)
    pkgs: set[str] = set()

    def harvest(table: dict) -> None:
        for key, spec in (table or {}).items():
            if isinstance(spec, dict) and "package" in spec:
                pkgs.add(str(spec["package"]))
            else:
                pkgs.add(str(key))

    harvest(data.get("dependencies"))
    for target_cfg in (data.get("target") or {}).values():
        if isinstance(target_cfg, dict):
            harvest(target_cfg.get("dependencies"))
    return pkgs


def strip_cfg_test_items(text: str) -> str:
    """Blank out #[cfg(test)] items while preserving line numbers and following prod code."""
    out = list(text)
    n = len(text)
    for m in re.finditer(r'#\[cfg\(test\)\]', text):
        i = m.end()
        # Skip whitespace and stacked attributes before the gated item.
        while i < n:
            while i < n and text[i].isspace():
                i += 1
            if i < n and text[i] == '#' and i + 1 < n and text[i + 1] == '[':
                depth = 0
                while i < n:
                    if text[i] == '[':
                        depth += 1
                    elif text[i] == ']':
                        depth -= 1
                        if depth == 0:
                            i += 1
                            break
                    i += 1
            else:
                break
        # Advance to the end of the single gated item: either `;` or matching `{...}`.
        brace_depth = 0
        while i < n:
            ch = text[i]
            if ch == '{':
                brace_depth += 1
            elif ch == '}':
                brace_depth -= 1
                if brace_depth <= 0:
                    i += 1
                    break
            elif ch == ';' and brace_depth == 0:
                i += 1
                break
            i += 1
        for k in range(m.start(), min(i, n)):
            if out[k] != '\n':
                out[k] = ' '
    return "".join(out)


def strip_rust_comments(text: str) -> str:
    """Replace // and /* */ comments with spaces while preserving line numbers."""
    def repl(m: re.Match) -> str:
        s = m.group(0)
        return "".join('\n' if ch == '\n' else ' ' for ch in s)
    return re.sub(r'//[^\n]*|/\*.*?\*/', repl, text, flags=re.S)


# 1. webclaw-core must stay network-free (no HTTP/runtime crates in runtime dependencies).
core_deps = collect_runtime_dep_packages("crates/webclaw-core/Cargo.toml")
forbidden_core = {"reqwest", "wreq", "hyper", "tokio", "axum", "chromey"}
bad_core = sorted(core_deps & forbidden_core)
if bad_core:
    sys.exit(f"webclaw-core runtime dependencies contain forbidden network/runtime crate(s): {bad_core}")
print("OK: webclaw-core has zero network dependencies")

# 2. webclaw-cli must route target-site HTTP through webclaw-fetch (no direct reqwest/regex).
cli_deps = collect_runtime_dep_packages("crates/webclaw-cli/Cargo.toml")
bad_cli = sorted(cli_deps & {"reqwest", "regex"})
if bad_cli:
    sys.exit(f"webclaw-cli runtime dependencies must not pull in {bad_cli}; route through webclaw-fetch")
print("OK: webclaw-cli has zero direct reqwest/regex dependencies")

# 3. Every vertical module under webclaw-fetch/src/extractors/ must be registered in define_verticals!.
shared_helpers = {"mod", "common", "og", "jsonld_product", "github_common"}
vertical_files = sorted(
    os.path.splitext(os.path.basename(p))[0]
    for p in glob.glob("crates/webclaw-fetch/src/extractors/*.rs")
)
vertical_files = [v for v in vertical_files if v not in shared_helpers]

with open("crates/webclaw-fetch/src/extractors/mod.rs", encoding="utf-8") as f:
    mod_rs = strip_rust_comments(f.read())

m = re.search(r'define_verticals!\s*\{\s*catalog:\s*\[(.*?)\]', mod_rs, re.S)
if not m:
    sys.exit("define_verticals! catalog block not found in extractors/mod.rs")

registered = sorted(re.findall(r'\b([a-z0-9_]+)\b', m.group(1)))
missing = sorted(set(vertical_files) - set(registered))
extra = sorted(set(registered) - set(vertical_files))
if missing or extra:
    sys.exit(f"extractors/mod.rs registry mismatch: missing={missing}, extra={extra}")
print(f"OK: all {len(vertical_files)} vertical extractors registered in define_verticals!")

# Preload production-only source text for Checks 4-9.
all_rs_files = sorted(glob.glob("crates/*/src/**/*.rs", recursive=True))
prod_cache: dict[str, str] = {}
for p in all_rs_files:
    with open(p, encoding="utf-8") as f:
        prod_cache[p] = strip_rust_comments(strip_cfg_test_items(f.read()))

# 4. No library crate may call std::process::exit in production code.
lib_crates = ("crates/webclaw-core/", "crates/webclaw-fetch/", "crates/webclaw-llm/", "crates/webclaw-pdf/")
hits = []
for p in all_rs_files:
    if not p.startswith(lib_crates):
        continue
    for lineno, line in enumerate(prod_cache[p].splitlines(), 1):
        if "process::exit" in line:
            hits.append(f"{p}:{lineno}: {line.strip()}")
if hits:
    sys.exit("Library crates must not call process::exit:\n  " + "\n  ".join(hits))
print("OK: zero process::exit calls in library crates")

# 5. Guard against UTF-8 byte-offset panics from slicing original strings with `.to_lowercase().find(...)`.
hits = []
for p in all_rs_files:
    lines = prod_cache[p].splitlines()
    for i, line in enumerate(lines, 1):
        if "to_lowercase()" in line and (".find(" in line or ".rfind(" in line):
            window = "\n".join(lines[i : min(len(lines), i + 5)])
            if re.search(r'\[\s*\.\.\s*[a-z_]|\[[a-z_][a-z0-9_]*\s*\.\.', window):
                hits.append(f"{p}:{i}: {line.strip()}")
if hits:
    sys.exit("Potential UTF-8 byte-offset slice after .to_lowercase().find():\n  " + "\n  ".join(hits))
print("OK: zero to_lowercase().find() byte-offset slice hazards")

# 6. Only cloud.rs in webclaw-fetch may use reqwest:: (all target-site fetches go through wreq).
hits = []
for p in all_rs_files:
    if not p.startswith("crates/webclaw-fetch/") or p == "crates/webclaw-fetch/src/cloud.rs":
        continue
    for lineno, line in enumerate(prod_cache[p].splitlines(), 1):
        if re.search(r'\breqwest::', line):
            hits.append(f"{p}:{lineno}: {line.strip()}")
if hits:
    sys.exit("Only crates/webclaw-fetch/src/cloud.rs may use reqwest::\n  " + "\n  ".join(hits))
print("OK: reqwest:: in webclaw-fetch is isolated to cloud.rs")

# 7. Prevent bypassing crate-wide panic/unwrap_used/expect_used denials outside literal-only macros.rs.
# Matches outer #[allow(...)], inner #![allow(...)], multiline attributes, and cfg_attr(..., allow(...)).
allow_re = re.compile(
    r'#!?\s*\[[^\]]*\ballow\s*\([^)]*clippy::(unwrap_used|expect_used|panic)\b',
    re.S,
)
hits = []
for p in all_rs_files:
    if p.endswith("/macros.rs"):
        continue
    prod = prod_cache[p]
    for m in allow_re.finditer(prod):
        lineno = prod[: m.start()].count("\n") + 1
        snippet = " ".join(m.group(0).split())
        hits.append(f"{p}:{lineno}: {snippet}")
if hits:
    sys.exit("Do not bypass clippy::panic/unwrap_used/expect_used outside macros.rs:\n  " + "\n  ".join(hits))
print("OK: zero bypasses of panic/unwrap_used/expect_used denials in production code")

# 8. Close Clippy's macro-body blind spot: no .unwrap()/.expect( inside macro_rules! outside macros.rs.
hits = []
for p in all_rs_files:
    if p.endswith("/macros.rs"):
        continue
    prod = prod_cache[p]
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
        body = prod[start : pos + 1]
        if ".unwrap()" in body or ".expect(" in body:
            lineno = prod[:start].count("\n") + 1
            hits.append(f"{p}:{lineno}: macro_rules! {m.group(1)} contains .unwrap()/.expect(")
if hits:
    sys.exit("Macro definitions outside macros.rs must not hide .unwrap()/.expect(:\n  " + "\n  ".join(hits))
print("OK: zero .unwrap()/.expect( hidden inside macro_rules! outside macros.rs")

# 9. Prevent heap-allocating push_str(&format!(...)) in production code, including across line breaks.
push_format_re = re.compile(r'\bpush_str\s*\(\s*&\s*format!\s*\(', re.S)
hits = []
for p in all_rs_files:
    prod = prod_cache[p]
    for m in push_format_re.finditer(prod):
        lineno = prod[: m.start()].count("\n") + 1
        snippet = " ".join(m.group(0).split())
        hits.append(f"{p}:{lineno}: {snippet}")
if hits:
    sys.exit("Use write!/writeln! instead of push_str(&format!(...)):\n  " + "\n  ".join(hits))
print("OK: zero push_str(&format!(...)) allocations in production code")

print("All architecture invariants verified.")
PY
