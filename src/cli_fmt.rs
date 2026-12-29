//! Celestial Atelier terminal presentation for Pincher's direct human-facing CLI.
//!
//! Strictly governs non-JSON human output (`version`, `runs`, `serve` readiness on stderr,
//! curated `clap` help styling, and top-level `pincher:` error diagnostics).
//!
//! Invariants:
//! - Zero ANSI escapes when the output stream is not a TTY, when `NO_COLOR` is non-empty,
//!   when `CLICOLOR=0`, or when `TERM=dumb`.
//! - Never alters `--json`, `--events-jsonl`, `probe`, `run`, `resume`, `decide`, `cancel`,
//!   or `events` machine stdout contracts.
//! - Sanitizes terminal escape sequences and control characters from untrusted text before
//!   rendering, and redacts secrets on error diagnostics.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::builder::styling::{Color, Effects, RgbColor, Style, Styles};
use pincher::{
    AccountAvailabilityState, AuthorityStatus, GovernanceTransport, HarnessDiscoveryReport,
    HostFreshness, HostRunState, RunSummary, redact_secrets,
};

// Calibrated Celestial Atelier / Molecular Continuity ANSI truecolor palette
// harmonized with Decapod Labs Obsidian & Gallery Paper design tokens.
const IVORY: (u8, u8, u8) = (246, 245, 241); // #f6f5f1 — Warm Ivory primary ink
const PLATINUM: (u8, u8, u8) = (198, 202, 210); // #c6cad2 — Refined Platinum secondary ink
const MUTED: (u8, u8, u8) = (148, 154, 166); // #949aa6 — Stone structural labels
const RULE: (u8, u8, u8) = (92, 99, 112); // #5c6370 — Quiet architectural hairlines
const VERMILION: (u8, u8, u8) = (229, 72, 38); // #e54826 — Precision Vermilion brand mark
const CELESTIAL: (u8, u8, u8) = (154, 184, 224); // #9ab8e0 — Celestial sky-silver
const GOLD: (u8, u8, u8) = (245, 185, 66); // #f5b942 — Luminous Gold attention
const JADE: (u8, u8, u8) = (78, 186, 158); // #4eba9e — Tranquil Jade verified/ready

const MAX_INTENT_DISPLAY_CHARS: usize = 92;
const MAX_SHOWN_ALLOWED_REPOS: usize = 5;
const LABEL_COL_WIDTH: usize = 12;
const STATUS_COL_WIDTH: usize = 19; // visible width of "◐ awaiting approval"
const AUTHORITY_COL_WIDTH: usize = 10; // visible width of "unverified" / "incomplete"
const UPDATED_COL_WIDTH: usize = 20; // "YYYY-MM-DD HH:MM UTC"

/// Controls whether Celestial Atelier ANSI truecolor escapes are emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleMode {
    Plain,
    Styled,
}

impl StyleMode {
    /// Detect style mode for stdout (interactive TTY + no color-suppression env vars).
    pub fn detect_stdout() -> Self {
        Self::detect_for_tty(std::io::stdout().is_terminal())
    }

    /// Detect style mode for stderr (interactive TTY + no color-suppression env vars).
    pub fn detect_stderr() -> Self {
        Self::detect_for_tty(std::io::stderr().is_terminal())
    }

    fn detect_for_tty(is_tty: bool) -> Self {
        let no_color = std::env::var("NO_COLOR").ok();
        let clicolor = std::env::var("CLICOLOR").ok();
        let term = std::env::var("TERM").ok();
        Self::resolve(
            is_tty,
            no_color.as_deref(),
            clicolor.as_deref(),
            term.as_deref(),
        )
    }

    /// Pure color-policy resolution following https://no-color.org/ and standard terminal conventions.
    pub fn resolve(
        is_tty: bool,
        no_color: Option<&str>,
        clicolor: Option<&str>,
        term: Option<&str>,
    ) -> Self {
        if !is_tty {
            return Self::Plain;
        }
        if no_color.is_some_and(|v| !v.is_empty()) {
            return Self::Plain;
        }
        if clicolor == Some("0") {
            return Self::Plain;
        }
        if term.is_some_and(|t| t.eq_ignore_ascii_case("dumb")) {
            return Self::Plain;
        }
        Self::Styled
    }

