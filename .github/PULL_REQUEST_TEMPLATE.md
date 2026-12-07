Provides a pinned Subtensor Wasm fork runner using Chopsticks, with source-state caching and bounded read-only RPC acquisition. Each intervening block is executed; final state, forecast price, source/runtime hashes, timings and assumptions are exported in the dtaostats JSON format. Optional public reference positions are queried through the runtime stake API to measure actual stake and combined price returns.

Validation: eight decoder/provider/accounting tests and Docker build. See `VALIDATION.md` for end-to-end execution evidence and measured limitations. Runtime 497/498 custom BLS imports trap if invoked; no successful cryptographic result is mocked. Four-week performance has not been established. Analytical full-liquidation metrics remain distinct from runtime transitions, and unsupported legacy dissolution excess remains unavailable.

Submission identity and exact committed revision: see `coldev.json` and the on-chain commitment. Please evaluate the originally committed revision.
