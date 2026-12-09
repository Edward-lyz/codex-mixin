# Fingerprint observer migration check

Purpose: decide whether removing the official-script hash shortcut would lose historical state or cause unbounded work. This is an isolated debug-build migration check, not a gateway performance comparison or an SLO.

Inputs: host baseline `6c390c2`, official marketplace `model-fingerprint` 1.1.0 from `Edward-lyz/codex-mixin-plugins@20827b7`. Clone the same starting ledger twice, including a second target with 17 turns, existing evidence, pending salts and an unknown future field. Feed 256 ordered synthetic successful turns to the same target (reported family mismatch on every seventh turn, varying latency/token counts). Feed one copy to the baseline native `process_model_fingerprint_turn` and one to the unchanged official package via `observer.on_turn_finished` on a single real Node stdio process. Use isolated temporary data directories; no service requests or credentials.

| Measured on the same Linux cloud host | Result |
|---|---:|
| Original Rust debug path, 256 turns | 384.877 ms |
| Node stdio, first turn including launch | 125.515 ms |
| Node stdio, remaining 255 turns combined | 116.830 ms |
| Node stdio, all 256 turns | 242.345 ms |
| Resident set of that Node process after 256 turns (not a peak or a Rust RSS comparison) | 56,344 KiB |

Health decisions matched, excluding host-generated wall-clock timestamps. The final ledgers retained the historical target, evidence, pending salts and unknown field. Two EWMA floats differed by less than 1e-13. Both paths include per-turn persistence; these timings do not isolate CPU cost and should not be extrapolated to high concurrency or release builds. Cold latency and a resident Node process are real costs even with cheaper warm events. No claim that this increases gateway throughput.

The migration keeps the old file in place. Before the first write the host preserves its prior bytes once under a new backup name; an unreadable/corrupt old ledger stops this path instead of resetting history. The host serializes managed writes across processes. Generic observers run on independently bounded, best-effort queues; check the dropped-event diagnostic when an observer falls behind. An aggregate built-in is not part of the stable contract.
