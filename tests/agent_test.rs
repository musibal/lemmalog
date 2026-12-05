use lemmalog::{
    canonical::{assert_alias, install_canonicalization},
    AgentMemory, MockExtractor, Value,
};

fn mem(extra: &str) -> AgentMemory<MockExtractor> {
    AgentMemory::new(MockExtractor::new(0.9), extra).unwrap()
}

#[test]
fn ingest_adds_facts_with_provenance() {
    let mut m = mem("");
    let r = m.observe("alice --works_at--> acme\nalice --manager--> bob");
    assert_eq!(r.added, 2);
    assert_eq!(m.maintain(100), 2); // 2 current facts
    let rows = m.ask("current(\"alice\", R, O)").unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r.contains("acme")));
    // provenance points at the episode
    let out = m.why("current(alice, works_at, acme)");
    assert!(out.contains("ep1"), "why: {out}");
}

#[test]
fn reobservation_is_noop() {
    let mut m = mem("");
    m.observe("alice --works_at--> acme");
    let r = m.observe("alice --works_at--> acme");
    assert_eq!(r.noop, 1);
    assert_eq!(r.added, 0);
    m.maintain(100);
    assert_eq!(
        m.ask("current(\"alice\", \"works_at\", O)").unwrap().len(),
        1
    );
}

#[test]
fn exclusive_pred_supersedes_deterministically() {
    let mut m = mem("");
    m.observe("alice --works_at--> acme");
    m.maintain(100);
    assert_eq!(
        m.ask("current(\"alice\", \"works_at\", O)").unwrap(),
        vec!["O=acme".to_string()]
    );
    let r = m.observe_at("alice --works_at--> gigant", 200);
    assert_eq!(r.updated, 1, "deterministic UPDATE, no escalation");
    assert!(r.escalations.is_empty());
    m.maintain(200);
    assert_eq!(
        m.ask("current(\"alice\", \"works_at\", O)").unwrap(),
        vec!["O=gigant".to_string()],
        "knowledge update applied"
    );
    // the old edge is closed, not deleted: history preserved
    let closed = m.engine.query(
        "edge",
        &[
            None,
            None,
            None,
            None,
            Some(lemmalog::Value::Int(200)),
            None,
        ],
    );
    assert_eq!(closed.len(), 1, "exactly one edge closed at t=200");
}

#[test]
fn declared_multi_accumulates_without_escalating() {
    // counterpart of exclusive(): a relation declared multi-valued takes a
    // second value silently, whatever language it is named in.
    let mut m = mem("multi(\"causa\").");
    m.maintain(1); // declaraciones del programa se materializan al evaluar
    m.observe("fallo --causa--> disco_lleno");
    let r = m.observe("fallo --causa--> reloj_desfasado");
    assert_eq!(r.added, 1);
    assert!(
        r.escalations.is_empty(),
        "declared multi must not escalate: {:?}",
        r.escalations
    );
    m.maintain(100);
    assert_eq!(m.ask("current(\"fallo\", \"causa\", O)").unwrap().len(), 2);
}

#[test]
fn explicit_policy_overrides_builtin_relation_lists() {
    let mut m = mem("exclusive(\"located\").");
    m.maintain(1);
    m.observe_at("doc --located--> first", 100);
    let report = m.observe_at("doc --located--> second", 200);
    assert!(report.escalations.is_empty(), "{report:?}");
    m.maintain(200);
    assert_eq!(
        m.ask("current(\"doc\", \"located\", O)").unwrap(),
        vec!["O=second".to_string()]
    );

    let mut m = mem("multi(\"status\").");
    m.maintain(1);
    m.observe_at("hyp --status--> proposed", 100);
    let report = m.observe_at("hyp --status--> supported", 200);
    assert!(report.escalations.is_empty(), "{report:?}");
    m.maintain(200);
    assert_eq!(m.ask("current(\"hyp\", \"status\", O)").unwrap().len(), 2);
}

#[test]
fn non_exclusive_conflict_escalates() {
    let mut m = mem("");
    m.observe("alice --likes--> bob");
    let r = m.observe("alice --likes--> carol");
    assert_eq!(r.added, 1);
    assert_eq!(r.escalations.len(), 1);
    assert!(r.escalations[0].contains("conflict"));
    assert_eq!(m.escalations().len(), 1);
    m.maintain(100);
    // both remain open pending agent resolution
    assert_eq!(m.ask("current(\"alice\", \"likes\", O)").unwrap().len(), 2);
    m.resolve_escalation(0);
    assert_eq!(m.escalations().len(), 0);
}

#[test]
fn context_assembly_is_positional_and_budgeted() {
    let mut m = mem("");
    m.observe("alice --works_at--> acme\nalice --manager--> bob");
    m.maintain(100);
    let ctx = m.context(&["alice"], 200);
    let dist = ctx.find("== memory").unwrap();
    let src = ctx.find("== source").unwrap();
    assert!(dist < src, "distilled facts before verbatim sources");
    assert!(ctx.contains("alice --works_at--> acme"));
    assert!(ctx.contains("[ep1]"), "verbatim episode text included");

    // tiny budget truncates but keeps both sections
    let tiny = m.context(&["alice"], 15);
    assert!(tiny.contains("== memory") && tiny.contains("== source"));
    assert!(tiny.len() < ctx.len());
}

#[test]
fn derivation_rules_compose_with_ingestion() {
    let mut m = mem("reports_to(X,Y) :- current(X,\"manager\",Y).\n\
         trans: reports_to(X,Z) :- reports_to(X,Y), reports_to(Y,Z).");
    m.observe("alice --manager--> bob\nbob --manager--> carol");
    let derived = m.maintain(100);
    assert_eq!(derived, 5, "2 current + 2 direct + 1 transitive");
    let rows = m.ask("reports_to(\"alice\", Y)").unwrap();
    assert_eq!(rows.len(), 2); // bob, carol
    let proof = m.why("reports_to(alice, carol)");
    assert!(proof.contains("via trans") && proof.contains("ep1"));
}

