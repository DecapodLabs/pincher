use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Permanent release-liveness & publication-hygiene regression check (`#54`).
///
/// Ensures:
/// 1. `Cargo.toml` package version matches `Cargo.lock`'s `pincher` package version (no silent drift).
/// 2. Compiled-in `decapod_kernel` dependency pin remains explicit and locked (`=0.185.0`).
/// 3. `.github/workflows/publish-crates.yml` exists, enforces least-privilege `contents: read`,
///    triggers on `v*` tags + `workflow_dispatch`, uses `CARGO_REGISTRY_TOKEN`, and runs
///    `cargo publish --locked`.
/// 4. `.decapod/config.toml` declares `source_coverage` for `.github/workflows/publish-crates.yml`.
#[test]
fn release_liveness_and_publish_workflow_contract_are_intact() {
    let root = repo_root();

    let cargo_toml_raw = fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml");
    let cargo_toml: toml::Value = cargo_toml_raw.parse().expect("parse Cargo.toml");
    let pkg_version = cargo_toml["package"]["version"]
        .as_str()
        .expect("package.version");
    assert!(
        !pkg_version.trim().is_empty() && pkg_version.split('.').count() == 3,
        "Cargo.toml package.version must be valid semver, got: {pkg_version}"
    );
    assert_eq!(
        pkg_version,
        env!("CARGO_PKG_VERSION"),
        "Cargo.toml version must match compiled CARGO_PKG_VERSION"
    );

    let decapod_dep = &cargo_toml["dependencies"]["decapod_kernel"];
    assert_eq!(
        decapod_dep["version"].as_str(),
        Some("=0.185.0"),
        "decapod_kernel pin must remain frozen at =0.185.0 unless explicitly upgraded"
    );

    let cargo_lock_raw = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
    let expected_lock_snippet = format!("name = \"pincher\"\nversion = \"{pkg_version}\"");
    assert!(
        cargo_lock_raw.contains(&expected_lock_snippet),
        "Cargo.lock pincher version drifted from Cargo.toml ({pkg_version})"
    );

    let workflow_path = root.join(".github/workflows/publish-crates.yml");
    let workflow = fs::read_to_string(&workflow_path)
        .expect(".github/workflows/publish-crates.yml must exist for automated crates.io releases");
    assert!(
        workflow.contains("contents: read"),
        "publish-crates.yml must keep least-privilege `contents: read`"
    );
    assert!(
        workflow.contains("- 'v*'"),
        "publish-crates.yml must trigger on `v*` release tags"
    );
    assert!(
        workflow.contains("workflow_dispatch"),
        "publish-crates.yml must retain `workflow_dispatch` recovery trigger"
    );
    assert!(
        workflow.contains("CARGO_REGISTRY_TOKEN"),
        "publish-crates.yml must pass CARGO_REGISTRY_TOKEN for crates.io publication"
    );
    assert!(
        workflow.contains("cargo publish --locked"),
        "publish-crates.yml must run `cargo publish --locked`"
    );

    let decapod_cfg =
        fs::read_to_string(root.join(".decapod/config.toml")).expect("read .decapod/config.toml");
    assert!(
        decapod_cfg.contains(".github/workflows/publish-crates.yml"),
        ".decapod/config.toml must cover .github/workflows/publish-crates.yml in source_coverage"
    );
}
