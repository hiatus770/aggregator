#!/bin/sh
# Build ag and link it into the user's bin directory. No sudo or shell-profile edits.
set -eu
umask 077

AG_INSTALL_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
AG_INSTALL_BIN_DIR="${HOME:?HOME is unset}/.local/bin"
AG_INSTALL_HOME="$HOME"
AG_INSTALL_BINARY=
AG_INSTALL_INSTRUCTIONS=1
AG_INSTALL_CUSTOM_HOME=0

usage() {
    cat <<'HELP'
Usage: ./install.sh [OPTIONS]

Build the release binary and link ~/.local/bin/ag to it. Existing checkout
indexes keep working. Append a two-line tool note to global agent instructions.

  --bin-dir PATH            Install into PATH instead of ~/.local/bin
  --binary PATH             Install an existing binary without building
  --instructions-home PATH  Use this home for instruction files (portable/test setup)
  --no-instructions         Only install the command
  -h, --help                Show this help

Keep the checkout: the installed command links to its binary. Re-run this
script after updating the source to rebuild it. No PATH export is needed when
~/.local/bin is already on PATH.
HELP
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --bin-dir|--binary|--instructions-home)
            if [ "$#" -lt 2 ] || [ -z "$2" ]; then
                printf 'Missing value for %s\n' "$1" >&2
                exit 2
            fi
            case "$1" in
                --bin-dir) AG_INSTALL_BIN_DIR=$2 ;;
                --binary) AG_INSTALL_BINARY=$2 ;;
                --instructions-home) AG_INSTALL_HOME=$2; AG_INSTALL_CUSTOM_HOME=1 ;;
            esac
            shift 2
            ;;
        --no-instructions) AG_INSTALL_INSTRUCTIONS=0; shift ;;
        -h|--help) usage; exit 0 ;;
        *) printf 'Unknown option: %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

if [ -z "$AG_INSTALL_BINARY" ]; then
    cargo build --release --locked --manifest-path "$AG_INSTALL_ROOT/Cargo.toml" --target-dir "$AG_INSTALL_ROOT/target"
    AG_INSTALL_BINARY="$AG_INSTALL_ROOT/target/release/ag"
fi
if [ ! -f "$AG_INSTALL_BINARY" ] || [ ! -x "$AG_INSTALL_BINARY" ]; then
    printf 'Not an executable binary: %s\n' "$AG_INSTALL_BINARY" >&2
    exit 1
fi
AG_INSTALL_BINARY=$(CDPATH= cd -- "$(dirname -- "$AG_INSTALL_BINARY")" && pwd)/$(basename -- "$AG_INSTALL_BINARY")
mkdir -p -- "$AG_INSTALL_BIN_DIR"
AG_INSTALL_BIN_DIR=$(CDPATH= cd -- "$AG_INSTALL_BIN_DIR" && pwd)
if [ "$AG_INSTALL_BINARY" = "$AG_INSTALL_BIN_DIR/ag" ]; then
    printf 'Source binary and install destination are the same: %s\n' "$AG_INSTALL_BINARY" >&2
    exit 1
fi
if [ -d "$AG_INSTALL_BIN_DIR/ag" ] && [ ! -L "$AG_INSTALL_BIN_DIR/ag" ]; then
    printf 'Cannot replace a directory: %s/ag\n' "$AG_INSTALL_BIN_DIR" >&2
    exit 1
fi
ln -sfn -- "$AG_INSTALL_BINARY" "$AG_INSTALL_BIN_DIR/ag"
printf 'Installed %s/ag -> %s\n' "$AG_INSTALL_BIN_DIR" "$AG_INSTALL_BINARY"

if [ "$AG_INSTALL_INSTRUCTIONS" -eq 0 ]; then
    exit 0
fi

AG_NOTE_ONE='The `ag` CLI indexes and searches local Claude, Codex, and Devin conversations, with paginated transcript reading.'
AG_NOTE_TWO='Run `ag --help` (and `ag <command> --help`) to learn how to search, read, refresh the index, or resume sessions.'

