#!/bin/sh
# Smartloop CLI installer.
#
#   curl -fsSL https://smartloop.ai/install | sh
#
# Environment:
#   SMARTLOOP_CLI_VERSION      Version to install (default: latest release)
#   SMARTLOOP_CLI_INSTALL_DIR  Install directory (default: $CARGO_HOME/bin when a
#                              Rust toolchain is present, else ~/.local/bin)
#   SMARTLOOP_NO_LANTERN       Set to 1 to leave out Lantern, the tray app that
#                              runs the agent Docent and Docent Studio share
set -eu

REPO="smartloop-ai/docent"

# Colors, only when stdout is a terminal. Palette slots rather than fixed
# shades, as docent itself uses: the lantern and the wordmark in 256-color
# pink (205), the fire in 256-color yellow (220).
if [ -t 1 ]; then
    MUTED='\033[0;2m'
    PINK='\033[38;5;205m'
    GREEN='\033[1;32m'
    RED='\033[0;31m'
    BOLD='\033[1m'
    NC='\033[0m'
    LOGO=1
else
    MUTED=''; PINK=''; GREEN=''; RED=''; BOLD=''; NC=''; LOGO=''
fi

# dash's echo has no -e and prints it literally, so every message goes through
# printf %b -- %b expands the backslash escapes the colour variables hold,
# which a printf format string would expand but an argument would not.
say() { printf '%b\n' "$1"; }

error() { say "${RED}Error:${NC} $1" >&2; exit 1; }

# One trap for both jobs: the scratch directory, and the cursor that
# download_with_progress hides -- a crash mid-download would otherwise leave it
# hidden in the user's terminal.
cleanup() {
    # Only when stdout is a terminal, or the escape shows up as literal bytes
    # in redirected output.
    [ -t 1 ] && printf '\033[?25h' 2>/dev/null
    [ -n "${TMP_DIR:-}" ] && rm -rf "$TMP_DIR"
    return 0
}
trap cleanup EXIT INT TERM

need() {
    command -v "$1" >/dev/null 2>&1 || error "$1 is required but not installed"
}

on_path() {
    case ":${PATH}:" in
        *":$1:"*) return 0 ;;
        *) return 1 ;;
    esac
}

# Map uname output onto the Rust target triple the release is built for.
detect_target() {
    local os arch os_part arch_part
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux)  os_part="unknown-linux-gnu" ;;
        Darwin) os_part="apple-darwin" ;;
        MINGW*|MSYS*|CYGWIN*) os_part="pc-windows-msvc" ;;
        *) error "Unsupported OS: $os" ;;
    esac

    case "$arch" in
        x86_64|amd64)  arch_part="x86_64" ;;
        arm64|aarch64) arch_part="aarch64" ;;
        *) error "Unsupported architecture: $arch" ;;
    esac

    if [ "$os_part" = "pc-windows-msvc" ] && [ "$arch_part" != "x86_64" ]; then
        error "Windows builds are published for x86_64 only"
    fi
    if [ "$os_part" = "apple-darwin" ] && [ "$arch_part" != "aarch64" ]; then
        error "macOS builds are published for Apple Silicon only"
    fi

    OS="$os_part"
    TARGET="${arch_part}-${os_part}"
    if [ "$os_part" = "pc-windows-msvc" ]; then
        ARCHIVE_EXT="zip"
        EXE=".exe"
    else
        ARCHIVE_EXT="tar.gz"
        EXE=""
    fi
    BIN_NAME="docent${EXE}"
    # The name before the rename: older releases' archives hold it, and
    # older installs left it as a second name, taken out now.
    OLD_NAME="smartloop${EXE}"
}

# Latest release tag, read straight off the redirect so no JSON parser and no
# API rate limit are involved.  A repo with no releases redirects to
# /releases instead of /releases/tag/vX.Y.Z, so require the /tag/ segment
# rather than handing the caller back a URL as if it were a version.
latest_version() {
    local url
    url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' \
        "https://github.com/${REPO}/releases/latest")" || return 1

    case "$url" in
        */tag/v*) printf '%s\n' "${url##*/tag/v}" ;;
        *) return 1 ;;
    esac
}

