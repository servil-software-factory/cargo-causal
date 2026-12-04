#!/usr/bin/env python3
"""Shipped-code safety counts for cargo-causal (SSF QA #4).

    python3 tools/counts.py              # enforce zero-tolerance safety counts
    python3 tools/counts.py --self-test  # prove every check rejects a planted violation
"""

import argparse
import glob
import os
import re
import sys
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

UNSAFE_RE = re.compile(r"\bunsafe\b")
DEBUG_ASSERT_RE = re.compile(r"\bdebug_assert(?:_eq|_ne)?\s*!")
TRUNC_ALLOW_RE = re.compile(r"#!?\s*\[[^\]]*\b(?:allow|expect|warn)\s*[\(\[\{][^)\]}]*\bclippy\s*::\s*cast_possible_truncation\b", re.S)
DROP_IMPL_RE = re.compile(r"\bimpl\b[^{]*\bDrop\b\s+for\b")
CFG_RE = re.compile(r"\bcfg(?:_attr)?!?\s*\(")
RAW_STR_RE = re.compile(r"(?:[bc]?r)(#*)\"")
CHAR_RE = re.compile(r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])'")
CFG_TEST_ATTR_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\((?:[^()]*,)?\s*test\s*(?:,[^()]*)?\))\s*\)\s*\]", re.S)

ZERO_TOLERANCE = ("unsafe_blocks", "debug_asserts", "truncation_allows", "vet_exemptions")


def strip_comments_and_strings(text):
    """Replace comments, normal/raw strings, and char literals with spaces
    (preserving newlines) so brace depth and regex scans never match literals."""
    out = []
    i = 0
    n = len(text)
    block_depth = 0
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if block_depth > 0:
            if ch == "/" and nxt == "*":
                block_depth += 1
                out.append("  ")
                i += 2
            elif ch == "*" and nxt == "/":
                block_depth -= 1
                out.append("  ")
                i += 2
            else:
                out.append("\n" if ch == "\n" else " ")
                i += 1
            continue
        if ch == "/" and nxt == "/":
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and nxt == "*":
            block_depth = 1
            out.append("  ")
            i += 2
            continue
        m_raw = RAW_STR_RE.match(text, i)
        if m_raw and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            hashes = m_raw.group(1)
            end_seq = '"' + hashes
            start_end = m_raw.end()
            out.append(" " * (start_end - i))
            i = start_end
            while i < n:
                if text.startswith(end_seq, i):
                    out.append(" " * len(end_seq))
                    i += len(end_seq)
                    break
                out.append("\n" if text[i] == "\n" else " ")
                i += 1
            continue
        if ch == '"' or (ch in ("b", "c") and nxt == '"' and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))):
            if ch in ("b", "c"):
                out.append(" ")
                i += 1
            out.append('"')
            i += 1
            while i < n:
                if text[i] == "\\" and i + 1 < n:
                    out.append("\n" if text[i] == "\n" else " ")
                    out.append("\n" if text[i + 1] == "\n" else " ")
                    i += 2
                elif text[i] == '"':
                    out.append('"')
                    i += 1
                    break
                else:
                    out.append("\n" if text[i] == "\n" else " ")
                    i += 1
            continue
        if ch == "'":
            m_ch = CHAR_RE.match(text, i)
            if m_ch:
                out.append(" " * (m_ch.end() - i))
                i = m_ch.end()
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def _skip_rust_item(cleaned, pos):
    """Advance past any stacked outer attributes and the attached Rust item
    ending at either a balanced `{ ... }` block or a top-level `;` (ignoring
    semicolons inside `[u8; N]` or `(...)`)."""
    n = len(cleaned)
    i = pos
    while i < n:
        while i < n and cleaned[i].isspace():
            i += 1
        if i < n and cleaned[i] == "#":
            j = i + 1
            while j < n and cleaned[j].isspace():
                j += 1
            if j < n and cleaned[j] == "[":
                depth = 0
                i = j
                while i < n:
                    if cleaned[i] == "[":
                        depth += 1
                    elif cleaned[i] == "]":
                        depth -= 1
                        if depth == 0:
                            i += 1
                            break
                    i += 1
                continue
        break
    brace = 0
    paren = 0
    bracket = 0
    saw_top_brace = False
    while i < n:
        ch = cleaned[i]
        if ch == "{":
            if paren == 0 and bracket == 0:
                saw_top_brace = True
            brace += 1
        elif ch == "}":
            if brace == 0 and paren == 0 and bracket == 0 and not saw_top_brace:
                # Reached enclosing struct/enum closing `}` after a comma-less field.
                return i
            if brace > 0:
                brace -= 1
                if saw_top_brace and brace == 0 and paren == 0 and bracket == 0:
                    return i + 1
        elif ch == "(":
            paren += 1
        elif ch == ")" and paren > 0:
            paren -= 1
        elif ch == "[":
            bracket += 1
        elif ch == "]" and bracket > 0:
            bracket -= 1
        elif ch in ";," and not saw_top_brace and brace == 0 and paren == 0 and bracket == 0:
            return i + 1
        i += 1
    return n


