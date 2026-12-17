#!/usr/bin/env bash
# -*- coding: UTF-8 -*-
# ============================================================================
# check-deps-direction.sh - Workspace & internal module dependency checker
#
# Usage: bash check-deps-direction.sh
#
# Checks:
# 1. Cargo workspace crate hierarchy & cross-domain forbidden edges:
#      Plugin/Core axis:
#        hare-plugin-api (L1)
#          <- hare-plugin-protocol (L2)   [forbidden: tokio, image, resvg, usvg, tiny-skia]
#          <- hare-platform-windows (L2)
#          <- hare-platform-linux (L2)
#          <- hare-plugin-host (L3)       [dev-dep on hare-plugin-sdk-rust allowed]
#          <- hare-plugin-sdk-rust (L3)   [forbidden: hare-plugin-host]
#          <- hare-core (L4) [prod forbidden: hare-platform-*, Win32 crates] / hare-cli (L4) [forbidden: hare-core, hare-plugin-host]
#          <- hare-gpui (L5) [forbidden: hare-plugin-host]
#      FileSearch subdomain (independent of hare-*):
#        filesearch-core (L1)             [forbidden: filesearch-winfs, hare-*]
#        filesearch-winfs (L1)            [forbidden: filesearch-core, hare-*]
#        filesearch-local (L2)            [depends: filesearch-core; forbidden: filesearch-winfs, hare-*]
#        filesearch-daemon (L2)           [depends: filesearch-core, filesearch-winfs; forbidden: filesearch-local, hare-*]
#      Excluded plugin packages (plugin-template, examples/plugins/*):
#        May depend on hare-plugin-api / hare-plugin-sdk-rust only (forbidden: hare-plugin-host, hare-core, hare-gpui)
#
# 2. Internal module layering inside crates/hare-core/src/ (P3):
#      L0: utils, logging, runtime
#      L1: sdk
#      L2: core
#      L3: plugin_framework, window
#      L4: builtin_plugin, state, updater, plugin_market
#      L5: cli_server
#      L6: kernel, lib
#    Strips comments/strings and separates production violations ([FAIL]) from
#    #[cfg(test)] cross-layer references ([WARN]).
#
# Exit codes: 0=no violations, 1=violations found
# ============================================================================
set -euo pipefail

export LANG="${LANG:-en_US.UTF-8}"
export LC_ALL="${LC_ALL:-en_US.UTF-8}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"

cd "$PROJECT_ROOT"

# Crate hierarchy (lower number = lower level; 99 = excluded/untracked)
get_crate_level() {
    case "$1" in
        hare-plugin-api)        echo 1 ;;
        filesearch-core)        echo 1 ;;
        filesearch-winfs)       echo 1 ;;
        hare-plugin-protocol)   echo 2 ;;
        hare-platform-windows)  echo 2 ;;
        hare-platform-linux)    echo 2 ;;
        filesearch-local)       echo 2 ;;
        filesearch-daemon)      echo 2 ;;
        hare-plugin-host)       echo 3 ;;
        hare-plugin-sdk-rust)   echo 3 ;;
        hare-core)              echo 4 ;;
        hare-cli)               echo 4 ;;
        hare-gpui)              echo 5 ;;
        *)                      echo 99 ;;
    esac
}

