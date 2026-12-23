# 4. Model routing

**One decision.** `Router::resolve` returns a `Decision`, which a turn acts on and `rizy route explain` prints, so the two cannot differ (FR-3.7).

**Files.** Endpoints and models come from `providers.toml` in the user's `~/.rizy` (or `RIZY_HOME`). Policy comes from `policy.toml` there and from `.rizy/policy.toml` in the workspace, if the user trusts it ([0008](0008-sandboxes.md)). A workspace cannot define endpoints, because a cloned repository could then send prompts and keys elsewhere.

**Which rule applies.** In each file the most specific matching rule wins, then the first. The workspace's rule sets the requirements, even when a pin chose the model. A workspace rule replaces the user's rule of the same name.

**`local_only` is the exception.** It holds if any matching rule in either file has it, even a replaced one, and `allow_downgrade` does not lift it. It protects data the user's employer owns, not the user's convenience. An endpoint is local if it is on this machine or marked `local = true`.

**`max_cost_per_mtok_out`** limits the rule's own choice, auto-routing and downgrades, but not a model the user pinned.

**Additions to the documented policy form:** `prefer` under `[defaults]`, `different_family` and `budget_fallthrough` on a rule, and `stages` for the user's own stages.

**Price stands in for strength** when a stage wants the strongest model, because nothing has been measured yet. A provider that publishes no price is listed at 0 and so ranks as weakest and cheapest.

**Not here yet.** Watching the policy file and the audit log come with the interfaces and the trace store. Budgets are enforced by the core (see decision 5), and `route validate` reports a budget for a model that is not configured.
