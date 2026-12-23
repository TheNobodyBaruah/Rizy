# Changelog

## Unreleased

- Rizy's workspace exists. There is nothing to run yet: this lays down the crate structure, content hashes, identifiers and offline test recordings that later features build on.
- Added the shared provider interface and the test suite every model provider must pass.
- Added adapters for OpenAI-compatible providers, including NVIDIA NIM and local servers, and for Anthropic. No command uses them yet. The Anthropic adapter has not been tested against the real service.
- Added `rizy route explain`, which shows which model a task would use and why, and `rizy route validate`, which finds policy rules that can never work.
