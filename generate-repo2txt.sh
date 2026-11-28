#!/bin/sh
set -eu

cat <<'REPO2TXT_EOF' > repo2txt.sh
#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="${1:-.}"
OUT_FILE="${2:-repo.txt}"
MAX_FILE_BYTES="${MAX_FILE_BYTES:-524288}" # 512 KiB per-file limit

if [[ ! -d "$ROOT_DIR" ]]; then
	echo "Error: directory not found: $ROOT_DIR" >&2
	exit 1
fi

ROOT_ABS="$(realpath "$ROOT_DIR")"
OUT_ABS="$(realpath -m "$OUT_FILE")"

tmp_body="$(mktemp)"
tmp_final="$(mktemp)"
trap 'rm -f "$tmp_body" "$tmp_final"' EXIT

collect_files() {
	if command -v git >/dev/null 2>&1 && git -C "$ROOT_ABS" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
		git -C "$ROOT_ABS" ls-files --cached --others --exclude-standard -z
	else
		(
			cd "$ROOT_ABS"
			find . \
				\( -name .git -o -name target -o -name node_modules -o -name dist -o -name build -o -name __pycache__ \) -prune \
				-o -type f -print0
		)
	fi
}

mapfile -d '' -t raw_files < <(collect_files | LC_ALL=C sort -z)

included_count=0
skipped_count=0
included_paths=()

for rel in "${raw_files[@]}"; do
	rel="${rel#./}"
	[[ -z "$rel" ]] && continue

	full="$ROOT_ABS/$rel"
	[[ -f "$full" && ! -L "$full" ]] || continue

	real_file="$(realpath "$full")"
	if [[ "$real_file" == "$OUT_ABS" ]]; then
		continue
	fi

	# Skip noisy lockfiles and self
	case "$(basename "$rel")" in
	Cargo.lock | package-lock.json | yarn.lock | pnpm-lock.yaml | repo2txt.sh | generate-repo2txt.sh)
		skipped_count=$((skipped_count + 1))
		continue
		;;
	esac

	size="$(stat -c%s "$full")"
	if ((size > MAX_FILE_BYTES)); then
		printf 'Skipping large file (%s bytes): %s\n' "$size" "$rel" >&2
		skipped_count=$((skipped_count + 1))
		continue
	fi

	# Skip binary files (non-empty files containing NUL bytes)
	if [[ -s "$full" ]] && ! grep -Iq '' "$full"; then
		skipped_count=$((skipped_count + 1))
		continue
	fi

	included_paths+=("$rel")
	included_count=$((included_count + 1))

	{
		printf -- '--- START OF FILE %s ---\n' "$rel"
		cat "$full"
		if [[ -s "$full" ]] && [[ "$(tail -c1 "$full" | wc -l)" -eq 0 ]]; then
			printf '\n'
		fi
		printf -- '--- END OF FILE %s ---\n\n' "$rel"
	} >>"$tmp_body"
done

{
	printf '# Repository Dump: %s\n' "$(basename "$ROOT_ABS")"
	printf '# Generated: %s\n' "$(date -Iseconds)"
	printf '# Files included: %d (skipped: %d)\n\n' "$included_count" "$skipped_count"
	printf '## File List\n'
	for p in "${included_paths[@]}"; do
		printf '  %s\n' "$p"
	done
	printf '\n'
	cat "$tmp_body"
} >"$tmp_final"

mv "$tmp_final" "$OUT_ABS"
printf 'Wrote %d files to %s (skipped %d files)\n' "$included_count" "$OUT_FILE" "$skipped_count" >&2
REPO2TXT_EOF

chmod +x repo2txt.sh
printf 'Created executable repo2txt.sh\n'