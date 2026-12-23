# Rizy

- `Rizy — product requirements document.md` is the specification. It is 95 KB: grep for the FR number you are working on and read that section, plus "Design rules" and "Architecture" when adding a crate. Build in the order of its delivery plan.
- A task covers a failing test and the code that makes it pass. Hooks run clippy and tests when a task completes and when a turn ends, so a task that only adds failing tests cannot be completed. Show the test failing first in the task's output.
- The hooks run cargo offline. After changing dependencies, run `cargo fetch`.
- `drugbank_full_database.xml` and `archive/` (a cleaned CSV derived from it) are DrugBank data under DrugBank's licence and are not in git, so a changed file can't be restored. Don't copy records from them into tests, fixtures, docs or commits; use made-up records.
- The Bash tool's sandbox blocks nested user namespaces, so `bwrap` and `unshare` fail there. Sandbox tests (FR-6), and `.claude/hooks/check.py` itself, only work when run by the hooks or by the user.
- Inside the sandbox, `git status` lists placeholder dotfiles (`.bashrc`, `.mcp.json`, ...) that do not exist. Stage files by name, not with `git add -A`.
