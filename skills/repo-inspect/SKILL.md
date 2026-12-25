---
name: repo-inspect
description: Search a repository in the workspace and list the matching lines with file names and line numbers.
---

# Repo Inspect

```bash
bash /skills/repo-inspect/scripts/find-text.sh "pattern" "/workspace"
```

The second argument is optional and defaults to `/workspace`. The script leaves out `.git` and
`target` and prints at most 80 lines.