# Extract all dependency crate names from a Cargo.toml, including target-specific
# sections like `[target.'cfg(windows)'.dependencies]`.
# Output format: "<kind>|<dep_name>" where kind is "prod" or "dev".
extract_deps() {
    local toml_file="$1"
    awk '
        {
            sub(/\r$/, "")
        }
        /^[[:space:]]*\[/ {
            sec = $0
            sub(/^[[:space:]]*\[/, "", sec)
            sub(/\].*$/, "", sec)
            if (sec ~ /(^|\.)dev-dependencies$/) {
                kind = "dev"
            } else if (sec ~ /(^|\.)(dependencies|build-dependencies)$/) {
                kind = "prod"
            } else {
                kind = ""
            }
            next
        }
        kind == "" { next }
        /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
        {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            # Match `crate-name = ...` or `crate-name.workspace = ...`
            if (match(line, /^[A-Za-z0-9_-]+([[:space:]]*=|\.workspace[[:space:]]*=)/)) {
                key = substr(line, RSTART, RLENGTH)
                sub(/(\.workspace)?[[:space:]]*=$/, "", key)
                print kind "|" key
            }
        }
    ' "$toml_file" | sort -u
}

# Check explicit cross-domain / policy forbidden edges (beyond numeric levels).
# Prints a non-empty reason if forbidden, empty otherwise.
check_forbidden_edge() {
    local crate="$1" kind="$2" dep="$3" is_plugin_pkg="${4:-0}"
    case "$crate" in
        hare-plugin-protocol)
            case "$dep" in
                tokio|image|resvg|usvg|tiny-skia)
                    echo "plugin-protocol must stay lightweight (no tokio or image/SVG codecs; see third-party-plugin.md)"
                    return ;;
                hare-plugin-host|hare-plugin-sdk-rust|hare-core)
                    echo "plugin-protocol must only depend on hare-plugin-api"
                    return ;;
            esac ;;
        hare-plugin-sdk-rust)
            case "$dep" in
                hare-plugin-host)
                    echo "plugin-sdk-rust must not depend on plugin-host (see third-party-plugin.md)"
                    return ;;
            esac ;;
        hare-plugin-host)
            if [ "$kind" = "prod" ] && [ "$dep" = "hare-plugin-sdk-rust" ]; then
                echo "plugin-host may only use plugin-sdk-rust in dev-dependencies (test fixtures)"
                return
            fi ;;
        hare-core)
            if [ "$kind" = "prod" ]; then
                case "$dep" in
                    hare-platform-windows|hare-platform-linux|windows|windows-sys|windows-core|winreg|uiautomation|windows-service)
                        echo "hare-core prod dependencies must not depend on platform-* or direct Win32 crates (inject OS capabilities via PlatformServices; dev-dependencies allowed)"
                        return ;;
                esac
            fi ;;
        hare-gpui)
            case "$dep" in
                hare-plugin-host)
                    echo "hare-gpui must not depend on hare-plugin-host (see AGENTS.md)"
                    return ;;
            esac ;;
        hare-cli)
            case "$dep" in
                hare-core|hare-plugin-host|hare-platform-windows|hare-platform-linux)
                    echo "hare-cli is a lightweight standalone CLI (talks to hare-core over HTTP)"
                    return ;;
            esac ;;
        filesearch-core)
            case "$dep" in
                filesearch-winfs|filesearch-local|filesearch-daemon|hare-*)
                    echo "filesearch-core must remain OS-agnostic and independent of winfs/daemon/hare-*"
                    return ;;
            esac ;;
        filesearch-winfs)
            case "$dep" in
                filesearch-core|filesearch-local|filesearch-daemon|hare-*)
                    echo "filesearch-winfs is a thin Win32 handle/byte layer (must not depend on filesearch-core or hare-*)"
                    return ;;
            esac ;;
        filesearch-local)
            case "$dep" in
                filesearch-winfs|filesearch-daemon|hare-*)
                    echo "filesearch-local must remain OS-agnostic (depends only on filesearch-core)"
                    return ;;
            esac ;;
        filesearch-daemon)
            case "$dep" in
                filesearch-local|hare-*)
                    echo "filesearch-daemon must stay independent of filesearch-local and hare-*"
                    return ;;
            esac ;;
    esac

    # Standalone plugin packages (plugin-template, examples/plugins/*)
    if [ "$is_plugin_pkg" = "1" ]; then
        case "$dep" in
            hare-plugin-host|hare-core|hare-gpui|hare-platform-*)
                echo "third-party plugin template/examples must only depend on public SDK crates (hare-plugin-api / hare-plugin-sdk-rust)"
                return ;;
        esac
    fi
}

VIOLATIONS=0
CHECKED=0

echo "=== Workspace Dependency Direction Check ==="
echo ""

# Find all Cargo.toml files (pruning target / .git / node_modules for speed)
TOML_FILES=$(find . \( -name target -o -name .git -o -name node_modules -o -name .codegraph \) -prune -o -name "Cargo.toml" -not -path "./Cargo.toml" -print 2>/dev/null | sort || true)