def non_test_code(text):
    """Mask out `#[cfg(test)]` / `#[cfg(all(test, ...))]` items by exact
    character span (preserving newlines and any shipped item on the same line)."""
    cleaned = strip_comments_and_strings(text)
    chars = list(cleaned)
    pos = 0
    n = len(cleaned)
    while pos < n:
        m = CFG_TEST_ATTR_RE.search(cleaned, pos)
        if not m:
            break
        end = _skip_rust_item(cleaned, m.end())
        for k in range(m.start(), end):
            if chars[k] != "\n":
                chars[k] = " "
        pos = end
    return "".join(chars)


def count_vet_exemptions(vet_cfg):
    data = tomllib.loads(vet_cfg)
    if "exemptions" not in data:
        return 0
    exemptions = data["exemptions"]
    if not isinstance(exemptions, dict):
        raise ValueError("supply-chain/config.toml: `exemptions` must be a TOML table")
    total = 0
    for crate, entries in exemptions.items():
        if not isinstance(entries, list) or not entries or not all(isinstance(e, dict) for e in entries):
            raise ValueError(f"supply-chain/config.toml: exemptions.{crate} must be a non-empty array of tables")
        total += len(entries)
    return total


def measure_map(files, vet_cfg):
    counts = {
        "unsafe_blocks": 0,
        "debug_asserts": 0,
        "truncation_allows": 0,
        "vet_exemptions": count_vet_exemptions(vet_cfg),
        "drop_impls": 0,
        "shipped_code_lines": 0,
        "cfg_conditions": 0,
    }
    for _rel, text in sorted(files.items()):
        body = non_test_code(text)
        counts["unsafe_blocks"] += len(UNSAFE_RE.findall(body))
        counts["debug_asserts"] += len(DEBUG_ASSERT_RE.findall(body))
        counts["truncation_allows"] += len(TRUNC_ALLOW_RE.findall(body))
        counts["drop_impls"] += len(DROP_IMPL_RE.findall(body))
        counts["cfg_conditions"] += len(CFG_RE.findall(body))
        counts["shipped_code_lines"] += sum(1 for ln in body.splitlines() if ln.strip())
    return counts


def shipped_files():
    out = {}
    paths = sorted(glob.glob(os.path.join(ROOT, "src", "**", "*.rs"), recursive=True))
    build_rs = os.path.join(ROOT, "build.rs")
    if os.path.isfile(build_rs):
        paths.append(build_rs)
    if not paths:
        sys.exit("counts: FAIL: no shipped Rust files discovered")
    for path in paths:
        rel = os.path.relpath(path, ROOT)
        with open(path, encoding="utf-8") as fh:
            out[rel] = fh.read()
    vet_path = os.path.join(ROOT, "supply-chain", "config.toml")
    if not os.path.isfile(vet_path):
        sys.exit("counts: FAIL: missing supply-chain/config.toml")
    with open(vet_path, encoding="utf-8") as fh:
        vet_cfg = fh.read()
    return out, vet_cfg


def violations(counts):
    return [f"{k}={counts[k]} (must be 0)" for k in ZERO_TOLERANCE if counts[k] != 0]


def _check(cond, msg):
    if not cond:
        sys.exit(f"counts self-test FAIL: {msg}")


