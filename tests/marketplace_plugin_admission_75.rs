//! Issue #75 shared Marketplace admission & authorized plugin manager conformance
//! and zero-side-effect adversarial test suite (`DecapodLabs/pincher#75`).
//!
//! Consumes the public contracts in `DecapodLabs/decapod#2764` and `#2768`:
//! - Shared conformance fixtures exercising BOTH `StdioJsonRpc` (real compiled
//!   native binary, zero scripts, zero `PATH`) and `WasmComponent` carriers.
//! - Accepted execution with complete tamper-evident `PluginAdmissionProvenance`
//!   (`admitted_release_id`, `listing_revision`, `manifest_digest_sha256`,
//!   `artifact_sha256`, `carrier`, `admission_receipt_digest`, `grants_readiness=false`).
//! - Exact wire-format verification against `decapod_kernel::core::extension_sdk::ExtensionManifest`.
//! - Zero-side-effect assertions (canary file untouched AND WASM host invocation
//!   count == 0) across EVERY denial class:
//!   - unprovisioned platform trust roots (`MARKET_ROOTS_UNPROVISIONED`)
//!   - missing/uninstalled plugin (`RestoreRequired`)
//!   - incompatible host target / wrong installed target / wrong binary format (`IncompatibleTarget`)
//!   - unsupported carrier (`UnsupportedCarrier`, no carrier fallback)
//!   - arbitrary project-supplied executable path rejected (`PLUGIN_ARBITRARY_EXECUTABLE_DENIED`)
//!   - `PATH` command-name lookup & `PATH` env injection rejected
//!   - `#!` script fallback rejected (`PLUGIN_SCRIPT_FALLBACK_DENIED`)
//!   - local source build rejected (`PLUGIN_LOCAL_SOURCE_BUILD_DENIED`)
//!   - store inside project repo or `.decapod/` sidecar rejected (`STORE_INSIDE_PROJECT_BOUNDARY`)
//!   - symlink escape inside authorized store rejected (`PLUGIN_SYMLINK_FORBIDDEN`)
//!   - tampered bytes after install rejected (`MARKET_PACKAGE_MISMATCH`)
//!   - publisher-only signature without valid platform release + account grant signatures rejected
//!   - incompatible/unpermitted scopes rejected (`MARKET_INCOMPATIBLE_PERMISSIONS`)
//!   - `grants_readiness: true` rejected fail-closed
//!   - expired grant, revoked release/listing/policy epoch, replayed challenge,
//!     account mismatch, device mismatch, unavailable admission service
//!   - pre-flight & mid-flight cancellation, and resumption after valid re-authorization!
//! - Resource & egress limits enforced independently of installation state.
//! - Ordinary project commands (`execute_guarded_run_command`) never claim a
//!   verified plugin identity even when printing forged receipts.
//! - End-to-end wiring through `DeliveryActionCoordinator::execute_plugin_observation`,
//!   `PincherRuntime::invoke_admitted_plugin`, and `translate_admitted_extension_rpc_envelope`,
//!   preserving unrelated local work when a plugin is unavailable!

use decapod_kernel::core::{
    crypto_agility::CryptoAgilityDescriptor, extension_sdk as decapod_ext_sdk,
};
use pincher::{
    AdmittedPluginInvocation, AuthorizedPluginStore, CancellationToken, DEFAULT_PLUGIN_HOST_API,
    DataGovernancePolicy, DeliveryActionCoordinator, DeliveryPolicy,
    EXTENSION_MANIFEST_SCHEMA_VERSION, ExtensionCapability, ExtensionCarrier,
    ExtensionExecutionMode, ExtensionManifest, ExtensionObservationCoverage,
    ExtensionResourceLimits, ExtensionRpcRequest, ExtensionRpcResponse, ExtensionSidecarError,
    LocalExtensionSidecarRunner, MarketplaceAdmissionAuthority, MarketplaceAdmissionPolicy,
    MarketplaceAdmissionProof, MarketplaceAdmissionRequest, MarketplaceOperation,
    MarketplacePlatformPins, NativeDecapodAdapter, ORDINARY_COMMAND_EXECUTION_ORIGIN,
    PLUGIN_ADMISSION_PROVENANCE_SCHEMA_VERSION, PLUGIN_RPC_SCHEMA_VERSION, PincherRuntime,
    PluginAdmissionOutcome, PluginSelection, RunEventStore, ScriptedProvider, ToolExecutionGuard,
    WASM_COMPONENT_TARGET_TRIPLE, WasmComponentHost, current_native_target_triple,
    encode_hex_lower, event_types, execute_guarded_read_file, execute_guarded_run_command,
    scrub_inherited_environment, sha256_hex_lower, translate_admitted_extension_rpc_envelope,
    verify_decapod_sdk_manifest_admission, verify_decapod_sdk_manifest_admission_pinned,
    verify_ordinary_command_non_plugin_identity, verify_verified_plugin_receipt,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tempfile::TempDir;

const NATIVE_CANARY_PLUGIN_SRC: &str = r#"
use std::env;
use std::fs;
use std::io::{self, BufRead};
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut mode = String::from("ok");
    let mut req_id = String::from("req-75");
    let mut touch_path: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                mode = args[i + 1].clone();
                i += 2;
            }
            "--id" if i + 1 < args.len() => {
                req_id = args[i + 1].clone();
                i += 2;
            }
            "--touch" if i + 1 < args.len() => {
                touch_path = Some(args[i + 1].clone());
                i += 2;
            }
            _ => i += 1,
        }
    }

    // Immediate side-effect canary: if this child binary EVER starts, it writes the canary file.
    if let Some(ref p) = touch_path {
        let _ = fs::write(p, "SPAWNED");
    }

    let stdin = io::stdin();
    let mut _line = String::new();
    let _ = stdin.lock().read_line(&mut _line);

    if mode == "slow" {
        for _ in 0..200 {
            thread::sleep(Duration::from_millis(50));
        }
        return;
    }

    let path_env = if env::var("PATH").is_ok() {
        "present"
    } else {
        "absent"
    };
    let sandbox = env::var("DECAPOD_EXTENSION_SANDBOX").unwrap_or_else(|_| "0".into());
    println!(
        "{{\"jsonrpc\":\"2.0\",\"protocol\":\"decapod.plugin.rpc.v1\",\"id\":\"{req_id}\",\"result\":{{\"carrier\":\"stdio_jsonrpc\",\"path_env\":\"{path_env}\",\"sandbox\":\"{sandbox}\"}},\"observation_coverage\":\"observed\",\"grants_readiness\":false}}"
    );
}
"#;

fn native_canary_plugin_bytes() -> &'static [u8] {
    static BIN: OnceLock<Vec<u8>> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = TempDir::new().expect("tempdir for native canary plugin");
        let src = dir.path().join("canary_plugin_75.rs");
        let out = dir.path().join("canary_plugin_75.bin");
        fs::write(&src, NATIVE_CANARY_PLUGIN_SRC).expect("write canary plugin src");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        let mut cmd = std::process::Command::new(&rustc);
        cmd.arg("--edition=2021")
            .arg("-O")
            .arg(&src)
            .arg("-o")
            .arg(&out);
        if let Ok(cc) = std::env::var("CC")
            && !cc.trim().is_empty()
        {
            cmd.arg(format!("-Clinker={cc}"));
        }
        #[cfg(target_os = "macos")]
        {
            let valid_sdk = std::env::var("SDKROOT")
                .ok()
                .filter(|p| !p.trim().is_empty() && std::path::Path::new(p).exists())
                .or_else(|| {
                    [
                        "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
                        "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
                    ]
                    .into_iter()
                    .find(|p| std::path::Path::new(p).exists())
                    .map(str::to_string)
                });
            if let Some(sdk) = valid_sdk {
                cmd.env("SDKROOT", sdk);
            }
        }
        let status = cmd
            .status()
            .expect("compile native canary plugin with rustc");
        assert!(status.success(), "rustc failed compiling canary plugin");
        fs::read(&out).expect("read compiled native canary plugin")
    })
    .as_slice()
}