verify_checksum() {
    local archive="$1" sums="$2" actual expected

    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$archive" | awk '{print $1}')"
    elif command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$archive" | awk '{print $1}')"
    else
        say "${MUTED}No sha256 tool found; skipping checksum verification${NC}"
        return 0
    fi

    expected="$(grep " $(basename "$archive")\$" "$sums" | awk '{print $1}')"
    [ -n "$expected" ] || error "No checksum published for $(basename "$archive")"
    [ "$actual" = "$expected" ] || error "Checksum mismatch for $(basename "$archive")"
}

# Integer arithmetic only -- the reference installer shells out to bc for this,
# but bc is absent from many minimal images and one decimal place does not
# warrant the dependency.
format_bytes() {
    local n="$1"
    if [ "$n" -ge 1073741824 ]; then
        printf '%d.%d GB' "$(( n / 1073741824 ))" "$(( (n % 1073741824) * 10 / 1073741824 ))"
    elif [ "$n" -ge 1048576 ]; then
        printf '%d.%d MB' "$(( n / 1048576 ))" "$(( (n % 1048576) * 10 / 1048576 ))"
    else
        printf '%d KB' "$(( n / 1024 ))"
    fi
}

# progress_bar -- adapted from progress-bar.sh by Edouard Lopez
# https://github.com/edouard-lopez/progress-bar.sh -- MIT License
progress_bar() {
    local bytes="$1" length="$2" label="${3:-Downloading}"
    [ "$length" -gt 0 ] || return 0

    local columns space_reserved=6
    columns="$(tput cols 2>/dev/null || echo 80)"
    local space_available=$(( columns - space_reserved ))
    [ "$space_available" -lt 10 ] && space_available=10

    local percent=$(( bytes * 100 / length ))
    [ "$percent" -gt 100 ] && percent=100

    local filled=$(( percent * space_available / 100 ))

    local bar="" i=0
    while [ "$i" -lt "$filled" ]; do bar="${bar}▇"; i=$((i + 1)); done
    while [ "$i" -lt "$space_available" ]; do bar="${bar} "; i=$((i + 1)); done

    local dl_str total_str
    dl_str="$(format_bytes "$bytes")"
    total_str="$(format_bytes "$length")"

    # Two-line display: label on line 1, bar on line 2
    printf "\r\033[K${MUTED}%s  %s / %s${NC}\n\r\033[K%s| %3d%%\033[1A\r" \
        "$label" "$dl_str" "$total_str" "$bar" "$percent"
}

end_progress() {
    # Move the cursor past the two-line progress display and restore it
    printf "\n\n\033[?25h"
}

download_with_progress() {
    local url="$1" output="$2" label="${3:-Downloading}"
    local length=0 bytes=0

    length="$(curl -sI -L "$url" | grep -i content-length | tail -1 | awk '{print $2}' | tr -d '\r')"
    length="${length:-0}"

    if [ "$length" -gt 0 ] && [ -t 2 ]; then
        printf "\033[?25l\n"
        curl -sL "$url" -o "$output" &
        local curl_pid=$!

        while kill -0 "$curl_pid" 2>/dev/null; do
            if [ -f "$output" ]; then
                bytes="$(wc -c < "$output" 2>/dev/null | tr -d ' ')" || true
                bytes="${bytes:-0}"
                progress_bar "$bytes" "$length" "$label"
            fi
            sleep 0.1
        done

        local ret=0
        wait "$curl_pid" || ret=$?
        progress_bar "$length" "$length" "$label"
        end_progress
        [ "$ret" -eq 0 ] || error "Download failed: $url"
    else
        curl -fL --progress-bar "$url" -o "$output" || error "Download failed: $url"
    fi
}

# Where the binary lands.  A Rust toolchain already has $CARGO_HOME/bin on
# PATH, so installing there leaves nothing to configure.  Otherwise use
# ~/.local/bin, the conventional home for user-installed binaries, and put it
# on PATH below if it is not there already.
default_install_dir() {
    local cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
    if [ -d "$cargo_bin" ] && [ -w "$cargo_bin" ]; then
        printf '%s\n' "$cargo_bin"
    else
        printf '%s\n' "$HOME/.local/bin"
    fi
}