    fn paint(self, rgb: (u8, u8, u8), bold: bool, text: &str) -> String {
        match self {
            Self::Plain => text.to_string(),
            Self::Styled => {
                let (r, g, b) = rgb;
                if bold {
                    format!("\x1b[1;38;2;{r};{g};{b}m{text}\x1b[0m")
                } else {
                    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[0m")
                }
            }
        }
    }

    fn brand_mark(self) -> String {
        self.paint(VERMILION, false, "◆")
    }

    fn dot(self) -> String {
        self.paint(RULE, false, "·")
    }

    fn label(self, text: &str) -> String {
        let padded = format!("{text:<LABEL_COL_WIDTH$}");
        self.paint(MUTED, false, &padded)
    }
}

/// Curated `clap` help styling harmonized with the Celestial Atelier palette.
/// `clap` automatically disables styling when not attached to a TTY or when `NO_COLOR` is set.
pub fn clap_styles() -> Styles {
    let rgb = |(r, g, b)| Color::Rgb(RgbColor(r, g, b));
    Styles::styled()
        .header(
            Style::new()
                .fg_color(Some(rgb(IVORY)))
                .effects(Effects::BOLD),
        )
        .usage(
            Style::new()
                .fg_color(Some(rgb(VERMILION)))
                .effects(Effects::BOLD),
        )
        .literal(
            Style::new()
                .fg_color(Some(rgb(CELESTIAL)))
                .effects(Effects::BOLD),
        )
        .placeholder(Style::new().fg_color(Some(rgb(MUTED))))
        .valid(Style::new().fg_color(Some(rgb(JADE))))
        .invalid(
            Style::new()
                .fg_color(Some(rgb(VERMILION)))
                .effects(Effects::BOLD),
        )
        .error(
            Style::new()
                .fg_color(Some(rgb(VERMILION)))
                .effects(Effects::BOLD),
        )
}

/// Render human-readable `pincher version` output (non-JSON mode only).
pub fn render_version(
    pkg_version: &str,
    kernel_version: &str,
    protocol: &str,
    transports: &[&str],
    mode: StyleMode,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {}",
        mode.brand_mark(),
        mode.paint(IVORY, true, "pincher"),
        mode.paint(CELESTIAL, false, pkg_version),
    );
    let _ = writeln!(
        out,
        "  {}",
        mode.paint(PLATINUM, false, "governed agent runtime · Decapod Labs"),
    );
    out.push('\n');

    let kernel_value = format!(
        "{} {}",
        mode.paint(IVORY, false, &format!("decapod {kernel_version}")),
        mode.paint(JADE, false, "(embedded)"),
    );
    let _ = writeln!(out, "  {} {}", mode.label("kernel"), kernel_value);
    let _ = writeln!(
        out,
        "  {} {}",
        mode.label("protocol"),
        mode.paint(IVORY, false, protocol),
    );

    let sep = format!(" {} ", mode.dot());
    let joined_transports = transports
        .iter()
        .map(|t| mode.paint(IVORY, false, t))
        .collect::<Vec<_>>()
        .join(&sep);
    let _ = write!(out, "  {} {}", mode.label("transports"), joined_transports);
    out
}

