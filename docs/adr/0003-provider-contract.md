# 3. The provider contract

**Push, then return.** `Provider::stream` pushes events into a bounded channel as they arrive and returns the assembled `Completion` at the end. A slow consumer slows the provider; a dropped receiver aborts the answer, so nobody pays for tokens no one reads.

**One assembler.** Adapters only translate their wire format into `Assembler` calls. Joining fragments, keeping concurrent tool calls apart and dropping calls from broken streams happen once, there.

**A broken stream is a result, not an error.** It returns `StopReason::Aborted` with the text received so far and no tool calls, not even finished ones. `ProviderError` is for requests that produced no answer.

**Invalid tool arguments are kept** as a JSON string, so the turn loop's validation can return the problem to the model (FR-1.2).

**The conformance suite** is `crates/harness-ai/tests/conformance`. An adapter supplies a provider per scenario; the suite is itself tested against deliberately broken providers.

**Two wire formats, one provider type.** `HttpProvider` covers every endpoint. `openai.rs` and `anthropic.rs` only build request bodies and decode events. A new provider that speaks either format is a configuration entry.

**Keys** come from the environment variable an endpoint names, are never printed, and are sent only over HTTPS or to this machine. Redirects are not followed.

**Switching models.** Stored history is never changed; `compile` derives what is sent. It removes other models' reasoning, as FR-2.5 asks, and passes a model's own messages back exactly, because recent Claude models reject a conversation whose earlier content changed.

**What is recorded.** `cargo run -p harness-ai --example record` saves real answers. The cut-off scenario is derived by truncating a real recording and the rate limit is a bare 429. `tests/adapters.rs` uses hand-written traffic based on each provider's documentation, so it shows that we read the documentation consistently, not that the provider behaves that way. The `UNRECORDED` list in `tests/recorded.rs` names the recordings that do not exist yet, and the test fails if that list is wrong in either direction.

**Local discovery.** `discover` finds servers and describes their models, but nothing calls it yet. Registering them in a running session (FR-2.4) comes with the interfaces (phase 7). Until then, a local server is a configuration entry.
