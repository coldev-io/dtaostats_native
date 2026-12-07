# Validation evidence

## Runtime 498 upgrade validation — 7 December 2026

The extractor supports both audited runtimes 497 and 498. The v498 source is pinned to `24df82f16984c684f0380344c27c3715995cb1dd`; the v497-to-v498 diff does not change the aggregate storage fields, coinbase implementation or weighted swap math used by the extractor. The new emission-weights API is not needed because the extractor reads the five emission slots and gamma shares directly from storage.

- Source block **9671240**, hash `0xe7bf282f6153f8b58cae135ce6a00ecbf46dc256e595b04baed1bc30780e6922`, runtime **498**.
- Every initial aggregate field matches the independent Python acquisition for all **134** live subnets.
- Eight decoder/provider/accounting tests pass, including full runtime-498 fixture decoding and rejection of unaudited runtime versions.
- The Docker image rebuilds and loads both packaged schemas.

- Two actual runtime blocks execute, ending at **9671242**, hash `0x1160b2067e7824d1d49809e0f679ec59dbc3c84db9437acc0f0c3fe9e794a1f8`. A repeated run produces the identical final state and hash; timestamps advance by 24 seconds.
- Executed on-chain Wasm SHA-256: `7521dae347c93a9d380c9216afc260ff7a272afd10331f734305c9eb95f04f1e`.
- The complete cold run, including neuron prefetch and public-node backoff, takes **898.52 seconds** and 1010 HTTP requests (34884375 response bytes).
- The repeated warm run takes **11.74 seconds** with **zero upstream HTTP requests**. This is a two-block smoke measurement, not a four-week speed claim.
- The Python step-1 model's maximum relative spot-price error over this two-block scenario is **0.000247%**. Long-horizon runtime parity remains unestablished.
- A real public SN72 reference position is read through the runtime stake API at both endpoints. No external transaction, signature mock or storage rewrite is injected.

Machine-readable upgrade evidence is in `validation/runtime-498.json`; the example export is `examples/dtaostats-runtime-498.json`. The full 201600-block horizon has not been executed and the Part 3 latency target remains unmet.

## Historical runtime 497 validation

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
