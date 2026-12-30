#!/usr/bin/env bash
# -*- coding: UTF-8 -*-
# ============================================================================
# lib.sh - Shared helpers for code-review scripts
#
# Sourced by collect-context.sh / classify-commits.sh.
# Single source of truth for subsystem classification and rule loading so the
# scripts never drift apart.
# ============================================================================

# --- UTF-8 locale detection (called once at startup) ----------------------
# Tries multiple locale names; sets _UTF8_OK=1 if bash character slicing
# works correctly, _UTF8_OK=0 if byte-safe fallback is needed.
_UTF8_OK=0
ensure_utf8_locale() {
    # Quick bash-level test: create a 2-byte UTF-8 char (Æ = 0xC3 0x86).
    # In UTF-8 locale: ${#s} = 1;  in C locale: ${#s} = 2.
    local test_bytes
    test_bytes=$(printf '\xc3\x86')
    if [ "${#test_bytes}" = "1" ]; then
        _UTF8_OK=1
        return 0
    fi
    # Current locale is not UTF-8 — try common names.
    for _loc in C.UTF-8 C.utf8 en_US.UTF-8 en_US.utf8 zh_CN.UTF-8 zh_CN.utf8; do
        if LC_ALL="$_loc" bash -c 'test "${#$(printf "\xc3\x86")}" = "1"' 2>/dev/null; then
            export LC_ALL="$_loc" LANG="$_loc"
            _UTF8_OK=1
            return 0
        fi
    done
    # No UTF-8 locale available — caller should use byte-safe truncation.
    return 1
}