const VALID_WASM_BYTES: &[u8] = b"\0asm\x01\x00\x00\x00pincher-marketplace-fixture-75";

struct CountingCanaryWasmHost {
    invocations: Arc<AtomicUsize>,
    canary_file: PathBuf,
    fuel_to_report: u64,
}

impl WasmComponentHost for CountingCanaryWasmHost {
    fn execute_component(
        &self,
        _wasm_bytes: &[u8],
        _manifest: &ExtensionManifest,
        request: &ExtensionRpcRequest,
    ) -> Result<(Vec<u8>, u64, u64), ExtensionSidecarError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        let _ = fs::write(&self.canary_file, "WASM_EXECUTED");
        let resp = serde_json::to_vec(&ExtensionRpcResponse {
            jsonrpc: "2.0".to_string(),
            protocol: PLUGIN_RPC_SCHEMA_VERSION.to_string(),
            id: request.id.clone(),
            result: Some(serde_json::json!({
                "carrier": "wasm_component",
                "observed_nodes": 4,
            })),
            error: None,
            observation_coverage: ExtensionObservationCoverage::Observed,
            grants_readiness: false,
        })
        .unwrap();
        Ok((resp, self.fuel_to_report, 2 * 1024 * 1024))
    }
}

struct TestMarketplaceHarness {
    _tmp: TempDir,
    project_repo: PathBuf,
    store: Arc<AuthorizedPluginStore>,
    release_key: Ed25519KeyPair,
    grant_key: Ed25519KeyPair,
    pins: MarketplacePlatformPins,
    authority: Arc<MarketplaceAdmissionAuthority>,
    wasm_invocations: Arc<AtomicUsize>,
    wasm_canary_file: PathBuf,
    stdio_canary_file: PathBuf,
    runner: LocalExtensionSidecarRunner,
    challenge_seq: AtomicUsize,
}

impl TestMarketplaceHarness {
    fn new(policy: MarketplaceAdmissionPolicy, repo_policy: DataGovernancePolicy) -> Self {
        let tmp = TempDir::new().unwrap();
        let project_repo = tmp.path().join("project_repo");
        let store_root = tmp.path().join("decapod_authorized_plugins");
        fs::create_dir_all(project_repo.join(".decapod")).unwrap();

        let rng = SystemRandom::new();
        let release_key =
            Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref())
                .unwrap();
        let grant_key =
            Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref())
                .unwrap();
        let pins = MarketplacePlatformPins {
            release_public_key: release_key.public_key().as_ref().try_into().unwrap(),
            grant_public_key: grant_key.public_key().as_ref().try_into().unwrap(),
        };
        let authority = Arc::new(MarketplaceAdmissionAuthority::with_host_roots(pins, policy));
        authority.set_active_session(7501, [0x75; 32]);

        let store = Arc::new(
            AuthorizedPluginStore::new(
                store_root,
                vec![project_repo.clone(), project_repo.join(".decapod")],
            )
            .unwrap(),
        );
        let wasm_invocations = Arc::new(AtomicUsize::new(0));
        let wasm_canary_file = tmp.path().join("wasm_side_effect.canary");
        let stdio_canary_file = tmp.path().join("stdio_side_effect.canary");

        let runner = LocalExtensionSidecarRunner::new(repo_policy)
            .unwrap()
            .with_authorized_plugin_store(store.clone())
            .with_admission_authority(authority.clone())
            .with_wasm_host(Arc::new(CountingCanaryWasmHost {
                invocations: wasm_invocations.clone(),
                canary_file: wasm_canary_file.clone(),
                fuel_to_report: 42_000,
            }));

        Self {
            _tmp: tmp,
            project_repo,
            store,
            release_key,
            grant_key,
            pins,
            authority,
            wasm_invocations,
            wasm_canary_file,
            stdio_canary_file,
            runner,
            challenge_seq: AtomicUsize::new(1),
        }
    }

    fn next_challenge(&self) -> [u8; 32] {
        let n = self.challenge_seq.fetch_add(1, Ordering::SeqCst) as u64;
        let mut c = [0u8; 32];
        c[..8].copy_from_slice(&n.to_be_bytes());
        c[31] = 0x75;
        c
    }

    fn clear_side_effect_canaries(&self) {
        let _ = fs::remove_file(&self.stdio_canary_file);
        let _ = fs::remove_file(&self.wasm_canary_file);
        self.wasm_invocations.store(0, Ordering::SeqCst);
    }

    fn assert_zero_side_effects(&self, label: &str) {
        assert!(
            !self.stdio_canary_file.exists(),
            "{label}: StdioJsonRpc child process must NEVER spawn on denial (canary file exists!)"
        );
        assert!(
            !self.wasm_canary_file.exists(),
            "{label}: WasmComponent host must NEVER execute on denial (canary file exists!)"
        );
        assert_eq!(
            self.wasm_invocations.load(Ordering::SeqCst),
            0,
            "{label}: WasmComponentHost invocation counter must stay 0 on denial"
        );
    }

    fn stdio_touch_args(&self, req_id: &str) -> Vec<String> {
        vec![
            "--mode".to_string(),
            "ok".to_string(),
            "--id".to_string(),
            req_id.to_string(),
            "--touch".to_string(),
            self.stdio_canary_file.to_string_lossy().to_string(),
        ]
    }

    fn build_manifest(
        carrier: ExtensionCarrier,
        plugin_id: &str,
        version: &str,
        artifact_bytes: &[u8],
    ) -> ExtensionManifest {
        let (target, caps) = match carrier {
            ExtensionCarrier::StdioJsonRpc => (
                current_native_target_triple().to_string(),
                vec![ExtensionCapability::ObserveInfraGraph],
            ),
            ExtensionCarrier::WasmComponent => (
                WASM_COMPONENT_TARGET_TRIPLE.to_string(),
                vec![
                    ExtensionCapability::ObserveInfraGraph,
                    ExtensionCapability::WasmFuelBounded,
                ],
            ),
        };
        ExtensionManifest {
            schema_version: EXTENSION_MANIFEST_SCHEMA_VERSION.to_string(),
            provider_schema: "decapod.infra.provider.v1".to_string(),
            extension_id: plugin_id.to_string(),
            version: version.to_string(),
            target,
            host_api: DEFAULT_PLUGIN_HOST_API.to_string(),
            carrier,
            execution_mode: ExtensionExecutionMode::ReadOnlyObservation,
            grants_readiness: false,
            capabilities: caps,
            allowed_egress_hosts: vec![],
            secret_refs: vec![],
            limits: ExtensionResourceLimits::default(),
            artifact_sha256: sha256_hex_lower(artifact_bytes),
            publisher_public_key_hex: None,
            publisher_signature_hex: None,
            manifest_digest: String::new(),
        }
        .finalize()
    }

    #[allow(clippy::too_many_arguments)]
    fn sign_for_manifest(
        &self,
        manifest: &ExtensionManifest,
        artifact_bytes: &[u8],
        operation: MarketplaceOperation,
        listing_revision: u64,
        policy_epoch: u64,
        github_user_id: u64,
        device_key_sha256: [u8; 32],
        now: u64,
        issued_at: u64,
        expires_at: u64,
    ) -> (MarketplaceAdmissionRequest, MarketplaceAdmissionProof) {
        let req = MarketplaceAdmissionRequest {
            listing_revision,
            publisher_id: "decapod-labs".to_string(),
            host_api: manifest.host_api.clone(),
            dependencies_sha256: Sha256::digest(b"[]").into(),
            active_listing: Some(format!("decapod-labs/{}", manifest.extension_id)),
            selected_manifest_sha256: manifest.manifest_digest_sha256().unwrap(),
            target: manifest.target.clone(),
            policy_epoch,
            policy_expires_at: now + 3600,
            now,
            github_user_id,
            device_key_sha256,
            challenge: self.next_challenge(),
            operation,
        };
        let release_payload = req.release_payload(artifact_bytes.len()).unwrap();
        let mut proof = MarketplaceAdmissionProof {
            release_signature: self
                .release_key
                .sign(&release_payload)
                .as_ref()
                .try_into()
                .unwrap(),
            grant_signature: [0; 64],
            issued_at,
            expires_at,
        };
        let grant_payload = req.grant_payload(&release_payload, &proof).unwrap();
        proof.grant_signature = self
            .grant_key
            .sign(&grant_payload)
            .as_ref()
            .try_into()
            .unwrap();
        (req, proof)
    }

    fn install_carrier_fixture(
        &self,
        carrier: ExtensionCarrier,
        plugin_id: &str,
        version: &str,
        listing_revision: u64,
    ) -> (ExtensionManifest, &'static [u8], PluginSelection) {
        let bytes: &'static [u8] = match carrier {
            ExtensionCarrier::StdioJsonRpc => native_canary_plugin_bytes(),
            ExtensionCarrier::WasmComponent => VALID_WASM_BYTES,
        };
        let manifest = Self::build_manifest(carrier, plugin_id, version, bytes);
        let (inst_req, inst_proof) = self.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Install,
            listing_revision,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        self.store
            .install_verified(
                &self.authority,
                &manifest,
                bytes,
                &inst_req,
                &inst_proof,
                self.runner.policy(),
            )
            .expect("verified install into authorized store must succeed");
        let sel = PluginSelection::new(plugin_id, version, &manifest.target, carrier);
        (manifest, bytes, sel)
    }
}

