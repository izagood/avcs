#!/usr/bin/env bash
# Fetches the TypeScript implementation that the tests compare with into reference/.
# It was removed from this repository. This is the last commit that has it.
set -euo pipefail

commit=5bb716d90e62aea5aa381d99956a40252ac8940a

cd "$(dirname "${BASH_SOURCE[0]}")/.."
if [ "$(git -C reference rev-parse --show-toplevel 2>/dev/null)" != "$PWD/reference" ]; then
  git init -q reference
fi
git -C reference fetch -q --depth 1 https://github.com/izagood/avcs.git "$commit"
git -C reference -c advice.detachedHead=false checkout -q --force "$commit"
(cd reference && npm ci --ignore-scripts --no-audit --no-fund)