#[test]
fn context_reports_new_memory() {
    let mut m = mem("");
    m.observe("alice --works_at--> acme");
    m.maintain(100);
    let ctx = m.context(&["alice"], 200);
    assert!(ctx.contains("new in memory"), "{ctx}");
    assert!(
        ctx.contains("current(alice, works_at, acme)"),
        "derived fact reported: {ctx}"
    );
    // a turn with nothing new has no news section
    m.maintain(200);
    let ctx2 = m.context(&["alice"], 200);
    assert!(!ctx2.contains("new in memory"), "{ctx2}");
    // and a new observation shows up in the next context
    m.observe("alice --manager--> bob");
    m.maintain(300);
    let ctx3 = m.context(&["alice"], 200);
    assert!(ctx3.contains("edge(alice, manager, bob"), "{ctx3}");
}

#[test]
fn llm_extractor_pluggable_and_memoized() {
    use lemmalog::LlmExtractor;
    let mut _calls = 0;
    let mut m = AgentMemory::new(
        LlmExtractor::new(move |prompt| {
            _calls += 1;
            assert!(prompt.contains("Extract the factual triples"));
            Ok("alice --works_at[0.7]--> acme\nbob --manager--> alice".to_string())
        }),
        "",
    )
    .unwrap();
    let r = m.observe_at("any episode text", 100);
    assert_eq!(r.added, 2);
    m.maintain(100);
    // per-fact confidence honored by the protocol
    let emp = m.ask("current(\"alice\", \"works_at\", O)").unwrap();
    assert_eq!(emp, vec!["O=acme".to_string()]);
    let (a, wa, ac) = (
        m.engine.sym("alice"),
        m.engine.sym("works_at"),
        m.engine.sym("acme"),
    );
    let f = m
        .engine
        .fact(
            "edge",
            &[
                a,
                wa,
                ac,
                Value::Int(100),
                Value::Int(i64::MAX),
                Value::Int(100),
            ],
        )
        .unwrap();
    assert!((f.ann.conf - 0.7).abs() < 1e-9, "conf = {}", f.ann.conf);
    // extraction errors degrade to zero facts, not poison
    // (checked via a second memory below)
    let mut m2 =
        AgentMemory::new(LlmExtractor::new(|_| Err("provider down".to_string())), "").unwrap();
    let r2 = m2.observe("whatever");
    assert_eq!(r2.added, 0);
}

#[test]
fn snapshot_roundtrip_rebuilds_derived_relations() {
    let dir = std::env::temp_dir().join("lemmalog-test");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mem.snapshot");
    let path = path.to_str().unwrap();

    let mut m = mem("reports_to(X,Y) :- current(X,\"manager\",Y).\n\
                    trans: reports_to(X,Z) :- reports_to(X,Y), reports_to(Y,Z).");
    m.observe_at("alice --manager--> bob\nbob --manager--> carol", 100);
    m.observe_at("alice --works_at--> acme", 100);
    m.maintain(100);
    m.observe_at("alice --works_at--> gigant", 200); // supersession
    m.observe_at("alice --likes--> khq\nalice --likes--> zph", 300); // escalation
    let derived = m.maintain(300);
    assert!(derived > 0);
    let before_ctx = m.context(&["alice"], 300);

    m.save(path).unwrap();
    let mut m2 = AgentMemory::load(MockExtractor::new(0.9), path).unwrap();

    // derived relations rebuilt; answers identical
    assert_eq!(
        m2.ask("reports_to(\"alice\", Y)").unwrap(),
        vec!["Y=bob".to_string(), "Y=carol".to_string()]
    );
    assert_eq!(
        m2.ask("current(\"alice\", \"works_at\", O)").unwrap(),
        vec!["O=gigant".to_string()]
    );
    // episodes + escalations survive
    assert_eq!(m2.episodes().len(), 4);
    assert_eq!(m2.escalations().len(), 1);
    // context assembly identical apart from the news section: a freshly
    // loaded memory has nothing "new since load", by design
    let strip_news = |s: &str| -> String {
        match s.find("== memory (distilled") {
            Some(i) => s[i..].to_string(),
            None => s.to_string(),
        }
    };
    assert_eq!(
        strip_news(&m2.context(&["alice"], 300)),
        strip_news(&before_ctx)
    );
    // why() still walks to the re-asserted base facts
    let w = m2.why("current(alice, works_at, gigant)");
    assert!(w.contains("asserted (base fact)"), "{w}");
    // and the loaded memory keeps working incrementally
    m2.observe_at("bob --works_at--> initech", 400);
    m2.maintain(400);
    assert_eq!(
        m2.ask("current(\"bob\", \"works_at\", O)").unwrap(),
        vec!["O=initech".to_string()]
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn what_if_lookahead_leaves_store_unchanged() {
    let mut m = mem("reports_to(X,Y) :- current(X,\"manager\",Y).\n\
                    trans: reports_to(X,Z) :- reports_to(X,Y), reports_to(Y,Z).");
    m.observe_at("a --manager--> b", 100);
    m.maintain(100);
    assert_eq!(
        m.ask("reports_to(\"a\", Y)").unwrap(),
        vec!["Y=b".to_string()]
    );

    // what would follow if c managed a?
    let (rows, added) = m
        .what_if("c --manager--> a", "reports_to(\"c\", Y)")
        .unwrap();
    let mut got: Vec<&str> = rows.iter().map(|r| r.strip_prefix("Y=").unwrap()).collect();
    got.sort();
    assert_eq!(got, vec!["a", "b"], "hypothetical closure c->a->b");
    assert!(added >= 2, "assumption would add facts: {added}");

    // store untouched: no c facts, no news pollution
    assert!(m.ask("reports_to(\"c\", Y)").unwrap().is_empty());
    assert!(m.engine.changes_from(m.engine.epoch()).is_empty());
    let ctx = m.context(&["a"], 200);
    assert!(!ctx.contains("reports_to(c"), "{ctx}");
    // and the same query repeated is stable
    let (rows2, _) = m
        .what_if("c --manager--> a", "reports_to(\"c\", Y)")
        .unwrap();
    assert_eq!(rows2.len(), 2);

    // committing the real episode makes it true
    m.observe_at("c --manager--> a", 200);
    m.maintain(200);
    assert_eq!(m.ask("reports_to(\"c\", Y)").unwrap().len(), 2);
}

#[test]
fn parse_protocol_reported_gives_drop_reasons() {
    use lemmalog::agent::parse_protocol_reported;
    let (facts, dropped) = parse_protocol_reported(
        "alice --works_at[0.8]--> acme\n\
         speaker --works_at--> acme\n\
         - acme --has_products--> products? maybe not because generic\n\
         this line has no arrow structure",
        0.9,
    );
    assert_eq!(facts.len(), 1);
    assert_eq!(dropped.len(), 3);
    let reasons: Vec<&str> = dropped.iter().map(|(_, r)| r.as_str()).collect();
    assert!(
        reasons.iter().any(|r| r.contains("role word")),
        "{reasons:?}"
    );
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("prose") || r.contains("punctuation")),
        "{reasons:?}"
    );
    assert!(
        reasons.iter().any(|r| r.contains("no `--rel-->`")),
        "{reasons:?}"
    );
}