# --- UTF-8-safe string truncation ------------------------------------------
# Truncates $1 to at most $2 characters (default 40), never splitting a
# multi-byte UTF-8 sequence.  Uses fast bash slicing when _UTF8_OK=1,
# falls back to od-based byte parsing otherwise.
truncate_utf8() {
    local s="$1"
    local max="${2:-40}"
    if [ "${_UTF8_OK:-0}" = "1" ]; then
        printf '%s' "${s:0:$max}"
        return
    fi
    # Byte-safe fallback: convert to hex via od (1 subprocess), then
    # walk UTF-8 sequences in pure bash, converting back with printf %b.
    local hex result_hex count i total b seglen
    hex=$(printf '%s' "$s" | od -An -tx1 | tr -d ' \n')
    result_hex=""
    count=0
    i=0
    total=${#hex}
    while [ "$i" -lt "$total" ] && [ "$count" -lt "$max" ]; do
        b=$((16#${hex:i:2}))
        seglen=2            # hex digits per character (1 byte = 2 hex)
        if   [ "$b" -ge 240 ]; then seglen=8  # 4-byte UTF-8
        elif [ "$b" -ge 224 ]; then seglen=6  # 3-byte (CJK)
        elif [ "$b" -ge 192 ]; then seglen=4  # 2-byte
        fi
        result_hex+="${hex:i:seglen}"
        i=$((i + seglen))
        count=$((count + 1))
    done
    # Convert hex pairs back to \xHH escapes, then let printf %b decode.
    local escaped="" j
    j=0
    while [ "$j" -lt "${#result_hex}" ]; do
        escaped+="\\x${result_hex:j:2}"
        j=$((j + 2))
    done
    printf '%b' "$escaped"
}

# Canonical list of "core" subsystems. Touching >=2 of these signals extra
# architecture-boundary attention.
CORE_SUBSYSTEMS="plugin-api plugin-protocol plugin-host plugin-sdk-rust platform-windows platform-linux filesearch-core filesearch-daemon filesearch-local filesearch-winfs hare-cli app-search app-settings app-host app-shell app-tray app-deeplink app-platform app-theme app plugin_framework builtin_plugin core sdk cli_server kernel runtime updater plugin_market state window"

# Map a repo-relative path to a subsystem label.
# Sets the global variable CLASSIFY_SUB (no subshell — safe for tight loops).
classify_subsystem() {
    case "$1" in
        # --- workspace crates -------------------------------------------------
        crates/plugin-api/*)                      CLASSIFY_SUB="plugin-api" ;;
        crates/plugin-protocol/*)                 CLASSIFY_SUB="plugin-protocol" ;;
        crates/plugin-host/*)                     CLASSIFY_SUB="plugin-host" ;;
        crates/plugin-sdk-rust/*)                 CLASSIFY_SUB="plugin-sdk-rust" ;;
        crates/platform-windows/*)                CLASSIFY_SUB="platform-windows" ;;
        crates/platform-linux/*)                  CLASSIFY_SUB="platform-linux" ;;
        crates/filesearch-core/*)                 CLASSIFY_SUB="filesearch-core" ;;
        crates/filesearch-daemon/*)               CLASSIFY_SUB="filesearch-daemon" ;;
        crates/filesearch-local/*)                CLASSIFY_SUB="filesearch-local" ;;
        crates/filesearch-winfs/*)                CLASSIFY_SUB="filesearch-winfs" ;;
        hare-cli/*)                               CLASSIFY_SUB="hare-cli" ;;
        plugin-template/*)                        CLASSIFY_SUB="plugin-template" ;;
        examples/plugins/*)                       CLASSIFY_SUB="plugin-examples" ;;
        xtask/*)                                  CLASSIFY_SUB="xtask" ;;
        # --- crates/hare-core backend -----------------------------------------
        crates/hare-core/src/plugin_framework/*)  CLASSIFY_SUB="plugin_framework" ;;
        crates/hare-core/src/builtin_plugin/*)    CLASSIFY_SUB="builtin_plugin" ;;
        crates/hare-core/src/plugin_market/*)     CLASSIFY_SUB="plugin_market" ;;
        crates/hare-core/src/core/*)              CLASSIFY_SUB="core" ;;
        crates/hare-core/src/cli_server/*)        CLASSIFY_SUB="cli_server" ;;
        crates/hare-core/src/state/*)             CLASSIFY_SUB="state" ;;
        crates/hare-core/src/window/*)            CLASSIFY_SUB="window" ;;
        crates/hare-core/src/updater/*)           CLASSIFY_SUB="updater" ;;
        crates/hare-core/src/utils/*)             CLASSIFY_SUB="utils" ;;
        crates/hare-core/src/sdk.rs)              CLASSIFY_SUB="sdk" ;;
        crates/hare-core/src/logging.rs)          CLASSIFY_SUB="logging" ;;
        crates/hare-core/src/kernel.rs)           CLASSIFY_SUB="kernel" ;;
        crates/hare-core/src/runtime.rs)          CLASSIFY_SUB="runtime" ;;
        crates/hare-core/src/lib.rs)              CLASSIFY_SUB="backend-entry" ;;
        crates/hare-core/tests/*)                 CLASSIFY_SUB="hare-core-tests" ;;
        crates/hare-core/benches/*)               CLASSIFY_SUB="hare-core-benches" ;;
        crates/hare-core/locales/*)               CLASSIFY_SUB="locales" ;;
        crates/hare-core/assets/wiki/*)           CLASSIFY_SUB="wiki" ;;
        # --- GPUI host --------------------------------------------------------
        app/src/search/*)                         CLASSIFY_SUB="app-search" ;;
        app/src/settings/*)                       CLASSIFY_SUB="app-settings" ;;
        app/src/platform/*)                       CLASSIFY_SUB="app-platform" ;;
        app/src/host.rs)                          CLASSIFY_SUB="app-host" ;;
        app/src/tray.rs)                          CLASSIFY_SUB="app-tray" ;;
        app/src/deeplink.rs)                      CLASSIFY_SUB="app-deeplink" ;;
        app/src/shell.rs)                         CLASSIFY_SUB="app-shell" ;;
        app/src/theme.rs)                         CLASSIFY_SUB="app-theme" ;;
        app/src/*)                                CLASSIFY_SUB="app" ;;
        app/build.rs|app/Cargo.toml)              CLASSIFY_SUB="app" ;;
        installer/*)                              CLASSIFY_SUB="installer" ;;
        # --- config / meta ----------------------------------------------------
        crates/hare-core/Cargo.toml|Cargo.toml|Cargo.lock) CLASSIFY_SUB="workspace-config" ;;
        .github/*)                                CLASSIFY_SUB="ci" ;;
        .agents/rules/*|.agents/RULES.md|AGENTS.md) CLASSIFY_SUB="rules" ;;
        *)                                        CLASSIFY_SUB="other" ;;
    esac
}

# Return 0 if the given subsystem label is a "core" subsystem.
is_core_subsystem() {
    local sub="$1"
    for s in $CORE_SUBSYSTEMS; do
        [ "$sub" = "$s" ] && return 0
    done
    return 1
}

# --- Rule file selection (frontmatter-driven) -----------------------------
# Rule files in .agents/rules/ declare their own applicability via the `scope`
# field in their YAML frontmatter. Both inline and YAML list forms are supported:
#   scope: "tool:edit(*.rs), tool:write(*.rs)"
#   scope:
#     - tool:edit(crates/hare-core/src/plugin_framework/**)
#     - 'tool:write(crates/**/*.rs)'
#
# Each scope token has the form `tool:ACTION(glob)`; the glob inside the
# parentheses names the repo-relative paths the rule governs.
#
# For a changed path P, a rule is loaded when P matches any of its scope
# globs. Rules with no `scope` field (or `alwaysApply: true`) are loaded for
# every review — a safety net so a rule is never silently dropped.
#
# Glob -> bash case-pattern conversion (bash case `*` already spans `/`):
#   dir/**        -> dir/*      (matches the whole subtree)
#   dir/**/*.ext  -> dir/*.ext
#   *.rs          -> *.rs       (unchanged)

declare -A _RULE_GLOBS=()    # rulepath -> space-separated bash case-globs
_RULE_GLOB_ORDER=()          # rulepaths with globs, in sorted discovery order
_RULE_ALWAYS=""              # space-separated rulepaths loaded for every review
_RULES_INITIALIZED=0

# Strip surrounding whitespace and matching single/double quotes.
_strip_yaml_scalar() {
    local v="$1"
    v="${v%$'\r'}"
    v="${v#"${v%%[![:space:]]*}"}"
    v="${v%"${v##*[![:space:]]}"}"
    case "$v" in
        \"*\"|\'*\') v="${v#?}"; v="${v%?}" ;;
    esac
    printf '%s' "$v"
}

# Read a rule file's frontmatter once and classify it.
# Echoes "ALWAYS" when the rule should load for every review (alwaysApply:true
# or no usable scope), otherwise echoes the space-separated bash case-globs
# distilled from the `scope` field.
_classify_rule_file() {
    local file="$1" in_fm=0 in_scope_list=0 always_apply=0 line av raw_tokens="" token glob globs=""
    while IFS= read -r line || [ -n "$line" ]; do
        line="${line%$'\r'}"
        if [ "$in_fm" = "0" ]; then
            case "$line" in ---) in_fm=1 ;; esac
            continue
        fi
        case "$line" in
            ---) break ;;
        esac

        # Continue collecting YAML list items under `scope:`
        if [ "$in_scope_list" = "1" ]; then
            case "$line" in
                [[:space:]]*-*)
                    local item="${line#*-}"
                    item="$(_strip_yaml_scalar "$item")"
                    if [ -n "$item" ]; then
                        raw_tokens="${raw_tokens:+${raw_tokens},}${item}"
                    fi
                    continue
                    ;;
                ""|[[:space:]]*\#*)
                    continue
                    ;;
                *)
                    in_scope_list=0
                    ;;
            esac
        fi

        case "$line" in
            alwaysApply:*)
                av="$(_strip_yaml_scalar "${line#alwaysApply:}")"
                case "$av" in true|True|TRUE|yes|Yes|1) always_apply=1 ;; esac
                ;;
            scope:*)
                local sv
                sv="$(_strip_yaml_scalar "${line#scope:}")"
                if [ -z "$sv" ]; then
                    in_scope_list=1
                else
                    raw_tokens="${raw_tokens:+${raw_tokens},}${sv}"
                fi
                ;;
        esac
    done < "$file"

    [ "$always_apply" = "1" ] && { printf 'ALWAYS'; return 0; }
    [ -z "$raw_tokens" ] && { printf 'ALWAYS'; return 0; }

    # Normalize `**` for bash case matching (case `*` spans `/`):
    #   `**/` -> ``  (so dir/**/*.ext becomes dir/*.ext)
    #   `**`  -> `*` (so dir/** becomes dir/*)
    raw_tokens=$(printf '%s' "$raw_tokens" | sed 's#\*\*/##g; s#\*\*#*#g')

    # Split on comma via `read -ra` (NOT bare `for ... in $raw_tokens`) so the
    # glob characters inside each token are NOT subjected to pathname expansion.
    local -a tokens
    IFS=',' read -ra tokens <<< "$raw_tokens"
    for token in "${tokens[@]}"; do
        token="$(_strip_yaml_scalar "$token")"
        case "$token" in
            tool:*'('*')'*)
                glob="${token#*(}"
                glob="${glob%)*}"
                ;;
            *) continue ;;
        esac
        [ -n "$glob" ] || continue
        case " $globs " in *" $glob "*) ;; *) globs="$globs $glob" ;; esac
    done

    [ -z "$globs" ] && { printf 'ALWAYS'; return 0; }
    printf '%s' "$globs"
}

