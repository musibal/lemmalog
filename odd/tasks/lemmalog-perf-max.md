Objective: make lemmalog fast and useful in daily agent work without changing a single derived fact.
Branch: perf-max (from http-transport 8ee8301) on hbd-24 ~/.prime/lemmalog-src-worktrees/perf-max. Delivery: work-unit commits, deploy only with explicit OK.
Test runner: cargo test --release --features gate; correctness gate: examples/oracle.rs dumps byte-identical to baseline.

## Specs

- S1 (L1) "quiero un lemmalog optimizado al maximo. quiero usarlo. quiero que de verdades matematicas y que sea util"
- S2 (L2) "conviertelo en una herramienta util y eficiente" / "solo usas una cpu cuando la maquina hbd-24 tiene 4"
- S3 Correctness invariant (derived from S1): for the real store, every phase dump of examples/oracle.rs
  (load, observe, retract, install, clock, what_if, uninstall, save) is byte-identical to the baseline build.
- S4 Latency targets measured with lemmabench/bench.sh on a copy of the live store:
  commit < 1 s, query/why < 50 ms, context < 300 ms, install_rules < 3 s, what_if < 2 s.
- S5 Memory: RSS of a long-running server stays bounded (change feed capped).
- S6 Usage: tool messages tell the truth (install "backfill derived +N" reports what was derived).

## Tasks

- T1 S3 inline: differential oracle + baseline (8ee8301): load 37.3s observe 14.6s retract 36.0s install 32.3s clock 32.7s what_if 19.8s uninstall 23.1s save 0.12s; 291,599 rows; deterministic (2 runs identical). DONE
- T2 S3,S4 inline: identical clauses evaluated once (current_canon x4, same_as/maps_to x3 in the live store).
- T3 S3,S4 inline: negation readers are cleared only when a new tuple can match the negated literal.
- T4 S3,S4 inline: inert clock advance does not re-evaluate now()-rules (reads ~440 ms -> ms).
- T5 S3,S4 inline: allocation diet on the hot path (provenance sets, hasher).
- T6 S2,S3,S4 inline: use the 4 cores in stratum evaluation.
- T7 S5 inline: bound the change feed; what_if stops cloning it.
- T8 S6 inline: truthful install/backfill message.
- T9 deploy: backup snapshot, build, restart lemmajevgaun.service — needs Pere's OK.

## Log

- L1 2026-12-05 Pere: "Tienes trabajo. qiuiero un lemmalog optimizado al maximo. quiero usarlo. quiero que de verdades matematicas y que sea util"
- L2 2026-12-05 Pere: "Tienes trabajo. ademas de que solo usas una cpu cuando la maquina hbd-24 tiene 4. conviertelo en una herramienta util y eficiente"
- L3 Canonical code is hbd-24 (Pere). Live bench (bench.sh, copy of store): boot 10.8s, query 0.5s (9 ms when the clock does not tick), context 1.3s, commit 11.6-31.3s, install 33.7s, what_if 20.2s, RSS 2.6 GB fresh / 8.2 GB after 36 days.
- L4 perf (oracle): >35% malloc/free, BTreeMap clone/drop (provenance), SipHash; eval_stratum+emit_head+lookup ~14%. [prof]: scoped_recompute 13-26 s with +0 on every write; uso_canon 42 s total; current_canon defined 4x identically.