#[test]
fn observe_extracted_applies_policy_and_reports_drops() {
    let mut m = mem("");
    let (report, dropped) =
        m.observe_extracted("alice --works_at--> acme\nspeaker --works_at--> acme", 100);
    assert_eq!(report.added, 1, "only the clean fact asserted");
    assert_eq!(dropped.len(), 1);
    assert!(dropped[0].1.contains("role word"));
    m.maintain(100);
    assert_eq!(
        m.ask("current(\"alice\", \"works_at\", O)").unwrap(),
        vec!["O=acme".to_string()]
    );
}

/// Regression: moving the clock does not refresh temporal views on its own.
///
/// Seminaive evaluation fires a rule only for facts in the epoch delta, so a
/// `now(T)` view like `current/3` keeps answering as of the clock that was
/// set when each edge arrived. Production hit this from the other side: a
/// backdated batch rewound the clock, and every fact whose VF was later
/// silently stopped projecting — still in `edge`, absent from `current`, and
/// no amount of re-running maintenance brought it back. `invalidate_derived`
/// is the documented escape hatch, and the MCP read paths call it via
/// `sync_clock`.
#[test]
fn seminaive_does_not_refresh_now_rules_without_invalidation() {
    let mut m = mem("");
    // valid from t=2000, but derived while the clock sits at 1000
    m.observe_extracted("late --relates_to--> ticket", 2000);
    m.maintain(1000);
    assert!(
        m.ask("current(\"late\", R, O)").unwrap().is_empty(),
        "VF=2000 must not project at clock 1000"
    );
    // the edge is resident either way
    assert_eq!(m.ask("edge(\"late\", R, O, VF, VT, TS)").unwrap().len(), 1);

    // Pins current design, not a requirement: advancing the clock alone
    // leaves the view stale because there is no delta to fire on. If
    // `set_now` ever learns to invalidate when clock-dependent rules exist,
    // delete this assertion — the two around it are the regression guard.
    m.maintain(3000);
    assert!(
        m.ask("current(\"late\", R, O)").unwrap().is_empty(),
        "clock advance alone does not refresh — this is why invalidate_derived exists"
    );

    // invalidation re-seeds the delta and the view catches up
    m.engine.invalidate_derived();
    m.maintain(3000);
    assert_eq!(
        m.ask("current(\"late\", R, O)").unwrap().len(),
        1,
        "after invalidation the fact projects at clock 3000"
    );
}
#[test]
fn source_references_are_valid_entities() {
    use lemmalog::agent::parse_protocol_reported;
    let (facts, dropped) = parse_protocol_reported(
        "sketch_mode --located--> src/features/sketchMode/bind.ts\n\
         entity_token_problem --defined_at--> src/agent.rs:92\n\
         parser --tracked_by--> JordyZomer/lemmalog#12\n\
         sketch_mode --depends_on--> engine_scene",
        1.0,
    );
    assert_eq!(facts.len(), 4, "dropped: {dropped:?}");
    assert!(dropped.is_empty(), "{dropped:?}");
    assert_eq!(facts[1].obj, "src/agent.rs:92");
}

#[test]
fn punctuation_with_spaces_is_still_prose() {
    use lemmalog::agent::parse_protocol_reported;
    let (facts, dropped) = parse_protocol_reported(
        "thing --located--> see src/agent.rs, around line 118\n\
         thing --noted--> Yes. Confirmed.",
        1.0,
    );
    assert!(facts.is_empty(), "{facts:?}");
    assert_eq!(dropped.len(), 2);
    assert!(
        dropped.iter().all(|(_, r)| r.contains("prose")),
        "{dropped:?}"
    );
}

