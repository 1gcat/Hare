#!/usr/bin/env bash
# -*- coding: UTF-8 -*-
# ============================================================================
# collect-context.sh - Code review context collection script
#
# Usage: bash collect-context.sh <mode> [range_or_n]
#   mode:
#     working-tree  - Review working tree changes (git diff HEAD)
#     staged        - Review staged changes (git diff --cached)
#     branch        - Review all changes in current branch vs default branch
#     range         - Review specified git range (requires range_or_n)
#     commits       - Review last N commits (requires range_or_n=N)
#
# Output: Structured context report for main agent and sub agents
# Exit codes: 0=success, 1=arg error, 2=git command failed
# ============================================================================
set -euo pipefail

MODE="${1:-working-tree}"
ARG="${2:-}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"

export LANG="${LANG:-en_US.UTF-8}"
export LC_ALL="${LC_ALL:-en_US.UTF-8}"

# Fail fast if git is missing (common on Windows when `bash` resolves to WSL bash without git).
if ! command -v git >/dev/null 2>&1; then
    echo "[ERROR] 'git' not found in PATH. On Windows, run this script with Git Bash (e.g. \"C:\\Program Files\\Git\\bin\\bash.exe\") instead of WSL bash." >&2
    exit 2
fi

# Shared classification / rule-mapping helpers (single source of truth)
# shellcheck source=lib.sh
. "$SCRIPT_DIR/lib.sh"

# Detect UTF-8 locale for safe character truncation.
ensure_utf8_locale

# --- Resolve diff range -----------------------------------------------------
resolve_range() {
    case "$MODE" in
        working-tree)
            echo "HEAD"
            ;;
        staged)
            echo "--cached"
            ;;
        branch)
            # Resolve default branch locally (no network round-trip).
            local default_branch=""
            default_branch=$(git -C "$PROJECT_ROOT" symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null \
                | sed 's#^origin/##' || true)
            local merge_base=""
            # Try, in order: origin/<detected>, origin/main, origin/master, local main/master
            for ref in "origin/$default_branch" "origin/main" "origin/master" "main" "master"; do
                [ -z "$ref" ] && continue
                [ "$ref" = "origin/" ] && continue
                if git -C "$PROJECT_ROOT" rev-parse --verify --quiet "$ref" >/dev/null 2>&1; then
                    merge_base=$(git -C "$PROJECT_ROOT" merge-base HEAD "$ref" 2>/dev/null || true)
                    [ -n "$merge_base" ] && break
                fi
            done
            if [ -z "$merge_base" ]; then
                echo "ERROR" >&2
                exit 2
            fi
            echo "${merge_base}..HEAD"
            ;;
        range)
            if [ -z "$ARG" ]; then
                echo "ERROR" >&2
                exit 1
            fi
            echo "$ARG"
            ;;
        commits)
            if [ -z "$ARG" ]; then
                echo "ERROR" >&2
                exit 1
            fi
            echo "HEAD~${ARG}..HEAD"
            ;;
        *)
            echo "ERROR" >&2
            exit 1
            ;;
    esac
}

count_lines() {
    if [ -z "$1" ]; then echo 0; else echo "$1" | wc -l | tr -d ' '; fi
}

# --- Main -------------------------------------------------------------------
RANGE=$(resolve_range)
if [ "$RANGE" = "ERROR" ]; then
    echo "[ERROR] Failed to resolve diff range" >&2
    exit 2
fi

cd "$PROJECT_ROOT"

# Helper: run the right git diff command based on range type (keep UTF-8 paths unquoted)
run_diff_stat() {
    if [ "$RANGE" = "--cached" ]; then
        git -c core.quotepath=false diff --cached --stat
    elif [ "$RANGE" = "HEAD" ]; then
        git -c core.quotepath=false diff HEAD --stat
    else
        git -c core.quotepath=false diff "$RANGE" --stat
    fi
}

run_diff_names() {
    if [ "$RANGE" = "--cached" ]; then
        git -c core.quotepath=false diff --cached --name-only
    elif [ "$RANGE" = "HEAD" ]; then
        git -c core.quotepath=false diff HEAD --name-only
    else
        git -c core.quotepath=false diff "$RANGE" --name-only
    fi
}

# Determine range label
if [ "$RANGE" = "--cached" ]; then
    RANGE_LABEL="staged"
elif [ "$RANGE" = "HEAD" ]; then
    RANGE_LABEL="working-tree (vs HEAD)"
else
    RANGE_LABEL="$RANGE"
fi

echo "============================================================"
echo "  Code Review Context Report"
echo "  Range: $RANGE_LABEL"
echo "  Time:  $(date '+%Y-%m-%d %H:%M:%S')"
echo "============================================================"
echo ""

