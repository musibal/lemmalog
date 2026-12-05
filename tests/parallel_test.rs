//! The parallel solver must be invisible: same rows, same confidence, same
//! provenance and the same `why` supports as the sequential evaluator, after
//! a cold run, an incremental update and a retraction.

use lemmalog::{Ann, Engine, Value};

const PROGRAM: &str = "current(E,R,O) :- edge(E,R,O,VF,VT,_), now(T), VF =< T, T < VT.\n\
    link(X, Y) :- current(X, \"r0\", Y).\n\
    link(X, Y) :- current(X, \"r1\", Y).\n\
    pair(X, Z) :- current(X, \"r2\", Y), current(Y, \"r3\", Z).\n\
    tagged(X, \"hot\") :- current(X, \"r4\", _), !current(X, \"r0\", _).\n\
    reach(X, Y) :- link(X, Y).\n\
    reach(X, Z) :- reach(X, Y), link(Y, Z).\n\
    fanout(X, count(Y)) :- current(X, _, Y).\n\
    lonely(X) :- current(X, \"r2\", _), !pair(X, _).";

fn engine(threads: usize) -> Engine {
    let mut e = Engine::new();
    e.solver_threads = threads;
    e.par_min = 1; // force the parallel path whenever threads > 1
    e.install_program(PROGRAM).unwrap();
    e.set_now(100);
    e
}

/// Deterministic pseudo-random facts with varied confidence and provenance.
fn load(e: &mut Engine, n: u64, salt: u64) {
    let mut x = 0x9e37_79b9_7f4a_7c15u64 ^ salt;
    for i in 0..n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let s = format!("n{}", x % 40);
        let r = format!("r{}", (x >> 8) % 5);
        let o = format!("n{}", (x >> 16) % 40);
        let conf = 0.5 + ((x >> 24) % 50) as f64 / 100.0;
        let ep = format!("ep{}", i % 13);
        let mut args: Vec<Value> = [s, r, o].iter().map(|v| e.sym(v)).collect();
        args.extend([Value::Int(0), Value::Int(i64::MAX), Value::Int(i as i64)]);
        e.declare("edge", &args, Ann::base(conf, [ep]));
    }
}

fn state(e: &Engine) -> Vec<String> {
    let mut out = Vec::new();
    for (pred, rel) in &e.relations {
        if pred.starts_with("__agg:") {
            continue;
        }
        for row in &rel.rows {
            out.push(format!(
                "{} {:.9} {:?} || {}",
                e.render_fact(pred, &row.key),
                row.fact.ann.conf,
                row.fact.ann.prov,
                e.why(pred, &row.key)
            ));
        }
    }
    out.sort();
    out
}

#[test]
fn parallel_and_sequential_evaluation_agree_exactly() {
    let mut seq = engine(1);
    let mut par = engine(4);
    for e in [&mut seq, &mut par] {
        load(e, 600, 1);
        e.run();
    }
    let cold = state(&seq);
    assert!(cold.len() > 1000, "program too small to exercise anything: {}", cold.len());
    assert_eq!(cold, state(&par), "cold run differs");

    for e in [&mut seq, &mut par] {
        load(e, 150, 2);
        e.run();
    }
    assert_eq!(state(&seq), state(&par), "incremental run differs");

    for e in [&mut seq, &mut par] {
        let victim = e.relations["edge"].rows[7].key.clone();
        e.retract("edge", &victim);
        e.run();
    }
    assert_eq!(state(&seq), state(&par), "retraction differs");
}