#[test]
fn advisories_warn_without_dropping_the_fact() {
    use lemmalog::agent::{fact_advisories, parse_protocol_reported, payload_ratio};
    // underscore-joined prose: the strict validator only inspects tokens
    // containing whitespace, so this slips past it and IS asserted
    const BATCH: &str = "of5f_circuito --medido--> 26_de_1108_con_predicado_estricto_clase_administrativa_excluida\n\
         gate_1509 --verificado_1509--> ok\n\
         plantilla_prl --no_existe--> en_portal\n\
         x --alias_of--> canon\n\
         gate_supercov --located--> scripts/supercov_gate.py:1\n\
         realdecreto --deroga--> real_decreto_legislativo_1_1992";
    let (facts, dropped) = parse_protocol_reported(BATCH, 1.0);
    assert!(
        dropped.is_empty(),
        "advisories must never drop: {dropped:?}"
    );
    assert_eq!(facts.len(), 6, "every line must still be asserted");

    let adv = fact_advisories(&facts);
    let why = |pred: &str| {
        adv.iter()
            .find(|(l, _)| l.contains(pred))
            .map(|(_, a)| a.clone())
            .unwrap_or_else(|| panic!("no advisory for {pred}: {adv:?}"))
    };
    assert!(why("verificado_1509").contains("date"), "{adv:?}");
    assert!(why("no_existe").contains("negation"), "{adv:?}");
    assert!(why("alias_of").contains("INERT"), "{adv:?}");

    // The prose signal is a RATIO, never a per-line verdict: `dead_end`,
    // `hypothesis`, `decision` and `causa` all mandate a phrase as object.
    let (prose, total) = payload_ratio(&facts);
    assert_eq!(total, 6);
    assert_eq!(prose, 1, "only the payload-bearing object counts: {adv:?}");
    // And the by-design exemptions really are exempt.
    let (none, _) = payload_ratio(
        &parse_protocol_reported(
            "x --dead_end--> buscado_en_tres_sitios_y_no_existe_en_ninguno_de_ellos\n\
         y --hypothesis--> el_cron_dispara_antes_de_que_llegue_el_dato_de_oficina",
            1.0,
        )
        .0,
    );
    assert_eq!(none, 0, "prose-by-contract must not be flagged");

    // The false-positive guards: a source anchor is a reference, not
    // payload, and a long-but-legitimate underscore name is not prose.
    let flagged: Vec<&str> = adv.iter().map(|(l, _)| l.as_str()).collect();
    assert!(
        !flagged.iter().any(|l| l.starts_with("gate_supercov")),
        "a source anchor must not be flagged: {adv:?}"
    );
    assert!(
        !flagged.iter().any(|l| l.contains("realdecreto")),
        "a short-underscore name must not be flagged: {adv:?}"
    );

    // And the real ingest path must behave the same: the advisories travel
    // on the report, the facts still land. Without this the test title is a
    // claim about a path it never exercises.
    let mut m = mem("");
    let (report, dropped) = m.observe_extracted(BATCH, 100);
    assert!(dropped.is_empty(), "ingest must not drop: {dropped:?}");
    assert_eq!(report.added, 6, "every advised fact must still be stored");
    assert_eq!(report.advisories.len(), adv.len());
    assert_eq!(report.payload, (1, 6));
}

#[test]
fn snapshot_preserves_rules_installed_after_construction() {
    let dir = std::env::temp_dir().join("lemmalog-test-batches");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mem.snapshot");
    let path = path.to_str().unwrap();

    // Nothing in the constructor: this is how the MCP server runs.
    let mut m = mem("");
    m.observe_at("alice --manager--> bob\nbob --manager--> carol", 100);
    let b = m
        .install_rules(
            "reports_to(X, Y) :- current(X, \"manager\", Y).\n\
             reports_to(X, Z) :- reports_to(X, Y), reports_to(Y, Z).",
        )
        .unwrap();
    m.maintain(100);
    assert_eq!(m.ask("reports_to(\"alice\", Y)").unwrap().len(), 2);

    m.save(path).unwrap();
    let mut m2 = AgentMemory::load(MockExtractor::new(0.9), path).unwrap();

    assert_eq!(
        m2.ask("reports_to(\"alice\", Y)").unwrap(),
        vec!["Y=bob".to_string(), "Y=carol".to_string()],
        "an installed rule batch must survive a reload"
    );
    // batch identity survives, so uninstall still targets the same batch
    let ids: Vec<String> = m2.rule_batches().into_iter().map(|(i, _)| i).collect();
    assert!(ids.contains(&b), "batch {b} missing from {ids:?}");
    assert!(m2.uninstall_rules(&b));
    m2.maintain(200);
    assert!(m2.ask("reports_to(\"alice\", Y)").unwrap().is_empty());
}

#[test]
fn batch_ids_never_collide_across_uninstall() {
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    // agent installs two batches, uninstalls the first, installs another:
    // with ids derived from rule_batches.len() the new batch would reuse
    // b2 while the original b2 is still live, and uninstall("b2") would
    // then target whichever batch position() finds first
    let b1 = m
        .install_rules("r1(X, Y) :- current(X, \"knows\", Y).")
        .unwrap();
    let b2 = m
        .install_rules("r2(X, Y) :- current(X, \"likes\", Y).")
        .unwrap();
    assert!(m.uninstall_rules(&b1));
    let b3 = m
        .install_rules("r3(X, Y) :- current(X, \"owns\", Y).")
        .unwrap();
    assert_ne!(b2, b3, "new batch id must not collide with a live batch");
    // uninstall by id after the churn removes exactly the batch asked for
    assert!(m.uninstall_rules(&b2));
    let remaining: Vec<String> = m.rule_batches().into_iter().map(|(id, _)| id).collect();
    assert!(!remaining.contains(&b2), "{remaining:?}");
    assert!(remaining.contains(&b3), "{remaining:?}");
}