# --- 1. Diff Stat -----------------------------------------------------------
echo "## 1. Diff Stat"
echo '```'
run_diff_stat || echo "(failed to get stat)"
echo '```'
echo ""

# --- Pre-compute all classification data in a single pass -------------------
CHANGED_FILES=$(run_diff_names || true)
N_FILES=$(count_lines "$CHANGED_FILES")

SUB_FILE_MAP=""               # "subsystem|file" per line (section 2)
declare -A _SUB_SEEN=()
SUB_LIST=""                   # unique subsystems, newline-separated (section 3)
declare -A _RULE_SEEN=()
RULE_LIST=""                  # unique rule files, newline-separated (section 4)
# Boolean flags (sections 5-6)
HAS_RUST=0; NEEDS_CARGO=0; NEEDS_XTASK=0; NEEDS_EXPOSURE=0; NEEDS_GPUI_TREE=0; NEEDS_PLUGIN_PKGS=""

while IFS= read -r f; do
    f="${f%$'\r'}"
    [ -z "$f" ] && continue

    # Subsystem classification (sections 2 & 3)
    classify_subsystem "$f"
    sub="$CLASSIFY_SUB"
    SUB_FILE_MAP="${SUB_FILE_MAP}${sub}|${f}"$'\n'
    if [ -z "${_SUB_SEEN[$sub]:-}" ]; then
        _SUB_SEEN[$sub]=1
        SUB_LIST="${SUB_LIST}${sub}"$'\n'
    fi

    # Rule mapping (section 4)
    map_rules_for_path "$f"
    for r in $MAP_RULES; do
        [ -z "$r" ] && continue
        if [ -z "${_RULE_SEEN[$r]:-}" ]; then
            _RULE_SEEN[$r]=1
            RULE_LIST="${RULE_LIST}${r}"$'\n'
        fi
    done

    # Verification trigger flags
    case "$f" in
        *.rs|*.toml) HAS_RUST=1 ;;
    esac
    case "$f" in
        *.rs|Cargo.toml|Cargo.lock|*/Cargo.toml|*/build.rs|crates/hare-core/locales/*|crates/hare-core/assets/wiki/*|app/icons/*)
            NEEDS_CARGO=1 ;;
    esac
    case "$f" in
        app/Cargo.toml|Cargo.lock)
            NEEDS_GPUI_TREE=1 ;;
    esac
    case "$f" in
        xtask/*|installer/*)
            NEEDS_XTASK=1 ;;
    esac
    case "$f" in
        crates/plugin-api/*|crates/plugin-protocol/*|crates/plugin-host/*|crates/plugin-sdk-rust/*|crates/hare-core/src/sdk.rs|crates/hare-core/src/plugin_framework/host_handler.rs|crates/hare-core/tests/host_api_exposure.rs)
            NEEDS_EXPOSURE=1 ;;
    esac
    case "$f" in
        plugin-template/*)
            case " $NEEDS_PLUGIN_PKGS " in *" plugin-template "*) ;; *) NEEDS_PLUGIN_PKGS="$NEEDS_PLUGIN_PKGS plugin-template" ;; esac ;;
        examples/plugins/inline-smart-demo/*)
            case " $NEEDS_PLUGIN_PKGS " in *" examples/plugins/inline-smart-demo "*) ;; *) NEEDS_PLUGIN_PKGS="$NEEDS_PLUGIN_PKGS examples/plugins/inline-smart-demo" ;; esac ;;
        examples/plugins/panel-ui-demo/*)
            case " $NEEDS_PLUGIN_PKGS " in *" examples/plugins/panel-ui-demo "*) ;; *) NEEDS_PLUGIN_PKGS="$NEEDS_PLUGIN_PKGS examples/plugins/panel-ui-demo" ;; esac ;;
    esac
done <<< "$CHANGED_FILES"

# --- 2. Changed files by subsystem ------------------------------------------
echo "## 2. Changed Files ($N_FILES files)"
echo ""
printf '%s' "$SUB_FILE_MAP" | sort | awk -F'|' '
{
    if ($1 != current) {
        if (current != "") print ""
        print "### " $1
        current = $1
    }
    print "  - " $2
}'
echo ""

# --- 3. Subsystem crossing stats --------------------------------------------
echo "## 3. Subsystem Crossing"
N_SUBSYSTEMS=${#_SUB_SEEN[@]}
SUBSYSTEMS=$(printf '%s' "$SUB_LIST" | sort)
echo "Total subsystems touched: $N_SUBSYSTEMS"
echo "Subsystems: $(printf '%s' "$SUBSYSTEMS" | tr '\n' ' ')"
echo ""

CORE_SUBSYSTEMS_HIT=""
N_CORE=0
while IFS= read -r s; do
    [ -z "$s" ] && continue
    if is_core_subsystem "$s"; then
        N_CORE=$((N_CORE + 1))
        CORE_SUBSYSTEMS_HIT="${CORE_SUBSYSTEMS_HIT}${s} "
    fi
done <<< "$SUBSYSTEMS"
echo "Core subsystems touched: $N_CORE ($CORE_SUBSYSTEMS_HIT)"
if [ "$N_CORE" -ge 2 ]; then
    echo "[WARN] Crosses 2+ core subsystems - pay extra attention to architecture boundaries"
fi
echo ""

# --- 4. Rule files to load --------------------------------------------------
echo "## 4. Rule Files to Load"
printf '%s' "$RULE_LIST" | sort | sed 's/^/- /'
echo ""

# --- 5. Architecture checks (if Rust/Cargo files changed) -------------------
if [ "$HAS_RUST" -gt 0 ]; then
    echo "## 5. Architecture Checks (Dependency Direction)"
    if [ -f "$SCRIPT_DIR/check-deps-direction.sh" ]; then
        bash "$SCRIPT_DIR/check-deps-direction.sh" || true
    else
        echo "(check-deps-direction.sh not found, skipped)"
    fi
    echo ""
fi

# --- 6. Build & verification suggestions ------------------------------------
if [ "$NEEDS_CARGO" -gt 0 ] || [ "$NEEDS_XTASK" -gt 0 ] || [ "$NEEDS_EXPOSURE" -gt 0 ] || [ "$NEEDS_GPUI_TREE" -gt 0 ] || [ -n "$NEEDS_PLUGIN_PKGS" ]; then
    echo "## 6. Build & Verification Suggestions"
    if [ "$NEEDS_CARGO" -gt 0 ]; then
        echo "[WARN] Rust sources / embedded assets changed - align with AGENTS.md & CI:"
        echo "       Format: cargo fmt --all -- --check"
        echo "       Check : cargo check --workspace --all-targets --all-features"
        echo "       Clippy: cargo clippy --workspace --all-targets --all-features -- -D warnings"
        echo "               (clippy::await_holding_lock deterministically flags sync guards held across .await;"
        echo "                note split-lock TOCTOU still requires manual review per no-sync-lock-across-await.md)"
        echo "       Tests : cargo test --workspace --all-features"
    fi
    if [ "$NEEDS_GPUI_TREE" -gt 0 ]; then
        echo "[WARN] app/Cargo.toml or Cargo.lock changed - verify pure gpui-fast single backend:"
        echo "       GPUI  : cargo tree -p hare-gpui -i gpui  (must output empty)"
    fi
    if [ "$NEEDS_EXPOSURE" -gt 0 ]; then
        echo "[WARN] Host API / plugin protocol / SDK changed - run exposure audit:"
        echo "       Audit : cargo test -p hare-core --test host_api_exposure"
    fi
    if [ "$NEEDS_XTASK" -gt 0 ]; then
        echo "[WARN] xtask/ or installer/ changed - verify excluded xtask crate:"
        echo "       xtask : cargo fmt --manifest-path xtask/Cargo.toml -- --check"
        echo "               cargo check --manifest-path xtask/Cargo.toml --all-targets"
        echo "               cargo clippy --manifest-path xtask/Cargo.toml --all-targets -- -D warnings"
        echo "               cargo test --manifest-path xtask/Cargo.toml"
    fi
    if [ -n "$NEEDS_PLUGIN_PKGS" ]; then
        echo "[WARN] Standalone plugin package(s) changed:$NEEDS_PLUGIN_PKGS"
        for pkg in $NEEDS_PLUGIN_PKGS; do
            echo "       Pkg   : cargo fmt --manifest-path $pkg/Cargo.toml -- --check && cargo clippy --manifest-path $pkg/Cargo.toml --all-targets -- -D warnings && cargo test --manifest-path $pkg/Cargo.toml && cargo run -p hare-cli -- plugins validate $pkg"
        done
    fi
    echo ""
fi

# --- 7. Big commit classification (for multi-commit ranges) -----------------
if [ "$MODE" = "commits" ] || [ "$MODE" = "range" ] || [ "$MODE" = "branch" ]; then
    if [ "$RANGE" != "HEAD" ] && [ "$RANGE" != "--cached" ]; then
        echo "## 7. Big Commit Classification"
        if [ -f "$SCRIPT_DIR/classify-commits.sh" ]; then
            bash "$SCRIPT_DIR/classify-commits.sh" "$RANGE" || echo "(classify-commits.sh failed)"
        else
            echo "(classify-commits.sh not found, skipped)"
        fi
        echo ""
    fi
fi

echo "============================================================"
echo "  Context collection complete"
echo "============================================================"
