#!/usr/bin/env python3
"""Copy the example agents, skills, commands, plugin and MCP server into the
eix config directory. Nothing is overwritten unless --force is given.

    ./examples/install.py              # into ${EIX_CONFIG_DIR:-~/.config/eix}
    ./examples/install.py --force      # replace existing files
    ./examples/install.py --dry-run    # print what would happen
"""

import os
import shutil
import sys
from pathlib import Path

USAGE = """\
Copy the example agents, skills, commands, plugin and MCP server into the
eix config directory. Nothing is overwritten unless --force is given.

    ./examples/install.py              # into ${EIX_CONFIG_DIR:-~/.config/eix}
    ./examples/install.py --force      # replace existing files
    ./examples/install.py --dry-run    # print what would happen
"""


def parse_args(argv):
    force = False
    dry_run = False
    for arg in argv:
        if arg == "--force":
            force = True
        elif arg == "--dry-run":
            dry_run = True
        elif arg in ("-h", "--help"):
            print(USAGE.rstrip())
            raise SystemExit(0)
        else:
            print(f"unknown argument: {arg}", file=sys.stderr)
            raise SystemExit(2)
    return force, dry_run


def config_dir():
    """The directory the daemon reads, matching `eix_core::config::config_dir`."""
    override = os.environ.get("EIX_CONFIG_DIR")
    if override:
        return Path(override)
    base = os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config"
    return Path(base) / "eix"


def copy_tree(src, dst, force, dry_run):
    if not src.is_dir():
        return
    for file in sorted(src.rglob("*")):
        if not file.is_file():
            continue
        rel = file.relative_to(src)
        # `config.toml` next to an example is a fragment to append by hand, not
        # a file to copy: copying it would overwrite the user's real config.
        if rel.name == "config.toml":
            continue
        out = dst / rel
        if out.exists() and not force:
            print(f"skip    {out} (exists; use --force)")
            continue
        if dry_run:
            print(f"copy    {out}")
            continue
        out.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(file, out)
        print(f"copy    {out}")


def main(argv):
    force, dry_run = parse_args(argv)
    here = Path(__file__).resolve().parent
    target = config_dir()
    print(f"target  {target}")

    copy_tree(here / "agents", target / "agents", force, dry_run)
    copy_tree(here / "skills", target / "skills", force, dry_run)
    copy_tree(here / "commands", target / "commands", force, dry_run)
    copy_tree(
        here / "plugins/repo-guard", target / "plugins/repo-guard", force, dry_run
    )
    copy_tree(
        here / "mcp/workspace-notes", target / "mcp/workspace-notes", force, dry_run
    )

    if not dry_run:
        for script in (
            target / "plugins/repo-guard/plugin.py",
            target / "mcp/workspace-notes/server.py",
        ):
            if script.exists():
                script.chmod(script.stat().st_mode | 0o111)

    print(f"""
Files are in place. Two config blocks still have to be added to
{target}/config.toml (they are in this repository, ready to append):

  cat {here}/plugins/repo-guard/config.toml >> {target}/config.toml
  cat {here}/mcp/workspace-notes/config.toml >> {target}/config.toml

Then reload the daemon and check what loaded:

  eix plugin test {target}/plugins/repo-guard
  eix doctor""")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