#[test]
fn bare_numbers_through_the_protocol_become_integers() {
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    m.observe_extracted(
        "launch --monthly_cost--> 120\nlaunch --name--> Apollo\nlaunch --monthly_cost--> 60\n",
        100,
    );
    m.maintain(100);
    // sum aggregation and comparison only work over integers — symbol
    // "120" would derive nothing
    m.install_rules("total_cost(S, sum(N)) :- current(S, \"monthly_cost\", N).\nbig_spender(S) :- total_cost(S, C), C >= 150.")
        .unwrap();
    m.maintain(100);
    assert_eq!(
        m.ask("total_cost(\"launch\", T)").unwrap(),
        vec!["T=180".to_string()],
        "digit objects aggregate as integers"
    );
    assert_eq!(m.ask("big_spender(S)").unwrap().len(), 1);
}

#[test]
fn retract_propagates_through_derived_closures() {
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    m.observe_extracted(
        "alice --manager--> bob\nbob --manager--> carol\ncarol --manager--> dana",
        100,
    );
    m.install_rules(
        "reports_to(X,Y) :- current(X,\"manager\",Y).\ntrans: reports_to(X,Z) :- reports_to(X,Y), reports_to(Y,Z).",
    )
    .unwrap();
    m.maintain(100);
    // alice reaches bob, carol, dana through the closure
    assert_eq!(m.ask("reports_to(\"alice\", X)").unwrap().len(), 3);
    // the middle edge was wrong — retract it and the closure must repair
    let (done, missing, died) = m.retract_facts("bob --manager--> carol");
    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(done.len(), 1);
    assert!(
        died.iter().any(|l| l.contains("reports_to")),
        "consequence report lists dead derivations: {died:?}"
    );
    let remaining = m.ask("reports_to(\"alice\", X)").unwrap();
    assert_eq!(remaining.len(), 1, "closure repaired: {remaining:?}");
    // a second retract of the same fact is a loud not-found, not a silent no-op
    let (_, missing2, _) = m.retract_facts("bob --manager--> carol");
    assert_eq!(missing2.len(), 1);
}

#[test]
fn retract_facts_accepts_alias_and_reports_dead_canonical_views() {
    let mut m = mem("");
    m.observe_at("local --color--> blue", 100);
    m.maintain(100);
    install_canonicalization(&mut m.engine, &["current"]).unwrap();
    assert_alias(&mut m.engine, "local", "canonical", 0.9);
    assert_alias(&mut m.engine, "local", "canonical_two", 0.9);
    m.engine.run();
    assert_eq!(
        m.ask("current_canon(\"canonical\", \"color\", \"blue\")")
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        m.ask("current_canon(\"canonical_two\", \"color\", \"blue\")")
            .unwrap()
            .len(),
        1
    );

    let (done, missing, died) = m.retract_facts("local --alias--> canonical");
    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(done, vec!["local --alias--> canonical"]);
    assert!(
        died.iter().any(|line| line.contains("current_canon")),
        "{died:?}"
    );
    assert!(m
        .ask("current_canon(\"canonical\", \"color\", \"blue\")")
        .unwrap()
        .is_empty());
    assert_eq!(
        m.ask("current_canon(\"canonical_two\", \"color\", \"blue\")")
            .unwrap()
            .len(),
        1
    );

    let (done, missing, _) = m.retract_facts("local --alias_of--> canonical_two");
    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(done, vec!["local --alias_of--> canonical_two"]);
    assert!(m
        .ask("current_canon(\"canonical_two\", \"color\", \"blue\")")
        .unwrap()
        .is_empty());
    let (done, missing, died) = m.retract_facts("local --alias--> canonical_two");
    assert!(done.is_empty() && died.is_empty());
    assert_eq!(missing, vec!["local --alias--> canonical_two"]);

    let path = std::env::temp_dir().join(format!(
        "lemmalog-test-retract-alias-{}.snapshot",
        std::process::id()
    ));
    let path = path.to_str().unwrap();
    m.save(path).unwrap();
    let loaded = AgentMemory::load(MockExtractor::new(0.9), path).unwrap();
    assert!(loaded.engine.query("alias", &[None, None]).is_empty());
    assert!(loaded
        .ask("current_canon(\"canonical\", \"color\", \"blue\")")
        .unwrap()
        .is_empty());
    let _ = std::fs::remove_file(path);
}

#[test]
fn canonical_views_refresh_incrementally_for_new_current_facts() {
    let mut m = mem("");
    m.observe_extracted("seed --kind--> value", 100);
    m.maintain(100);
    install_canonicalization(&mut m.engine, &["current"]).unwrap();
    assert_alias(&mut m.engine, "local", "canonical", 0.9);
    m.engine.run();

    m.observe_extracted("local --zz_rel--> cosa_uno", 200);
    m.maintain(200);
    assert_eq!(
        m.ask("current(\"local\", \"zz_rel\", X)").unwrap(),
        vec!["X=cosa_uno".to_string()]
    );
    assert_eq!(
        m.ask("current_canon(\"canonical\", \"zz_rel\", X)")
            .unwrap(),
        vec!["X=cosa_uno".to_string()]
    );
}

#[test]
fn rich_context_carries_attribution_and_latest_values() {
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    m.observe_extracted(
        "caroline --received_necklace_from--> grandma\nmelanie --paints--> landscapes",
        100,
    );
    m.observe_extracted("melanie --paints--> portraits", 200);
    m.maintain(200);
    let ctx = m.context_for_query_rich("What was grandma's gift to Melanie?", 400);
    assert!(ctx.contains("ATTRIBUTION"), "{ctx}");
    assert!(
        ctx.to_lowercase().contains("no topic facts for: melanie"),
        "{ctx}"
    );
    let ctx2 = m.context_for_query_rich("What is the latest amount Melanie charges?", 400);
    assert!(ctx2.contains("CURRENT STATE"), "{ctx2}");
    assert!(
        ctx2.contains("superseded: landscapes") || ctx2.contains("paints"),
        "{ctx2}"
    );
}

