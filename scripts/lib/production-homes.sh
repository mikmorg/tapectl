# shellcheck shell=bash
#
# production-homes.sh: where this host's own archive is, for a harness that
# must never work in it (docs/design/v2.6-guarantees.md, X1 and G30).
#
# The acceptance scripts and the drive phase write a tape and a catalog of
# their own, and refuse a work folder that is production's or holds it. Where
# production's is, is learned from every place that says so:
#   - home2's own state folder, by its path (contrib/hosts/home2.toml);
#   - this account's ~/.tapectl, and the package's default, /var/lib/tapectl;
#   - /etc/tapectl/config.toml, the system config `tapectl setup --system`
#     writes: its `[paths] state`, or the file's own folder without one;
#   - /etc/tapectl/home, the pointer a host set up before 2.6.0 has;
#   - the tapectl service user's home.
# It fails closed: a config or a pointer that is there and cannot be read, or
# whose answer this cannot tell, is a refusal.
#
# Then prod_unreachable RUN switches both files off for every tapectl the
# harness starts. A harness calls both (tests/script_production_homes.rs holds
# that). No `set -euo pipefail` prologue, so a test can source it. The caller
# has a die().

# contrib/hosts/home2.toml: production's state folder, and its staging folder
# with the one it had before 2.6.0.
HOME2_SVC_HOME="/srv/archive_meta/tapectl"
# shellcheck disable=SC2034  # read by span-acceptance.sh
HOME2_STAGING=("/srv/acache/tapectl/staging" "/srv/acache/tapectl-staging")

# The two files. A test sets them after it sources this; nothing else does.
PROD_SYSTEM_CONFIG=/etc/tapectl/config.toml
PROD_POINTER=/etc/tapectl/home

# prod_config_state FILE: the state folder FILE places, or nothing when it
# places none. Status 1 when FILE speaks of paths or a state in a way this
# does not read. Only the plain form is read (`[paths]`, then a quoted
# absolute `state = "..."` with no escape), which is what setup writes; python's
# tomllib is not on every host that runs a harness.
prod_config_state() {
    awk '
        { line = $0; sub(/^[ \t]+/, "", line); sub(/[ \t\r]+$/, "", line) }
        line == "" || line ~ /^#/ { next }
        line ~ /^\[/ {
            sub(/[ \t]*#.*$/, "", line)
            inside = (line == "[paths]")
            if (!inside && line ~ /^\[+[ \t"\047]*paths[ \t"\047.\]]/) bad = 1
            if (inside && seen++) bad = 1
            top = 1
            next
        }
        # `paths.state = ...` or `paths = {...}` above the first table.
        !top && line ~ /^["\047]?paths["\047]?[ \t]*[.=]/ { bad = 1; next }
        inside && line ~ /^["\047]?state["\047]?[ \t]*=/ {
            if (match(line, /^state[ \t]*=[ \t]*("\/[^"\\]*"|\047\/[^\047]*\047)[ \t]*(#.*)?$/) == 0) { bad = 1; next }
            v = line; sub(/^state[ \t]*=[ \t]*/, "", v)
            q = substr(v, 1, 1); v = substr(v, 2); v = substr(v, 1, index(v, q) - 1)
            print v
            if (found++) bad = 1
        }
        END { exit bad ? 1 : 0 }
    ' "$1"
}

# prod_homes_find: fill the array PROD_HOMES.
prod_homes_find() {
    local pointed state dir
    PROD_HOMES=("$HOME2_SVC_HOME" "$HOME2_SVC_HOME/.tapectl" "$HOME/.tapectl" /var/lib/tapectl)
    # A folder this account may not enter hides the file in it.
    dir="$(dirname "$PROD_SYSTEM_CONFIG")"
    if [ -d "$dir" ] && [ ! -x "$dir" ]; then
        die "$dir cannot be entered: refusing without knowing production's home"
    fi
    if [ -e "$PROD_SYSTEM_CONFIG" ] || [ -L "$PROD_SYSTEM_CONFIG" ]; then
        [ -f "$PROD_SYSTEM_CONFIG" ] && [ -r "$PROD_SYSTEM_CONFIG" ] ||
            die "$PROD_SYSTEM_CONFIG exists but cannot be read: refusing without knowing production's home"
        state="$(prod_config_state "$PROD_SYSTEM_CONFIG")" ||
            die "$PROD_SYSTEM_CONFIG places its archive in a way this script does not read: refusing without knowing production's home"
        PROD_HOMES+=("${state:-$dir}")
    fi
    if [ -e "$PROD_POINTER" ] || [ -L "$PROD_POINTER" ]; then
        pointed="$(head -1 "$PROD_POINTER" 2>/dev/null | tr -d '\r')" ||
            die "$PROD_POINTER exists but cannot be read: refusing without knowing production's home"
        [ -n "$pointed" ] ||
            die "$PROD_POINTER is empty or cannot be read: refusing without knowing production's home"
        PROD_HOMES+=("$pointed")
    fi
    dir="$(getent passwd tapectl 2>/dev/null | cut -d: -f6 || true)"
    [ -z "$dir" ] || PROD_HOMES+=("$dir" "$dir/.tapectl")
    return 0
}

# prod_unreachable RUN: every tapectl started from here on finds neither the
# system config nor the pointer, only the home it is named.
prod_unreachable() {
    export TAPECTL_SYSTEM_CONFIG="$1/no-system-config"
    export TAPECTL_HOME_POINTER="$1/no-home-pointer"
}
