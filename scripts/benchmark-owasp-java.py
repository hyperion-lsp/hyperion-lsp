#!/usr/bin/env python3
# Copyright 2026 Adrian Helvik
# SPDX-License-Identifier: AGPL-3.0-only
"""
Score Hyperion SAST (`hyperion-lsp scan`) against the official 2,740-case
OWASP BenchmarkJava v1.2 repository.

Usage:
  python3 scripts/benchmark-owasp-java.py \
      --benchmark-dir /path/to/BenchmarkJava \
      --hyperion-bin ./target/release/hyperion-lsp
"""

from __future__ import annotations

import argparse
import csv
import json
import os
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path

# Map Hyperion VulnType / CWE strings to OWASP BenchmarkJava expected CWE numbers.
# Note: Hyperion's WeakEncryptionMode / WeakCipher both map to CWE-327,
# WeakHashAlgorithm to CWE-328, InsecureRandom to CWE-330, etc.
VULN_TYPE_TO_OWASP_CWES = {
    "sql_injection": {89},
    "command_injection": {78},
    "path_traversal": {22},
    "xss": {79},
    "ldap_injection": {90},
    "xpath_injection": {643},
    "trust_boundary_violation": {501},
    "insecure_cookie": {614},
    "weak_cipher": {327},
    "weak_encryption_mode": {327},
    "weak_crypto": {327},
    "weak_hash_algorithm": {328},
    "weak_hash": {328},
    "insecure_random": {330},
    "weak_random": {330},
}


def cwe_int(cwe_str: str | None) -> int | None:
    if not cwe_str:
        return None
    s = str(cwe_str).upper().strip()
    if s.startswith("CWE-"):
        s = s[4:]
    try:
        return int(s)
    except ValueError:
        return None


def load_expected(csv_path: Path):
    cases = {}
    with csv_path.open("r", encoding="utf-8") as f:
        reader = csv.reader(f)
        for row in reader:
            if not row or row[0].startswith("#"):
                continue
            test_name = row[0].strip()
            category = row[1].strip()
            is_vuln = row[2].strip().lower() == "true"
            cwe = int(row[3].strip())
            cases[test_name] = (category, is_vuln, cwe)
    return cases


