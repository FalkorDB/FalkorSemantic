#!/bin/bash
# Pull updated code at session start

# Archon runs its agents in worktrees under ~/.archon/workspaces. Its own stages and CI
# build and test there, so this hook is only for interactive sessions.
case "$CLAUDE_PROJECT_DIR" in
    */.archon/workspaces/*) exit 0 ;;
esac

echo "Pulling latest changes..." >&2

cd "$CLAUDE_PROJECT_DIR" || exit 1

# Pull latest changes from current branch
git pull origin "$(git rev-parse --abbrev-ref HEAD)" 2>&1 || {
    echo "Git pull failed, but continuing..." >&2
}

echo "Repository updated" >&2
exit 0
