# Validation evidence

Verified on 2 December 2026 using Finney runtime 497 and source block **9631241**, hash `0x0a15dade93105b2b0b81a2514bf8c692819e312054baba052ab9add522ecb9ad`.

- Six decoder/provider/position-accounting tests pass.
- Docker builds using the official Node 24.21.0 image and locked npm dependencies.
- Python and native acquisition agree on every extracted field across all **131** live subnets.
- Two full runtime blocks execute, ending at **9631243**, hash `0xa97b2a62e708ff1d5da1a95e7067ecb3109d409540e6ef1c65b272cc6c2c87b6`.
- A repeated run from the same source produces the same final hash and all aggregate values.
- Timestamp advances by exactly 24 seconds over the two blocks. An existing public SN72 reference position is read through the runtime stake API at both endpoints; the initial stake is nonzero and the returned amounts decode correctly.
- The repeated run needs **zero upstream HTTP requests** and takes **11.77 seconds** including acquisition/extraction. This is a short-run measurement, not a 28-day performance result.
- The first successful execution after partially warming the source cache takes **229.67 seconds** and 315 HTTP requests. Initial network-wide neuron prefetch was separate: 32839 records, 353 HTTP requests, approximately 23.4 MB received. These costs must not be hidden in a warm-only benchmark.
- Against this two-block runtime result, the Python step-1 aggregate model's maximum relative spot-price error is **0.000250%**. That is a short-horizon comparison and does not establish four-week runtime parity.
- Unsupported runtime host imports remain traps. No successful BLS result, signature, balance, authority, weight, or intervening block is mocked or skipped.

Machine-readable evidence is in `validation/runtime-smoke.json`; the example export is `examples/dtaostats-runtime.json`. Source read cache files are excluded from Git.

## Remaining performance work

The full **201600-block** horizon has not been executed. Warm execution is currently too slow to claim the latency improvement sought by Part 3. This entry is a functioning runtime-execution baseline; a compiled native executor or a narrowly scoped runtime simulation API is the next performance step. An owned archive node improves initial state acquisition, but does not by itself solve the measured Wasm execution cost.

Reference-position returns are optional and use the runtime's stake API; without a supplied position, aggregate stake changes are not presented as an individual's yield. Historical custom dissolution excess is explicitly unavailable. Full-liquidation display metrics are analytical scenarios, not simulated holder transactions.