add_to_path() {
    local config_file="$1" command="$2"

    # Idempotent: re-running the installer must not stack duplicate exports.
    if grep -Fxq "$command" "$config_file" 2>/dev/null; then
        return 0
    fi

    if [ -w "$config_file" ]; then
        printf '\n# docent\n%s\n' "$command" >> "$config_file"
        say "${MUTED}Added ${NC}docent${MUTED} to \$PATH in ${NC}${config_file}"
    else
        say "${MUTED}Manually add to ${NC}${config_file}${MUTED}:${NC}"
        say "  $command"
    fi
}

# Nothing this script does can change the PATH of the shell that invoked it --
# piped into bash, it is a child process -- so persist the change in the rc
# file the user's shell reads at startup instead.
setup_path() {
    local dir="$1" current_shell config_files path_command config_file="" f

    on_path "$dir" && return 0

    current_shell="$(basename "${SHELL:-bash}")"

    case "$current_shell" in
        fish)
            config_files="$HOME/.config/fish/config.fish"
            path_command="fish_add_path $dir"
            ;;
        zsh)
            config_files="${ZDOTDIR:-$HOME}/.zshrc"
            path_command="export PATH=\"${dir}:\$PATH\""
            ;;
        bash)
            config_files="$HOME/.bashrc $HOME/.bash_profile $HOME/.profile"
            path_command="export PATH=\"${dir}:\$PATH\""
            ;;
        *)
            config_files="$HOME/.bashrc $HOME/.profile"
            path_command="export PATH=\"${dir}:\$PATH\""
            ;;
    esac

    for f in $config_files; do
        if [ -f "$f" ]; then
            config_file="$f"
            break
        fi
    done

    # No rc file yet (common for freshly created server users): create the
    # first candidate rather than leaving docent off PATH.
    if [ -z "$config_file" ]; then
        config_file="${config_files%% *}"
        if ! { mkdir -p "$(dirname "$config_file")" && touch "$config_file"; } 2>/dev/null; then
            say "${MUTED}Could not create ${NC}${config_file}${MUTED}. Manually add to your shell config:${NC}"
            say "  $path_command"
            return 0
        fi
        # A bash login shell (SSH) reads ~/.profile, not ~/.bashrc; with
        # neither present, add a ~/.profile that sources the new ~/.bashrc.
        if [ "$config_file" = "$HOME/.bashrc" ] && [ ! -e "$HOME/.bash_profile" ] && [ ! -e "$HOME/.bash_login" ] && [ ! -e "$HOME/.profile" ]; then
            printf '[ -f "$HOME/.bashrc" ] && . "$HOME/.bashrc"\n' > "$HOME/.profile"
        fi
    fi

    add_to_path "$config_file" "$path_command"
}

# Lantern, which the archive carries: it installs itself for the user, keeps a
# newer one another app brought, and starts at login. Without a desktop there
# is no tray, and docent runs the agent itself.
install_lantern() {
    local lantern="$1/lantern${EXE}" out
    [ -f "$lantern" ] && [ -z "${SMARTLOOP_NO_LANTERN:-}" ] || return 0
    case "$OS" in
        unknown-linux-gnu) [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ] || return 0 ;;
        *) [ -z "${SSH_CONNECTION:-}" ] || return 0 ;;
    esac
    chmod 755 "$lantern"
    # docent works without it, so it never fails the install.
    if out="$("$lantern" install 2>&1)"; then
        say "${MUTED}Lantern runs the agent from the system tray${NC}"
    else
        say "${MUTED}Lantern, the tray app, was not installed: ${out}${NC}"
    fi
}

