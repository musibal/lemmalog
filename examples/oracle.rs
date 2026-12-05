//! Differential oracle over a real snapshot.
//!
//! Loads a snapshot with a FIXED clock, applies a deterministic sequence of
//! the operations the MCP server performs (observe + maintain, retract,
//! install, clock advance, what_if, uninstall), times every phase, and
//! after each phase writes the complete derived state — every row of every
//! relation with its confidence and provenance, sorted — to `<out>/NN-phase.txt`.
//!
//! Two builds must produce byte-identical dumps: that is the correctness gate
//! for any optimisation of the engine.
//!
//! cargo run --release --features mcp --example oracle -- <snapshot> <outdir> [now]

use lemmalog::agent::{AgentMemory, MockExtractor};
use std::time::Instant;

type Mem = AgentMemory<MockExtractor>;

fn dump(m: &Mem, path: &str) -> usize {
    let e = &m.engine;
    let mut lines: Vec<String> = Vec::new();
    for (pred, rel) in &e.relations {
        // `__agg:` scratch relations carry an absolute clause index in their
        // name; they are an implementation detail, not part of the answer.
        if pred.starts_with("__agg:") {
            continue;
        }
        for row in &rel.rows {
            let args: Vec<String> = row.key.iter().map(|v| e.interner.display(v)).collect();
            let prov: Vec<&str> = row.fact.ann.prov.iter().map(String::as_str).collect();
            lines.push(format!(
                "{pred}({})\t{:.6}\t{}",
                args.join(", "),
                row.fact.ann.conf,
                prov.join(",")
            ));
        }
    }
    lines.sort_unstable();
    lines.dedup();
    std::fs::write(path, lines.join("\n") + "\n").expect("write dump");
    lines.len()
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let snap = &a[1];
    let out = &a[2];
    // Fixed reader clock so both builds see the same `current/3`.
    let now: i64 = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(1_796_500_000);
    std::fs::create_dir_all(out).unwrap();
    let mut step = 0usize;
    let mut phase = |m: &Mem, name: &str, t: Instant| {
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let n = dump(m, &format!("{out}/{step:02}-{name}.txt"));
        println!("{name:<24} {ms:>10.1} ms  rows={n}");
        step += 1;
    };

    let t = Instant::now();
    let mut m = Mem::load(MockExtractor::new(0.9), snap).expect("load");
    m.engine.set_now(now);
    m.engine.invalidate_derived();
    m.engine.run();
    phase(&m, "load", t);

    let t = Instant::now();
    let (_r, _d) = m.observe_extracted(
        "oracle_e --oracle_p[1.0]--> v1\nmusibal_robot_bridge --llama_rpc[1.0]--> musibal_robot",
        now,
    );
    m.maintain(now);
    phase(&m, "observe", t);

    // New tuples that DO match negated literals: closes an open hypothesis
    // (`!settled`), gives an owner to an ownerless item (`!current(X,
    // "requiere_ok_humano", "no")`) and evidence to an unevidenced one.
    let t = Instant::now();
    let (_r, _d) = m.observe_extracted(
        "H_panel_dos_clases_tipo_fallo --status[1.0]--> refuted\n\
         mcl-1l36 --requiere_ok_humano[1.0]--> no\n\
         H_needle_embeddings --evidencia[1.0]--> oracle_ev",
        now,
    );
    m.maintain(now);
    phase(&m, "observe_neg", t);

    let t = Instant::now();
    let (done, missing, died) = m.retract_facts(
        "lemmajevgaun --corre_en--> hbd-24\nH_panel_dos_clases_tipo_fallo --status--> refuted",
    );
    // the consequence report is part of the answer too
    std::fs::write(
        format!("{out}/retract-report.txt"),
        format!("done={done:?}\nmissing={missing:?}\ndied:\n{}\n", died.join("\n")),
    )
    .unwrap();
    println!("retract died={}", died.len());
    phase(&m, "retract", t);

    let t = Instant::now();
    let id = m
        .install_rules("oracle_r(A, B) :- current(A, \"llama_rpc\", B), !current(B, \"llama_rpc\", A).")
        .expect("install");
    m.engine.run();
    phase(&m, "install", t);

    let t = Instant::now();
    let later = now + 30 * 86_400;
    let old = m.engine.now;
    let inert = m.engine.clock_advance_is_inert(old, later);
    m.engine.set_now(later);
    if !inert {
        m.engine.invalidate_derived();
    }
    m.engine.run();
    phase(&m, "clock", t);

    let t = Instant::now();
    let (rows, _) = m
        .what_if("musibal_robot --llama_rpc[1.0]--> musibal_gateway", "alcanza(musibal_app, X)")
        .expect("what_if");
    println!("what_if rows={}", rows.len());
    phase(&m, "what_if", t);

    let t = Instant::now();
    m.engine.uninstall(&id);
    m.engine.run();
    phase(&m, "uninstall", t);

    let t = Instant::now();
    m.save(&format!("{out}/saved.snapshot")).unwrap();
    phase(&m, "save", t);
}
