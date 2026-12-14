//! DEC-001 / ARC-01: ORACLE builds and passes its tests with no simulation engine in its cargo tree
//! (AGENTS.md boundaries; ORACLE §2 DEC-001). The check reads the dependency tree cargo itself computes, so it
//! fails the moment EDICT, ANIMUS, OMEN, SCRIBE, host, godot, or link appears in any dependency kind.

#[test]
fn dec_001_no_simulation_engine_in_cargo_tree() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let out = std::process::Command::new("cargo")
        .args(["tree", "--manifest-path", &format!("{dir}/Cargo.toml"), "-e", "normal,dev,build", "--prefix", "none"])
        .output()
        .expect("cargo tree runs");
    assert!(out.status.success(), "cargo tree failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<String> = text.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).map(|l| l.to_string()).collect();
    assert!(lines.iter().any(|l| l.starts_with("blackaxiom-oracle ")), "the tree must list the crate itself: {lines:?}");
    let forbidden: Vec<String> = lines
        .iter()
        .filter(|l| {
            l.starts_with("blackaxiom-")
                && !l.starts_with("blackaxiom-oracle ")
                && !l.starts_with("blackaxiom-nexus ")
        })
        .cloned()
        .collect();
    assert!(forbidden.is_empty(), "forbidden crate in ORACLE cargo tree (DEC-001): {forbidden:?}");
}