def main() -> int:
    parser = argparse.ArgumentParser(description="Score hyperion-lsp scan on OWASP BenchmarkJava")
    parser.add_argument("--benchmark-dir", required=True, type=Path, help="Path to BenchmarkJava checkout")
    parser.add_argument(
        "--hyperion-bin",
        default=Path("target/release/hyperion-lsp"),
        type=Path,
        help="Path to hyperion-lsp binary",
    )
    parser.add_argument(
        "--dump-errors",
        nargs=2,
        metavar=("CATEGORY", "LIMIT"),
        help="Dump up to LIMIT FP and FN test names for a category (e.g. sqli 10)",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        help="Optional path to write full JSON summary",
    )
    args = parser.parse_args()

    csv_path = args.benchmark_dir / "expectedresults-1.2.csv"
    source_root = args.benchmark_dir / "src/main/java/org/owasp/benchmark"
    if not csv_path.is_file():
        print(f"error: expectedresults-1.2.csv not found at {csv_path}", file=sys.stderr)
        return 2
    if not source_root.is_dir():
        print(f"error: benchmark source directory not found at {source_root}", file=sys.stderr)
        return 2
    if not args.hyperion_bin.is_file():
        print(f"error: hyperion-lsp binary not found at {args.hyperion_bin}", file=sys.stderr)
        return 2

    expected = load_expected(csv_path)

    cmd = [
        str(args.hyperion_bin),
        "scan",
        str(source_root),
        "--format",
        "json",
        "--severity",
        "info",
        "--no-auto-classpath",
        "--reachability",
        "false",
    ]
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    elapsed_s = time.perf_counter() - t0

    if proc.returncode not in (0, 1):
        print(f"error: hyperion-lsp scan failed (code {proc.returncode}):\n{proc.stderr}", file=sys.stderr)
        return 2

    findings = json.loads(proc.stdout)
    if isinstance(findings, dict) and "findings" in findings:
        findings = findings["findings"]

    # Map BenchmarkTestNNNNN -> set of detected CWE ints
    detected_by_test: dict[str, set[int]] = defaultdict(set)
    for finding in findings:
        loc = finding.get("sink_location") or finding.get("source_location") or {}
        file_path = loc.get("file") or finding.get("file") or ""
        stem = Path(file_path).stem
        if not stem.startswith("BenchmarkTest"):
            continue
        cwes = set()
        vt = str(finding.get("vuln_type") or "").lower()
        cwes.update(VULN_TYPE_TO_OWASP_CWES.get(vt, set()))
        c_int = cwe_int(finding.get("cwe"))
        if c_int is not None:
            cwes.add(c_int)
        # Also normalize CWE-326/CWE-327 (crypto) and CWE-328/CWE-327 (weak hash)
        if 326 in cwes:
            cwes.add(327)
        detected_by_test[stem].update(cwes)

    stats = defaultdict(lambda: {"tp": 0, "fn": 0, "fp": 0, "tn": 0, "cwe": 0})
    fp_list = defaultdict(list)
    fn_list = defaultdict(list)

    for test_name, (category, is_vuln, expected_cwe) in sorted(expected.items()):
        s = stats[category]
        s["cwe"] = expected_cwe
        hit = expected_cwe in detected_by_test.get(test_name, set())
        if is_vuln and hit:
            s["tp"] += 1
        elif is_vuln and not hit:
            s["fn"] += 1
            fn_list[category].append(test_name)
        elif not is_vuln and hit:
            s["fp"] += 1
            fp_list[category].append(test_name)
        else:
            s["tn"] += 1

    print(
        f"OWASP BenchmarkJava v1.2 ({len(expected)} cases) — scanned in {elapsed_s:.2f}s "
        f"({elapsed_s * 1000.0 / len(expected):.2f} ms/file)"
    )
    print()
    print(f"{'Category':<14} {'CWE':<8} {'TP':>5} {'FN':>5} {'FP':>5} {'TN':>5} {'TPR':>8} {'FPR':>8} {'Score(J)':>9}")
    print("-" * 76)

    total_tp = total_fn = total_fp = total_tn = 0
    macro_tprs = []
    macro_fprs = []
    macro_scores = []
    per_category_summary = {}

    for cat in sorted(stats.keys()):
        s = stats[cat]
        tp, fn, fp, tn = s["tp"], s["fn"], s["fp"], s["tn"]
        total_tp += tp
        total_fn += fn
        total_fp += fp
        total_tn += tn
        tpr = (tp / (tp + fn) * 100.0) if (tp + fn) else 0.0
        fpr = (fp / (fp + tn) * 100.0) if (fp + tn) else 0.0
        score = tpr - fpr
        macro_tprs.append(tpr)
        macro_fprs.append(fpr)
        macro_scores.append(score)
        per_category_summary[cat] = {
            "cwe": s["cwe"],
            "tp": tp,
            "fn": fn,
            "fp": fp,
            "tn": tn,
            "tpr": round(tpr, 2),
            "fpr": round(fpr, 2),
            "youden_j": round(score, 2),
        }
        print(
            f"{cat:<14} CWE-{s['cwe']:<4} {tp:>5} {fn:>5} {fp:>5} {tn:>5} "
            f"{tpr:>7.1f}% {fpr:>7.1f}% {score:>8.1f}%"
        )

    print("-" * 76)
    overall_tpr = total_tp / (total_tp + total_fn) * 100.0
    overall_fpr = total_fp / (total_fp + total_tn) * 100.0
    overall_j = overall_tpr - overall_fpr
    owasp_macro_tpr = sum(macro_tprs) / len(macro_tprs)
    owasp_macro_fpr = sum(macro_fprs) / len(macro_fprs)
    owasp_macro_j = sum(macro_scores) / len(macro_scores)

    print(
        f"{'Micro Total':<14} {'ALL':<8} {total_tp:>5} {total_fn:>5} {total_fp:>5} {total_tn:>5} "
        f"{overall_tpr:>7.1f}% {overall_fpr:>7.1f}% {overall_j:>8.1f}%"
    )
    print(
        f"{'OWASP Avg':<14} {'11 cat':<8} {'':>5} {'':>5} {'':>5} {'':>5} "
        f"{owasp_macro_tpr:>7.1f}% {owasp_macro_fpr:>7.1f}% {owasp_macro_j:>8.1f}%"
    )

    if args.dump_errors:
        cat, lim_str = args.dump_errors
        lim = int(lim_str)
        print(f"\nSample FNs for '{cat}' ({len(fn_list[cat])} total): {fn_list[cat][:lim]}")
        print(f"Sample FPs for '{cat}' ({len(fp_list[cat])} total): {fp_list[cat][:lim]}")

    if args.json_out:
        payload = {
            "cases": len(expected),
            "elapsed_seconds": round(elapsed_s, 3),
            "ms_per_file": round(elapsed_s * 1000.0 / len(expected), 3),
            "micro": {
                "tp": total_tp,
                "fn": total_fn,
                "fp": total_fp,
                "tn": total_tn,
                "tpr": round(overall_tpr, 2),
                "fpr": round(overall_fpr, 2),
                "youden_j": round(overall_j, 2),
            },
            "owasp_macro": {
                "tpr": round(owasp_macro_tpr, 2),
                "fpr": round(owasp_macro_fpr, 2),
                "youden_j": round(owasp_macro_j, 2),
            },
            "categories": per_category_summary,
        }
        args.json_out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