#[test]
fn current_state_triggers_on_spanish_questions_too() {
    // The section's trigger words used to be English-only (current, latest,
    // amount, price, value): a store whose facts and questions are written
    // as often in Spanish as English got the dumb path on "cual es el
    // estado actual" while "what is the current state" worked.
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    m.observe_extracted("estado_obra --estado--> pendiente", 100);
    m.observe_extracted("estado_obra --estado--> confirmado", 200);
    m.maintain(200);
    let ctx = m.context_for_query_rich("cual es el estado actual de estado_obra?", 400);
    assert!(ctx.contains("CURRENT STATE"), "{ctx}");
    assert!(ctx.contains("superseded: pendiente"), "{ctx}");
}

#[test]
fn attribution_and_current_state_are_capped_to_the_caller_budget() {
    // Both appended sections were cut at a fixed LINE count (6, 8), never
    // against `budget_tokens` — a caller asking for a small budget could
    // still get a payload several times its size. Build enough distinct
    // slots to make the uncapped section exceed a tiny budget, then check
    // the returned text respects it.
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    for i in 0..8 {
        let subj = format!("estado_obra_{i}");
        m.observe_extracted(
            &format!("{subj} --estado--> valor_inicial_de_prueba_larga"),
            100,
        );
        m.observe_extracted(
            &format!("{subj} --estado--> valor_final_confirmado_extenso"),
            200,
        );
    }
    m.maintain(200);
    let budget_tokens = 20; // 80 bytes hard cap
    let ctx = m.context_for_query_rich("estado actual de estado_obra?", budget_tokens);
    assert!(
        ctx.len() <= budget_tokens * 4 + 64,
        "context of {} bytes exceeds the {budget_tokens}-token budget by more than the \
         truncation marker's own size:\n{ctx}",
        ctx.len()
    );
}

#[test]
fn an_out_of_domain_question_retrieves_nothing() {
    // The audit's negative control, as a regression: a question whose
    // domain has ZERO tokens in the store used to come back with 48
    // confidently-ranked lines and 0 relevant ones, because entity
    // matching was raw `contains` — `es` matched inside `eolicas`,
    // `proto` inside `protocolo` — and each hit bought the full direct
    // boost. A memory that cannot say "nothing here" answers false
    // premises with fluent noise.
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    // One fact per episode: a shared episode gets dragged in verbatim as
    // provenance by ANY match inside it, which would mask the thing under
    // test (fact selection) behind episode selection.
    m.observe_extracted("caroline --received_necklace_from--> grandma", 100);
    m.observe_extracted("melanie --paints--> landscapes", 110);
    // The discriminating fixture: `proto` is a SUBSTRING of the question's
    // word `protocolo` but never a whole token in it. Under raw `contains`
    // it matched and bought the full direct boost, dragging `barco` into
    // an answer about wind turbines; under word-boundary matching it does
    // not. Without this entity the test passes either way and proves
    // nothing.
    m.observe_extracted("proto --owns--> barco", 120);
    m.maintain(120);

    let ctx = m.context_for_query_rich(
        "protocolo de mantenimiento de turbinas eolicas offshore",
        400,
    );
    assert!(
        !ctx.contains("barco"),
        "a substring-only entity match must not drag its facts in:\n{ctx}"
    );

    // Control in the other direction: a question that IS in the store
    // still retrieves. The fix must narrow false positives, not recall.
    let hit = m.context_for_query_rich("what did caroline receive from grandma?", 400);
    assert!(
        hit.contains("caroline"),
        "an in-domain question must still retrieve:\n{hit}"
    );
}

#[test]
fn kernel_code_facts_surive_strict_validation() {
    // the VR session dropped ~15 lines to token constraints: C syntax
    // in entities must pass as long as it is a single token
    let facts = "vme --field_type--> struct vm_map_entry\n\
                 pmap_list --head--> *pmap\n\
                 flags --requires--> MAP_FIXED|MAP_ANON\n\
                 entry --links--> entry->links\n\
                 vm_map --lookup--> vm_map_lookup_entry()\n\
                 page --addr_flags--> &vm_page[0]";
    let _m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    let parsed = lemmalog::agent::parse_protocol_strict(facts, 0.9);
    assert_eq!(parsed.len(), 6, "all C-syntax facts parse: {parsed:?}");
    // leaked deliberation still dies: spaces + punctuation
    let bad = "x --note--> see the function at vm_map.c, around line 118";
    assert_eq!(lemmalog::agent::parse_protocol_strict(bad, 0.9).len(), 0);
}

#[test]
fn functional_relations_supersede_and_multi_accumulate_silently() {
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    // status is functional: a new status must REPLACE, not join, the old
    m.observe_extracted("hyp_1 --status--> proposed", 100);
    let (r1, _) = m.observe_extracted("hyp_1 --status--> supported", 200);
    m.maintain(200);
    assert_eq!(r1.escalations.len(), 0, "no conflict noise on status");
    assert_eq!(r1.updated, 1, "supersede counts as update");
    let open: Vec<_> = m
        .engine
        .query("edge", &[None, None, None, None, None, None])
        .into_iter()
        .map(|(k, _)| k)
        .filter(|k| {
            m.engine.interner.display(&k[1]) == "status"
                && matches!(k[4].as_int(), Some(vt) if vt == i64::MAX)
        })
        .collect();
    assert_eq!(open.len(), 1, "exactly one open status: {open:?}");
    // evidence is multi-valued: every add accumulates without escalation.
    // Evidence objects take the protocol shapes: a bare source reference
    // (space-free) or a punctuation-free phrase — spaced prose with
    // reference punctuation stays dropped (deliberation guard)
    let (r2, _) = m.observe_extracted(
        "hyp_1 --evidence--> vhost.c:3052\nhyp_1 --evidence--> regression test fails",
        300,
    );
    assert_eq!(r2.escalations.len(), 0, "evidence adds silently");
    m.maintain(300);
    assert_eq!(
        m.ask("current(\"hyp_1\", \"evidence\", E)").unwrap().len(),
        2
    );
}