def self_test():
    clean = (
        "fn ok(x: u32) -> u32 {\n"
        '    let _r = r#"unsafe { debug_assert!(false); #[allow(clippy::cast_possible_truncation)] }"#;\n'
        "    let _c = '\"';\n"
        "    x\n"
        "}\n"
        "#[cfg(test)]\n"
        "mod t { fn x() { unsafe {} debug_assert!(true); } }\n"
        "#[cfg(all(test, unix))] fn test_only(_: [u8; { 4 }]) { unsafe {} debug_assert!(true); }\n"
    )
    c0 = measure_map({"src/clean.rs": clean}, "")
    _check(not violations(c0), f"clean fixture triggered violations: {c0}")

    # Same-file resume & non-test cfg controls:
    # - shipped code immediately after raw string, char literal, #[cfg(test)]
    #   struct fields (comma & comma-less), and single-line/semicolon items MUST be scanned
    # - `#[cfg(all(test = "v"))]` is a key-value cfg, NOT bare `test`, so MUST be scanned!
    resume = (
        'fn a() { let _r = r#"unsafe{}"#; let _c = \'"\'; debug_assert!(true); }\n'
        "#[cfg(test)] mod t { fn ignored() { unsafe {} } } fn shipped_same_line() { unsafe {} }\n"
        "#[cfg(all(test, unix))] mod t2; fn shipped_after_semi() { debug_assert_eq!(1, 1); }\n"
        "struct S { #[cfg(test)] t: u8, } fn shipped_after_field() { debug_assert!(true); }\n"
        "struct S2 { #[cfg(test)] t: u8 } fn shipped_after_last_field() { unsafe {} }\n"
        '#[cfg(all(test = "v"))] fn not_bare_test() { unsafe {} }\n'
    )
    cr = measure_map({"src/resume.rs": resume}, "")
    _check(cr["unsafe_blocks"] == 3, f"expected 3 unsafe blocks (same-line + last-field + kv cfg), got {cr}")
    _check(cr["debug_asserts"] == 3, f"expected 3 debug_asserts after raw string, semi, and field, got {cr}")

    planted = [
        ("unsafe_blocks", {"src/a.rs": "fn f() { unsafe {} }\n"}, ""),
        ("debug_asserts", {"src/a.rs": "fn f() { debug_assert!(true); }\n"}, ""),
        ("truncation_allows", {"src/a.rs": "# [allow(clippy :: cast_possible_truncation)]\nfn f(x: u64) -> u32 { x as u32 }\n"}, ""),
        ("truncation_allows", {"src/a.rs": "#[allow{clippy::cast_possible_truncation}]\nfn f(x: u64) -> u32 { x as u32 }\n"}, ""),
        ("vet_exemptions", {"src/a.rs": "fn f() {}\n"}, '[[exemptions . foo]]\nversion = "1.0.0"\n'),
    ]
    for metric, files, vet in planted:
        cm = measure_map(files, vet)
        _check(cm[metric] == 1, f"planted {metric} got {cm[metric]}")
        _check(violations(cm), f"violations missed planted {metric}")
    for bad_vet in ('[exemptions]\nfoo = []\n', '[exemptions]\nfoo = "1.0"\n', '[exemptions]\nfoo = [1]\n'):
        rejected = False
        try:
            count_vet_exemptions(bad_vet)
        except ValueError:
            rejected = True
        _check(rejected, f"malformed exemptions TOML was not rejected: {bad_vet!r}")
    print(f"counts self-test: PASS ({len(planted)} planted-fault cases + same-line/array-type/kv-cfg & malformed TOML verified)")


def main(argv):
    ap = argparse.ArgumentParser(description="Shipped-code safety counts for cargo-causal", allow_abbrev=False)
    ap.add_argument("--self-test", action="store_true", help="Prove every check rejects a planted violation")
    args = ap.parse_args(argv)
    if args.self_test:
        self_test()
        return
    files, vet_cfg = shipped_files()
    counts = measure_map(files, vet_cfg)
    bad = violations(counts)
    summary = ", ".join(f"{k}={v}" for k, v in counts.items())
    if bad:
        sys.exit("counts: FAIL: " + "; ".join(bad) + f" ({summary})")
    print(f"counts: OK ({summary})")


if __name__ == "__main__":
    main(sys.argv[1:])