/// Render human-readable `pincher runs` output (non-JSON mode only).
pub fn render_runs(repo: &Path, runs: &[RunSummary], mode: StyleMode) -> String {
    let repo_display = sanitize_preserve_length(&repo.display().to_string());
    let mut out = String::new();

    let _ = writeln!(
        out,
        "{} {} {} {}",
        mode.brand_mark(),
        mode.paint(IVORY, true, "pincher runs"),
        mode.dot(),
        mode.paint(CELESTIAL, false, &repo_display),
    );

    if runs.is_empty() {
        let _ = writeln!(
            out,
            "  {}",
            mode.paint(MUTED, false, "No governed runs recorded yet."),
        );
        out.push('\n');
        let _ = writeln!(out, "  {}", mode.paint(MUTED, false, "Start a run with:"));
        let quoted_repo = shell_quote_if_needed(&repo_display);
        let cmd = format!("pincher run --repo {quoted_repo} --intent \"<describe your change>\"");
        let _ = write!(out, "    {}", mode.paint(IVORY, false, &cmd));
        return out;
    }

    let count_label = if runs.len() == 1 {
        "1 run · reconciled against Decapod".to_string()
    } else {
        format!("{} runs · reconciled against Decapod", runs.len())
    };
    let _ = writeln!(out, "  {}", mode.paint(MUTED, false, &count_label));
    out.push('\n');

    let run_id_col_width = runs
        .iter()
        .map(|r| r.run_id.chars().count())
        .max()
        .unwrap_or(6)
        .max(6);

    let header_status = pad_styled(&mode.paint(MUTED, false, "STATUS"), 6, STATUS_COL_WIDTH);
    let header_run_id = pad_styled(&mode.paint(MUTED, false, "RUN ID"), 6, run_id_col_width);
    let header_auth = pad_styled(
        &mode.paint(MUTED, false, "AUTHORITY"),
        9,
        AUTHORITY_COL_WIDTH,
    );
    let header_updated = mode.paint(MUTED, false, "UPDATED");

    let _ = writeln!(
        out,
        "  {header_status}  {header_run_id}  {header_auth}  {header_updated}",
    );

    let rule_width =
        STATUS_COL_WIDTH + 2 + run_id_col_width + 2 + AUTHORITY_COL_WIDTH + 2 + UPDATED_COL_WIDTH;
    let _ = writeln!(
        out,
        "  {}",
        mode.paint(RULE, false, &"─".repeat(rule_width)),
    );

    for (idx, run) in runs.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }

        let (glyph, state_text, state_rgb, state_bold) = status_presentation(run.state);
        let status_plain = format!("{glyph} {state_text}");
        let status_visible_len = status_plain.chars().count();
        let status_styled = format!(
            "{} {}",
            mode.paint(state_rgb, false, glyph),
            mode.paint(state_rgb, state_bold, state_text),
        );
        let status_cell = pad_styled(&status_styled, status_visible_len, STATUS_COL_WIDTH);

        let run_id_safe = sanitize_preserve_length(&run.run_id);
        let run_id_cell = pad_styled(
            &mode.paint(PLATINUM, false, &run_id_safe),
            run_id_safe.chars().count(),
            run_id_col_width,
        );

        let (auth_text, auth_rgb) = authority_presentation(run.authority_status, run.authoritative);
        let auth_cell = pad_styled(
            &mode.paint(auth_rgb, false, auth_text),
            auth_text.chars().count(),
            AUTHORITY_COL_WIDTH,
        );

        let updated_text = run.updated_at.format("%Y-%m-%d %H:%M UTC").to_string();
        let updated_cell = mode.paint(MUTED, false, &updated_text);

        let _ = writeln!(
            out,
            "  {status_cell}  {run_id_cell}  {auth_cell}  {updated_cell}",
        );

        let intent_clean = sanitize_single_line(&run.intent, MAX_INTENT_DISPLAY_CHARS);
        let intent_display = if intent_clean.is_empty() {
            "(untitled intent)".to_string()
        } else {
            intent_clean
        };
        let _ = writeln!(out, "    {}", mode.paint(IVORY, false, &intent_display));

        let raw_target = run
            .active_target
            .as_ref()
            .map(|t| t.compact_label.as_str())
            .unwrap_or("[unknown] target:unavailable");
        let target_clean = sanitize_preserve_length(raw_target);

        let mut meta_line = format!(
            "    {}  {}",
            mode.paint(RULE, false, "target"),
            mode.paint(PLATINUM, false, &target_clean),
        );

        if let Some(todo_id) = run.todo_id.as_deref().filter(|t| !t.trim().is_empty()) {
            let todo_clean = sanitize_preserve_length(todo_id);
            if !target_clean.contains(&todo_clean) {
                let _ = write!(
                    meta_line,
                    "  {}  {} {}",
                    mode.dot(),
                    mode.paint(RULE, false, "todo"),
                    mode.paint(MUTED, false, &todo_clean),
                );
            }
        }

        if run.pending_decisions > 0 {
            let decision_note = if run.pending_decisions == 1 {
                "1 pending decision".to_string()
            } else {
                format!("{} pending decisions", run.pending_decisions)
            };
            let _ = write!(
                meta_line,
                "  {}  {}",
                mode.dot(),
                mode.paint(GOLD, false, &decision_note),
            );
        }

        out.push_str(&meta_line);
        if idx + 1 < runs.len() {
            out.push('\n');
        }
    }

    out
}

/// Metadata rendered on stderr once `pincher serve` has successfully bound its loopback socket.
pub struct ServeSummary<'a> {
    pub version: &'a str,
    pub listen: SocketAddr,
    pub protocol: &'a str,
    pub transport: GovernanceTransport,
    pub kernel_version: &'a str,
    pub agent_id: &'a str,
    pub allowed_repos: &'a [PathBuf],
}

/// Render calm, legible `pincher serve` startup readiness card (written to stderr; never logs tokens).
pub fn render_serve_ready(summary: &ServeSummary<'_>, mode: StyleMode) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} {} {}",
        mode.brand_mark(),
        mode.paint(IVORY, true, "pincher serve"),
        mode.dot(),
        mode.paint(CELESTIAL, false, summary.version),
    );
    let _ = writeln!(
        out,
        "  {}",
        mode.paint(PLATINUM, false, "authenticated loopback host runtime"),
    );
    out.push('\n');

    let listen_url = format!("http://{}", summary.listen);
    let _ = writeln!(
        out,
        "  {} {}",
        mode.label("listen"),
        mode.paint(JADE, true, &listen_url),
    );
    let _ = writeln!(
        out,
        "  {} {}",
        mode.label("protocol"),
        mode.paint(IVORY, false, summary.protocol),
    );

    let transport_detail = match summary.transport {
        GovernanceTransport::NativeLibrary => format!(
            "{} {}",
            mode.paint(IVORY, false, summary.transport.as_str()),
            mode.paint(
                JADE,
                false,
                &format!("(decapod {})", summary.kernel_version)
            ),
        ),
        GovernanceTransport::ProcessCliRpc => format!(
            "{} {}",
            mode.paint(IVORY, false, summary.transport.as_str()),
            mode.paint(MUTED, false, "(external decapod)"),
        ),
    };
    let _ = writeln!(out, "  {} {}", mode.label("transport"), transport_detail);
    let _ = writeln!(
        out,
        "  {} {}",
        mode.label("auth"),
        mode.paint(IVORY, false, "bearer token (stdin)"),
    );
    let _ = writeln!(
        out,
        "  {} {}",
        mode.label("agent"),
        mode.paint(IVORY, false, &sanitize_preserve_length(summary.agent_id)),
    );

    match summary.allowed_repos {
        [] => {
            let _ = writeln!(
                out,
                "  {} {}",
                mode.label("scope"),
                mode.paint(MUTED, false, "all local repositories"),
            );
        }
        [single] => {
            let single_display = sanitize_preserve_length(&single.display().to_string());
            let _ = writeln!(
                out,
                "  {} {}",
                mode.label("scope"),
                mode.paint(IVORY, false, &single_display),
            );
        }
        many => {
            let count_text = format!("{} allowed repositories", many.len());
            let _ = writeln!(
                out,
                "  {} {}",
                mode.label("scope"),
                mode.paint(IVORY, false, &count_text),
            );
            for path in many.iter().take(MAX_SHOWN_ALLOWED_REPOS) {
                let p = sanitize_preserve_length(&path.display().to_string());
                let _ = writeln!(
                    out,
                    "  {} {}",
                    " ".repeat(LABEL_COL_WIDTH),
                    mode.paint(MUTED, false, &p),
                );
            }
            if many.len() > MAX_SHOWN_ALLOWED_REPOS {
                let remaining = many.len() - MAX_SHOWN_ALLOWED_REPOS;
                let more = format!("(+{remaining} more)");
                let _ = writeln!(
                    out,
                    "  {} {}",
                    " ".repeat(LABEL_COL_WIDTH),
                    mode.paint(RULE, false, &more),
                );
            }
        }
    }

    out.push('\n');
    let _ = write!(
        out,
        "  {}",
        mode.paint(
            MUTED,
            false,
            "Listening for Amnion and Darkmatter requests · Ctrl-C to stop.",
        ),
    );
    out
}