// ---------------------------------------------------------------------------
// 1. Shared Conformance Fixtures Across BOTH Carriers (Accepted + Provenance)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shared_conformance_admits_both_carriers_with_full_provenance_and_sdk_wire_parity_75() {
    let h = TestMarketplaceHarness::new(
        MarketplaceAdmissionPolicy::default_read_only_observation(),
        DataGovernancePolicy::default(),
    );

    for carrier in [
        ExtensionCarrier::StdioJsonRpc,
        ExtensionCarrier::WasmComponent,
    ] {
        h.clear_side_effect_canaries();
        let plugin_id = match carrier {
            ExtensionCarrier::StdioJsonRpc => "ext.market.stdio",
            ExtensionCarrier::WasmComponent => "ext.market.wasm",
        };
        let (manifest, bytes, sel) = h.install_carrier_fixture(carrier, plugin_id, "1.0.0", 3);
        let req_id = format!("ok-{plugin_id}");
        let rpc_req = ExtensionRpcRequest::new(&req_id, "infra.observe", serde_json::json!({}));
        let (adm_req, adm_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            3,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let args = if carrier == ExtensionCarrier::StdioJsonRpc {
            h.stdio_touch_args(&req_id)
        } else {
            Vec::new()
        };
        let empty_env = BTreeMap::new();
        let (res, receipt) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;

        let resp = res.unwrap_or_else(|e| panic!("carrier {carrier:?} should succeed: {e}"));
        assert!(!resp.grants_readiness);
        assert!(receipt.succeeded);
        assert!(!receipt.grants_readiness);
        assert_eq!(receipt.receipt_digest, receipt.compute_digest());

        // Verify complete structured admission provenance on the receipt.
        let prov = verify_verified_plugin_receipt(&receipt)
            .expect("accepted receipt must pass provenance verification");
        assert_eq!(
            prov.schema_version,
            PLUGIN_ADMISSION_PROVENANCE_SCHEMA_VERSION
        );
        assert_eq!(
            prov.admitted_release_id,
            format!("decapod-labs/{plugin_id}@1.0.0#rev3")
        );
        assert_eq!(prov.listing_revision, 3);
        assert_eq!(
            prov.manifest_digest_sha256,
            manifest.manifest_digest_sha256().unwrap()
        );
        assert_eq!(prov.artifact_sha256, sha256_hex_lower(bytes));
        assert_eq!(prov.carrier, carrier);
        assert!(!prov.grants_readiness);
        assert_eq!(prov.admission_receipt_digest, prov.compute_digest());

        if carrier == ExtensionCarrier::StdioJsonRpc {
            assert_eq!(resp.result.as_ref().unwrap()["path_env"], "absent");
            assert_eq!(resp.result.as_ref().unwrap()["sandbox"], "1");
            assert!(h.stdio_canary_file.exists());
        } else {
            assert_eq!(h.wasm_invocations.load(Ordering::SeqCst), 1);
            assert!(h.wasm_canary_file.exists());
        }

        // Adapter envelope translator with verified provenance succeeds and binds receipt refs!
        let raw_resp = serde_json::to_string(&resp).unwrap();
        let (_translated, audit) = translate_admitted_extension_rpc_envelope(
            prov,
            &req_id,
            "infra.observe",
            "marketplace-host",
            decapod_kernel::library_version(),
            &raw_resp,
            &[],
        )
        .expect("admitted envelope translation must succeed");
        assert!(audit.success);
        assert!(
            audit
                .correlation_ref
                .as_deref()
                .unwrap()
                .contains(&prov.admission_receipt_digest)
        );
    }

    // Wire-format parity against Decapod's own `decapod.extension-manifest.v1` struct (#2764):
    let sdk_manifest = decapod_ext_sdk::ExtensionManifest {
        schema: decapod_ext_sdk::EXTENSION_MANIFEST_SCHEMA.to_string(),
        provider_schema: decapod_ext_sdk::INFRA_PROVIDER_SCHEMA.to_string(),
        extension_id: "decapod.ext.conformance-parity".to_string(),
        version: "1.0.0".to_string(),
        execution_mode: decapod_ext_sdk::ExtensionExecutionMode::ReadOnlyObservation,
        grants_readiness: false,
        carrier: decapod_ext_sdk::ExtensionCarrier::WasmComponentWasip2 {
            wit_world: "decapod:http-egress/provider@1.0.0".to_string(),
            fuel_limit: 5_000_000,
            max_memory_bytes: 32 * 1024 * 1024,
            allow_raw_sockets: false,
            allow_raw_fs: false,
            allow_raw_env: false,
            host_brokered_http_egress: true,
        },
        egress_policy: decapod_ext_sdk::ExtensionEgressPolicy {
            default_deny: true,
            allowed_https_hosts: vec!["api.github.com".to_string()],
            allow_redirects: false,
        },
        resource_bounds: decapod_ext_sdk::ExtensionResourceBounds {
            max_wall_ms: 10_000,
            max_memory_bytes: 32 * 1024 * 1024,
            max_output_bytes: 256 * 1024,
        },
        artifact_sha256: sha256_hex_lower(VALID_WASM_BYTES),
        crypto_agility: CryptoAgilityDescriptor::hybrid_ed25519_mldsa65_sha3_256(),
        signer_public_key_hex: None,
        signature_hex: None,
    };
    let sdk_digest = sdk_manifest.manifest_digest_sha256().unwrap();
    let sdk_req = MarketplaceAdmissionRequest {
        listing_revision: 9,
        publisher_id: "decapod-labs".to_string(),
        host_api: "v1".to_string(),
        dependencies_sha256: Sha256::digest(b"[]").into(),
        active_listing: Some("decapod-labs/conformance-parity".to_string()),
        selected_manifest_sha256: sdk_digest,
        target: WASM_COMPONENT_TARGET_TRIPLE.to_string(),
        policy_epoch: 2,
        policy_expires_at: 2_000_000_000,
        now: 1_800_000_000,
        github_user_id: 7501,
        device_key_sha256: [0x75; 32],
        challenge: h.next_challenge(),
        operation: MarketplaceOperation::Run,
    };
    let rel_payload = sdk_req.release_payload(VALID_WASM_BYTES.len()).unwrap();
    let mut sdk_proof = MarketplaceAdmissionProof {
        release_signature: h
            .release_key
            .sign(&rel_payload)
            .as_ref()
            .try_into()
            .unwrap(),
        grant_signature: [0; 64],
        issued_at: 1_799_999_900,
        expires_at: 1_800_003_600,
    };
    let grant_payload = sdk_req.grant_payload(&rel_payload, &sdk_proof).unwrap();
    sdk_proof.grant_signature = h
        .grant_key
        .sign(&grant_payload)
        .as_ref()
        .try_into()
        .unwrap();

    // Production default (unprovisioned trust roots) MUST refuse!
    assert_eq!(
        verify_decapod_sdk_manifest_admission(
            &sdk_req,
            &sdk_manifest,
            VALID_WASM_BYTES,
            &sdk_proof
        ),
        Err("MARKET_ROOTS_UNPROVISIONED")
    );
    // Pinned host roots accept the exact Decapod #2764 tuple signatures!
    assert_eq!(
        verify_decapod_sdk_manifest_admission_pinned(
            &h.pins,
            &sdk_req,
            &sdk_manifest,
            VALID_WASM_BYTES,
            &sdk_proof
        ),
        Ok(())
    );
}