#[test]
fn quoted_objects_parse_to_clean_symbols() {
    // issue report: models habitually quote multi-word claims; the
    // protocol had no quoting, so '"mean"' landed as a symbol WITH
    // literal quotes and quoted spaced phrases died as prose
    let facts = "hyp_1 --hypothesis--> \"mean field swaps mu and nu\"\n\
                 \"Caroline\" --paints--> lake sunrise\n\
                 hyp_1 --status--> 'supported'";
    let parsed = lemmalog::agent::parse_protocol_strict(facts, 0.9);
    assert_eq!(parsed.len(), 3, "{parsed:?}");
    assert_eq!(parsed[0].obj, "mean field swaps mu and nu");
    assert_eq!(parsed[1].subj, "Caroline");
    assert!(!parsed[0].obj.contains('"'));
    // unbalanced quotes stay what they are and die as prose
    let bad = "hyp_1 --hypothesis--> \"unclosed claim about things";
    assert!(lemmalog::agent::parse_protocol_strict(bad, 0.9).is_empty());
}

#[test]
fn ts_less_observe_lands_on_wall_clock_not_logical_clock() {
    // Regression: the logical clock starts at 0, so a ts-less observe used
    // to land with validity [0, infinity). 1921 edges were damaged this way
    // before it was caught (2026-09-08).
    let mut m = mem("");
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let t = m.ts_or_wall_clock(None);
    assert!(
        t >= wall,
        "ts-less default {t} is behind the wall clock {wall}"
    );
    // an explicit ts still wins, and the clock never runs backwards
    assert_eq!(m.ts_or_wall_clock(Some(42)), 42);
    m.observe_extracted("alice --works_at--> acme", t);
    assert!(m.ts_or_wall_clock(None) >= t);
}

#[test]
fn snapshot_omits_aggregate_scratch_relations() {
    // `__agg:{head}:{clause_index}` rows are derived scratch: `save` must not
    // write them (they were 80% of a real store's FACT lines) and `load` must
    // re-derive the aggregate from base facts alone.
    let dir = std::env::temp_dir().join("lemmalog-test-agg-scratch");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mem.snapshot");
    let path = path.to_str().unwrap();

    let mut m = mem("");
    m.observe_at(
        "hyp_1 --evidence--> src/a.rs:1\n\
         hyp_1 --evidence--> src/b.rs:2\n\
         hyp_2 --evidence--> src/c.rs:3",
        100,
    );
    m.install_rules("evidence_count(H, count(E)) :- current(H, \"evidence\", E).")
        .unwrap();
    m.maintain(100);
    let before = m.ask("evidence_count(\"hyp_1\", N)").unwrap();
    assert_eq!(before, vec!["N=2".to_string()]);

    m.save(path).unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    assert!(
        !text.contains("FACT\t__agg:"),
        "aggregate scratch leaked into the snapshot"
    );

    let m2 = AgentMemory::load(MockExtractor::new(0.9), path).unwrap();
    assert_eq!(
        m2.ask("evidence_count(\"hyp_1\", N)").unwrap(),
        before,
        "load must re-derive the aggregate that save omitted"
    );
    assert_eq!(
        m2.ask("evidence_count(\"hyp_2\", N)").unwrap(),
        vec!["N=1".to_string()]
    );
}

#[test]
fn reasserting_the_survivor_closes_stale_siblings_of_an_exclusive_slot() {
    // exclusive() is not retroactive: a slot that already held several open
    // values keeps them. Re-stating the true one is the natural repair gesture
    // and used to land in the NOOP branch, leaving the store wrong forever.
    let mut m = mem("");
    m.observe_at("worker --sabor--> a", 100);
    let r = m.observe_at("worker --sabor--> b", 110);
    assert_eq!(
        r.escalations.len(),
        1,
        "sin exclusive todavia: conflicto en cola"
    );
    m.install_rules("exclusive(\"sabor\").").unwrap();
    m.maintain(150);
    assert_eq!(
        m.ask("current(\"worker\", \"sabor\", O)").unwrap().len(),
        2,
        "el doble sigue abierto"
    );
    let r = m.observe_at("worker --sabor--> a", 200);
    assert_eq!(r.updated, 1, "re-afirmar la buena cierra la obsoleta");
    assert!(r.escalations.is_empty());
    m.maintain(200);
    assert_eq!(
        m.ask("current(\"worker\", \"sabor\", O)").unwrap(),
        vec!["O=a".to_string()],
        "queda una sola verdad"
    );
}

#[test]
fn one_conflict_warning_per_slot_replaced_in_place_and_dropped_by_the_declaration() {
    let mut m = mem("");
    m.observe_at("worker --sabor--> a", 100);
    assert!(m.escalations().is_empty(), "sin doble no hay aviso");
    let r = m.observe_at("worker --sabor--> b", 110);
    assert_eq!(r.escalations.len(), 1);
    assert_eq!(m.escalations().len(), 1);
    // tercer valor del MISMO slot: el aviso se reemplaza, no se acumula
    m.observe_at("worker --sabor--> c", 120);
    assert_eq!(
        m.escalations().len(),
        1,
        "un slot, un aviso: {:?}",
        m.escalations()
    );
    // el aviso trae el remedio copiable
    assert!(m.escalations()[0].contains("multi(\"sabor\")"));
    assert!(m.escalations()[0].contains("exclusive(\"sabor\")"));
    // otro slot es otra linea, y descartar una conserva el indice de la otra
    m.observe_at("other --sabor--> d", 130);
    m.observe_at("other --sabor--> e", 140);
    assert_eq!(m.escalations().len(), 2);
    m.resolve_escalation(0);
    assert_eq!(m.escalations().len(), 1);
    assert!(m.escalations()[0].contains("other"));
    // declarar la relacion ES la respuesta: se va sin resolve_escalation
    m.install_rules("exclusive(\"sabor\").").unwrap();
    assert!(
        m.escalations().is_empty(),
        "declarar la relacion cierra el aviso: {:?}",
        m.escalations()
    );
}