/// Render human-readable Celestial Atelier output for `pincher harnesses` (#88).
///
/// Keeps installed executable, supported capabilities, account availability, and
/// observed freshness visually distinct. Never emits credentials or raw sessions.
pub fn render_harnesses(report: &HarnessDiscoveryReport, mode: StyleMode) -> String {
    let mut out = String::new();
    let installed_count = report
        .harnesses
        .iter()
        .filter(|h| h.executable.installed)
        .count();
    let mode_label = if report.login_probe_performed {
        "explicit login probe"
    } else {
        "offline passive"
    };

    let _ = writeln!(
        out,
        "{} {} {} {} {} {}",
        mode.brand_mark(),
        mode.paint(IVORY, true, "pincher harnesses"),
        mode.dot(),
        mode.paint(
            CELESTIAL,
            false,
            &format!("{installed_count}/{} installed", report.harnesses.len())
        ),
        mode.dot(),
        mode.paint(MUTED, false, mode_label),
    );
    let _ = writeln!(
        out,
        "  {}",
        mode.paint(
            PLATINUM,
            false,
            "credentials_read=false · sign_in_attempted=false · presence/login is never a task grant",
        ),
    );
    out.push('\n');

    for (idx, h) in report.harnesses.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let (badge_glyph, badge_text, badge_rgb, badge_bold) = if h.executable.installed {
            ("●", "installed", JADE, true)
        } else {
            ("○", "missing", MUTED, false)
        };
        let _ = writeln!(
            out,
            "  {} {} {} {} {}",
            mode.paint(badge_rgb, false, badge_glyph),
            mode.paint(IVORY, true, &sanitize_preserve_length(&h.id)),
            mode.paint(
                PLATINUM,
                false,
                &format!("({})", sanitize_preserve_length(&h.label))
            ),
            mode.dot(),
            mode.paint(badge_rgb, badge_bold, badge_text),
        );

        // 1. Installed executable
        let exec_text = if h.executable.builtin {
            match h.executable.resolved_path.as_deref() {
                Some(path) => format!("built-in ({})", sanitize_preserve_length(path)),
                None => "built-in runtime".to_string(),
            }
        } else if h.executable.installed {
            sanitize_preserve_length(
                h.executable
                    .resolved_path
                    .as_deref()
                    .or(h.executable.binary_name.as_deref())
                    .unwrap_or("installed"),
            )
        } else {
            sanitize_preserve_length(
                h.executable
                    .reason
                    .as_deref()
                    .unwrap_or("CLI not found on PATH"),
            )
        };
        let exec_rgb = if h.executable.installed { IVORY } else { MUTED };
        let _ = writeln!(
            out,
            "    {} {}",
            mode.label("executable"),
            mode.paint(exec_rgb, false, &exec_text),
        );

        // 2. Supported capabilities
        let egress_cap = if h.capabilities.supports_local_only_egress {
            "local_only + hosted"
        } else {
            "hosted remote only"
        };
        let listing_cap = if h.capabilities.supports_authorized_account_listing {
            "authorized account listing"
        } else {
            "no authorized account listing"
        };
        let models_display = sanitize_preserve_length(&h.capabilities.supported_models.join(", "));
        let caps_text = format!("models=[{models_display}] · egress={egress_cap} · {listing_cap}");
        let _ = writeln!(
            out,
            "    {} {}",
            mode.label("capabilities"),
            mode.paint(PLATINUM, false, &caps_text),
        );

        // 3. Account availability
        let (acct_state, acct_rgb) = match h.account_availability.state {
            AccountAvailabilityState::Available => ("available", JADE),
            AccountAvailabilityState::Unavailable => ("unavailable", VERMILION),
            AccountAvailabilityState::Unconfigured => ("unconfigured", GOLD),
            AccountAvailabilityState::Unknown => ("unknown", MUTED),
        };
        let mut acct_detail = acct_state.to_string();
        if !h.account_availability.available_accounts.is_empty() {
            let safe_accounts =
                sanitize_preserve_length(&h.account_availability.available_accounts.join(", "));
            let _ = write!(acct_detail, " [accounts: {safe_accounts}]");
        }
        if let Some(ref reason) = h.account_availability.reason {
            let clean_reason = sanitize_preserve_length(&redact_secrets(reason));
            let _ = write!(acct_detail, " — {clean_reason}");
        }
        let _ = writeln!(
            out,
            "    {} {}",
            mode.label("account"),
            mode.paint(acct_rgb, false, &acct_detail),
        );

        // 4. Observed freshness
        let observed_str = h
            .freshness
            .observed_at
            .format("%Y-%m-%d %H:%M:%S UTC")
            .to_string();
        let usage_note = match h.freshness.usage_source.as_deref() {
            Some(src) => format!(
                "{} ({})",
                freshness_label(h.freshness.usage_freshness),
                sanitize_preserve_length(src)
            ),
            None => freshness_label(h.freshness.usage_freshness).to_string(),
        };
        let freshness_text = format!(
            "executable={} · account={} · usage={} · observed={} ({})",
            freshness_label(h.freshness.executable_freshness),
            freshness_label(h.freshness.account_freshness),
            usage_note,
            observed_str,
            sanitize_preserve_length(&h.freshness.discovery_mode),
        );
        let _ = writeln!(
            out,
            "    {} {}",
            mode.label("freshness"),
            mode.paint(MUTED, false, &freshness_text),
        );
    }

    if let Some(ref buckets) = report.quota_buckets
        && !buckets.is_empty()
    {
        out.push('\n');
        let _ = writeln!(
            out,
            "  {}",
            mode.paint(IVORY, true, "observed usage windows (#60)"),
        );
        for b in buckets {
            let harness = sanitize_preserve_length(b["harness"].as_str().unwrap_or("unknown"));
            let id = sanitize_preserve_length(b["id"].as_str().unwrap_or("window"));
            let rem = match b["remaining_fraction"].as_f64() {
                Some(v) => format!("{:.0}%", v * 100.0),
                None => "unknown".to_string(),
            };
            let reset = b["reset_time"].as_str().unwrap_or("unknown");
            let _ = writeln!(
                out,
                "    {} {} {} remaining={} {} reset={}",
                mode.paint(CELESTIAL, false, &harness),
                mode.paint(IVORY, false, &id),
                mode.dot(),
                mode.paint(PLATINUM, false, &rem),
                mode.dot(),
                mode.paint(MUTED, false, &sanitize_preserve_length(reset)),
            );
        }
    }

    if let Some(ref check) = report.selection_check {
        out.push('\n');
        let _ = writeln!(
            out,
            "  {}",
            mode.paint(IVORY, true, "launch selection binding check"),
        );
        if check.allowed
            && let Some(ref binding) = check.binding
        {
            let acct_suffix = binding
                .account
                .as_deref()
                .map(|a| format!("@{}", sanitize_preserve_length(a)))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "    {} {} {}/{}{} {} egress={} {} binding={}",
                mode.paint(JADE, false, "●"),
                mode.paint(JADE, true, "runnable"),
                mode.paint(IVORY, false, &sanitize_preserve_length(&binding.harness)),
                mode.paint(IVORY, false, &sanitize_preserve_length(&binding.model)),
                mode.paint(CELESTIAL, false, &acct_suffix),
                mode.dot(),
                mode.paint(PLATINUM, false, binding.egress_scope.as_str()),
                mode.dot(),
                mode.paint(MUTED, false, &binding.binding_fingerprint),
            );
            let _ = write!(
                out,
                "    {}",
                mode.paint(
                    MUTED,
                    false,
                    "re-checked again at launch; grants_task_authority=false",
                ),
            );
        } else if let Some(ref denial) = check.denial {
            let _ = write!(
                out,
                "    {} {} [{}] {}",
                mode.paint(VERMILION, false, "▲"),
                mode.paint(VERMILION, true, "denied"),
                mode.paint(GOLD, false, denial.code.as_str()),
                mode.paint(
                    IVORY,
                    false,
                    &sanitize_preserve_length(&redact_secrets(&denial.message)),
                ),
            );
        }
    }

    out.trim_end_matches('\n').to_string()
}

