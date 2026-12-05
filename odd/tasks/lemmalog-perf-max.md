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

- T1 S3 inline: differential oracle (examples/oracle.rs, scripts/oracle-check.sh). DONE 84341b6
- T2 S3,S4 inline: identical clauses evaluated once. DONE 1067a65
- T3 S3,S4 inline: negation reader rebuilt only when a new tuple can match. DONE d73f537
- T4 S3,S4 inline: no invalidation pass after a from-scratch recompute. DONE 51fb30b
- T5 S3,S4 inline: allocation diet in the join loop + FxHash. DONE 4ce7b4b, 9322920
- T6 S2,S3,S4 inline: independent rules of a stratum solved on every core. DONE d08378f
- T7 S4 inline: retrieval index reused while the store is unchanged (tests/agent_test.rs cached_context_always_equals_a_fresh_index). DONE 2b7a0f6
- T8 S5 inline: change log and feed bounded by whole epochs (tests/engine_test.rs change_feed_is_bounded_and_reports_its_floor). DONE d93b9cd
- T9 S6 inline: install_rules reports rows per rule head (tests/engine_test.rs batch_head_counts_report_rows_per_rule_head). DONE 23f86e7
- T10 S4 open: retraction still 5.7 s (scoped recompute of every dependent of edge); needs DRed. PENDING
- T11 deploy: backup snapshot, build, restart lemmajevgaun.service, LOG_BODIES=0. Needs Pere OK. PENDING

## Evidence (hbd-24, 4 cores, copy of the live store, 291,599 rows)

Oracle phases (examples/oracle.rs), base http-transport 8ee8301 vs perf-max; all 9 dumps byte-identical (scripts/oracle-check.sh):

| phase | base ms | perf-max ms |
|---|---|---|
| load | 38339 | 5834 |
| observe | 15219 | 525 |
| observe_neg | 17504 | 4680 |
| retract | 38061 | 8672 |
| install | 34558 | 4338 |
| clock | 34350 | 3871 |
| what_if | 21154 | 2243 |
| uninstall | 23793 | 2887 |
| save | 124 | 123 |

MCP server (scripts/bench-mcp.sh, two runs each, ms): boot 11045/11260 -> 2770/2541; query 508/522 -> 53/50;
why 503/498 -> 61/61; commit add 11740/11785 -> 280/284; commit retract 32149/32063 -> 5797/5691;
install_rules 34823/34574 -> 3798/3669; what_if 20714/20633 -> 2283/2291; context 1283/1280 -> 1252/1266 (first call; cached afterwards).

Memory (scripts/soak-mcp.sh, install+uninstall = full recompute per cycle): base 830 MB boot -> 2851 MB after 5 cycles;
perf-max 573 MB boot -> 950 MB (5) -> 973 MB (10) -> 993 MB (15), feed truncation reported by lemmalog_changes.

Tests: cargo test --release --features "mcp gate": all suites ok, 0 failed.

## Log

- L1 2026-12-05 Pere: "Tienes trabajo. qiuiero un lemmalog optimizado al maximo. quiero usarlo. quiero que de verdades matematicas y que sea util"
- L2 2026-12-05 Pere: "Tienes trabajo. ademas de que solo usas una cpu cuando la maquina hbd-24 tiene 4. conviertelo en una herramienta util y eficiente"
- L3 Canonical code is hbd-24 (Pere). Live bench (bench.sh, copy of store): boot 10.8s, query 0.5s (9 ms when the clock does not tick), context 1.3s, commit 11.6-31.3s, install 33.7s, what_if 20.2s, RSS 2.6 GB fresh / 8.2 GB after 36 days.
- L4 perf (oracle): >35% malloc/free, BTreeMap clone/drop (provenance), SipHash; eval_stratum+emit_head+lookup ~14%. [prof]: scoped_recompute 13-26 s with +0 on every write; uso_canon 42 s total; current_canon defined 4x identically.
- L5 2026-12-05 Pere: "se listo joder. avanza". T2-T9 committed; oracle byte-identical; T10/T11 pending.