# Initialize the rule cache by scanning .agents/rules/ once (lazy, idempotent).
_init_rule_cache() {
    [ "$_RULES_INITIALIZED" = "1" ] && return 0
    _RULES_INITIALIZED=1

    local lib_dir rules_dir f relpath cls
    lib_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    rules_dir="$lib_dir/../../../rules"
    [ ! -d "$rules_dir" ] && return 0

    while IFS= read -r f; do
        [ -z "$f" ] && continue
        relpath=".agents/rules/${f##*/}"
        cls="$(_classify_rule_file "$f")"
        if [ "$cls" = "ALWAYS" ]; then
            _RULE_ALWAYS="${_RULE_ALWAYS:+$_RULE_ALWAYS }$relpath"
        else
            _RULE_GLOBS[$relpath]="$cls"
            _RULE_GLOB_ORDER+=("$relpath")
        fi
    done < <(find "$rules_dir" -maxdepth 1 -name '*.md' -type f 2>/dev/null | sort)
}

# Map a repo-relative path to the .agents/rules/*.md files that govern it.
# Sets the global variable MAP_RULES (space-separated paths relative to repo root).
map_rules_for_path() {
    _init_rule_cache

    # .agents/RULES.md and AGENTS.md are always attached (project-wide
    # engineering discipline + directory/dependency conventions).
    local result=" .agents/RULES.md AGENTS.md"
    local seen=" .agents/RULES.md AGENTS.md"
    local r g
    local -a garr

    # Rules declared always (no scope, or alwaysApply: true).
    # Filenames carry no glob chars, but split via read -ra for safety.
    IFS=' ' read -ra garr <<< "$_RULE_ALWAYS"
    for r in "${garr[@]}"; do
        case " $seen " in *" $r "*) ;; *) seen="$seen $r"; result="$result $r" ;; esac
    done

    # Rules whose declared scope globs match the changed path. The globs are
    # split into garr via read -ra (NOT bare `for g in ${...}`) so the glob
    # characters survive unexpanded and reach the case pattern intact.
    for r in "${_RULE_GLOB_ORDER[@]}"; do
        case " $seen " in *" $r "*) continue ;; esac
        IFS=' ' read -ra garr <<< "${_RULE_GLOBS[$r]}"
        for g in "${garr[@]}"; do
            case "$1" in $g)
                seen="$seen $r"; result="$result $r"
                break
                ;;
            esac
        done
    done

    MAP_RULES="$result"
}