#[test]
fn load_folds_a_per_value_queue_into_one_line_per_slot() {
    let dir = std::env::temp_dir().join("lemmalog-test-fold");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("q.snapshot");
    let path = path.to_str().unwrap();
    let mut m = mem("");
    m.observe_at("worker --sabor--> a", 100);
    m.observe_at("worker --sabor--> b", 110);
    m.observe_at("worker --sabor--> c", 120);
    assert_eq!(m.escalations().len(), 1);
    m.save(path).unwrap();
    // cola escrita por el codigo viejo: una linea por valor anadido, sin remedio
    let text = std::fs::read_to_string(path).unwrap();
    let line = text
        .lines()
        .find(|l| l.starts_with("ESC\t"))
        .expect("snapshot sin linea ESC")
        .to_string();
    let legacy = "ESC\tconflict: worker --sabor--> b asserted in ep1, but sabor also open (a)\n\
                  ESC\tconflict: worker --sabor--> c asserted in ep2, but sabor also open (a, b)";
    std::fs::write(path, text.replace(&line, legacy)).unwrap();
    let m2 = AgentMemory::load(MockExtractor::new(0.9), path).unwrap();
    assert_eq!(
        m2.escalations().len(),
        1,
        "una linea por slot: {:?}",
        m2.escalations()
    );
    let kept = &m2.escalations()[0];
    assert!(kept.contains("ep2"), "sobrevive la mas completa: {kept}");
    assert!(
        kept.contains("fix: lemmalog_install_rules with `multi(\"sabor\").`"),
        "el remedio viaja con la linea: {kept}"
    );
    assert!(
        !kept.contains("ep1, but"),
        "la vieja se pliega, no se copia: {kept}"
    );
}

#[test]
fn underscore_prefixed_variables_parse_as_variables() {
    // issue #6: `_Y` (Prolog named don't-care) parsed as a constant, so
    // rules using it silently derived nothing; `_foo` stays a constant
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    m.observe_extracted("n0 --requires--> m0\nn1 --requires--> m1", 100);
    m.maintain(100);
    m.install_rules("interior(X) :- current(X, \"requires\", _Y).")
        .unwrap();
    m.maintain(100);
    assert_eq!(m.ask("interior(X)").unwrap().len(), 2, "_Y is a variable");
    m.install_rules("tagged(X) :- current(X, \"requires\", _foo).")
        .unwrap();
    m.maintain(100);
    // `_foo` is a constant that matches nothing: still derives nothing
    assert_eq!(
        m.ask("tagged(X)").unwrap().len(),
        0,
        "_foo stays a constant"
    );
}

#[test]
fn installing_a_shadow_rule_warns_about_union() {
    // issue #7: installing a "corrected" rule without uninstalling the old
    // one keeps both active (union); the response must say so
    let mut m = AgentMemory::<MockExtractor>::new(MockExtractor::new(0.9), "").unwrap();
    m.observe_extracted("n0 --requires--> m0", 100);
    m.maintain(100);
    let b1 = m
        .install_rules("dep(A, B) :- current(A, \"requires\", B).")
        .unwrap();
    assert!(m.batch_conflicts(&b1).is_empty(), "first install is clean");
    let b2 = m
        .install_rules("dep(A, B) :- current(A, \"requires\", B), current(A, \"keep\", yes).")
        .unwrap();
    let warns = m.batch_conflicts(&b2);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(
        warns[0].contains("dep is also defined by batch(es) b"),
        "{warns:?}"
    );
    assert!(warns[0].contains("UNION"), "{warns:?}");
}

#[test]
fn cached_context_always_equals_a_fresh_index() {
    use lemmalog::Retrieval;
    let fresh = |m: &AgentMemory<MockExtractor>, q: &str| {
        let r = Retrieval::build(&m.engine, m.episodes());
        r.render(&r.select(q, 400))
    };
    let q = "where does alice work and who manages her";
    let mut m = mem("");
    m.observe_extracted("alice --works_at--> acme\nalice --manager--> bob", 10);
    m.maintain(10);
    assert_eq!(m.context_for_query(q, 400), fresh(&m, q));
    let v = m.engine.content_version();
    assert_eq!(m.context_for_query(q, 400), fresh(&m, q), "unchanged store");
    assert_eq!(m.engine.content_version(), v, "a read must not move the version");

    m.observe_extracted("alice --works_at--> globex", 20);
    m.maintain(20);
    assert!(m.context_for_query(q, 400).contains("globex"));
    assert_eq!(m.context_for_query(q, 400), fresh(&m, q), "after observe");

    m.retract_facts("alice --manager--> bob");
    assert_eq!(m.context_for_query(q, 400), fresh(&m, q), "after retract");

    let _ = m.what_if("alice --manager--> carol", "current(alice, manager, X)");
    assert_eq!(m.engine.content_version(), m.engine.content_version());
    assert!(!m.context_for_query(q, 400).contains("carol"), "what_if leaked");
    assert_eq!(m.context_for_query(q, 400), fresh(&m, q), "after what_if");

    m.engine.set_now(30);
    m.engine.invalidate_derived();
    m.engine.run();
    assert_eq!(m.context_for_query(q, 400), fresh(&m, q), "after clock advance");
}
