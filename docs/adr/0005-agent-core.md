# 5. The agent core

**Where tools are defined.** The `Tool` trait is in `harness-ext`, because tools are built there and it may not depend on the core. The core turns tools into what a model sees, checks arguments against their schemas and runs them.

**Events.** One bounded channel carries everything, tagged with the agent and its depth. A slow reader slows the run. `Settled` is the last event of every run and the only sign that the agent is idle.

**History is always valid.** An answer with tool calls joins the history together with one result per call, in the model's order, whatever happened to the tools. Unknown tools, bad arguments, crashes and cancelled calls all produce error results. Earlier messages, the system prompt and the tools never change, because recent models reject signed reasoning whose past was altered. The answer is announced before its tools run, so a recorder can tell what was under way if the process dies.

**What decides what happens after a turn,** first match wins:

1. Cancellation, then an error: the run ends.
2. The host's hook says stop.
3. The hook asks for another turn.
4. A steering message is waiting.
5. The answer was cut short or declined: the run ends.
6. Tool results are waiting for the model, unless every tool in the batch succeeded and called the job complete.
7. A follow-up is waiting.
8. Nothing is left: done.

The limit on turns applies to all of these. Every way to end has its own `Outcome`, and only `Done` leaves no queued messages.

**Cancellation.** One token per run reaches tools and the agents they start. The provider is told by closing its channel, so that the partial answer is kept. Tools and providers get a grace period of 5 seconds and are then dropped. A tool that blocks its thread cannot be dropped. If nobody reads the events for a whole grace period after a cancellation, later ones can be lost, `Settled` included; the `RunReport` always arrives.

**The twelve interruption points.** The plan asks for them in this phase without listing them; FR-4.2 describes them as killing the process and resuming. We read it as two tests. This phase cancels at twelve named points of a turn and checks that the conversation can go on. Killing the process at twelve points needs sessions on disk and comes with FR-4.2.

**Retries** repeat the same request on the same model, only when the provider is busy or could not be reached. A request that was sent and got no reply, or whose answer broke off, is not repeated, because it may have been paid for.

**Budgets.** What a request could cost at most is set aside before it is sent, so a limit is not passed even with several agents at once. The price is that a run stops slightly early. Both policy files' limits apply, each with its own account, so a workspace can tighten the user's budget but not loosen it. Input is estimated at 2.5 bytes per token until FR-4.3, which suits English text on current models; a limit can still be passed if the estimate is low. An answer that broke off is charged for what arrived, even if the provider counted less. Descriptors have no cache prices, so cache reads count as ordinary input and cache writes as a quarter more. Spending is kept in memory: until it is stored, a campaign's budget starts again with every new ledger. `budget_fallthrough` on a rule lets routing move to the next scope when a model's own budget is spent.

**A pin for one call covers one model request,** as FR-3.3 says ("applies to the next turn only"). After the first tool results, routing decides again. A choice for the whole task is a session override.

**Long conversations.** If a conversation has outgrown every allowed model, or the provider says it is too long, the compactor gets one chance and the request goes out once more.

**Not here yet.** The real compactor and stored sessions are in [0006](0006-sessions-and-storage.md). Local servers are still not registered at runtime (FR-2.4): the core takes a fixed list of providers, and the interfaces that assemble it come in phase 7.
