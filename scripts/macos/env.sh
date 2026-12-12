# shellcheck shell=bash
# Source before running Cargo on an Apple Silicon Mac with Homebrew Opus.
export PATH="$HOME/.cargo/bin:$PATH"
export OPUS_LIB_STATIC=true
OPUS_LIB_DIR="${OPUS_LIB_DIR:-$(brew --prefix opus)/lib}"
export OPUS_LIB_DIR
