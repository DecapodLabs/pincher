use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Permanent release-liveness & automated cascade publication regression check (`#54`).
///
/// Ensures:
/// 1. `Cargo.toml` package version matches `CARGO_PKG_VERSION` and `Cargo.lock`'s `pincher` version.
/// 2. Compiled-in `decapod_kernel` dependency pin in `Cargo.toml` is an exact `=X.Y.Z` pin matching
///    both `decapod_kernel::library_version()` and `Cargo.lock`'s `decapod` package version.
/// 3. `.github/release.toml` configures `release-plz` (`CHANGELOG.md`, `v{{ version }}`,
///    `pr_labels = ["release"]`, `allow_dirty = true`).
/// 4. `.github/workflows/release.yml` replaces retired bare `.github/workflows/publish-crates.yml`,
///    running `release-plz/action@v0.5`, building native Apple Silicon `pincher` +
///    `pincher-v${VERSION}-darwin-arm64.sha256` assets on `macos-15`, and emitting
///    `upstream-release-published` cascade dispatches to `DecapodLabs/darkmatter` and
///    `DecapodLabs/homebrew-tap`.
/// 5. `.github/workflows/cascade-upgrade.yml` and `scripts/cascade-upgrade-deps.py` automate
///    upstream `decapod` upgrades gated behind fmt/clippy/test.
/// 6. `.decapod/config.toml` declares `source_coverage` for `decapod-validate.yml`, `release.yml`,
///    and `cascade-upgrade.yml`.
/// 7. `.gitignore` does not ignore tracked `Cargo.lock` (required by `release-plz`).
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

    let linked_decapod = decapod_kernel::library_version();
    let expected_decapod_pin = format!("={linked_decapod}");
    let decapod_dep = &cargo_toml["dependencies"]["decapod_kernel"];
    assert_eq!(
        decapod_dep["version"].as_str(),
        Some(expected_decapod_pin.as_str()),
        "decapod_kernel pin must remain an exact =X.Y.Z pin matching linked decapod_kernel"
    );

    let cargo_lock_raw = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
    let expected_lock_snippet = format!("name = \"pincher\"\nversion = \"{pkg_version}\"");
    assert!(
        cargo_lock_raw.contains(&expected_lock_snippet),
        "Cargo.lock pincher version drifted from Cargo.toml ({pkg_version})"
    );
    let expected_decapod_lock = format!("name = \"decapod\"\nversion = \"{linked_decapod}\"");
    assert!(
        cargo_lock_raw.contains(&expected_decapod_lock),
        "Cargo.lock decapod version drifted from linked decapod_kernel ({linked_decapod})"
    );

    let gitignore = fs::read_to_string(root.join(".gitignore")).expect("read .gitignore");
    let ignores_cargo_lock = gitignore.lines().map(str::trim).any(|line| {
        !line.is_empty()
            && !line.starts_with('#')
            && matches!(line, "Cargo.lock" | "/Cargo.lock" | "**/Cargo.lock")
    });
    assert!(
        !ignores_cargo_lock,
        ".gitignore must not list committed Cargo.lock (release-plz rejects ignored tracked Cargo.lock)"
    );

    assert!(
        !root.join(".github/workflows/publish-crates.yml").exists(),
        "bare .github/workflows/publish-crates.yml must stay retired in favor of release.yml"
    );

    let release_toml = fs::read_to_string(root.join(".github/release.toml"))
        .expect(".github/release.toml must exist for release-plz");
    for needle in [
        "changelog_update = true",
        "changelog_path = \"CHANGELOG.md\"",
        "git_tag_name = \"v{{ version }}\"",
        "pr_labels = [\"release\"]",
        "allow_dirty = true",
    ] {
        assert!(
            release_toml.contains(needle),
            ".github/release.toml missing required setting `{needle}`"
        );
    }

    let release_wf = fs::read_to_string(root.join(".github/workflows/release.yml"))
        .expect(".github/workflows/release.yml must exist for automated release cuts");
    for needle in [
        "release-plz/action@v0.5",
        "config: .github/release.toml",
        "CARGO_REGISTRY_TOKEN",
        "macos-15",
        "cargo build --release --locked --bin pincher",
        "pincher-v${VERSION}-darwin-arm64.sha256",
        "gh release upload",
        "upstream-release-published",
        "DecapodLabs/darkmatter",
        "DecapodLabs/homebrew-tap",
    ] {
        assert!(
            release_wf.contains(needle),
            "release.yml missing required contract `{needle}`"
        );
    }

    let cascade_wf = fs::read_to_string(root.join(".github/workflows/cascade-upgrade.yml"))
        .expect(".github/workflows/cascade-upgrade.yml must exist for dependency cascade");
    for needle in [
        "upstream-release-published",
        "scripts/cascade-upgrade-deps.py",
        "cargo test --locked",
        "cascade/deps-upgrade",
    ] {
        assert!(
            cascade_wf.contains(needle),
            "cascade-upgrade.yml missing required contract `{needle}`"
        );
    }
    assert!(
        root.join("scripts/cascade-upgrade-deps.py").is_file(),
        "scripts/cascade-upgrade-deps.py must exist"
    );

    let decapod_cfg =
        fs::read_to_string(root.join(".decapod/config.toml")).expect("read .decapod/config.toml");
    for covered in [
        ".github/workflows/decapod-validate.yml",
        ".github/workflows/release.yml",
        ".github/workflows/cascade-upgrade.yml",
    ] {
        assert!(
            decapod_cfg.contains(covered),
            ".decapod/config.toml must cover {covered} in source_coverage"
        );
    }
}