print_banner() {
    say ""
    if [ -n "$LOGO" ]; then
        say "  \033[38;5;205m█▀█${NC}"
        say "\033[38;5;205m▀█████▀${NC}  ${PINK}█▀▀▀▄ ▄▀▀▀▄ ▄▀▀▀▀ █▀▀▀▀ █▄  █ ▀▀█▀▀${NC}"
        say " \033[38;5;205m█\033[38;5;220m█\033[38;5;205m█\033[38;5;220m█\033[38;5;205m█${NC}   ${PINK}█   █ █   █ █     █▀▀▀  █ ▀▄█   █${NC}  ${MUTED}by Smartloop${NC}"
        say " \033[38;5;205m█\033[38;5;220;48;5;205m▀\033[38;5;205m█\033[38;5;220;48;5;205m▀\033[38;5;205m█${NC}   ${PINK}▀▀▀▀   ▀▀▀   ▀▀▀▀ ▀▀▀▀▀ ▀   ▀   ▀${NC}"
        say "\033[38;5;205m▀▀▀▀▀▀▀${NC}"
    else
        say "█▀▀▀▄ ▄▀▀▀▄ ▄▀▀▀▀ █▀▀▀▀ █▄  █ ▀▀█▀▀"
        say "█   █ █   █ █     █▀▀▀  █ ▀▄█   █  by Smartloop"
        say "▀▀▀▀   ▀▀▀   ▀▀▀▀ ▀▀▀▀▀ ▀   ▀   ▀"
    fi
    say "${MUTED}Frontier quality. Local first.${NC}"
    say ""
    say "${MUTED}Version: ${NC}${VERSION}"
    say ""

    if on_path "$INSTALL_DIR"; then
        say "${MUTED}To get started:${NC}"
        say ""
        say "  docent                  ${MUTED}# Start chatting${NC}"
    else
        say "${MUTED}To get started, restart your terminal or run:${NC}"
        say ""
        case "$(basename "${SHELL:-bash}")" in
            fish) say "  source ~/.config/fish/config.fish" ;;
            zsh)  say "  source ${ZDOTDIR:-$HOME}/.zshrc" ;;
            *)    say "  source ~/.bashrc" ;;
        esac
        say ""
        say "${MUTED}Then run:${NC}"
        say ""
        say "  docent                  ${MUTED}# Start chatting${NC}"
    fi

    say ""
    say "${MUTED}For more information visit ${NC}https://smartloop.ai/docs/intro/"
    say ""
}