fn freshness_label(f: HostFreshness) -> &'static str {
    match f {
        HostFreshness::Fresh => "fresh",
        HostFreshness::Stale => "stale",
        HostFreshness::Unavailable => "unavailable",
        HostFreshness::Unknown => "unknown",
    }
}

/// Render crisp, human-respectful top-level error diagnostics without noisy `Error: ` framing.
pub fn render_error(err: &anyhow::Error, mode: StyleMode) -> String {
    let raw_primary = redact_secrets(&err.to_string());
    let primary = clean_error_message(&raw_primary);

    let mut out = match mode {
        StyleMode::Styled => format!(
            "{} {} {}",
            mode.brand_mark(),
            mode.paint(IVORY, true, "pincher:"),
            mode.paint(IVORY, false, &primary),
        ),
        StyleMode::Plain => format!("pincher: {primary}"),
    };

    let mut seen: Vec<String> = vec![primary];
    for cause in err.chain().skip(1) {
        let raw_cause = redact_secrets(&cause.to_string());
        let cleaned = clean_error_message(&raw_cause);
        if cleaned.is_empty() || seen.iter().any(|prior| prior.contains(&cleaned)) {
            continue;
        }
        let _ = write!(
            out,
            "\n  {} {}",
            mode.paint(MUTED, false, "cause:"),
            mode.paint(MUTED, false, &cleaned),
        );
        seen.push(cleaned);
    }

    out
}

