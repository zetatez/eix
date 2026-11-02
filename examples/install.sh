#!/usr/bin/env bash
# Copy the example agents, skills, commands, plugin and MCP server into the eix
# config directory. Nothing is overwritten unless --force is given.
#
#   ./examples/install.sh              # into ${EIX_CONFIG_DIR:-~/.config/eix}
#   ./examples/install.sh --force      # replace existing files
#   ./examples/install.sh --dry-run    # print what would happen
set -euo pipefail

force=0
dry_run=0
for arg in "$@"; do
	case "$arg" in
	--force) force=1 ;;
	--dry-run) dry_run=1 ;;
	-h | --help)
		sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'
		exit 0
		;;
	*)
		echo "unknown argument: $arg" >&2
		exit 2
		;;
	esac
done

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
target="${EIX_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/eix}"

copy_tree() {
	local src="$1" dst="$2"
	[[ -d "$src" ]] || return 0
	while IFS= read -r -d '' file; do
		local rel="${file#"$src"/}"
		local out="$dst/$rel"
		# `config.toml` next to an example is a fragment to append by hand, not a
		# file to copy: copying it would overwrite the user's real config.
		if [[ "$(basename "$rel")" == "config.toml" ]]; then
			continue
		fi
		if [[ -e "$out" && $force -eq 0 ]]; then
			echo "skip    $out (exists; use --force)"
			continue
		fi
		if [[ $dry_run -eq 1 ]]; then
			echo "copy    $out"
			continue
		fi
		mkdir -p "$(dirname "$out")"
		cp "$file" "$out"
		echo "copy    $out"
	done < <(find "$src" -type f -print0 | sort -z)
}

echo "target  $target"
copy_tree "$here/agents" "$target/agents"
copy_tree "$here/skills" "$target/skills"
copy_tree "$here/commands" "$target/cmds"
copy_tree "$here/plugins/repo-guard" "$target/plugins/repo-guard"
copy_tree "$here/mcp/workspace-notes" "$target/mcp/workspace-notes"

if [[ $dry_run -eq 0 ]]; then
	chmod +x "$target/plugins/repo-guard/plugin.py" 2>/dev/null || true
	chmod +x "$target/mcp/workspace-notes/server.py" 2>/dev/null || true
fi

cat <<EOF

Files are in place. Two config blocks still have to be added to
$target/config.toml (they are in this repository, ready to append):

  cat $here/plugins/repo-guard/config.toml >> $target/config.toml
  cat $here/mcp/workspace-notes/config.toml >> $target/config.toml

Then reload the daemon and check what loaded:

  eix plugin test $target/plugins/repo-guard
  eix doctor
EOF
