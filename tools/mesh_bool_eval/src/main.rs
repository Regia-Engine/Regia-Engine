//! Prints per-operation acceptance without stopping after a candidate panic.
#[cfg(feature = "candidate")]
fn main() -> Result<(), String> {
    use mesh_bool_eval::{Op, adapter::Candidate, check_operation, fixtures, validation};
    if std::env::args().any(|a| a == "--invalid") {
        for input in mesh_bool_eval::diagnostics::cases() {
            println!(
                "{} {}",
                input.name,
                mesh_bool_eval::diagnostics::probe::<Candidate>(&input)
            );
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--source-regions") {
        use mesh_bool_eval::Backend;
        for mut case in fixtures::cases() {
            for m in [&mut case.a, &mut case.b] {
                m.faces = (0..m.triangles.len()).map(|i| i as u32 + 1000).collect();
            }
            for op in [Op::Union, Op::Difference, Op::Intersection] {
                let result = Candidate::boolean(&case.a, &case.b, op)
                    .and_then(|out| validation::contained_sources(&out, [&case.a, &case.b]));
                println!("{} {op:?} {result:?}", case.name);
            }
        }
        return Ok(());
    }
    let cases = if std::env::args().any(|a| a == "--extended") {
        fixtures::extended()
    } else if std::env::args().any(|a| a == "--large") {
        vec![fixtures::large()]
    } else {
        fixtures::cases()
    };
    let mut failures = 0;
    for case in cases {
        validation::closed(&case.a)?;
        validation::closed(&case.b)?;
        for (op, expected) in [Op::Union, Op::Difference, Op::Intersection]
            .into_iter()
            .zip(case.volumes)
        {
            let start = std::time::Instant::now();
            match std::panic::catch_unwind(|| check_operation::<Candidate>(&case, op, expected)) {
                Ok(Ok(hash)) => println!(
                    "{} {op:?} PASS {hash:016x} {:.6}s",
                    case.name,
                    start.elapsed().as_secs_f64()
                ),
                result => {
                    failures += 1;
                    println!(
                        "{} {op:?} FAIL {result:?} {:.6}s",
                        case.name,
                        start.elapsed().as_secs_f64()
                    );
                }
            }
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(format!("{failures} operations failed"))
    }
}
#[cfg(not(feature = "candidate"))]
fn main() {
    eprintln!("Select an evaluation candidate first.");
}