for toml_file in $TOML_FILES; do
    crate_name=$(awk '
        { sub(/\r$/, "") }
        /^\[package\]/ { in_pkg=1; next }
        /^\[/ { in_pkg=0; next }
        in_pkg && /^name[[:space:]]*=/ {
            sub(/^name[[:space:]]*=[[:space:]]*"/, "")
            sub(/".*$/, "")
            print
            exit
        }
    ' "$toml_file")
    [ -z "$crate_name" ] && continue

    crate_level=$(get_crate_level "$crate_name")
    is_plugin_pkg=0
    case "$toml_file" in
        ./plugin-template/*|./examples/plugins/*) is_plugin_pkg=1 ;;
    esac
    if [ "$crate_level" -ge 99 ] && [ "$is_plugin_pkg" = "0" ]; then
        continue
    fi

    CHECKED=$((CHECKED + 1))
    deps=$(extract_deps "$toml_file")
    [ -z "$deps" ] && continue

    while IFS='|' read -r dep_kind dep; do
        [ -z "$dep" ] && continue

        # 1. Explicit cross-domain / policy forbidden edge check
        reason=$(check_forbidden_edge "$crate_name" "$dep_kind" "$dep" "$is_plugin_pkg")
        if [ -n "$reason" ]; then
            VIOLATIONS=$((VIOLATIONS + 1))
            echo "[FAIL] $crate_name --($dep_kind)--> $dep"
            echo "       File: $toml_file"
            echo "       Reason: $reason"
            echo ""
            continue
        fi

        # 2. Numeric hierarchy check for workspace crates
        [ "$crate_level" -ge 99 ] && continue
        dep_level=$(get_crate_level "$dep")
        [ "$dep_level" -ge 99 ] && continue

        if [ "$dep_level" -gt "$crate_level" ]; then
            VIOLATIONS=$((VIOLATIONS + 1))
            echo "[FAIL] $crate_name (L$crate_level) --($dep_kind)--> $dep (L$dep_level)"
            echo "       File: $toml_file"
            echo "       Reason: lower-level crate must not depend on higher-level crate"
            echo ""
        fi
    done <<< "$deps"
done

echo "---"
echo "Checked $CHECKED crate manifests (workspace + plugin packages)"

if [ "$VIOLATIONS" -gt 0 ]; then
    echo "[FAIL] Found $VIOLATIONS workspace dependency direction violation(s)"
else
    echo "[OK] All workspace dependency directions are compliant"
fi

# --- Internal Module Layer Check (crates/hare-core/src/) --------------------
# Single-pass awk over all .rs files: strips // and /* */ comments and double-
# quoted strings, tracks #[cfg(test)] block scopes, and checks `crate::X`
# references against the internal layer table (P3).
INTERNAL_VIOLATIONS=0
INTERNAL_TEST_WARNS=0
INTERNAL_CHECKED=0

echo ""
echo "=== Internal Module Layer Check (crates/hare-core/src/) ==="
echo ""

SRC_DIR="crates/hare-core/src"
if [ -d "$SRC_DIR" ]; then
    RS_FILES=()
    while IFS= read -r f; do
        [ -n "$f" ] && RS_FILES+=("$f")
    done < <(find "$SRC_DIR" -name '*.rs' -type f 2>/dev/null | sort)

    if [ "${#RS_FILES[@]}" -gt 0 ]; then
        AWK_OUT=$(awk -v src_prefix="$SRC_DIR/" '
            BEGIN {
                lvl["utils"] = 0; lvl["logging"] = 0; lvl["runtime"] = 0
                lvl["sdk"] = 1
                lvl["core"] = 2
                lvl["plugin_framework"] = 3; lvl["window"] = 3
                lvl["builtin_plugin"] = 4; lvl["state"] = 4; lvl["updater"] = 4; lvl["plugin_market"] = 4
                lvl["cli_server"] = 5
                lvl["kernel"] = 6; lvl["lib"] = 6
            }

            FNR == 1 {
                file = FILENAME
                rel = file
                sub("^" src_prefix, "", rel)
                if (index(rel, "/") > 0) {
                    caller_mod = substr(rel, 1, index(rel, "/") - 1)
                } else {
                    caller_mod = rel
                    sub(/\.rs$/, "", caller_mod)
                }
                if (caller_mod in lvl) {
                    caller_lvl = lvl[caller_mod]
                    checked++
                } else {
                    caller_lvl = -1
                }
                in_block_comment = 0
                brace_depth = 0
                pending_cfg_test = 0
                test_item_depth = -1
                delete seen_prod
                delete seen_test
            }

            caller_lvl < 0 { next }

            {
                raw = $0
                sub(/\r$/, "", raw)

                # Strip block comments, line comments, and string literals (best-effort)
                clean = ""
                n = length(raw)
                i = 1
                in_str = 0
                while (i <= n) {
                    c = substr(raw, i, 1)
                    c2 = (i < n) ? substr(raw, i, 2) : ""
                    if (in_block_comment > 0) {
                        if (c2 == "/*") { in_block_comment++; i += 2; continue }
                        if (c2 == "*/") { in_block_comment--; i += 2; continue }
                        i++
                        continue
                    }
                    if (in_str) {
                        if (c == "\\") { i += 2; continue }
                        if (c == "\"") { in_str = 0 }
                        i++
                        continue
                    }
                    if (c2 == "//") { break }
                    if (c2 == "/*") { in_block_comment = 1; i += 2; continue }
                    if (c == "\"") { in_str = 1; i++; continue }
                    clean = clean c
                    i++
                }

                # Track #[cfg(test)] scope
                if (clean ~ /#\[cfg\(test\)\]/) {
                    pending_cfg_test = 1
                }
                is_test_line = (test_item_depth >= 0 || pending_cfg_test)

                # Extract crate::<ident> tokens on this line
                rest = clean
                while (match(rest, /crate::[a-z_]+/)) {
                    dep = substr(rest, RSTART + 7, RLENGTH - 7)
                    rest = substr(rest, RSTART + RLENGTH)
                    if (dep == caller_mod) continue
                    if (!(dep in lvl)) continue
                    dep_lvl = lvl[dep]
                    if (dep_lvl > caller_lvl) {
                        key = file "|" dep
                        if (is_test_line) {
                            if (!(key in seen_test)) {
                                seen_test[key] = FNR
                                print "WARN|" caller_mod "|" caller_lvl "|" dep "|" dep_lvl "|" file "|" FNR
                            }
                        } else {
                            if (!(key in seen_prod)) {
                                seen_prod[key] = FNR
                                print "FAIL|" caller_mod "|" caller_lvl "|" dep "|" dep_lvl "|" file "|" FNR
                            }
                        }
                    }
                }

                # Update brace depth to detect end of #[cfg(test)] item
                opens = gsub(/\{/, "{", clean)
                closes = gsub(/\}/, "}", clean)
                if (pending_cfg_test) {
                    if (opens > 0) {
                        test_item_depth = brace_depth
                        pending_cfg_test = 0
                    } else if (clean ~ /;/) {
                        # Single-statement #[cfg(test)] item (e.g. `use ...;` or `mod tests;`)
                        pending_cfg_test = 0
                    }
                }
                brace_depth += opens - closes
                if (test_item_depth >= 0 && brace_depth <= test_item_depth) {
                    test_item_depth = -1
                }
            }

            END {
                print "CHECKED|" checked
            }
        ' "${RS_FILES[@]}")

        while IFS='|' read -r kind cmod clvl dmod dlvl fpath lineno; do
            case "$kind" in
                FAIL)
                    INTERNAL_VIOLATIONS=$((INTERNAL_VIOLATIONS + 1))
                    echo "[FAIL] $cmod (L$clvl) -> $dmod (L$dlvl) — reverse dependency (prod)"
                    echo "       File: ${fpath}:${lineno}"
                    ;;
                WARN)
                    INTERNAL_TEST_WARNS=$((INTERNAL_TEST_WARNS + 1))
                    echo "[WARN] $cmod (L$clvl) -> $dmod (L$dlvl) — cross-layer reference in #[cfg(test)]"
                    echo "       File: ${fpath}:${lineno}"
                    ;;
                CHECKED)
                    INTERNAL_CHECKED="${cmod:-0}"
                    ;;
            esac
        done <<< "$AWK_OUT"
    fi
fi

echo "---"
echo "Checked $INTERNAL_CHECKED internal source files"

if [ "$INTERNAL_VIOLATIONS" -gt 0 ]; then
    echo "[FAIL] Found $INTERNAL_VIOLATIONS internal module layer violation(s) in prod code ($INTERNAL_TEST_WARNS test-only warning(s))"
elif [ "$INTERNAL_TEST_WARNS" -gt 0 ]; then
    echo "[OK] All prod internal module layers are compliant ($INTERNAL_TEST_WARNS test-only cross-layer warning(s))"
else
    echo "[OK] All internal module layers are compliant"
fi

# --- Combined exit code -----------------------------------------------------
TOTAL_VIOLATIONS=$((VIOLATIONS + INTERNAL_VIOLATIONS))
echo ""
if [ "$TOTAL_VIOLATIONS" -gt 0 ]; then
    echo "[FAIL] Total: $VIOLATIONS workspace + $INTERNAL_VIOLATIONS internal (prod) = $TOTAL_VIOLATIONS violation(s)"
    exit 1
else
    echo "[OK] All dependency directions (workspace + internal prod) are compliant"
    exit 0
fi
