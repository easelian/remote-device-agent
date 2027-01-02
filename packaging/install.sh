#!/bin/sh
# Install one verified standalone executable for the current user.
set -eu
umask 077

rdh_base=${RDH_BASE:-}
rdh_version=${RDH_VERSION:-}
rdh_offline=
rdh_libc=${RDH_LIBC:-musl}
rdh_temporary=
rdh_no_start=${RDH_NO_START:-0}
rdh_no_modify_path=${RDH_NO_MODIFY_PATH:-0}

usage() {
    cat <<'USAGE'
usage: install.sh [--version VERSION] [--base HTTPS_URL|DIRECTORY]
                  [--offline PACKAGE_OR_BINARY] [--libc musl|gnu] [--no-start] [--no-modify-path]

Install the newest published release (including prereleases) as
$HOME/.local/bin/rdh-agent, verify its SHA256SUMS entry and version, and launch rdh-agent.
Downloads use GitHub first and fall back to Remote Device Hub for the same release.
RDH_INSTALL_DIR overrides the absolute installation directory.
RDH_VERSION, RDH_BASE and RDH_LIBC override release defaults (Linux: musl).
RDH_NO_START=1 disables launch; RDH_NO_MODIFY_PATH=1 leaves shell files unchanged.
RDH_SHELL_RC selects a custom shell startup file. Existing rdh-agent files are preserved;
rerunning starts the same verified release. Use rdh-agent update to change versions.
USAGE
}
die() { printf '%s\n' "Remote Device Hub installer: $*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
value() { [ "$#" -ge 2 ] && [ -n "$2" ] || die "$1 requires a value"; }
while [ "$#" -gt 0 ]; do
    case $1 in
        --base) value "$@"; rdh_base=$2; shift 2 ;;
        --version) value "$@"; rdh_version=${2#v}; shift 2 ;;
        --offline) value "$@"; rdh_offline=$2; shift 2 ;;
        --libc) value "$@"; rdh_libc=$2; shift 2 ;;
        --no-start) rdh_no_start=1; shift ;;
        --no-modify-path) rdh_no_modify_path=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown installer option: $1" ;;
    esac