append_note() {
    AG_NOTE_PATH=$1
    mkdir -p -- "$(dirname -- "$AG_NOTE_PATH")"
    AG_NOTE_FIRST_MISSING=1
    AG_NOTE_SECOND_MISSING=1
    if [ -f "$AG_NOTE_PATH" ]; then
        if grep -Fqx -- "$AG_NOTE_ONE" "$AG_NOTE_PATH"; then AG_NOTE_FIRST_MISSING=0; fi
        if grep -Fqx -- "$AG_NOTE_TWO" "$AG_NOTE_PATH"; then AG_NOTE_SECOND_MISSING=0; fi
    fi
    if [ "$AG_NOTE_FIRST_MISSING" -eq 0 ] && [ "$AG_NOTE_SECOND_MISSING" -eq 0 ]; then
        printf 'Already documented: %s\n' "$AG_NOTE_PATH"
        return
    fi
    # A separator also preserves files whose existing final line lacks a newline.
    if [ -s "$AG_NOTE_PATH" ]; then printf '\n' >> "$AG_NOTE_PATH"; fi
    if [ "$AG_NOTE_FIRST_MISSING" -eq 1 ]; then printf '%s\n' "$AG_NOTE_ONE" >> "$AG_NOTE_PATH"; fi
    if [ "$AG_NOTE_SECOND_MISSING" -eq 1 ]; then printf '%s\n' "$AG_NOTE_TWO" >> "$AG_NOTE_PATH"; fi
    printf 'Documented ag: %s\n' "$AG_NOTE_PATH"
}

instruction_file() {
    AG_RULES_DIR=$1
    for AG_RULES_NAME in AGENTS.override.md AGENTS.md AGENTS.MD CLAUDE.md CLAUDE.MD; do
        if [ -f "$AG_RULES_DIR/$AG_RULES_NAME" ]; then
            printf '%s\n' "$AG_RULES_DIR/$AG_RULES_NAME"
            return
        fi
    done
    printf '%s/AGENTS.md\n' "$AG_RULES_DIR"
}

if [ "$AG_INSTALL_CUSTOM_HOME" -eq 1 ]; then
    AG_CODEX_DIR="$AG_INSTALL_HOME/.codex"
    AG_CLAUDE_DIR="$AG_INSTALL_HOME/.claude"
    AG_CONFIG_DIR="$AG_INSTALL_HOME/.config"
    AG_PI_DIR="$AG_INSTALL_HOME/.pi/agent"
    AG_COPILOT_DIR="$AG_INSTALL_HOME/.copilot"
else
    AG_CODEX_DIR="${CODEX_HOME:-$AG_INSTALL_HOME/.codex}"
    AG_CLAUDE_DIR="${CLAUDE_CONFIG_DIR:-$AG_INSTALL_HOME/.claude}"
    AG_CONFIG_DIR="${XDG_CONFIG_HOME:-$AG_INSTALL_HOME/.config}"
    AG_PI_DIR="${PI_CODING_AGENT_DIR:-$AG_INSTALL_HOME/.pi/agent}"
    AG_COPILOT_DIR="${COPILOT_HOME:-$AG_INSTALL_HOME/.copilot}"
fi

# Codex only loads the override or base AGENTS file at global scope.
if [ -f "$AG_CODEX_DIR/AGENTS.override.md" ]; then
    append_note "$AG_CODEX_DIR/AGENTS.override.md"
else
    append_note "$AG_CODEX_DIR/AGENTS.md"
fi
append_note "$AG_CLAUDE_DIR/CLAUDE.md"
append_note "$AG_CONFIG_DIR/devin/AGENTS.md"

if [ -f "$AG_CONFIG_DIR/opencode/AGENTS.md" ]; then
    append_note "$AG_CONFIG_DIR/opencode/AGENTS.md"
elif [ -d "$AG_CONFIG_DIR/opencode" ]; then
    # Don't mask OpenCode's existing Claude global-instruction fallback.
    # If that compatibility is disabled, its own global file is necessary.
    if [ "${OPENCODE_DISABLE_CLAUDE_CODE:-0}" = 1 ] || [ "${OPENCODE_DISABLE_CLAUDE_CODE_PROMPT:-0}" = 1 ]; then
        append_note "$AG_CONFIG_DIR/opencode/AGENTS.md"
    else
        printf 'OpenCode inherits the note from %s/CLAUDE.md\n' "$AG_CLAUDE_DIR"
    fi
fi
if [ -d "$AG_PI_DIR" ]; then append_note "$(instruction_file "$AG_PI_DIR")"; fi
if [ -d "$AG_COPILOT_DIR" ]; then append_note "$AG_COPILOT_DIR/copilot-instructions.md"; fi
