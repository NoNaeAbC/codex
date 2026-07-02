#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
target_dir="${1:-$repo_root/target}"
budget_bytes="${TARGET_BUDGET_BYTES:-32212254720}"

size_bytes() {
  du -sb "$1" | awk '{print $1}'
}

print_size() {
  du -sh "$1" | awk '{print $1}'
}

prune_path() {
  local path="$1"
  if [[ -e "$path" ]]; then
    rm -rf "$path"
    printf 'pruned %s\n' "$path"
  fi
}

if [[ ! -d "$target_dir" ]]; then
  printf 'target directory not found: %s\n' "$target_dir" >&2
  exit 1
fi

current_bytes="$(size_bytes "$target_dir")"
printf 'target size before: %s (%s bytes)\n' "$(print_size "$target_dir")" "$current_bytes"

if (( current_bytes <= budget_bytes )); then
  printf 'target is already within budget\n'
  exit 0
fi

prune_order=(
  "$target_dir/debug/incremental"
  "$target_dir/release/incremental"
  "$target_dir/debug/deps"
  "$target_dir/release/deps"
  "$target_dir/debug/.fingerprint"
  "$target_dir/release/.fingerprint"
  "$target_dir/debug/build"
  "$target_dir/release/build"
  "$target_dir/debug/gn_out"
)

for path in "${prune_order[@]}"; do
  prune_path "$path"
  current_bytes="$(size_bytes "$target_dir")"
  if (( current_bytes <= budget_bytes )); then
    printf 'target size after: %s (%s bytes)\n' "$(print_size "$target_dir")" "$current_bytes"
    exit 0
  fi
done

printf 'target size after pruning: %s (%s bytes)\n' "$(print_size "$target_dir")" "$current_bytes"
if (( current_bytes > budget_bytes )); then
  printf 'target is still over budget\n' >&2
  exit 2
fi
