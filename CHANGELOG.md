# Changelog

## Unreleased

- Rizy's workspace exists. There is nothing to run yet: this lays down the crate structure, content hashes, identifiers and offline test recordings that later features build on.
- Added the shared provider interface and the test suite every model provider must pass.
- Added adapters for OpenAI-compatible providers, including NVIDIA NIM and local servers, and for Anthropic. No command uses them yet. The Anthropic adapter has not been tested against the real service.
- Added `rizy route explain`, which shows which model a task would use and why, and `rizy route validate`, which finds policy rules that can never work.
- Added the agent core: it turns a prompt into model requests and tool calls, runs independent tools side by side, accepts messages while it works, can be cancelled at any point and stops before a budget is exceeded. No command uses it yet.
- When a provider is busy, the error now quotes its explanation.
- Conversations can be stored in a file and continued after a crash, with interrupted tool calls repaired and nothing stored ever rewritten. Long conversations are summarised before they outgrow the model. No command uses this yet.
- Added storage for large files addressed by content, tables that can be queried with SQL, resumable jobs, an audit log, a record of where every result came from, and a ledger of candidates that were already evaluated. No command uses these yet.
- Work can be recorded: what each model was asked and answered, which model was chosen and why, tool calls, costs and times. Recording is off unless you turn it on, stays on your machine, leaves out credentials, and old recordings are deleted by age and size. Recorded work can be graded, exported, checked against a changed harness, given to another model, or continued from any step. No command uses this yet.
- Tools run only if a sandbox works. If it cannot start, every tool call is refused, and nothing ever runs unprotected. Programs that tools start see only the files they were given, no network, no credentials and no git hooks, and have limits on time, memory and processes. You can let programs see single credentials in your own settings; by default they see none. Every call is in the audit log and, if recording is on, in the trace. This works on Linux and WSL, needs bubblewrap, and only for files on a Linux disk, not under `/mnt/c`. No command uses it yet.
- **Changed:** `rizy route` ignores a project's own `.rizy/policy.toml` until you trust the project. `rizy trust` shows what a project brings along and asks you; `--yes` agrees without asking, for scripts, and `--remove` takes it back. Trust ends when one of these files changes. In CI, run `rizy trust --yes` before `rizy route validate`, or the project's policy is not checked.
- Tools can open and replace files only in the agent's folder. Paths and links that lead out are refused, and so are private files such as `.env`. Sandboxes now need bubblewrap 0.10 or newer. No command uses this yet.