fn status_presentation(state: HostRunState) -> (&'static str, &'static str, (u8, u8, u8), bool) {
    match state {
        HostRunState::Ready => ("●", "ready", JADE, true),
        HostRunState::Active => ("◉", "active", CELESTIAL, false),
        HostRunState::Verifying => ("◎", "verifying", CELESTIAL, false),
        HostRunState::Created => ("○", "created", MUTED, false),
        HostRunState::AwaitingApproval => ("◐", "awaiting approval", GOLD, true),
        HostRunState::Interrupted => ("◔", "interrupted", GOLD, false),
        HostRunState::Blocked => ("▲", "blocked", VERMILION, true),
        HostRunState::Failed => ("×", "failed", VERMILION, true),
        HostRunState::HandedOff => ("↗", "handed off", MUTED, false),
    }
}

fn authority_presentation(
    status: AuthorityStatus,
    authoritative: bool,
) -> (&'static str, (u8, u8, u8)) {
    match status {
        AuthorityStatus::VerifiedCurrent if authoritative => ("verified", JADE),
        AuthorityStatus::VerifiedCurrent | AuthorityStatus::Unverified => ("unverified", MUTED),
        AuthorityStatus::Blocked => ("blocked", VERMILION),
        AuthorityStatus::Incomplete => ("incomplete", GOLD),
        AuthorityStatus::Failed => ("failed", VERMILION),
        AuthorityStatus::Historical => ("historical", GOLD),
    }
}

fn pad_styled(styled: &str, visible_len: usize, width: usize) -> String {
    let pad = width.saturating_sub(visible_len);
    format!("{styled}{}", " ".repeat(pad))
}

fn clean_error_message(raw: &str) -> String {
    let stripped = strip_ansi_sequences(raw);
    let trimmed = stripped.trim();
    let without_prefix = trimmed
        .strip_prefix("Error: ")
        .or_else(|| trimmed.strip_prefix("error: "))
        .unwrap_or(trimmed);
    without_prefix
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect::<String>()
        .trim()
        .to_string()
}

fn sanitize_preserve_length(raw: &str) -> String {
    let stripped = strip_ansi_sequences(raw);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for ch in stripped.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let collapsed = sanitize_preserve_length(raw);
    if max_chars == 0 {
        return String::new();
    }
    let count = collapsed.chars().count();
    if count <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let mut truncated: String = collapsed.chars().take(keep).collect();
    while truncated.ends_with(' ') {
        truncated.pop();
    }
    truncated.push('…');
    truncated
}

fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn shell_quote_if_needed(path: &str) -> String {
    if path.is_empty()
        || path.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '$' | '`' | '\\' | ';' | '&' | '|' | '<' | '>'
                )
        })
    {
        format!("'{}'", path.replace('\'', "'\\''"))
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, anyhow};
    use chrono::{TimeZone, Utc};
    use pincher::{
        DispatchTargetIdentity, DispatchTargetState, HostFreshness, HostSourceType,
        ProofApplicability, RequestMode,
    };

    fn sample_run(
        run_id: &str,
        state: HostRunState,
        authority_status: AuthorityStatus,
        authoritative: bool,
        intent: &str,
        compact_label: Option<&str>,
    ) -> RunSummary {
        let ts = Utc.with_ymd_and_hms(2026, 12, 25, 19, 30, 0).unwrap();
        let active_target = compact_label.map(|label| DispatchTargetIdentity {
            schema_version: pincher::DISPATCH_TARGET_SCHEMA_VERSION.to_string(),
            binding_state: DispatchTargetState::BoundExecution,
            repo_identity: Some("pincher@57ee918c".to_string()),
            repo_fingerprint: Some("57ee918c".to_string()),
            canonical_repo_path: Some("/tmp/pincher".to_string()),
            worktree_path: Some("/tmp/pincher/.decapod/workspaces/cli".to_string()),
            branch: Some("agent/cli/feat".to_string()),
            agent_id: Some("pincher-runtime".to_string()),
            harness: Some("pincher".to_string()),
            model: Some("nvidia/nemotron-3-ultra-550b-a55b".to_string()),
            account: None,
            todo_id: Some("feat_01test".to_string()),
            run_id: Some(run_id.to_string()),
            work_unit_id: Some("wu_feat_01test".to_string()),
            effective_scope: "root".to_string(),
            request_mode: Some(RequestMode::GovernedChange),
            path_scope: Vec::new(),
            binding_fingerprint: "fp_test".to_string(),
            compact_label: label.to_string(),
            stale_reasons: Vec::new(),
        });

        RunSummary {
            schema_version: pincher::HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            run_id: run_id.to_string(),
            intent_id: format!("intent_{run_id}"),
            intent: intent.to_string(),
            state,
            source_type: HostSourceType::Pincher,
            freshness: HostFreshness::Fresh,
            authoritative,
            authority_status,
            proof_applicability: ProofApplicability::Current,
            publication_ready: authoritative,
            validation_scope: Some("workbranch".to_string()),
            kernel_receipt_id: None,
            kernel_receipt_sha256: None,
            repo_path: "/tmp/pincher".to_string(),
            worktree_path: None,
            branch: None,
            head_sha: None,
            candidate_tree_sha: None,
            accepted_base_sha: None,
            expected_base_sha: None,
            path_scope: Vec::new(),
            boundary_verified: None,
            agent_id: "pincher-runtime".to_string(),
            todo_id: Some("feat_01test".to_string()),
            work_unit_id: None,
            transport: GovernanceTransport::NativeLibrary.as_str().to_string(),
            request_mode: RequestMode::GovernedChange,
            selection_context: None,
            comparison_context: None,
            inference_binding: None,
            active_target,
            disposition: None,
            outcome_state: None,
            pending_decisions: 0,
            denied_actions: 0,
            validation_passed: Some(authoritative),
            proof_verified: Some(authoritative),
            event_count: 12,
            created_at: ts,
            updated_at: ts,
            error_message: None,
        }
    }

    #[test]
    fn style_mode_respects_tty_no_color_clicolor_and_dumb_term() {
        assert_eq!(
            StyleMode::resolve(true, None, None, Some("xterm-256color")),
            StyleMode::Styled
        );
        assert_eq!(
            StyleMode::resolve(true, Some(""), None, Some("xterm-256color")),
            StyleMode::Styled
        );
        assert_eq!(
            StyleMode::resolve(false, None, None, Some("xterm-256color")),
            StyleMode::Plain
        );
        assert_eq!(
            StyleMode::resolve(true, Some("1"), None, Some("xterm-256color")),
            StyleMode::Plain
        );
        assert_eq!(
            StyleMode::resolve(true, None, Some("0"), Some("xterm-256color")),
            StyleMode::Plain
        );
        assert_eq!(
            StyleMode::resolve(true, None, None, Some("dumb")),
            StyleMode::Plain
        );
    }

    #[test]
    fn render_version_plain_has_no_ansi_and_styled_matches_visible_text() {
        let plain = render_version(
            "0.6.0",
            "0.203.0",
            "pincher.host.v1",
            &["native-library", "process-cli-rpc"],
            StyleMode::Plain,
        );
        let styled = render_version(
            "0.6.0",
            "0.203.0",
            "pincher.host.v1",
            &["native-library", "process-cli-rpc"],
            StyleMode::Styled,
        );

        assert!(!plain.contains('\x1b'));
        assert!(styled.contains("\x1b[38;2;229;72;38m◆\x1b[0m"));
        assert!(styled.contains("\x1b[1;38;2;246;245;241mpincher\x1b[0m"));
        assert_eq!(strip_ansi_sequences(&styled), plain);
        assert!(plain.contains("◆ pincher 0.6.0"));
        assert!(plain.contains("decapod 0.203.0 (embedded)"));
        assert!(plain.contains("pincher.host.v1"));
        assert!(plain.contains("native-library · process-cli-rpc"));
    }

    #[test]
    fn render_runs_empty_state_is_calm_and_helpful() {
        let plain = render_runs(Path::new("/tmp/my repo"), &[], StyleMode::Plain);
        let styled = render_runs(Path::new("/tmp/my repo"), &[], StyleMode::Styled);

        assert!(!plain.contains('\x1b'));
        assert_eq!(strip_ansi_sequences(&styled), plain);
        assert!(plain.contains("No governed runs recorded yet."));
        assert!(plain.contains("pincher run --repo '/tmp/my repo' --intent"));
    }

    #[test]
    fn render_runs_preserves_alignment_compact_target_and_authority_honesty() {
        let mut awaiting = sample_run(
            "run_01MAQ8H1B2C3",
            HostRunState::AwaitingApproval,
            AuthorityStatus::VerifiedCurrent, // even if status claims verified, authoritative=false must render unverified
            false,
            "Line one\n\twith\x1b[31m injected\x1b[0m whitespace and very long details that exceed ninety two visible characters to verify graceful ellipsis truncation",
            None,
        );
        awaiting.pending_decisions = 1;

        let ready = sample_run(
            "run_01MAQ9K2P4V8X1Z3M5",
            HostRunState::Ready,
            AuthorityStatus::VerifiedCurrent,
            true,
            "Add unit tests for parser edge cases",
            Some("[bound] pincher@57ee918c wt:cli-craft pincher/nemotron"),
        );

        let plain = render_runs(
            Path::new("/tmp/pincher"),
            &[ready, awaiting],
            StyleMode::Plain,
        );
        let styled = render_runs(
            Path::new("/tmp/pincher"),
            &[
                sample_run(
                    "run_01MAQ9K2P4V8X1Z3M5",
                    HostRunState::Ready,
                    AuthorityStatus::VerifiedCurrent,
                    true,
                    "Add unit tests for parser edge cases",
                    Some("[bound] pincher@57ee918c wt:cli-craft pincher/nemotron"),
                ),
                {
                    let mut r = sample_run(
                        "run_01MAQ8H1B2C3",
                        HostRunState::AwaitingApproval,
                        AuthorityStatus::VerifiedCurrent,
                        false,
                        "Line one\n\twith\x1b[31m injected\x1b[0m whitespace and very long details that exceed ninety two visible characters to verify graceful ellipsis truncation",
                        None,
                    );
                    r.pending_decisions = 1;
                    r
                },
            ],
            StyleMode::Styled,
        );

        assert!(!plain.contains('\x1b'));
        assert_eq!(strip_ansi_sequences(&styled), plain);
        assert!(plain.contains("2 runs · reconciled against Decapod"));
        assert!(plain.contains("● ready"));
        assert!(plain.contains("verified"));
        assert!(plain.contains("[bound] pincher@57ee918c wt:cli-craft pincher/nemotron"));
        assert!(plain.contains("◐ awaiting approval"));
        assert!(plain.contains("unverified"));
        assert!(plain.contains("[unknown] target:unavailable"));
        assert!(plain.contains("1 pending decision"));
        assert!(plain.contains("Line one with injected whitespace"));
        assert!(plain.contains('…'));
    }

    #[test]
    fn render_serve_ready_shows_provenance_and_never_leaks_tokens() {
        let repos = vec![PathBuf::from("/tmp/repo-a"), PathBuf::from("/tmp/repo-b")];
        let summary = ServeSummary {
            version: "0.6.0",
            listen: "127.0.0.1:7433".parse().unwrap(),
            protocol: "pincher.host.v1",
            transport: GovernanceTransport::NativeLibrary,
            kernel_version: "0.203.0",
            agent_id: "pincher-runtime",
            allowed_repos: &repos,
        };

        let plain = render_serve_ready(&summary, StyleMode::Plain);
        let styled = render_serve_ready(&summary, StyleMode::Styled);

        assert!(!plain.contains('\x1b'));
        assert_eq!(strip_ansi_sequences(&styled), plain);
        assert!(plain.contains("http://127.0.0.1:7433"));
        assert!(plain.contains("native-library (decapod 0.203.0)"));
        assert!(plain.contains("bearer token (stdin)"));
        assert!(plain.contains("2 allowed repositories"));
        assert!(plain.contains("/tmp/repo-a"));
        assert!(plain.contains("/tmp/repo-b"));
    }

    #[test]
    fn render_error_removes_redundant_prefix_preserves_codes_and_redacts_secrets() {
        let inner = anyhow!("INVALID_TODO_ID: bearer sk-secretcanary12345678901234567890 rejected");
        let wrapped: anyhow::Error = Err::<(), _>(inner)
            .context("Error: failed to admit governed run")
            .unwrap_err();

        let plain = render_error(&wrapped, StyleMode::Plain);
        let styled = render_error(&wrapped, StyleMode::Styled);

        assert!(!plain.contains('\x1b'));
        assert!(plain.starts_with("pincher: failed to admit governed run"));
        assert!(!plain.contains("Error: "));
        assert!(plain.contains("cause: INVALID_TODO_ID:"));
        assert!(!plain.contains("sk-secretcanary12345678901234567890"));
        assert!(styled.contains("\x1b[38;2;229;72;38m◆\x1b[0m"));
        assert!(
            strip_ansi_sequences(&styled).starts_with("◆ pincher: failed to admit governed run")
        );
    }

    #[test]
    fn render_harnesses_separates_facets_and_preserves_ansi_parity() {
        let mut opts = pincher::HarnessDiscoveryOptions::passive_from_env();
        opts.path_env = None;
        let report = pincher::discover_local_harnesses(&opts);

        let plain = render_harnesses(&report, StyleMode::Plain);
        let styled = render_harnesses(&report, StyleMode::Styled);

        assert!(!plain.contains('\x1b'));
        assert_eq!(strip_ansi_sequences(&styled), plain);
        assert!(plain.contains("pincher harnesses"));
        assert!(plain.contains("executable"));
        assert!(plain.contains("capabilities"));
        assert!(plain.contains("account"));
        assert!(plain.contains("freshness"));
        assert!(plain.contains("unknown"));
        assert!(plain.contains("credentials_read=false"));
    }
}