install_docent() {
    need curl
    need tar

    say "${MUTED}Reading package lists...${NC}"
    detect_target
    say "${MUTED}Reading package lists... Done${NC}"

    VERSION="${SMARTLOOP_CLI_VERSION:-$(latest_version || true)}"
    [ -n "$VERSION" ] || error "Could not determine the latest release; set SMARTLOOP_CLI_VERSION"
    VERSION="${VERSION#v}"

    INSTALL_DIR="${SMARTLOOP_CLI_INSTALL_DIR:-$(default_install_dir)}"

    local base_url="https://github.com/${REPO}/releases/download/v${VERSION}"

    say "${MUTED}The following NEW packages will be installed:${NC}"
    say "  ${BOLD}docent${NC} ${MUTED}(${VERSION}, ${TARGET})${NC}"

    TMP_DIR="$(mktemp -d)"

    curl -fsSL "${base_url}/SHA256SUMS" -o "${TMP_DIR}/SHA256SUMS" \
        || error "Could not download SHA256SUMS"
    # Releases before the rename ship `smartloop-*` archives holding a
    # `smartloop` binary.
    local name="docent-${VERSION}-${TARGET}" packed="$BIN_NAME"
    if ! grep -q " ${name}.${ARCHIVE_EXT}\$" "${TMP_DIR}/SHA256SUMS"; then
        name="smartloop-${VERSION}-${TARGET}"
        packed="$OLD_NAME"
    fi
    local archive="${name}.${ARCHIVE_EXT}"

    say "${MUTED}[1/3] Downloading docent (${VERSION})${NC}"
    download_with_progress "${base_url}/${archive}" "${TMP_DIR}/${archive}" \
        "Get:1 docent ${VERSION}"
    verify_checksum "${TMP_DIR}/${archive}" "${TMP_DIR}/SHA256SUMS"

    say "${MUTED}[2/3] Unpacking docent (${VERSION})${NC}"
    if [ "$ARCHIVE_EXT" = "zip" ]; then
        need unzip
        unzip -q "${TMP_DIR}/${archive}" -d "$TMP_DIR"
    else
        tar -xzf "${TMP_DIR}/${archive}" -C "$TMP_DIR"
    fi

    say "${MUTED}[3/3] Setting up docent (${VERSION})${NC}"
    mkdir -p "$INSTALL_DIR"
    # Installs before the rename have `docent` as a link to `smartloop`:
    # remove it rather than write through it.
    rm -f "${INSTALL_DIR}/${BIN_NAME}"
    if [ "$packed" != "$BIN_NAME" ]; then
        mv "${TMP_DIR}/${name}/${packed}" "${TMP_DIR}/${name}/${BIN_NAME}"
    fi
    if [ -d "${TMP_DIR}/${name}/lib" ]; then
        # Linux builds carry the Vulkan loader in lib/, found next to the real
        # binary, so the folder lives in its own place and the bin directory
        # gets symlinks.
        local data_dir="${XDG_DATA_HOME:-$HOME/.local/share}/docent"
        local payload="${data_dir}/${VERSION}"
        mkdir -p "$data_dir"
        rm -rf "$payload"
        cp -R "${TMP_DIR}/${name}" "$payload"
        # Lantern installs itself elsewhere, below.
        rm -f "${payload}/lantern"
        chmod 755 "${payload}/${BIN_NAME}"
        ln -sf "${payload}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
        # Earlier versions' folders are no longer referenced.
        for old in "$data_dir"/*; do
            [ "$old" = "$payload" ] || rm -rf "$old"
        done
        # As is the folder from before the rename.
        rm -rf "${XDG_DATA_HOME:-$HOME/.local/share}/smartloop"
    else
        install -m 755 "${TMP_DIR}/${name}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}" 2>/dev/null \
            || { cp "${TMP_DIR}/${name}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}" \
                 && chmod 755 "${INSTALL_DIR}/${BIN_NAME}"; }
    fi

    # Put the bin directory on PATH before verifying: if verification fails
    # for a fixable reason (a missing system library), `docent` should still
    # be found once the user fixes it, not fail a second time with "command
    # not found". (Windows is handled after the DLLs are copied, below.)
    if [ "$OS" != "pc-windows-msvc" ]; then
        say "${MUTED}Processing triggers for docent (${VERSION}) ...${NC}"
        setup_path "$INSTALL_DIR"
    fi

    local verify_out
    if ! verify_out="$("${INSTALL_DIR}/${BIN_NAME}" --version 2>&1)"; then
        say "${verify_out}" >&2
        # Name what is missing rather than leave the user to run ldd: a
        # minimal image can lack a system library the binary links. ldd the
        # real file, not the symlink, or $ORIGIN/lib (the bundled libraries)
        # resolves against the bin directory and they show as missing too.
        if [ "$OS" = "unknown-linux-gnu" ] && command -v ldd >/dev/null 2>&1; then
            local real missing
            real="$(readlink -f "${INSTALL_DIR}/${BIN_NAME}" 2>/dev/null || echo "${INSTALL_DIR}/${BIN_NAME}")"
            missing="$(ldd "$real" 2>/dev/null | awk '/not found/{print $1}' | tr '\n' ' ')"
            [ -z "$missing" ] || say "${MUTED}Missing shared libraries:${NC} ${missing}" >&2
        fi
        error "Installation verification failed: 'docent --version' did not succeed"
    fi

    # The `smartloop` name an older install left, a link or a copy, goes.
    rm -f "${INSTALL_DIR}/${OLD_NAME}"
    if [ "$OS" = "pc-windows-msvc" ]; then
        cp "${TMP_DIR}/${name}"/*.dll "$INSTALL_DIR"/ 2>/dev/null || true
    fi

    say "${GREEN}Installed${NC} ${INSTALL_DIR}/${BIN_NAME}"
    install_lantern "${TMP_DIR}/${name}"

    if [ "$OS" = "pc-windows-msvc" ]; then
        say "${MUTED}Processing triggers for docent (${VERSION}) ...${NC}"
        # No POSIX rc file to edit under MSYS/Cygwin; install.ps1 sets the real
        # Windows user PATH.
        on_path "$INSTALL_DIR" || {
            say "${MUTED}Add the following to your PATH:${NC}"
            say "  ${BOLD}${INSTALL_DIR}${NC}"
        }
    fi

    print_banner
}

install_docent
