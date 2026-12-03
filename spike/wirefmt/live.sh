#!/bin/sh
# Launch the disposable Ghostty wire-format transfer diagnostic.
#
#   spike/wirefmt/live.sh
#
# Regenerates the headless artifacts, then opens a new Ghostty instance whose
# foreground process is `wirefmt terminal`. Results land in target/wirefmt/:
#   terminal.log       every command summary, exact reply, and shm ownership
#   terminal.metrics   flat key=value metrics
#   terminal.exit      helper exit status (written by run.sh)
#
# The user's existing Ghostty windows, tmux server, and settings are untouched.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$root"

cargo build --release --offline --manifest-path spike/wirefmt/Cargo.toml
cargo run --release --offline --manifest-path spike/wirefmt/Cargo.toml -- bench \
  >target/wirefmt/bench.out

mkdir -p target/wirefmt
rm -f target/wirefmt/terminal.log target/wirefmt/terminal.metrics \
  target/wirefmt/terminal.exit

cat >target/wirefmt/run.sh <<EOF
#!/bin/sh
cd '$root'
script -qk target/wirefmt/session.typescript '$root/spike/wirefmt/target/release/wirefmt' terminal
echo \$? > '$root/target/wirefmt/terminal.exit'
EOF
chmod +x target/wirefmt/run.sh

open -na Ghostty --args -e "$root/target/wirefmt/run.sh"
