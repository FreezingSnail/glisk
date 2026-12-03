#!/bin/sh
# Launch the disposable two-frame Ghostty diagnostic in a new Ghostty window.
#
#   spike/frames/live.sh
#
# The window runs spike/frames/target/release/ghostty-frames under a typescript
# recorder. Results land in target/diag/:
#   frames.log        program log (commands + exact replies, escaped)
#   session.typescript raw terminal I/O, including replies (-k)
#   exit-status       child exit code
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$root"

cargo build --release --manifest-path spike/frames/Cargo.toml
mkdir -p target/diag
rm -f target/diag/frames.log target/diag/session.typescript target/diag/exit-status

cat >target/diag/run.sh <<EOF
#!/bin/sh
cd '$root'
script -qk target/diag/session.typescript \\
  spike/frames/target/release/ghostty-frames target/diag/frames.log
echo \$? > target/diag/exit-status
EOF
chmod +x target/diag/run.sh

open -na Ghostty --args -e "$root/target/diag/run.sh"