done
case $rdh_no_start:$rdh_no_modify_path in 0:0|0:1|1:0|1:1) ;; *) die 'RDH_NO_START and RDH_NO_MODIFY_PATH must be 0 or 1' ;; esac
rdh_bin_dir=${RDH_INSTALL_DIR:-${HOME:?HOME is unset; set RDH_INSTALL_DIR}/.local/bin}
case $rdh_bin_dir in /*) ;; *) die 'RDH_INSTALL_DIR must be absolute' ;; esac
if [ "$rdh_no_modify_path" = 0 ]; then
    case $rdh_bin_dir in *:*|*'
'*) die 'the command directory cannot contain a colon or newline when updating PATH' ;; esac
fi
launch_agent() {
    if [ "$rdh_resume" = 1 ]; then
        printf 'If the Agent is already running, it will stay in its original window and this command will exit.\n'
    fi
    printf 'Starting Remote Device Hub. Keep this window open. Press Ctrl+C to stop.\n'
    if [ -t 0 ]; then
        exec "$rdh_bin_dir/rdh-agent"
    elif ( : < /dev/tty ) >/dev/null 2>&1; then
        # curl | sh owns stdin. Restore the terminal for local approval prompts.
        exec "$rdh_bin_dir/rdh-agent" < /dev/tty
    else
        # A non-PTY launch can still pair through the printed URL. Never read
        # local approvals from the installer stream or silently detach.
        exec "$rdh_bin_dir/rdh-agent" < /dev/null
    fi
}
rdh_resume=0
if [ -e "$rdh_bin_dir/rdh-agent" ] || [ -L "$rdh_bin_dir/rdh-agent" ]; then
    if [ "$rdh_no_start" = 1 ] || [ -n "$rdh_offline" ] || [ -L "$rdh_bin_dir/rdh-agent" ] ||
       [ ! -f "$rdh_bin_dir/rdh-agent" ] || [ ! -x "$rdh_bin_dir/rdh-agent" ]; then
        die 'command path already exists; use rdh-agent update'
    fi
    rdh_resume=1
fi
case $rdh_libc in musl|gnu) ;; *) die '--libc must be musl or gnu' ;; esac
rdh_system=$(uname -s)
rdh_arch=$(uname -m)
case $rdh_arch in x86_64|amd64) rdh_arch=x64 ;; arm64|aarch64) rdh_arch=arm64 ;; *) die 'unsupported CPU architecture' ;; esac
case $rdh_system in
    Linux) rdh_platform=linux-$rdh_arch-$rdh_libc ;;
    Darwin) rdh_platform=darwin-$rdh_arch ;;
    *) die 'use install.ps1 on Windows; other operating systems are unsupported' ;;
esac
if [ -n "$rdh_offline" ]; then
    case $rdh_offline in /*) ;; *) die '--offline requires an absolute path' ;; esac
    rdh_name=${rdh_offline##*/}
    rdh_name=${rdh_name%.sfx}
    rdh_detected=${rdh_name#rdh-}
    rdh_detected=${rdh_detected%-$rdh_platform}
    [ "$rdh_name" = "rdh-$rdh_detected-$rdh_platform" ] || die 'offline binary name does not match this platform'
    [ -z "$rdh_version" ] || [ "$rdh_version" = "$rdh_detected" ] || die 'offline binary version differs from --version'
    rdh_version=$rdh_detected
fi
rdh_mirror=https://rdh.easelian.com/agent/release
rdh_discovered_from_mirror=0
rdh_github_connect_timeout=5
version_from_json() {
    printf '%s\n' "$1" | tr '\n' ' ' | \
        sed -n 's/.*"'"$2"'"[[:space:]]*:[[:space:]]*"\(v[0-9][0-9A-Za-z.-]*\)".*/\1/p'
}
fetch_release_index() {
    curl --fail --show-error --silent --location --proto '=https' --proto-redir '=https' \
        --connect-timeout "$2" --max-time 15 --max-filesize 1048576 \
        -H 'Accept: application/json' "$1"
}
if [ -z "$rdh_version" ]; then
    have curl || die 'curl is required to find the latest release'
    if rdh_release=$(fetch_release_index \
        'https://api.github.com/repos/easelian/remote-device-agent/releases?per_page=1' "$rdh_github_connect_timeout") &&
        rdh_tag=$(version_from_json "$rdh_release" tag_name) && [ -n "$rdh_tag" ]; then
        rdh_version=${rdh_tag#v}
    else
        printf 'GitHub release lookup failed. Checking Remote Device Hub.\n' >&2
        rdh_release=$(fetch_release_index "$rdh_mirror/latest.json" 8) \
            || die 'could not find the latest release; retry or specify --version'
        rdh_tag=$(version_from_json "$rdh_release" tag)
        [ -n "$rdh_tag" ] || die 'the mirror did not return a supported version tag'
        rdh_version=${rdh_tag#v}
        rdh_discovered_from_mirror=1
    fi
fi
printf '%s\n' "$rdh_version" | LC_ALL=C awk '
    /^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?$/ { valid=1 }
    END { exit !valid }' || die 'invalid version'
case $rdh_version in *'
'*) die 'invalid version' ;; esac
rdh_mirror_base=$rdh_mirror/v$rdh_version
rdh_primary=0
if [ -z "$rdh_base" ]; then
    if [ "$rdh_discovered_from_mirror" = 1 ]; then
        rdh_base=$rdh_mirror_base
    else
        rdh_base=https://github.com/easelian/remote-device-agent/releases/download/v$rdh_version
        rdh_primary=1
    fi
fi
rdh_name=rdh-$rdh_version-$rdh_platform
rdh_temporary=$(mktemp -d "${TMPDIR:-/tmp}/rdh-install.XXXXXXXX") || die 'cannot create temporary directory'
trap 'if [ -n "$rdh_temporary" ]; then rm -rf "$rdh_temporary"; fi' 0
trap 'exit 130' INT
trap 'exit 143' TERM
fetch() {
    rdh_fetch_name=$1
    rdh_fetch_destination=$2
    case $rdh_base in
        https://*)
            have curl || die 'curl is required for HTTPS downloads'
            rdh_fetch_timeout=20
            rdh_fetch_connect_timeout=8
            if [ "$rdh_primary" = 1 ]; then
                rdh_fetch_connect_timeout=$rdh_github_connect_timeout
            fi
            rdh_fetch_limit=65536
            set --
            if [ "$rdh_fetch_name" = "$rdh_name" ] || [ "$rdh_fetch_name" = "$rdh_name.sfx" ]; then
                rdh_fetch_timeout=300
                rdh_fetch_limit=134217728
                if [ "$rdh_fetch_name" = "$rdh_name.sfx" ]; then rdh_fetch_limit=5000000; fi
                if [ "$rdh_primary" = 1 ]; then
                    rdh_fetch_timeout=120
                    set -- --speed-time 15 --speed-limit 1024
                fi
                printf 'Downloading Remote Device Hub %s (%s)...\n' "$rdh_version" "$rdh_platform" >&2
                rdh_progress=--progress-bar
            else
                rdh_progress=--silent
            fi
            curl --fail --show-error "$rdh_progress" --location --proto '=https' --proto-redir '=https' \
                --connect-timeout "$rdh_fetch_connect_timeout" --max-time "$rdh_fetch_timeout" --max-filesize "$rdh_fetch_limit" "$@" \
                --output "$rdh_fetch_destination" "${rdh_base%/}/$rdh_fetch_name"
            ;;
        *://*) die '--base must use HTTPS or a local directory' ;;
        *) cp "$rdh_base/$rdh_fetch_name" "$rdh_fetch_destination" ;;
    esac
}
fetch_release() {
    rdh_checksum_part=$rdh_temporary/checksum.part
    if fetch SHA256SUMS "$rdh_checksum_part"; then
        :
    else
        rdh_checksum_status=$?
        # Older releases and explicit local sources can provide a per-file checksum.
        if [ "$rdh_primary" = 1 ] && [ "$rdh_checksum_status" -ne 22 ]; then
            return "$rdh_checksum_status"
        fi
        fetch "$rdh_name.sha256" "$rdh_checksum_part" || return
    fi
    mv "$rdh_checksum_part" "$rdh_temporary/checksum" || return
    select_asset
    if [ "$rdh_resume" = 1 ]; then return 0; fi
    fetch "$rdh_asset" "$rdh_temporary/$rdh_asset"
}
select_asset() {
    rdh_record=$rdh_temporary/checksum
    [ "$(wc -c < "$rdh_record")" -le 65536 ] || die 'checksum record is too large'
    # Bind both hashes to the same release. Never silently switch to a raw
    # download when a package is advertised but unavailable.
    rdh_hashes=$(LC_ALL=C awk -v name="$rdh_name" '
        { sub(/\r$/, "") }
        NF != 2 || length($1) != 64 || $1 ~ /[^0-9a-f]/ || $0 != $1 "  " $2 { invalid=1 }
        $2 == name { raw++; hash=$1 }
        $2 == name ".sfx" { packed++; package=$1 }
        END { if (invalid || raw != 1 || packed > 1) exit 1; print hash ":" package }' "$rdh_record") || die 'invalid checksum record'
    [ -z "$rdh_github_hash" ] || [ "$rdh_github_hash" = "$rdh_hashes" ] || die 'mirror checksum differs from GitHub'
    rdh_expected=${rdh_hashes%:*}
    rdh_package_hash=${rdh_hashes#*:}
    rdh_asset=$rdh_name
    if [ -n "$rdh_offline" ]; then
        rdh_asset=${rdh_offline##*/}
    elif [ -n "$rdh_package_hash" ]; then
        rdh_asset=$rdh_name.sfx
    fi
}
verify_hash() {
    if have sha256sum; then
        rdh_actual=$(sha256sum "$1")
    elif have shasum; then
        rdh_actual=$(shasum -a 256 "$1")
    else
        die 'sha256sum or shasum is required'
    fi
    [ "${rdh_actual%% *}" = "$2" ] || die "$3 checksum mismatch"
}
rdh_github_hash=
if [ -n "$rdh_offline" ]; then
    rdh_checksum_dir=${rdh_offline%/*}
    if [ -f "$rdh_checksum_dir/SHA256SUMS" ]; then
        cp "$rdh_checksum_dir/SHA256SUMS" "$rdh_temporary/checksum"
    else
        cp "$rdh_offline.sha256" "$rdh_temporary/checksum"
    fi
    select_asset
    cp "$rdh_offline" "$rdh_temporary/$rdh_asset"
elif [ "$rdh_primary" = 0 ]; then
    fetch_release || die 'download failed for the selected release'
elif ! fetch_release; then
    if [ -f "$rdh_temporary/checksum" ]; then
        rdh_github_hash=$rdh_hashes
    fi
    rm -f "$rdh_temporary/checksum" "$rdh_temporary/checksum.part" "$rdh_temporary/$rdh_name" "$rdh_temporary/$rdh_name.sfx"
    printf 'GitHub download failed. Trying Remote Device Hub for %s.\n' "$rdh_version" >&2
    rdh_primary=0
    rdh_base=$rdh_mirror_base
    fetch_release || die 'Remote Device Hub download failed for the selected release'
fi
if [ "$rdh_resume" = 1 ]; then
    rdh_target=$rdh_bin_dir/rdh-agent
    [ -f "$rdh_target" ] && [ ! -L "$rdh_target" ] && [ -x "$rdh_target" ] || die 'installation changed; retry'
    verify_hash "$rdh_target" "$rdh_expected" 'Existing file differs from this release. No files changed. For an older Agent use rdh-agent update. Installed file'
    rm -rf "$rdh_temporary"
    rdh_temporary=
    printf 'Verified existing Agent %s. Reusing your settings.\n' "$rdh_version"
    launch_agent
    exit 0
fi
if [ "$rdh_asset" = "$rdh_name.sfx" ]; then
    rdh_package=$rdh_temporary/$rdh_asset
    [ "$(wc -c < "$rdh_package")" -le 5000000 ] || die 'Agent package exceeds 5 MB'
    verify_hash "$rdh_package" "$rdh_package_hash" 'Agent package'
    chmod 700 "$rdh_package"
    "$rdh_package" --extract > "$rdh_temporary/$rdh_name" || die 'Agent extraction failed'
fi
[ "$(wc -c < "$rdh_temporary/$rdh_name")" -le 134217728 ] || die 'native executable is too large'
verify_hash "$rdh_temporary/$rdh_name" "$rdh_expected" 'native executable'
chmod 700 "$rdh_temporary/$rdh_name"
rdh_reported=$("$rdh_temporary/$rdh_name" --version) || die 'native executable self-check failed'
[ "$rdh_reported" = "$rdh_version" ] || die 'native executable version mismatch'

# Stage beside the destination so publication cannot expose a partial copy.
mkdir -p "$rdh_bin_dir"
rdh_stage=$(mktemp -d "$rdh_bin_dir/.rdh-install.XXXXXXXX") || die 'cannot stage executable'
trap '[ -z "$rdh_temporary" ] || rm -rf "$rdh_temporary"; [ -z "$rdh_stage" ] || rm -rf "$rdh_stage"' 0
cp "$rdh_temporary/$rdh_name" "$rdh_stage/rdh-agent"
chmod 700 "$rdh_stage/rdh-agent"
# A hard link publishes atomically and refuses to overwrite an existing entry.
ln "$rdh_stage/rdh-agent" "$rdh_bin_dir/rdh-agent" || die 'command path already exists or cannot be installed'
rm -rf "$rdh_stage" "$rdh_temporary"
rdh_stage=
rdh_temporary=
printf 'Installed %s/rdh-agent\n' "$rdh_bin_dir"

append_path() {
    rdh_rc=$1
    if [ -e "$rdh_rc" ] || [ -L "$rdh_rc" ]; then
        [ -f "$rdh_rc" ] || die "shell startup path is not a regular file: $rdh_rc"
    else
        mkdir -p "$(dirname "$rdh_rc")"
    fi
    if [ ! -f "$rdh_rc" ] || ! grep -Fqx "$rdh_path_line" "$rdh_rc"; then
        printf '\n%s\n' "$rdh_path_line" >> "$rdh_rc"
    fi
    printf 'PATH configured in %s\n' "$rdh_rc"
}

if [ "$rdh_no_modify_path" = 0 ]; then
    rdh_escaped=$(printf '%s' "$rdh_bin_dir" | sed "s/'/'\\\\''/g")
    rdh_path_line="case \":\${PATH-}:\" in *:'$rdh_escaped':*) ;; *) export PATH='$rdh_escaped':\"\${PATH-}\" ;; esac # Remote Device Hub"
    rdh_shell=${SHELL:-sh}
    rdh_shell=${rdh_shell##*/}
    if [ "$rdh_shell" = fish ]; then
        rdh_escaped=$(printf '%s' "$rdh_bin_dir" | sed "s/\\\\/\\\\\\\\/g; s/'/\\\\'/g")
        rdh_path_line="if not contains -- '$rdh_escaped' \$PATH; set -gx PATH '$rdh_escaped' \$PATH; end # Remote Device Hub"
    fi
    if [ -n "${RDH_SHELL_RC:-}" ]; then
        append_path "$RDH_SHELL_RC"
    else
        [ -n "${HOME:-}" ] || die 'HOME is unset; set RDH_SHELL_RC or use --no-modify-path'
        case $rdh_shell in
            zsh)
                append_path "${ZDOTDIR:-$HOME}/.zprofile"
                append_path "${ZDOTDIR:-$HOME}/.zshrc"
                ;;
            fish)
                append_path "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish"
                ;;
            *)
                if [ "$rdh_shell" = bash ]; then append_path "$HOME/.bashrc"; fi
                if [ -f "$HOME/.bash_profile" ] && [ "$rdh_shell" = bash ]; then
                    append_path "$HOME/.bash_profile"
                elif [ -f "$HOME/.bash_login" ] && [ "$rdh_shell" = bash ]; then
                    append_path "$HOME/.bash_login"
                else
                    append_path "$HOME/.profile"
                fi
                ;;
        esac
    fi
    case ":${PATH-}:" in *:"$rdh_bin_dir":*) ;; *) PATH=$rdh_bin_dir:${PATH-}; export PATH ;; esac
    printf 'PATH saved for new terminals.\n'
fi
if [ "$rdh_no_start" = 0 ]; then launch_agent; fi