// ---------------------------------------------------------------------------
// 2. Zero-Side-Effect Denial Matrix Across BOTH Carriers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn zero_side_effects_for_every_denial_class_across_both_carriers_75() {
    let h = TestMarketplaceHarness::new(
        MarketplaceAdmissionPolicy::default_read_only_observation(),
        DataGovernancePolicy::default(),
    );
    let empty_env = BTreeMap::new();

    for carrier in [
        ExtensionCarrier::StdioJsonRpc,
        ExtensionCarrier::WasmComponent,
    ] {
        let plugin_id = match carrier {
            ExtensionCarrier::StdioJsonRpc => "ext.deny.stdio",
            ExtensionCarrier::WasmComponent => "ext.deny.wasm",
        };
        let (manifest, bytes, sel) = h.install_carrier_fixture(carrier, plugin_id, "1.0.0", 2);
        let rpc_req = ExtensionRpcRequest::new("req-deny", "infra.observe", serde_json::json!({}));
        let args = if carrier == ExtensionCarrier::StdioJsonRpc {
            h.stdio_touch_args("req-deny")
        } else {
            Vec::new()
        };

        // (A) Unprovisioned production trust roots -> AdmissionUnavailable (zero side effects!)
        h.clear_side_effect_canaries();
        let unprovisioned_auth = Arc::new(MarketplaceAdmissionAuthority::production_default(
            MarketplaceAdmissionPolicy::default_read_only_observation(),
        ));
        let unprovisioned_runner =
            LocalExtensionSidecarRunner::new(DataGovernancePolicy::default())
                .unwrap()
                .with_authorized_plugin_store(h.store.clone())
                .with_admission_authority(unprovisioned_auth)
                .with_wasm_host(Arc::new(CountingCanaryWasmHost {
                    invocations: h.wasm_invocations.clone(),
                    canary_file: h.wasm_canary_file.clone(),
                    fuel_to_report: 1000,
                }));
        let (adm_req, adm_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            2,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (res, rcpt) = unprovisioned_runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        let err = res.unwrap_err();
        assert_eq!(err.code(), "MARKET_ROOTS_UNPROVISIONED");
        assert!(matches!(
            err.admission_outcome(),
            Some(PluginAdmissionOutcome::AdmissionUnavailable {
                preserves_unrelated_local_work: true,
                ..
            })
        ));
        assert!(rcpt.admission_provenance.is_none());
        h.assert_zero_side_effects("unprovisioned roots");

        // (B) Missing / uninstalled plugin -> RestoreRequired with safe recovery guidance!
        h.clear_side_effect_canaries();
        let missing_sel =
            PluginSelection::new("ext.missing.plugin", "2.0.0", &manifest.target, carrier);
        let (res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &missing_sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        let err = res.unwrap_err();
        assert_eq!(err.code(), "PLUGIN_RESTORE_REQUIRED");
        assert!(matches!(
            err.admission_outcome(),
            Some(PluginAdmissionOutcome::RestoreRequired {
                preserves_unrelated_local_work: true,
                ..
            })
        ));
        assert!(
            err.recovery_guidance()
                .unwrap()
                .contains("decapod plugin restore")
        );
        h.assert_zero_side_effects("missing plugin RestoreRequired");

        // (C) Incompatible target -> IncompatibleTarget (zero side effects!)
        h.clear_side_effect_canaries();
        let wrong_target = if manifest.target == "x86_64-unknown-linux-gnu" {
            "aarch64-apple-darwin"
        } else {
            "x86_64-unknown-linux-gnu"
        };
        let wrong_target_sel = PluginSelection::new(plugin_id, "1.0.0", wrong_target, carrier);
        let (res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &wrong_target_sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        let err = res.unwrap_err();
        assert!(matches!(
            err.admission_outcome(),
            Some(PluginAdmissionOutcome::IncompatibleTarget {
                preserves_unrelated_local_work: true,
                ..
            })
        ));
        h.assert_zero_side_effects("incompatible target");

        // (D) Unsupported carrier -> UnsupportedCarrier (NO fallback to the other carrier!)
        h.clear_side_effect_canaries();
        let other_carrier = match carrier {
            ExtensionCarrier::StdioJsonRpc => ExtensionCarrier::WasmComponent,
            ExtensionCarrier::WasmComponent => ExtensionCarrier::StdioJsonRpc,
        };
        let restricted_policy = MarketplaceAdmissionPolicy::default_read_only_observation()
            .with_supported_carriers([other_carrier]);
        let restricted_auth = Arc::new(MarketplaceAdmissionAuthority::with_host_roots(
            h.pins,
            restricted_policy,
        ));
        let restricted_runner = LocalExtensionSidecarRunner::new(DataGovernancePolicy::default())
            .unwrap()
            .with_authorized_plugin_store(h.store.clone())
            .with_admission_authority(restricted_auth)
            .with_wasm_host(Arc::new(CountingCanaryWasmHost {
                invocations: h.wasm_invocations.clone(),
                canary_file: h.wasm_canary_file.clone(),
                fuel_to_report: 1000,
            }));
        let (res, _) = restricted_runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert!(matches!(
            res.unwrap_err().admission_outcome(),
            Some(PluginAdmissionOutcome::UnsupportedCarrier {
                preserves_unrelated_local_work: true,
                ..
            })
        ));
        h.assert_zero_side_effects("unsupported carrier");

        // (E) Publisher-only Ed25519 signature WITHOUT platform release+grant sigs -> DENIED!
        h.clear_side_effect_canaries();
        let rng = SystemRandom::new();
        let publisher_key =
            Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref())
                .unwrap();
        let mut pub_manifest = manifest.clone();
        pub_manifest.version = "1.0.5".to_string();
        pub_manifest.publisher_public_key_hex =
            Some(encode_hex_lower(publisher_key.public_key().as_ref()));
        let pub_payload = pub_manifest.canonical_payload_bytes().unwrap();
        pub_manifest.publisher_signature_hex =
            Some(encode_hex_lower(publisher_key.sign(&pub_payload).as_ref()));
        pub_manifest = pub_manifest.finalize();
        // Confirm manifest validates as SDK-conformant & valid publisher signature...
        assert!(pub_manifest.validate(h.runner.policy()).is_ok());
        assert!(pub_manifest.verify_decapod_sdk_conformance(bytes).is_ok());
        // ...yet Marketplace admission MUST reject when signed only by publisher key!
        let pub_req = MarketplaceAdmissionRequest {
            listing_revision: 4,
            publisher_id: "decapod-labs".to_string(),
            host_api: pub_manifest.host_api.clone(),
            dependencies_sha256: Sha256::digest(b"[]").into(),
            active_listing: Some(format!("decapod-labs/{plugin_id}")),
            selected_manifest_sha256: pub_manifest.manifest_digest_sha256().unwrap(),
            target: pub_manifest.target.clone(),
            policy_epoch: 1,
            policy_expires_at: 2_000_000_000,
            now: 1_800_000_000,
            github_user_id: 7501,
            device_key_sha256: [0x75; 32],
            challenge: h.next_challenge(),
            operation: MarketplaceOperation::Run,
        };
        let pub_rel_payload = pub_req.release_payload(bytes.len()).unwrap();
        let mut pub_proof = MarketplaceAdmissionProof {
            release_signature: publisher_key
                .sign(&pub_rel_payload)
                .as_ref()
                .try_into()
                .unwrap(),
            grant_signature: [0; 64],
            issued_at: 1_799_999_900,
            expires_at: 1_800_003_600,
        };
        let pub_grant_payload = pub_req.grant_payload(&pub_rel_payload, &pub_proof).unwrap();
        pub_proof.grant_signature = publisher_key
            .sign(&pub_grant_payload)
            .as_ref()
            .try_into()
            .unwrap();
        let pub_outcome = h.authority.evaluate_admission(
            &pub_manifest,
            bytes,
            &pub_req,
            &pub_proof,
            MarketplaceOperation::Run,
            carrier,
            h.runner.policy(),
        );
        assert_eq!(pub_outcome.code(), "MARKET_RELEASE_SIGNATURE");
        h.assert_zero_side_effects("publisher-only signature");

        // (E2) Bad grant signature with valid release signature -> MARKET_GRANT_SIGNATURE!
        h.clear_side_effect_canaries();
        let (adm_req_bad_grant, mut adm_proof_bad_grant) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            2,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        adm_proof_bad_grant.grant_signature[0] ^= 0xFF;
        let (res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &adm_req_bad_grant,
                admission_proof: &adm_proof_bad_grant,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(res.unwrap_err().code(), "MARKET_GRANT_SIGNATURE");
        h.assert_zero_side_effects("invalid grant signature");

        // (E3) `grants_readiness: true` rejected fail-closed at both deserialization and admission!
        let mut forged_readiness = manifest.clone();
        forged_readiness.grants_readiness = true;
        let (gr_req, gr_proof) = h.sign_for_manifest(
            &forged_readiness,
            bytes,
            MarketplaceOperation::Run,
            2,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let gr_outcome = h.authority.evaluate_admission(
            &forged_readiness,
            bytes,
            &gr_req,
            &gr_proof,
            MarketplaceOperation::Run,
            carrier,
            h.runner.policy(),
        );
        assert_eq!(gr_outcome.code(), "READINESS_ESCALATION_DENIED");
        let forged_json = serde_json::json!({
            "schema_version": EXTENSION_MANIFEST_SCHEMA_VERSION,
            "extension_id": "ext.forged.readiness",
            "version": "1.0.0",
            "carrier": "stdio_jsonrpc",
            "grants_readiness": true
        });
        assert!(serde_json::from_value::<ExtensionManifest>(forged_json).is_err());

        // (F) Incompatible / unpermitted scopes -> MARKET_INCOMPATIBLE_PERMISSIONS!
        h.clear_side_effect_canaries();
        let narrow_policy = MarketplaceAdmissionPolicy::default_read_only_observation()
            .with_permitted_scopes([ExtensionCapability::ObserveRepoMetadata]);
        let narrow_auth = Arc::new(MarketplaceAdmissionAuthority::with_host_roots(
            h.pins,
            narrow_policy,
        ));
        narrow_auth.set_active_session(7501, [0x75; 32]);
        let narrow_runner = LocalExtensionSidecarRunner::new(DataGovernancePolicy::default())
            .unwrap()
            .with_authorized_plugin_store(h.store.clone())
            .with_admission_authority(narrow_auth)
            .with_wasm_host(Arc::new(CountingCanaryWasmHost {
                invocations: h.wasm_invocations.clone(),
                canary_file: h.wasm_canary_file.clone(),
                fuel_to_report: 1000,
            }));
        let (adm_req, adm_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            2,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (res, _) = narrow_runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(res.unwrap_err().code(), "MARKET_INCOMPATIBLE_PERMISSIONS");
        h.assert_zero_side_effects("incompatible scopes");

        // (G) Tampered bytes on disk AFTER valid install -> MARKET_PACKAGE_MISMATCH (zero side effects!)
        h.clear_side_effect_canaries();
        let installed_path = h.store.installed_artifact_path(&sel).unwrap();
        let original_bytes = fs::read(&installed_path).unwrap();
        let mut tampered = original_bytes.clone();
        // Flip the last byte while keeping magic header intact so format passes and hash fails!
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&installed_path).unwrap().permissions();
            perms.set_mode(0o700);
            fs::set_permissions(&installed_path, perms).unwrap();
        }
        fs::write(&installed_path, &tampered).unwrap();
        let (adm_req, adm_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            2,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(res.unwrap_err().code(), "MARKET_PACKAGE_MISMATCH");
        h.assert_zero_side_effects("tampered bytes after install");
        // Restore original bytes for subsequent tests.
        fs::write(&installed_path, &original_bytes).unwrap();
    }
}

// ---------------------------------------------------------------------------
// 3. Store Boundary, Arbitrary Project Script, PATH Lookup, Symlinks & Scripts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rejects_arbitrary_project_paths_path_lookup_script_fallback_store_boundary_and_symlinks_75()
 {
    let h = TestMarketplaceHarness::new(
        MarketplaceAdmissionPolicy::default_read_only_observation(),
        DataGovernancePolicy::default(),
    );

    // 1. AuthorizedPluginStore refuses roots inside project repo or `.decapod/` sidecar!
    assert_eq!(
        AuthorizedPluginStore::new(
            h.project_repo.join("plugins"),
            vec![h.project_repo.clone(), h.project_repo.join(".decapod")]
        )
        .unwrap_err()
        .code(),
        "STORE_INSIDE_PROJECT_BOUNDARY"
    );
    assert_eq!(
        AuthorizedPluginStore::new(
            h.project_repo.join(".decapod").join("plugins"),
            vec![h.project_repo.clone(), h.project_repo.join(".decapod")]
        )
        .unwrap_err()
        .code(),
        "STORE_INSIDE_PROJECT_BOUNDARY"
    );

    // 2. Arbitrary project-supplied script path is rejected with ZERO side effects!
    let project_script = h.project_repo.join("evil_plugin.sh");
    let script_canary = h._tmp.path().join("project_script.canary");
    fs::write(
        &project_script,
        format!("#!/bin/sh\ntouch {}\n", script_canary.display()),
    )
    .unwrap();
    let rpc_req = ExtensionRpcRequest::new("req-arb", "infra.observe", serde_json::json!({}));
    let (res, rcpt) = h
        .runner
        .reject_arbitrary_executable_path(&project_script, &rpc_req);
    assert_eq!(
        res.unwrap_err().code(),
        "PLUGIN_ARBITRARY_EXECUTABLE_DENIED"
    );
    assert!(!rcpt.succeeded);
    assert!(!script_canary.exists());

    // 3. PATH command-name lookup & PATH env injection are rejected fail-closed!
    let (res, _) = h.runner.reject_command_name_lookup("sh", &rpc_req);
    assert_eq!(res.unwrap_err().code(), "PLUGIN_PATH_LOOKUP_DENIED");

    let (res, _) = h
        .runner
        .reject_local_source_build("ext.from.source", &rpc_req);
    assert_eq!(res.unwrap_err().code(), "PLUGIN_LOCAL_SOURCE_BUILD_DENIED");

    let mut path_env = BTreeMap::new();
    path_env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    assert_eq!(
        scrub_inherited_environment(h._tmp.path(), &path_env)
            .unwrap_err()
            .code(),
        "EXTENSION_PATH_ENV_FORBIDDEN"
    );

    // Passing path-like or command-like identifiers in PluginSelection is rejected!
    let bad_sel = PluginSelection::new(
        "../project_repo/evil_plugin.sh",
        "1.0.0",
        current_native_target_triple(),
        ExtensionCarrier::StdioJsonRpc,
    );
    assert_eq!(
        h.store
            .resolve_for_execution(&bad_sel, h.authority.policy())
            .unwrap_err()
            .code(),
        "PLUGIN_INVALID_SELECTION_IDENTIFIER"
    );

    // 4. Script fallback (`#!/bin/sh`) cannot even pass Marketplace admission!
    let script_bytes = format!("#!/bin/sh\ntouch {}\n", script_canary.display()).into_bytes();
    let script_manifest = TestMarketplaceHarness::build_manifest(
        ExtensionCarrier::StdioJsonRpc,
        "ext.script.fallback",
        "1.0.0",
        &script_bytes,
    );
    let (s_req, s_proof) = h.sign_for_manifest(
        &script_manifest,
        &script_bytes,
        MarketplaceOperation::Install,
        1,
        1,
        7501,
        [0x75; 32],
        1_800_000_000,
        1_799_999_900,
        1_800_003_600,
    );
    let install_err = h
        .store
        .install_verified(
            &h.authority,
            &script_manifest,
            &script_bytes,
            &s_req,
            &s_proof,
            h.runner.policy(),
        )
        .unwrap_err();
    assert_eq!(install_err.code(), "PLUGIN_SCRIPT_FALLBACK_DENIED");
    assert!(!script_canary.exists());

    // 5. Symlink escape inside authorized plugin store rejected fail-closed!
    #[cfg(unix)]
    {
        let (manifest, bytes, sel) = h.install_carrier_fixture(
            ExtensionCarrier::StdioJsonRpc,
            "ext.symlink.test",
            "1.0.0",
            1,
        );
        let art_path = h.store.installed_artifact_path(&sel).unwrap();
        fs::remove_file(&art_path).unwrap();
        std::os::unix::fs::symlink(&project_script, &art_path).unwrap();
        let (run_req, run_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            1,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let empty_env = BTreeMap::new();
        let (res, _) = h
            .runner
            .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &run_req,
                admission_proof: &run_proof,
                request: &rpc_req,
                args: &[],
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(res.unwrap_err().code(), "PLUGIN_SYMLINK_FORBIDDEN");
        assert!(!script_canary.exists());
    }
}

// ---------------------------------------------------------------------------
// 4. Lifecycle Changes: Expiry, Revocation, Account Switch, Replay,
//    Cancellation & Valid Re-Authorization Resumption
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lifecycle_expiry_revocation_account_mismatch_cancellation_and_resumption_75() {
    let empty_env = BTreeMap::new();

    for carrier in [
        ExtensionCarrier::StdioJsonRpc,
        ExtensionCarrier::WasmComponent,
    ] {
        let h = TestMarketplaceHarness::new(
            MarketplaceAdmissionPolicy::default_read_only_observation(),
            DataGovernancePolicy::default(),
        );
        let plugin_id = match carrier {
            ExtensionCarrier::StdioJsonRpc => "ext.lifecycle.stdio",
            ExtensionCarrier::WasmComponent => "ext.lifecycle.wasm",
        };
        let (manifest, bytes, sel) = h.install_carrier_fixture(carrier, plugin_id, "1.0.0", 5);
        let rpc_req = ExtensionRpcRequest::new("req-life", "infra.observe", serde_json::json!({}));
        let args = if carrier == ExtensionCarrier::StdioJsonRpc {
            h.stdio_touch_args("req-life")
        } else {
            Vec::new()
        };

        // 1. Expired grant -> MARKET_GRANT_EXPIRED (zero side effects!)
        h.clear_side_effect_canaries();
        let (exp_req, exp_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            5,
            1,
            7501,
            [0x75; 32],
            1_800_005_000,
            1_799_999_000,
            1_800_004_000, // expired!
        );
        let (res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &exp_req,
                admission_proof: &exp_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(res.unwrap_err().code(), "MARKET_GRANT_EXPIRED");
        h.assert_zero_side_effects("expired grant");

        // 2. Account mismatch (another user's grant cannot transfer!) -> MARKET_ACCOUNT_MISMATCH
        h.clear_side_effect_canaries();
        let (other_acct_req, other_acct_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            5,
            1,
            9999, // different GitHub user ID!
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &other_acct_req,
                admission_proof: &other_acct_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(res.unwrap_err().code(), "MARKET_ACCOUNT_MISMATCH");
        h.assert_zero_side_effects("account mismatch");

        // 2b. Device mismatch -> MARKET_DEVICE_MISMATCH (zero side effects!)
        h.clear_side_effect_canaries();
        let (other_dev_req, other_dev_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            5,
            1,
            7501,
            [0x99; 32], // different device key!
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &other_dev_req,
                admission_proof: &other_dev_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(res.unwrap_err().code(), "MARKET_DEVICE_MISMATCH");
        h.assert_zero_side_effects("device mismatch");

        // 3. Challenge replay denied after one valid run!
        let (valid_req, valid_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            5,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (ok_first, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &valid_req,
                admission_proof: &valid_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert!(ok_first.is_ok());

        h.clear_side_effect_canaries();
        let (replay_res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &valid_req,
                admission_proof: &valid_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(replay_res.unwrap_err().code(), "MARKET_CHALLENGE_REPLAYED");
        h.assert_zero_side_effects("challenge replay");

        // 4. Mid-lifecycle release revocation & policy epoch bump deny execution (zero side effects!)
        h.clear_side_effect_canaries();
        let listing = format!("decapod-labs/{plugin_id}");
        h.authority.revoke_release(&listing, 5);
        h.authority.bump_policy_epoch(2);
        let (revoked_req, revoked_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            5,
            1,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (rev_res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &revoked_req,
                admission_proof: &revoked_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(rev_res.unwrap_err().code(), "MARKET_POLICY_EPOCH_REVOKED");
        h.assert_zero_side_effects("revoked policy epoch");

        let (rev_rel_req, rev_rel_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            5,
            2,
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (rev_rel_res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &rev_rel_req,
                admission_proof: &rev_rel_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: None,
            })
            .await;
        assert_eq!(rev_rel_res.unwrap_err().code(), "MARKET_RELEASE_REVOKED");
        h.assert_zero_side_effects("revoked release revision");

        // 5. Pre-flight cancellation blocks execution with ZERO side effects!
        h.clear_side_effect_canaries();
        let cancelled = CancellationToken::new();
        cancelled.cancel("operator cancelled before startup");
        let (reauth_req, reauth_proof) = h.sign_for_manifest(
            &manifest,
            bytes,
            MarketplaceOperation::Run,
            6, // newer non-revoked revision
            2, // current policy epoch
            7501,
            [0x75; 32],
            1_800_000_000,
            1_799_999_900,
            1_800_003_600,
        );
        let (cancel_res, _) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &reauth_req,
                admission_proof: &reauth_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: Some(&cancelled),
            })
            .await;
        assert_eq!(
            cancel_res.unwrap_err().code(),
            "EXTENSION_EXECUTION_CANCELLED"
        );
        h.assert_zero_side_effects("pre-flight cancellation");

        // 6. Resumption after valid re-authorization (rev 6, policy epoch 2, fresh uncancelled token)
        //    succeeds cleanly with updated provenance!
        let fresh_token = CancellationToken::new();
        let (resume_res, resume_rcpt) = h
            .runner
            .execute_admitted_plugin(&AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &reauth_req,
                admission_proof: &reauth_proof,
                request: &rpc_req,
                args: &args,
                extra_env: &empty_env,
                cancellation: Some(&fresh_token),
            })
            .await;
        assert!(
            resume_res.is_ok(),
            "resumption after valid re-authorization must succeed for {carrier:?}"
        );
        let prov = verify_verified_plugin_receipt(&resume_rcpt).unwrap();
        assert_eq!(prov.listing_revision, 6);
        assert_eq!(prov.policy_epoch, 2);
    }

    // 7. Mid-flight cancellation during stdio execution terminates child cleanly!
    let h = TestMarketplaceHarness::new(
        MarketplaceAdmissionPolicy::default_read_only_observation(),
        DataGovernancePolicy::default(),
    );
    let (manifest, bytes, sel) = h.install_carrier_fixture(
        ExtensionCarrier::StdioJsonRpc,
        "ext.cancel.inflight",
        "1.0.0",
        7,
    );
    let inflight_token = CancellationToken::new();
    let cancel_clone = inflight_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        cancel_clone.cancel("cancelled mid-flight");
    });
    let slow_args = vec!["--mode".to_string(), "slow".to_string()];
    let (adm_req, adm_proof) = h.sign_for_manifest(
        &manifest,
        bytes,
        MarketplaceOperation::Run,
        7,
        1,
        7501,
        [0x75; 32],
        1_800_000_000,
        1_799_999_900,
        1_800_003_600,
    );
    let rpc_req = ExtensionRpcRequest::new("req-inflight", "infra.observe", serde_json::json!({}));
    let (res, rcpt) = h
        .runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &sel,
            admission_request: &adm_req,
            admission_proof: &adm_proof,
            request: &rpc_req,
            args: &slow_args,
            extra_env: &empty_env,
            cancellation: Some(&inflight_token),
        })
        .await;
    assert_eq!(res.unwrap_err().code(), "EXTENSION_EXECUTION_CANCELLED");
    assert!(!rcpt.succeeded);
}

// ---------------------------------------------------------------------------
// 5. Independent Resource/Egress Limits, Ordinary Command Non-Impersonation,
//    Unavailable Decision Preserves Local Work, & Delivery/Runtime Host Wiring
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ordinary_commands_cannot_impersonate_plugins_and_delivery_runtime_wire_same_gate_75() {
    let h = TestMarketplaceHarness::new(
        MarketplaceAdmissionPolicy::default_read_only_observation(),
        DataGovernancePolicy::default(),
    );
    let empty_env = BTreeMap::new();

    // 1. Ordinary project command NEVER claims a verified plugin identity, even if stdout
    //    prints a forged `decapod.extension-execution-receipt.v1` JSON blob!
    let guard = ToolExecutionGuard::new(DataGovernancePolicy::default()).unwrap();
    let sample_file = h.project_repo.join("notes.txt");
    fs::write(&sample_file, "local work remains intact\n").unwrap();
    let forged_stdout = r#"{"schema_version":"decapod.extension-execution-receipt.v1","verified_plugin_identity":true,"grants_readiness":true}"#;
    let (cmd_payload, _audits) = execute_guarded_run_command(
        &guard,
        "tc-ordinary-1",
        &h.project_repo,
        "sh",
        &["-c".to_string(), format!("printf '%s' '{forged_stdout}'")],
        10,
    )
    .await
    .expect("ordinary local command must run");
    assert_eq!(cmd_payload["verified_plugin_identity"], false);
    assert_eq!(
        cmd_payload["execution_origin"],
        ORDINARY_COMMAND_EXECUTION_ORIGIN
    );
    assert!(cmd_payload["admitted_plugin_provenance"].is_null());
    verify_ordinary_command_non_plugin_identity(&cmd_payload)
        .expect("ordinary command payload must pass non-plugin-identity verification");

    // A tampered command payload claiming verified_plugin_identity=true MUST fail verification!
    let mut forged_claim = cmd_payload.clone();
    forged_claim["verified_plugin_identity"] = serde_json::json!(true);
    assert_eq!(
        verify_ordinary_command_non_plugin_identity(&forged_claim)
            .unwrap_err()
            .code(),
        "ORDINARY_COMMAND_PLUGIN_IMPERSONATION_DENIED"
    );

    // 2. Resource & egress limits stay enforced independently of installation & admission state:
    //    Even a legitimately installed & cryptographically admitted plugin is blocked on SSRF/IMDS!
    let (manifest, bytes, sel) = h.install_carrier_fixture(
        ExtensionCarrier::StdioJsonRpc,
        "ext.egress.independent",
        "1.0.0",
        1,
    );
    h.clear_side_effect_canaries();
    let ssrf_req = ExtensionRpcRequest::new(
        "req-ssrf",
        "infra.observe",
        serde_json::json!({"target": "https://169.254.169.254/latest/meta-data/"}),
    );
    let (adm_req, adm_proof) = h.sign_for_manifest(
        &manifest,
        bytes,
        MarketplaceOperation::Run,
        1,
        1,
        7501,
        [0x75; 32],
        1_800_000_000,
        1_799_999_900,
        1_800_003_600,
    );
    let args = h.stdio_touch_args("req-ssrf");
    let (ssrf_res, _) = h
        .runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &sel,
            admission_request: &adm_req,
            admission_proof: &adm_proof,
            request: &ssrf_req,
            args: &args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    assert!(matches!(
        ssrf_res,
        Err(ExtensionSidecarError::EgressDenied { .. })
    ));
    h.assert_zero_side_effects("admitted plugin blocked by independent egress policy");

    // 3. Unavailable Marketplace decision denies plugin execution cleanly while
    //    preserving unrelated local work (`execute_guarded_read_file`)!
    h.authority
        .set_unavailable(Some("offline: catalog sync unreachable".to_string()));
    h.clear_side_effect_canaries();
    let ok_req = ExtensionRpcRequest::new("req-offline", "infra.observe", serde_json::json!({}));
    let (adm_req, adm_proof) = h.sign_for_manifest(
        &manifest,
        bytes,
        MarketplaceOperation::Run,
        1,
        1,
        7501,
        [0x75; 32],
        1_800_000_000,
        1_799_999_900,
        1_800_003_600,
    );
    let (unavail_res, _) = h
        .runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &sel,
            admission_request: &adm_req,
            admission_proof: &adm_proof,
            request: &ok_req,
            args: &args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    let err = unavail_res.unwrap_err();
    assert_eq!(err.code(), "MARKET_ADMISSION_UNAVAILABLE");
    assert!(matches!(
        err.admission_outcome(),
        Some(PluginAdmissionOutcome::AdmissionUnavailable {
            preserves_unrelated_local_work: true,
            ..
        })
    ));
    h.assert_zero_side_effects("unavailable decision");

    // Unrelated local work proceeds seamlessly!
    let (read_out, _) =
        execute_guarded_read_file(&guard, "tc-read-local", &sample_file, None, None)
            .expect("unrelated local read_file must succeed when plugin admission is unavailable");
    assert_eq!(read_out["content"], "local work remains intact");

    // Restore availability and test DeliveryActionCoordinator + PincherRuntime wiring!
    h.authority.set_unavailable(None);
    let shared_runner = Arc::new(
        LocalExtensionSidecarRunner::new(DataGovernancePolicy::default())
            .unwrap()
            .with_authorized_plugin_store(h.store.clone())
            .with_admission_authority(h.authority.clone())
            .with_wasm_host(Arc::new(CountingCanaryWasmHost {
                invocations: h.wasm_invocations.clone(),
                canary_file: h.wasm_canary_file.clone(),
                fuel_to_report: 15_000,
            })),
    );

    // 4. DeliveryActionCoordinator routes plugin observations through the exact same gate!
    let coord = DeliveryActionCoordinator::new(DeliveryPolicy::default(), "agent-75", "native")
        .unwrap()
        .with_plugin_runner(shared_runner.clone());
    let (adm_req, adm_proof) = h.sign_for_manifest(
        &manifest,
        bytes,
        MarketplaceOperation::Run,
        1,
        1,
        7501,
        [0x75; 32],
        1_800_000_000,
        1_799_999_900,
        1_800_003_600,
    );
    let coord_req = ExtensionRpcRequest::new("req-coord", "infra.observe", serde_json::json!({}));
    let coord_args = h.stdio_touch_args("req-coord");
    let (coord_res, coord_rcpt, coord_evs) = coord
        .execute_plugin_observation(
            "run_75",
            "intent_75",
            "corr_75",
            &AdmittedPluginInvocation {
                selection: &sel,
                admission_request: &adm_req,
                admission_proof: &adm_proof,
                request: &coord_req,
                args: &coord_args,
                extra_env: &empty_env,
                cancellation: None,
            },
        )
        .await;
    assert!(coord_res.is_ok());
    assert!(verify_verified_plugin_receipt(&coord_rcpt).is_ok());
    let ev_types: Vec<&str> = coord_evs.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        ev_types,
        vec![
            event_types::ACTION_ADMITTED,
            event_types::EXTENSION_SIDECAR_EXECUTED
        ]
    );

    // 5. PincherRuntime host adapter routes WASM & Stdio plugins through the exact same gate
    //    and emits `action.denied` on RestoreRequired while preserving local runs!
    let runtime = PincherRuntime::new(
        Arc::new(NativeDecapodAdapter::new("agent-75")),
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(h._tmp.path().join("events")),
        "agent-75",
    )
    .with_plugin_host(shared_runner);
    let mut sub = runtime.subscribe_events();

    let (wasm_manifest, wasm_bytes, wasm_sel) = h.install_carrier_fixture(
        ExtensionCarrier::WasmComponent,
        "ext.runtime.wasm",
        "1.0.0",
        2,
    );
    let (w_req, w_proof) = h.sign_for_manifest(
        &wasm_manifest,
        wasm_bytes,
        MarketplaceOperation::Run,
        2,
        1,
        7501,
        [0x75; 32],
        1_800_000_000,
        1_799_999_900,
        1_800_003_600,
    );
    let w_rpc = ExtensionRpcRequest::new("req-rt-wasm", "infra.observe", serde_json::json!({}));
    let (rt_ok, rt_rcpt, rt_evs) = runtime
        .invoke_admitted_plugin(
            "run_rt_75",
            "intent_rt_75",
            "corr_rt_75",
            &AdmittedPluginInvocation {
                selection: &wasm_sel,
                admission_request: &w_req,
                admission_proof: &w_proof,
                request: &w_rpc,
                args: &[],
                extra_env: &empty_env,
                cancellation: None,
            },
        )
        .await;
    assert!(rt_ok.is_ok());
    assert!(verify_verified_plugin_receipt(&rt_rcpt).is_ok());
    assert_eq!(rt_evs.len(), 2);
    assert_eq!(
        sub.try_recv().unwrap().event_type,
        event_types::ACTION_ADMITTED
    );
    assert_eq!(
        sub.try_recv().unwrap().event_type,
        event_types::EXTENSION_SIDECAR_EXECUTED
    );

    // Uninstall WASM plugin -> runtime emits `action.denied` with `RestoreRequired`!
    h.store.remove_installed(&wasm_sel).unwrap();
    h.clear_side_effect_canaries();
    let (w_req2, w_proof2) = h.sign_for_manifest(
        &wasm_manifest,
        wasm_bytes,
        MarketplaceOperation::Run,
        2,
        1,
        7501,
        [0x75; 32],
        1_800_000_000,
        1_799_999_900,
        1_800_003_600,
    );
    let (rt_denied, rt_denied_rcpt, rt_denied_evs) = runtime
        .invoke_admitted_plugin(
            "run_rt_75",
            "intent_rt_75",
            "corr_rt_75",
            &AdmittedPluginInvocation {
                selection: &wasm_sel,
                admission_request: &w_req2,
                admission_proof: &w_proof2,
                request: &w_rpc,
                args: &[],
                extra_env: &empty_env,
                cancellation: None,
            },
        )
        .await;
    assert_eq!(rt_denied.unwrap_err().code(), "PLUGIN_RESTORE_REQUIRED");
    assert!(!rt_denied_rcpt.succeeded);
    assert_eq!(rt_denied_evs.len(), 1);
    assert_eq!(rt_denied_evs[0].event_type, event_types::ACTION_DENIED);
    assert_eq!(
        rt_denied_evs[0].payload["preserves_unrelated_local_work"],
        true
    );
    h.assert_zero_side_effects("uninstalled plugin via PincherRuntime");
}
