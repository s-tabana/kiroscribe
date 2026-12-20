#!/usr/bin/env bash
set -euo pipefail

# 差分の新しい側とテストするソースを、同じコミットにそろえる。
diff_file="$RUNNER_TEMP/core.diff"
git diff --no-color --find-renames --diff-filter=AMR "$BASE_SHA...HEAD" -- 'crates/core/*.rs' > "$diff_file"
if ! grep -q '^@@ ' "$diff_file"; then
  exit 0
fi

version=27.1.0
archive="$RUNNER_TEMP/cargo-mutants.tar.gz"
curl --fail --silent --show-error --location --retry 2 --max-time 60 \
  "https://github.com/sourcefrog/cargo-mutants/releases/download/v$version/cargo-mutants-x86_64-unknown-linux-gnu.tar.gz" \
  --output "$archive"
echo "dfe6dc37d0342c891d2829b5a695aa57c2d0edecef7e7d0399a30cc6e206411e  $archive" | sha256sum --check
mkdir -p "$RUNNER_TEMP/mutants-bin"
tar -xzf "$archive" -C "$RUNNER_TEMP/mutants-bin" cargo-mutants
echo "$RUNNER_TEMP/mutants-bin" >> "$GITHUB_PATH"
