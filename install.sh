#!/bin/sh
# Installs `bribey` on Linux and macOS. Uses the prebuilt release when one exists; otherwise builds from source.
#   curl -fsSL https://raw.githubusercontent.com/tharunpista/bribey/main/install.sh | sh
# Run the same line again to update.
# BRIBEY_BASE_URL=<url>  download from here instead of the latest GitHub release (for testing)
# BRIBEY_SOURCE=<path>   build from this checkout instead of GitHub (for testing)
set -eu

REPO=https://github.com/tharunpista/bribey
tmp=
staged=

step() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
cleanup() { rm -rf "$tmp" "$staged"; }

fetch() { # file
    set -- "$base/$1" -o "$tmp/$1"
    # Only an explicit override may use anything but HTTPS.
    [ -n "${BRIBEY_BASE_URL:-}" ] || set -- --proto '=https' --tlsv1.2 "$@"
    curl -fsSL "$@" </dev/null
}

# Everything runs from main() so a truncated `curl | sh` download does nothing.
main() {
    base=${BRIBEY_BASE_URL:-$REPO/releases/latest/download}
    os=$(uname -s)
    arch=$(uname -m)
    case $arch in
        x86_64 | amd64) cpu=x86_64 ;;
        aarch64 | arm64) cpu=aarch64 ;;
        *) die "unsupported architecture: $arch" ;;
    esac
    case $os in
        Linux) target=$cpu-unknown-linux-gnu ;;
        Darwin) target=$cpu-apple-darwin ;;
        *) die "unsupported OS: $os (on Windows use install.ps1)" ;;
    esac
    asset=bribey-$target.tar.gz
    command -v curl >/dev/null 2>&1 || die "curl is required"
    command -v tar >/dev/null 2>&1 || die "tar is required"

    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    tmp=$(mktemp -d) || die "cannot create a temporary folder"

    if [ -n "${BRIBEY_SOURCE:-}" ] || ! { step "Downloading $asset" && fetch "$asset" && fetch SHA256SUMS; } 2>/dev/null; then
        install_from_source
        next_steps
        return
    fi

    step "Verifying the checksum"
    want=$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$want" ] || die "SHA256SUMS has no entry for $asset"
    if command -v sha256sum >/dev/null 2>&1; then
        got=$(sha256sum "$tmp/$asset")
    elif command -v shasum >/dev/null 2>&1; then
        got=$(shasum -a 256 "$tmp/$asset")
    else
        die "need sha256sum or shasum to verify the download"
    fi
    [ "${got%% *}" = "$want" ] || die "checksum mismatch for $asset; nothing was installed"

    dir=$HOME/.local/bin
    step "Installing to $dir"
    tar -xzf "$tmp/$asset" -C "$tmp" bribey || die "could not unpack $asset"
    mkdir -p "$dir" || die "cannot create $dir"
    # Run the new binary before it replaces a working one.
    staged=$dir/.bribey.new.$$
    cp "$tmp/bribey" "$staged" && chmod 755 "$staged" || die "cannot write to $dir"
    version=$("$staged" --version </dev/null) || die "the downloaded binary does not run on this system"
    mv -f "$staged" "$dir/bribey" || die "cannot install $dir/bribey"
    echo "$version"

    case :$PATH: in
        *:"$dir":*) ;;
        *) add_to_path ;;
    esac
    next_steps
}

# No release for this system: build the same code with Rust, installing the missing tools first.
install_from_source() {
    step "No prebuilt release for $target; building from source (about 5-10 minutes the first time)"
    command -v git >/dev/null 2>&1 || die "git is required: install git, then run this again"
    if ! command -v cargo >/dev/null 2>&1; then
        step "Installing Rust with rustup (stable, minimal)"
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable \
            || die "rustup failed; install Rust from https://rustup.rs, then run this again"
    fi
    # shellcheck disable=SC1091
    [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
    command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH; open a new terminal and run this again"
    case $os in
        Linux) command -v cc >/dev/null 2>&1 || die "a C compiler is needed: install build-essential (Debian/Ubuntu) or gcc (Fedora), then run this again" ;;
        Darwin) xcode-select -p >/dev/null 2>&1 || die "Xcode Command Line Tools are needed: run 'xcode-select --install', then run this again" ;;
    esac
    step "Building bribey (cargo install --locked, replaces an older build)"
    if [ -n "${BRIBEY_SOURCE:-}" ]; then
        cargo install --path "$BRIBEY_SOURCE/bribey-cli" --locked --force --root "$HOME/.local" || die "build failed"
    else
        cargo install --git "$REPO" bribey-cli --locked --force --root "$HOME/.local" || die "build failed"
    fi
    dir=$HOME/.local/bin
    "$dir/bribey" --version </dev/null || die "the built binary does not run"
    case :$PATH: in
        *:"$dir":*) ;;
        *) add_to_path ;;
    esac
}

next_steps() {
    step "Done. Open a new terminal, then run:"
    echo "1. Run:        bribey"
    echo "2. Set up:     bribey setup"
    echo "3. Add a key:  bribey key set NAME"
    echo "4. Docs:       $REPO#readme"
    echo "5. Update:     run the install line again"
    echo "6. Uninstall:  rm ~/.local/bin/bribey   (settings stay in ~/.config/bribey)"
}

add_to_path() {
    # shellcheck disable=SC2016  # $HOME and $PATH must reach the profile unexpanded
    line='export PATH="$HOME/.local/bin:$PATH"'
    case ${SHELL:-} in
        */zsh) profile=${ZDOTDIR:-$HOME}/.zshrc ;;
        */bash) if [ "$os" = Darwin ]; then profile=$HOME/.bash_profile; else profile=$HOME/.bashrc; fi ;;
        */fish)
            profile=$HOME/.config/fish/conf.d/bribey.fish
            # shellcheck disable=SC2016
            line='set -gx PATH $HOME/.local/bin $PATH'
            mkdir -p "${profile%/*}"
            ;;
        *) profile=$HOME/.profile ;;
    esac
    if ! grep -qxF "$line" "$profile" 2>/dev/null; then
        printf '\n%s\n' "$line" >>"$profile" || die "installed, but could not add $HOME/.local/bin to PATH in $profile"
    fi
    step "$profile adds ~/.local/bin to PATH. Open a new terminal to use 'bribey'."
}

main "$@"
