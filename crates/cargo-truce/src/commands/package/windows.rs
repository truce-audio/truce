//! Windows packaging: Authenticode signing + Inno Setup installer.
//!
//! Flow: build each format (release) → stage into `target\package\windows\{suffix}\`
//! → Authenticode-sign binaries → PACE-sign AAX if present → render `.iss`
//! → run `ISCC.exe` → Authenticode-sign the installer → output to `dist\`.
//!
//! Builds are **universal by default** - both `x86_64-pc-windows-msvc` and
//! `aarch64-pc-windows-msvc` slices are produced and stitched into a single
//! Inno Setup installer that runs on both architectures. Bundle formats
//! (VST3, AAX) carry both archs in architecture-scoped subdirectories inside
//! the bundle and let the host pick at load time; single-file formats (CLAP,
//! VST2) use Inno Setup `Check:` directives to install the matching DLL for
//! the installing machine. Pass `--host-only` to skip the cross-arch build
//! for faster dev iteration (or use `--universal` explicitly as a no-op).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::PkgFormat;
use super::formats::PluginFormats;
use super::stage::stage_external_packaged;
use crate::commands::build_dylibs::BuildFormat;
use crate::external::ExternalFormat;
use crate::install_scope::{PkgScope, note_once};
use crate::{
    Config, PluginDef, Res, build_aax_template, cargo_build, load_config, project_root,
    read_workspace_version, release_lib_for_target, resolve_aax_sdk_path, rustup_has_target,
    tag_info, tag_ok, tag_warn, tmp_aax_template, tmp_manifests,
};

// ---------------------------------------------------------------------------
// Target architectures
// ---------------------------------------------------------------------------

/// Windows CPU architecture we can build for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetArch {
    X64,
    Arm64,
}

impl TargetArch {
    /// Architecture of the host running `cargo truce package`. Currently x64
    /// always - we don't have arm64 Windows as a supported host yet. Used to
    /// decide which archs can ship AAX (AAX template only builds for the host).
    fn host() -> Self {
        if cfg!(target_arch = "aarch64") {
            TargetArch::Arm64
        } else {
            TargetArch::X64
        }
    }

    /// Rust target triple passed to `cargo build --target`.
    fn triple(self) -> &'static str {
        match self {
            TargetArch::X64 => "x86_64-pc-windows-msvc",
            TargetArch::Arm64 => "aarch64-pc-windows-msvc",
        }
    }

    /// Short tag used in staging paths (`target/package/windows/{bundle_id}/clap/{tag}/…`).
    fn tag(self) -> &'static str {
        match self {
            TargetArch::X64 => "x64",
            TargetArch::Arm64 => "arm64",
        }
    }

    /// Arch sub-directory name inside a VST3 bundle (e.g. `Contents/x86_64-win/`).
    /// Steinberg defined `x86_64-win` and `arm64-win` for VST3 bundles on Windows.
    fn vst3_bundle_subdir(self) -> &'static str {
        match self {
            TargetArch::X64 => "x86_64-win",
            TargetArch::Arm64 => "arm64-win",
        }
    }

    /// Arch sub-directory name inside an AAX bundle (e.g. `Contents/x64/`).
    fn aax_bundle_subdir(self) -> &'static str {
        match self {
            TargetArch::X64 => "x64",
            TargetArch::Arm64 => "arm64",
        }
    }

    /// Inno Setup `Check:` predicate to guard this arch's `[Files]` entries.
    /// Returns the Pascal expression that should be true when the arch
    /// matches the machine running the installer.
    fn iss_check(self) -> &'static str {
        match self {
            TargetArch::X64 => "not IsArm64",
            TargetArch::Arm64 => "IsArm64",
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_package_windows(
    args: &[String],
    selection: &super::SuiteSelection,
    assemble_from: Option<&Path>,
) -> Res {
    let opts = parse_args(args)?;
    if assemble_from.is_some() {
        if opts.no_installer {
            return Err("--assemble-from makes the installer; drop --no-installer".into());
        }
        if opts.target_cpu_arg.is_some() {
            return Err("--assemble-from doesn't build, so --target-cpu has no effect".into());
        }
    }

    // Fail fast: `cargo truce package` ends with an Inno Setup run,
    // and dual-arch builds can spend 20+ minutes before reaching it.
    // Surface a missing toolchain now instead of after every cargo
    // build, signtool, and AAX template step. `--no-installer` skips
    // ISCC entirely, so the check is gated on that.
    if !opts.no_installer {
        require_iscc()?;
    }

    let target_cpu = opts
        .target_cpu_arg
        .as_deref()
        .map(crate::util::parse_target_cpu_arg)
        .unwrap_or_default();
    crate::set_target_cpu(target_cpu);

    let config = load_config()?;
    let root = project_root();
    let version = read_workspace_version(&root).unwrap_or_else(|e| {
        eprintln!("WARNING: {e}; defaulting installer version to 0.0.0");
        "0.0.0".to_string()
    });

    let plugins = resolve_plugins(&config, opts.plugin_filter.as_deref())?;
    let archs = opts.archs();
    let universal = archs.len() > 1;

    // `-p <crate>` narrows the per-plugin loop to one plugin; that
    // can't satisfy a multi-member suite. Skip suite installers when
    // -p is active so the run doesn't fail looking for unstaged
    // siblings at the suite step.
    let suites: Vec<crate::config::ResolvedSuite<'_>> = if opts.plugin_filter.is_some() {
        if !config.suites.is_empty() {
            eprintln!("(-p set; skipping suite installers - they need every member plugin staged)");
        }
        Vec::new()
    } else {
        config
            .suites
            .iter()
            .filter(|s| selection.want_suite(&s.name, &s.bundle_id))
            .map(|s| s.resolve(&config.plugin))
            .collect::<std::result::Result<_, _>>()?
    };
    // With `--suite <name>`, build and package only those suites' members
    // (and their per-plugin installers) instead of every plugin.
    let plugins =
        super::suite_members(selection, opts.plugin_filter.is_some(), &suites).unwrap_or(plugins);
    let need_staging_for_suites = !selection.want_per_plugin() && !suites.is_empty();

    // Each plugin's formats; `formats` is every format any of them ships.
    let requested = requested_formats(&config, opts.format_str.as_deref())?;
    let plugin_formats =
        PluginFormats::resolve(&root, &plugins, requested.as_deref(), windows_formats)?;
    let formats = plugin_formats.all().to_vec();

    // Scope resolution: CLI > truce.toml [packaging] preferred_scope >
    // OS default (`--ask`).
    let scope = resolve_pkg_scope(opts.cli_scope, &config)?;
    eprintln!("Package scope: {}", scope.label());

    // System-only formats (AAX, VST2 on Windows) stay in the package
    // even under `--user`. The note tells the developer the end
    // user will see a UAC prompt for those. The `.iss` template
    // routes CLAP / VST3 to user paths and AAX / VST2 to system
    // paths in that mode (and bumps `PrivilegesRequired` to admin
    // so the installer can write to `{commoncf}` / `{commonpf}`).
    if matches!(scope, PkgScope::User) {
        for f in &formats {
            match f {
                PkgFormat::Aax => note_once(
                    "AAX is system-only; --user package keeps AAX but installs it to \
                     %COMMONPROGRAMFILES%\\Avid (end user will see one UAC prompt).",
                ),
                PkgFormat::Vst2 => note_once(
                    "VST2 on Windows is system-only; --user package keeps VST2 but installs \
                     it to %PROGRAMFILES%\\Steinberg\\VstPlugins (end user will see one UAC prompt).",
                ),
                _ => {}
            }
        }
    }

    if universal && formats.iter().any(|f| matches!(f, PkgFormat::Aax)) {
        eprintln!(
            "NOTE: AAX is host-arch-only ({}); the universal installer won't \
             carry an ARM64 AAX bundle. Avid's AAX SDK 2.9 ships x64 libs only, \
             and our template build (vcvars64 + MSVC) is x64-only. CLAP/VST2/VST3 \
             ship universally; AAX stays single-arch.",
            TargetArch::host().tag(),
        );
    }

    // Warn about missing signing credentials unless --no-sign was passed.
    if assemble_from.is_some() {
        eprintln!(
            "Assembling from already-built bundles: no build, and the bundles are \
             packaged as found (not re-signed); only the installer is signed."
        );
    }
    if !opts.no_sign && !WindowsSigningEnv::from_env().is_configured() {
        eprintln!(
            "WARNING: no Windows signing credentials configured. Binaries and \
             installer will be unsigned. Pass --no-sign to silence this warning, or \
             set TRUCE_AZURE_ACCOUNT (+ TRUCE_AZURE_PROFILE), TRUCE_CERT_SHA1, or \
             TRUCE_PFX_PATH in .cargo/config.toml [env]. See \
             https://truce.audio/ for the full list."
        );
    }

    if assemble_from.is_none() {
        build_all_formats(&plugins, &plugin_formats, &archs, &root)?;
    }

    let dist_dir = truce_build::target_dir(&root).join("dist");
    fs::create_dir_all(&dist_dir)?;
    // Assembled trees get a staging root of their own, so a `<DIR>` that
    // is a previous run's `plugin/` staging is never the copy's target.
    // Joined a component at a time: a `/` inside one `join` would print
    // as `target\package/windows/...` on Windows.
    let plugins_root = truce_build::target_dir(&root)
        .join("package")
        .join("windows")
        .join(if assemble_from.is_some() {
            "assemble"
        } else {
            "plugin"
        });

    for p in &plugins {
        eprintln!("\nPackaging: {} ({})", p.name, archs_label(&archs));

        let staging = plugins_root.join(&p.bundle_id);
        let formats = plugin_formats.of(p);
        let presets = if let Some(from) = assemble_from {
            let src = super::assemble::plugin_dir(from, p)?;
            check_assembled(&root, p, formats, &archs, &src)?;
            super::assemble::copy_into_staging(&src, &staging)?;
            // The build that staged the tree staged its presets too.
            detect_windows_presets(p, formats, &staging)
        } else {
            let _ = fs::remove_dir_all(&staging);
            fs::create_dir_all(&staging)?;

            let mut all_signable: Vec<PathBuf> = Vec::new();
            for &arch in &archs {
                let staged = stage_plugin(&root, p, &config, formats, &staging, arch)?;
                all_signable.extend(staged.signable);
            }
            // Factory presets (arch-independent, not signed). Staged here
            // so all output modes carry them; the per-plugin `render_iss`
            // below references them via the returned flags.
            let presets = stage_windows_presets(&root, &config, p, formats, &staging)?;

            if !opts.no_sign {
                // PACE-sign every AAX bundle (one per arch). PACE wraps the
                // binary; Authenticode signs the wrapped result - so PACE
                // first. `--no-pace-sign` (or `--no-sign`) skips the
                // wraptool round-trip while keeping Authenticode for smoke
                // tests.
                if !opts.no_pace_sign && formats.iter().any(|f| matches!(f, PkgFormat::Aax)) {
                    // Only the host arch stages AAX; there a missing
                    // wrapper is an error, not a skip, or the installer
                    // would ship it unsigned (or not at all) silently.
                    let staged = Staged { dir: &staging, p };
                    for &arch in &archs {
                        let Some(wrapper) = staged.expected(PkgFormat::Aax, arch) else {
                            continue;
                        };
                        if !wrapper.exists() {
                            return Err(format!(
                                "{}: no staged AAX wrapper at {} to PACE-sign",
                                p.name,
                                wrapper.display()
                            )
                            .into());
                        }
                        pace_sign_aax(&wrapper)?;
                    }
                }
                sign_files(&all_signable)?;
            }
            presets
        };

        if opts.no_installer {
            eprintln!(
                "  Skipped installer build (--no-installer). Staging at {}",
                staging.display()
            );
            continue;
        }

        if !selection.want_per_plugin() {
            // Suite-only output: keep the staging dir on disk so the
            // suite step below can reference it; skip per-plugin .iss /
            // ISCC / signtool.
            if need_staging_for_suites {
                eprintln!("  (--no-per-plugin) Skipping per-plugin .exe; staging kept for suite.");
            }
            continue;
        }

        let iss = render_iss(
            &config, p, formats, &archs, &staging, &version, &dist_dir, scope, presets,
        );
        let iss_path = staging.join("installer.iss");
        fs::write(&iss_path, &iss)?;
        run_iscc(&iss_path)?;

        let installer = dist_dir.join(format!(
            "{}-{}-windows{}.exe",
            p.crate_name,
            version,
            scope.dist_suffix()
        ));
        if !installer.exists() {
            return Err(format!(
                "ISCC reported success but installer is missing: {}",
                installer.display()
            )
            .into());
        }

        // Inno Setup's bootstrap is ~700 KB on its own; any installer
        // with actual payload should be well above the 50 KB floor.
        // Catches `.iss` regressions that compress to nothing.
        super::verify::assert_min_size(&installer)?;

        if !opts.no_sign {
            sign_files(std::slice::from_ref(&installer))?;
        }
        eprintln!("  Installer: {}", installer.display());
    }

    if !suites.is_empty() {
        eprintln!("\nSuite installers");
        let suite_root = truce_build::target_dir(&root)
            .join("package")
            .join("windows")
            .join("suite");
        for suite in &suites {
            package_one_suite(
                &config,
                suite,
                &plugin_formats,
                &archs,
                &plugins_root,
                &suite_root,
                &version,
                &dist_dir,
                scope,
                opts.no_sign,
            )?;
        }
    }

    eprintln!("\nDone. Installers in {}", dist_dir.display());
    Ok(())
}

fn archs_label(archs: &[TargetArch]) -> String {
    archs.iter().map(|a| a.tag()).collect::<Vec<_>>().join("+")
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

// Sparse independent CLI flags; bitflags would just add ceremony.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct Opts {
    plugin_filter: Option<String>,
    format_str: Option<String>,
    no_sign: bool,
    /// Skip just PACE - Authenticode still runs. Useful for dev iteration when
    /// the slow PACE round-trip isn't needed but we still want a signed
    /// installer for smoke testing. `--no-sign` implies this.
    no_pace_sign: bool,
    no_installer: bool,
    /// Build only the host arch. Default is universal (x64 + ARM64) so a
    /// single `cargo truce package` run produces the release artefact users
    /// expect; `--host-only` opts out for dev iteration speed.
    host_only: bool,
    /// Install scope the resulting installer targets. `--ask` (the
    /// default) lets the end user pick at install time via Inno
    /// Setup's "Choose installation mode" page; `--user` /
    /// `--system` hard-lock to one mode.
    cli_scope: Option<PkgScope>,
    /// Raw `--target-cpu` value (parsed into `TargetCpu` via
    /// `parse_target_cpu_arg`). `None` keeps the per-arch default.
    target_cpu_arg: Option<String>,
}

impl Opts {
    fn archs(&self) -> Vec<TargetArch> {
        if self.host_only {
            vec![TargetArch::host()]
        } else {
            vec![TargetArch::X64, TargetArch::Arm64]
        }
    }
}

fn set_cli_scope(slot: &mut Option<PkgScope>, want: PkgScope) -> Res {
    if let Some(prev) = *slot
        && prev != want
    {
        return Err("--user, --system, and --ask are mutually exclusive".into());
    }
    *slot = Some(want);
    Ok(())
}

fn resolve_pkg_scope(
    cli: Option<PkgScope>,
    config: &Config,
) -> Result<PkgScope, crate::CargoTruceError> {
    if let Some(s) = cli {
        return Ok(s);
    }
    if let Some(ref raw) = config.packaging.preferred_scope {
        return raw.parse::<PkgScope>().map_err(Into::into);
    }
    Ok(PkgScope::os_default())
}

fn parse_args(args: &[String]) -> std::result::Result<Opts, crate::CargoTruceError> {
    let mut opts = Opts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" => {
                opts.plugin_filter = Some(crate::util::arg_value(args, &mut i, "-p")?.to_string());
            }
            "--formats" => {
                opts.format_str =
                    Some(crate::util::arg_value(args, &mut i, "--formats")?.to_string());
            }
            "--no-sign" => opts.no_sign = true,
            "--no-pace-sign" => opts.no_pace_sign = true,
            "--no-installer" => opts.no_installer = true,
            "--user" => set_cli_scope(&mut opts.cli_scope, PkgScope::User)?,
            "--system" => set_cli_scope(&mut opts.cli_scope, PkgScope::System)?,
            "--ask" => set_cli_scope(&mut opts.cli_scope, PkgScope::Ask)?,
            // Universal is the default; accepted explicitly as a no-op so
            // existing CI scripts (and cross-platform invocations) keep working.
            // Bodies match `--no-notarize` - kept as separate arms so each
            // flag's rationale stays adjacent to its name.
            #[allow(clippy::match_same_arms)]
            "--universal" => {}
            "--host-only" => opts.host_only = true,
            "--target-cpu" => {
                opts.target_cpu_arg =
                    Some(crate::util::arg_value(args, &mut i, "--target-cpu")?.to_string());
            }
            // --no-notarize is a macOS concept; accept and ignore on Windows so
            // cross-platform CI scripts don't break.
            "--no-notarize" => {}
            other => return Err(format!("unknown flag: {other}").into()),
        }
        i += 1;
    }
    Ok(opts)
}

/// `--formats`, else `[packaging] formats` from truce.toml; `None` when
/// neither is set, so each plugin takes its own default features.
fn requested_formats(
    config: &Config,
    format_str: Option<&str>,
) -> std::result::Result<Option<Vec<PkgFormat>>, crate::CargoTruceError> {
    if let Some(s) = format_str {
        Ok(Some(PkgFormat::parse_list(s)?))
    } else if !config.packaging.formats.is_empty() {
        Ok(Some(PkgFormat::parse_list(
            &config.packaging.formats.join(","),
        )?))
    } else {
        Ok(None)
    }
}

/// What a Windows installer can carry of a run's formats. AU v2 / v3 are
/// macOS-only: dropped silently, so a cross-platform truce.toml listing
/// them doesn't fail the Windows runner.
fn windows_formats(
    formats: Vec<PkgFormat>,
) -> std::result::Result<Vec<PkgFormat>, crate::CargoTruceError> {
    let filtered: Vec<PkgFormat> = formats
        .into_iter()
        .filter(|f| !matches!(f, PkgFormat::Au2 | PkgFormat::Au3))
        .collect();
    if filtered.is_empty() {
        return Err("no Windows-eligible formats selected (AU is macOS-only)".into());
    }
    Ok(filtered)
}

fn resolve_plugins<'a>(
    config: &'a Config,
    filter: Option<&str>,
) -> std::result::Result<Vec<&'a PluginDef>, crate::CargoTruceError> {
    crate::commands::pick_plugins(config, filter)
}

// ---------------------------------------------------------------------------
// Build
// ---------------------------------------------------------------------------

/// Build one format's cdylib for one architecture, then park the
/// result under its format-suffixed name.
///
/// Every format build for an arch writes the same
/// `target/{triple}/release/{stem}.dll`, so each one is copied aside
/// the moment it lands - otherwise the next format's link step
/// clobbers it before staging gets to read it. Archs have separate
/// `target/{triple}/` trees and so never collide with each other.
fn build_format_arch(
    plugins: &[&PluginDef],
    root: &Path,
    arch: TargetArch,
    format: BuildFormat,
) -> Res {
    eprintln!("Building {} ({})...", format.label(), arch.tag());
    let triple = arch.triple();
    let mut build_args: Vec<String> = vec!["--target".into(), triple.into()];
    for p in plugins {
        build_args.push("-p".into());
        build_args.push(p.crate_name.clone());
    }
    build_args.extend_from_slice(&[
        "--no-default-features".into(),
        "--features".into(),
        format.feature().into(),
    ]);
    let arg_refs: Vec<&str> = build_args.iter().map(std::string::String::as_str).collect();
    // MACOSX_DEPLOYMENT_TARGET is ignored on Windows.
    cargo_build(&[], &arg_refs, "")?;
    for p in plugins {
        let src = release_lib_for_target(root, &p.dylib_stem(), Some(triple));
        let dst = release_lib_for_target(
            root,
            &format!("{}{}", p.dylib_stem(), format.dylib_suffix()),
            Some(triple),
        );
        // A plugin can legitimately produce no output for a format its
        // own feature set doesn't enable; staging reports the gap.
        if src.exists() {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// Run the cargo builds for each selected format x arch. One
/// `cargo build` per format with distinct `--features` so the
/// format-specific code paths can't cross-contaminate, plus an outer
/// loop over architectures.
fn build_all_formats(
    plugins: &[&PluginDef],
    plugin_formats: &PluginFormats,
    archs: &[TargetArch],
    root: &Path,
) -> Res {
    let formats = plugin_formats.all();
    let aax_plugins = plugin_formats.plugins_with(plugins, PkgFormat::Aax);
    let standalone_plugins = plugin_formats.plugins_with(plugins, PkgFormat::Standalone);

    // Every format staged from one plugin cdylib, in `formats` order.
    // `build_format` hands back `None` for the two that aren't - the
    // standalone host is a `[[bin]]`, AU v3 wraps the AU v2 build -
    // and AAX comes last below because it is host-arch-only.
    // Each build covers only the plugins packaged in that format.
    let cdylib_formats: Vec<(PkgFormat, BuildFormat)> = formats
        .iter()
        .filter(|f| !matches!(f, PkgFormat::Aax))
        .filter_map(|&f| f.build_format().map(|b| (f, b)))
        .collect();

    for &arch in archs {
        eprintln!("Building for {}", arch.tag());
        let triple = arch.triple();

        for &(pkg, format) in &cdylib_formats {
            build_format_arch(
                &plugin_formats.plugins_with(plugins, pkg),
                root,
                arch,
                format,
            )?;
        }

        if !standalone_plugins.is_empty() {
            // Standalone is a `[[bin]]` not a cdylib, so the build
            // outputs land at `target/{triple}/release/{bin_stem}.exe`
            // - no per-format suffix to manage. We just leave the
            // per-arch outputs in place; `stage_standalone` reads
            // them directly.
            //
            // Suppress the stray console window the packaged `.exe`
            // would otherwise pop next to the plugin GUI when launched
            // from Start Menu / Explorer. Done at the build level (not
            // a `#![windows_subsystem = "windows"]` attribute on every
            // plugin's `main.rs`) so plugin authors get this for free.
            // `/ENTRY:mainCRTStartup` keeps the standard Rust entry
            // point - without it, `link.exe` defaults to `WinMainCRTStartup`
            // under `/SUBSYSTEM:WINDOWS` and fails because Rust didn't
            // emit a `WinMain`. `truce_standalone::run` re-attaches to
            // the parent console at startup, so `--help`, `--list-devices`,
            // and error diagnostics still print when the same `.exe` is
            // run from cmd or PowerShell. Override with
            // `TRUCE_STANDALONE_KEEP_CONSOLE=1` (or in `.cargo/config.toml`
            // `[env]`) when you want the console subsystem back -
            // useful for debugging a release build's startup output.
            //
            // Per-bin via `cargo rustc --bin` rather than `RUSTFLAGS`
            // on a multi-target `cargo build`: RUSTFLAGS is process-
            // global, so it would also be applied to the plugin's own
            // cdylib link step (which happens because the bin depends
            // on the lib). `/SUBSYSTEM:WINDOWS /ENTRY:mainCRTStartup`
            // on a DLL link tells `link.exe` to look for `main`, and
            // it fails with `LNK2019: unresolved external symbol main`.
            // `cargo rustc -- <flags>` only forwards the flags to the
            // chosen target's final rustc invocation.
            eprintln!("Building Standalone ({})...", arch.tag());
            let keep_console = crate::read_build_env("TRUCE_STANDALONE_KEEP_CONSOLE")
                .is_some_and(|v| v != "0" && !v.is_empty());
            let link_args: &[&str] = if keep_console {
                &[]
            } else {
                &[
                    "-C",
                    "link-arg=/SUBSYSTEM:WINDOWS",
                    "-C",
                    "link-arg=/ENTRY:mainCRTStartup",
                ]
            };
            let base_args: Vec<String> = vec![
                "--target".into(),
                triple.into(),
                "--no-default-features".into(),
                "--features".into(),
                "standalone".into(),
            ];
            let base_refs: Vec<&str> = base_args.iter().map(std::string::String::as_str).collect();
            for p in &standalone_plugins {
                let bin_name = crate::read_standalone_bin_name(&p.crate_name)
                    .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
                crate::cargo_rustc_bin(&[], &base_refs, &p.crate_name, &bin_name, link_args)?;
            }
        }

        // AAX staging is host-arch-only (see stage_aax), so only build the
        // AAX Rust cdylib for the host arch. The Rust code itself cross-
        // compiles fine - we're just avoiding orphan binaries that would
        // have nothing to pair with in the installer.
        if !aax_plugins.is_empty() && arch == TargetArch::host() {
            build_format_arch(&aax_plugins, root, arch, BuildFormat::Aax)?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Staging
// ---------------------------------------------------------------------------

struct StagedPlugin {
    /// Files to feed signtool for one arch's staging pass.
    signable: Vec<PathBuf>,
}

/// Where each format lands in one plugin's Windows staging tree: the
/// layout `--no-installer` leaves and `--assemble-from` reads. Staging,
/// PACE signing, the `.iss` and the assemble check all take their paths
/// from here, so they can't disagree.
struct Staged<'a> {
    dir: &'a Path,
    p: &'a PluginDef,
}

impl Staged<'_> {
    fn clap(&self, arch: TargetArch) -> PathBuf {
        self.dir
            .join("clap")
            .join(arch.tag())
            .join(format!("{}.clap", self.p.file_stem()))
    }

    /// The VST3 bundle's per-arch directory (`Contents/x86_64-win`, ...).
    fn vst3_arch_dir(&self, arch: TargetArch) -> PathBuf {
        self.dir
            .join("vst3")
            .join(format!("{}.vst3", self.p.file_stem()))
            .join("Contents")
            .join(arch.vst3_bundle_subdir())
    }

    fn vst3(&self, arch: TargetArch) -> PathBuf {
        self.vst3_arch_dir(arch)
            .join(format!("{}.vst3", self.p.file_stem()))
    }

    fn vst2(&self, arch: TargetArch) -> PathBuf {
        self.dir
            .join("vst2")
            .join(arch.tag())
            .join(format!("{}.dll", self.p.file_stem()))
    }

    /// Where an external format's helper stages its bundle for `arch`.
    fn external_dir(&self, e: &ExternalFormat, arch: TargetArch) -> PathBuf {
        self.dir.join(&e.format).join(arch.tag())
    }

    fn external(&self, e: &ExternalFormat, arch: TargetArch) -> PathBuf {
        self.external_dir(e, arch).join(e.bundle_name_for(self.p))
    }

    fn aax_contents(&self) -> PathBuf {
        self.dir
            .join("aax")
            .join(format!("{}.aaxplugin", self.p.file_stem()))
            .join("Contents")
    }

    fn aax_arch_dir(&self, arch: TargetArch) -> PathBuf {
        self.aax_contents().join(arch.aax_bundle_subdir())
    }

    /// The AAX template wrapper for `arch` - what PACE wraps.
    fn aax_wrapper(&self, arch: TargetArch) -> PathBuf {
        self.aax_arch_dir(arch)
            .join(format!("{}.aaxplugin", self.p.file_stem()))
    }

    /// The arch-tagged Rust cdylib the wrapper loads from `Resources/`.
    fn aax_resource_dll(&self, arch: TargetArch) -> PathBuf {
        self.aax_contents().join("Resources").join(format!(
            "{}_aax_{}.dll",
            self.p.dylib_stem(),
            arch.tag()
        ))
    }

    fn standalone(&self, arch: TargetArch) -> PathBuf {
        let bin_stem = crate::read_standalone_bin_name(&self.p.crate_name)
            .unwrap_or_else(|| format!("{}-standalone", self.p.crate_name));
        self.dir
            .join("standalone")
            .join(arch.tag())
            .join(format!("{bin_stem}.exe"))
    }

    /// The file or bundle a staged `fmt` has for `arch`, or `None` where
    /// `fmt` isn't staged for that arch (AAX off the host arch, see
    /// [`stage_aax`]).
    fn expected(&self, fmt: PkgFormat, arch: TargetArch) -> Option<PathBuf> {
        match fmt {
            PkgFormat::Clap => Some(self.clap(arch)),
            PkgFormat::Vst3 => Some(self.vst3(arch)),
            PkgFormat::Vst2 => Some(self.vst2(arch)),
            PkgFormat::External(e) => Some(self.external(e, arch)),
            PkgFormat::Aax => (arch == TargetArch::host()).then(|| self.aax_wrapper(arch)),
            PkgFormat::Standalone => Some(self.standalone(arch)),
            PkgFormat::Au2 | PkgFormat::Au3 => None,
        }
    }
}

/// `--assemble-from`: fail unless `src` (one plugin's tree under `<DIR>`)
/// has every selected format for every arch it's staged for, and - when
/// the plugin ships factory presets - the preset payloads
/// [`stage_windows_presets`] stages for them.
fn check_assembled(
    root: &Path,
    p: &PluginDef,
    formats: &[PkgFormat],
    archs: &[TargetArch],
    src: &Path,
) -> Res {
    let staged = Staged { dir: src, p };
    for &fmt in formats {
        for &arch in archs {
            if let Some(path) = staged.expected(fmt, arch)
                && !path.exists()
            {
                let label = format!("{} ({})", fmt.label(), arch.tag());
                return Err(super::assemble::missing(p, &label, &path));
            }
        }
        if let Some(presets) = staged_presets_dir(p, fmt, src) {
            super::assemble::require_staged_presets(root, p, &presets)?;
        }
    }
    Ok(())
}

/// Stage a single plugin for one architecture. Multi-arch packaging calls
/// this once per arch; the bundle formats (VST3, AAX) accumulate arch-scoped
/// subdirectories in the same bundle root across calls.
fn stage_plugin(
    root: &Path,
    p: &PluginDef,
    config: &Config,
    formats: &[PkgFormat],
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<StagedPlugin, crate::CargoTruceError> {
    let mut signable = Vec::new();
    for fmt in formats {
        eprint!("  Staging {} ({})... ", fmt.label(), arch.tag());
        match fmt {
            PkgFormat::Clap => {
                signable.push(stage_clap(root, p, staging, arch)?);
            }
            PkgFormat::Vst3 => {
                signable.push(stage_vst3(root, p, staging, arch)?);
            }
            PkgFormat::Vst2 => {
                signable.push(stage_vst2(root, p, staging, arch)?);
            }
            PkgFormat::External(e) => {
                signable.extend(stage_external_packaged(
                    e,
                    root,
                    p,
                    config,
                    &Staged { dir: staging, p }.external_dir(e, arch),
                    // Authenticode signing is a batched `signtool`
                    // pass over `signable` later; the macOS codesign
                    // identity has no meaning here.
                    "",
                    Some(arch.triple()),
                )?);
            }
            PkgFormat::Aax => {
                if let Some((wrapper, dylib)) = stage_aax(root, p, staging, arch)? {
                    signable.push(dylib);
                    signable.push(wrapper);
                } else {
                    eprintln!("skipped (AAX template is built for host arch only)");
                    continue;
                }
            }
            PkgFormat::Au2 | PkgFormat::Au3 => {
                return Err("AU is macOS-only; should have been filtered".into());
            }
            PkgFormat::Standalone => {
                signable.push(stage_standalone(root, p, staging, arch)?);
            }
        }
        eprintln!("ok");
    }
    Ok(StagedPlugin { signable })
}

fn stage_clap(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoTruceError> {
    let dll = release_lib_for_target(
        root,
        &format!("{}_clap", p.dylib_stem()),
        Some(arch.triple()),
    );
    if !dll.exists() {
        return Err(format!("Missing: {}", dll.display()).into());
    }
    let dst = Staged { dir: staging, p }.clap(arch);
    fs::create_dir_all(dst.parent().expect("a staged file has a parent"))?;
    fs::copy(&dll, &dst)?;
    Ok(dst)
}

/// Stage the standalone host `.exe` for one architecture. Build step
/// upstream produced `target/{triple}/release/{bin_stem}.exe`; we copy
/// it to `<staging>/standalone/<arch>/{bin_stem}.exe`, embed the
/// per-monitor v2 DPI manifest (crisp editor on non-100% displays),
/// and - if the plugin sets `windows_icon` and the path resolves on
/// disk - embed it as the standalone's `RT_GROUP_ICON`. Returned path
/// is fed to signtool.
fn stage_standalone(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoTruceError> {
    let dst = Staged { dir: staging, p }.standalone(arch);
    let exe_name = dst.file_name().expect("a staged file has a name");
    let bin_stem = Path::new(exe_name).with_extension("");

    let built = truce_build::target_dir(root)
        .join(arch.triple())
        .join("release")
        .join(exe_name);
    if !built.exists() {
        return Err(format!(
            "Standalone build produced no binary at {}. \
             Make sure the plugin's Cargo.toml declares a [[bin]] target named '{}'.",
            built.display(),
            bin_stem.display()
        )
        .into());
    }

    fs::create_dir_all(dst.parent().expect("a staged file has a parent"))?;
    fs::copy(&built, &dst)?;
    let version = crate::plugin_version(p, root)?;
    super::windows_manifest::embed_dpi_manifest(&dst, &version)?;
    if let Some(icon) = plugin_windows_icon(p, root) {
        super::windows_manifest::embed_icon(&dst, &icon)?;
    }
    Ok(dst)
}

/// Resolve `[[plugin]].windows_icon` to an absolute on-disk path.
/// Missing file → `None` (non-fatal: a developer mid-rebrand
/// shouldn't get a packaging error from a stale path).
fn plugin_windows_icon(p: &PluginDef, root: &Path) -> Option<PathBuf> {
    p.windows_icon
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists())
}

fn stage_vst3(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoTruceError> {
    // VST3 on Windows is a bundle directory. Multi-arch bundles carry both
    // arch subdirs side-by-side - the host picks at load time.
    let dll = release_lib_for_target(
        root,
        &format!("{}_vst3", p.dylib_stem()),
        Some(arch.triple()),
    );
    if !dll.exists() {
        return Err(format!("Missing: {}", dll.display()).into());
    }
    let staged = Staged { dir: staging, p };
    fs::create_dir_all(staged.vst3_arch_dir(arch))?;
    let inner = staged.vst3(arch);
    fs::copy(&dll, &inner)?;
    Ok(inner)
}

fn stage_vst2(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<PathBuf, crate::CargoTruceError> {
    let dll = release_lib_for_target(
        root,
        &format!("{}_vst2", p.dylib_stem()),
        Some(arch.triple()),
    );
    if !dll.exists() {
        return Err(format!("Missing: {}", dll.display()).into());
    }
    let dst = Staged { dir: staging, p }.vst2(arch);
    fs::create_dir_all(dst.parent().expect("a staged file has a parent"))?;
    fs::copy(&dll, &dst)?;
    Ok(dst)
}

/// Which factory-preset payloads were staged, to drive the extra
/// `[Files]` entries in `render_iss`.
#[derive(Default, Clone, Copy)]
struct WindowsPresets {
    /// CLAP `<stem>.presets/` sibling staged under `clap-presets/`.
    clap: bool,
    /// VST3 `.vstpreset` tree staged under `vst3-presets/`.
    vst3: bool,
    /// Standalone `<bin_stem>.presets/` sibling staged under
    /// `standalone-presets/`, installed next to the `.exe` in `{app}`.
    standalone: bool,
}

/// Emit `p`'s factory presets into the Windows staging tree, once
/// (presets are arch-independent). CLAP gets a `<stem>.presets/`
/// sibling, VST3 presets stage as a loose `<Vendor>/<Plugin>/` tree the installer
/// merges into the shared VST3 Presets folder, and the standalone gets
/// a `<bin_stem>.presets/` sibling the installer drops next to its
/// `.exe`. No-op when the plugin ships no preset library.
fn stage_windows_presets(
    root: &Path,
    config: &Config,
    p: &PluginDef,
    formats: &[PkgFormat],
    staging: &Path,
) -> std::result::Result<WindowsPresets, crate::CargoTruceError> {
    use crate::commands::install::presets;

    let Some(fp) = presets::load_factory_presets(root, p, config)? else {
        return Ok(WindowsPresets::default());
    };
    let mut out = WindowsPresets::default();

    let dir_for = |fmt| staged_presets_dir(p, fmt, staging).expect("a format with staged presets");
    if formats.contains(&PkgFormat::Clap) {
        let dir = dir_for(PkgFormat::Clap);
        presets::emit_trucepreset_tree(&fp, &dir, false, &format!("{}-clap", p.bundle_id))?;
        out.clap = true;
    }
    if formats.contains(&PkgFormat::Vst3) {
        let payload = presets::vst3_preset_payload(&fp, p, config);
        out.vst3 = !payload.is_empty();
        let vst3_dir = dir_for(PkgFormat::Vst3);
        for (rel, bytes) in &payload {
            let dst = vst3_dir.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dst, bytes)?;
        }
    }
    if formats.contains(&PkgFormat::Standalone) {
        // The installed standalone resolves factory presets from a
        // sibling `<bin_stem>.presets/` next to its `.exe`
        // (`standalone_factory_root`). Stage that tree under a
        // placeholder exe path so the directory name matches exactly
        // what `emit_standalone_factory` writes for `cargo truce run`
        // and the macOS bundle - the installer then drops it into
        // `{app}` beside the real `.exe`.
        let placeholder_exe = dir_for(PkgFormat::Standalone).with_extension("exe");
        presets::emit_standalone_factory(root, p, config, &placeholder_exe)?;
        out.standalone = true;
    }
    Ok(out)
}

/// Where [`stage_windows_presets`] stages `fmt`'s factory presets in a
/// plugin's tree, for the formats that carry them outside the bundle.
fn staged_presets_dir(p: &PluginDef, fmt: PkgFormat, staging: &Path) -> Option<PathBuf> {
    match fmt {
        PkgFormat::Clap => Some(
            staging
                .join("clap-presets")
                .join(format!("{}.presets", p.file_stem())),
        ),
        PkgFormat::Vst3 => Some(staging.join("vst3-presets")),
        PkgFormat::Standalone => {
            let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
                .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
            Some(
                staging
                    .join("standalone-presets")
                    .join(format!("{bin_stem}.presets")),
            )
        }
        _ => None,
    }
}

/// Which of the selected `formats`' preset payloads are present in a
/// plugin's staging dir (emitted by [`stage_windows_presets`]). Lets the
/// suite renderer pick them up without threading per-plugin flags
/// through. A payload of an unselected format - an `--assemble-from`
/// tree staged with more formats than this run packages - is ignored,
/// since the installer defines no component for it.
fn detect_windows_presets(p: &PluginDef, formats: &[PkgFormat], staging: &Path) -> WindowsPresets {
    let staged = |fmt| {
        formats.contains(&fmt) && staged_presets_dir(p, fmt, staging).is_some_and(|d| d.is_dir())
    };
    WindowsPresets {
        clap: staged(PkgFormat::Clap),
        vst3: staged(PkgFormat::Vst3),
        standalone: staged(PkgFormat::Standalone),
    }
}

/// `[Files]` entries for the staged presets: the CLAP `<stem>.presets/`
/// sibling, the VST3 preset tree, and the standalone
/// `<bin_stem>.presets/` sibling. An external format's presets ride
/// inside its own bundle entry, so they need none here. Inno `[Files]`
/// merges into the destination (it never wipes), so dropping the VST3
/// tree into the shared preset folder leaves user presets intact.
/// `component_prefix` namespaces the `Components:` clause for suite
/// installers (`<plugin>\clap`); `None` for the per-plugin installer.
fn iss_preset_files(
    p: &PluginDef,
    staging: &Path,
    scope: PkgScope,
    presets: WindowsPresets,
    component_prefix: Option<&str>,
) -> String {
    let comp = |suffix: &str| -> String {
        match component_prefix {
            Some(prefix) => format!("{prefix}\\{suffix}"),
            None => suffix.to_string(),
        }
    };
    let mut out = String::new();
    let dir_for = |fmt| staged_presets_dir(p, fmt, staging).expect("a format with staged presets");
    if presets.clap {
        let src = dir_for(PkgFormat::Clap).join("*");
        let name = iss_escape_quoted(&p.file_stem());
        let dest = format!("{}\\CLAP\\{name}.presets", scoped_cf(scope));
        out.push_str(&iss_dual_dest(
            &iss_escape_path(&src),
            &dest,
            &comp("clap"),
            None,
            /* is_dir = */ true,
        ));
    }
    if presets.vst3 {
        let src = dir_for(PkgFormat::Vst3).join("*");
        // System scope -> %PROGRAMDATA%, otherwise the user's Documents,
        // mirroring the runtime VST3 preset root.
        let dest = if matches!(scope, PkgScope::System) {
            "{commonappdata}\\VST3 Presets"
        } else {
            "{userdocs}\\VST3 Presets"
        };
        out.push_str(&iss_dual_dest(
            &iss_escape_path(&src),
            dest,
            &comp("vst3"),
            None,
            /* is_dir = */ true,
        ));
    }
    if presets.standalone {
        // Factory presets ride next to the `.exe` in `{app}` as a
        // sibling `<bin_stem>.presets/` - the exact path the installed
        // standalone resolves at runtime. Gated under the `standalone`
        // component so a custom install that drops the standalone also
        // drops its presets.
        let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
            .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
        let src = dir_for(PkgFormat::Standalone).join("*");
        let dest = format!("{{app}}\\{}.presets", iss_escape_quoted(&bin_stem));
        out.push_str(&iss_dual_dest(
            &iss_escape_path(&src),
            &dest,
            &comp("standalone"),
            None,
            /* is_dir = */ true,
        ));
    }
    out
}

/// Build/stage the AAX bundle for one architecture. Returns
/// `Some((wrapper_binary, resources_dylib))` on success so both get
/// Authenticode-signed, or `None` when the arch can't be staged (today,
/// anything that isn't the host arch - see below).
///
/// For universal builds the host-arch pass writes under
/// `{Name}.aaxplugin/Contents/{x64,arm64}/` + `Contents/Resources/`.
///
/// ### Cross-arch AAX is intentionally skipped
///
/// The AAX template (`TruceAAXTemplate.aaxplugin`) is a C++ bundle that
/// links against Avid's AAX SDK libraries. Our `build_aax_template()` runs
/// cmake + MSVC via `vcvars64.bat`, which produces an x64 binary. To
/// produce an ARM64 template we'd need both:
///
/// 1. A cross-compile path via `vcvars_arm64.bat` / `vcvarsx86_arm64.bat`.
/// 2. ARM64 `AAX_SDK_Interface.lib` / `AAXLibrary.lib` from Avid. As of
///    AAX SDK 2.9 Avid ships x64 libs only - attempting to link arm64
///    objects against the x64 libs will fail at link time.
///
/// Rather than silently shipping an x64 template inside the arm64 bundle
/// subdir (which would fail to load at runtime), we skip AAX staging for
/// non-host archs and warn. CLAP/VST2/VST3 still ship universally; AAX
/// stays host-arch-only.
fn stage_aax(
    root: &Path,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
) -> std::result::Result<Option<(PathBuf, PathBuf)>, crate::CargoTruceError> {
    if arch != TargetArch::host() {
        return Ok(None);
    }

    // Build the template .aaxplugin wrapper if it isn't there yet.
    let template = tmp_aax_template()
        .join("build")
        .join("TruceAAXTemplate.aaxplugin");
    if !template.exists() {
        if let Some(sdk_path) = resolve_aax_sdk_path() {
            eprintln!("AAX: building template with SDK at {}", sdk_path.display());
            // On Windows, AAX stays host-arch regardless (SDK 2.9 ships x64
            // libs only - see stage_aax comments). `universal_mac` is a no-op.
            build_aax_template(&sdk_path, false)?;
        } else {
            return Err(
                "AAX SDK not configured. Set AAX_SDK_PATH in .cargo/config.toml [env] \
                 (or as a shell env var)."
                    .into(),
            );
        }
    }
    if !template.exists() {
        return Err("AAX template build succeeded but binary not found".into());
    }

    let dylib = release_lib_for_target(
        root,
        &format!("{}_aax", p.dylib_stem()),
        Some(arch.triple()),
    );
    if !dylib.exists() {
        return Err(format!(
            "Missing AAX Rust cdylib for {}: {}",
            arch.tag(),
            dylib.display()
        )
        .into());
    }

    let staged = Staged { dir: staging, p };
    let wrapper = staged.aax_wrapper(arch);
    // Arch-tagged dylib so multi-arch bundles don't collide in Resources/.
    // The bridge C++ code scans Resources/*.dll via FindFirstFileA and loads
    // the first one whose arch matches the current process - arch tagging
    // in the filename is purely for storage; the binary's own arch header
    // determines what LoadLibrary accepts.
    let resource_dll = staged.aax_resource_dll(arch);
    fs::create_dir_all(staged.aax_arch_dir(arch))?;
    fs::create_dir_all(resource_dll.parent().expect("a staged file has a parent"))?;
    fs::copy(&template, &wrapper)?;
    fs::copy(&dylib, &resource_dll)?;

    Ok(Some((wrapper, resource_dll)))
}

// ---------------------------------------------------------------------------
// Authenticode signing (signtool.exe)
// ---------------------------------------------------------------------------

/// Authenticode signing credentials, read from per-developer build
/// env (`.cargo/config.toml [env]` or shell). One of three credential
/// sources must be set: Azure Trusted Signing, a cert thumbprint
/// already in the store, or a `.pfx` file.
struct WindowsSigningEnv {
    azure_account: Option<String>,
    azure_profile: Option<String>,
    azure_endpoint: Option<String>,
    azure_dlib: Option<String>,
    cert_sha1: Option<String>,
    cert_store: Option<String>,
    pfx_path: Option<String>,
    pfx_password: Option<String>,
    timestamp_url: String,
}

impl WindowsSigningEnv {
    fn from_env() -> Self {
        Self {
            azure_account: crate::read_build_env("TRUCE_AZURE_ACCOUNT"),
            azure_profile: crate::read_build_env("TRUCE_AZURE_PROFILE"),
            azure_endpoint: crate::read_build_env("TRUCE_AZURE_ENDPOINT"),
            azure_dlib: crate::read_build_env("TRUCE_AZURE_DLIB"),
            cert_sha1: crate::read_build_env("TRUCE_CERT_SHA1"),
            cert_store: crate::read_build_env("TRUCE_CERT_STORE"),
            pfx_path: crate::read_build_env("TRUCE_PFX_PATH"),
            pfx_password: crate::read_build_env("TRUCE_PFX_PASSWORD"),
            timestamp_url: crate::read_build_env("TRUCE_TIMESTAMP_URL")
                .unwrap_or_else(|| "http://timestamp.digicert.com".to_string()),
        }
    }

    fn is_configured(&self) -> bool {
        self.azure_account.is_some() || self.cert_sha1.is_some() || self.pfx_path.is_some()
    }
}

fn sign_files(files: &[PathBuf]) -> Res {
    if files.is_empty() {
        return Ok(());
    }
    let env = WindowsSigningEnv::from_env();
    if !env.is_configured() {
        // No creds - emit a single notice and carry on. The warning at the top
        // of cmd_package already covered the "why."
        return Ok(());
    }
    let signtool = locate_signtool()
        .ok_or("signtool.exe not found on PATH. Install the Windows 10 SDK or Windows 11 SDK.")?;

    let mut args: Vec<String> = vec![
        "sign".into(),
        "/fd".into(),
        "SHA256".into(),
        "/tr".into(),
        env.timestamp_url.clone(),
        "/td".into(),
        "SHA256".into(),
    ];

    // Credential source - Azure wins, then thumbprint, then pfx.
    if let (Some(account), Some(profile)) = (&env.azure_account, &env.azure_profile) {
        let dlib = env.azure_dlib.clone().unwrap_or_else(default_azure_dlib);
        let endpoint = azure_endpoint(env.azure_endpoint.as_deref());
        let metadata_path = tmp_manifests().join("truce_azure_signing_metadata.json");
        let metadata = format!(
            r#"{{
  "Endpoint": "{endpoint}",
  "CodeSigningAccountName": "{account}",
  "CertificateProfileName": "{profile}"
}}"#,
        );
        fs::write(&metadata_path, metadata)?;
        args.extend_from_slice(&[
            "/dlib".into(),
            dlib,
            "/dmdf".into(),
            metadata_path.display().to_string(),
        ]);
    } else if let Some(sha1) = &env.cert_sha1 {
        args.extend_from_slice(&["/sha1".into(), sha1.clone()]);
        if let Some(store) = &env.cert_store {
            args.extend_from_slice(&["/s".into(), store.clone()]);
        }
    } else if let Some(pfx) = &env.pfx_path {
        args.extend_from_slice(&["/f".into(), pfx.clone()]);
        if let Some(pw) = &env.pfx_password {
            args.extend_from_slice(&["/p".into(), pw.clone()]);
        }
    }

    for f in files {
        args.push(f.display().to_string());
    }

    eprintln!("  signtool: signing {} file(s)", files.len());
    let status = Command::new(&signtool).args(&args).status()?;
    if !status.success() {
        return Err("signtool failed".into());
    }
    Ok(())
}

fn default_azure_dlib() -> String {
    r"C:\Program Files\Microsoft Trusted Signing Client\bin\x64\Azure.CodeSigning.Dlib.dll"
        .to_string()
}

fn azure_endpoint(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) if v.starts_with("http://") || v.starts_with("https://") => v.to_string(),
        Some(v) => format!("https://{}.codesigning.azure.net", v.trim_matches('/')),
        None => "https://eus.codesigning.azure.net".to_string(),
    }
}

fn locate_signtool() -> Option<PathBuf> {
    if let Ok(p) = which("signtool.exe") {
        return Some(p);
    }
    let candidates = [r"C:\Program Files (x86)\Windows Kits\10\bin\x64\signtool.exe"];
    for c in &candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return Some(p);
        }
    }
    // Fallback: highest-versioned SDK subdir. Win10 SDK directory
    // names sort correctly lexically (`10.0.22621.0` > `10.0.19041.0`),
    // so `Iterator::max` on the path pulls out the newest.
    let sdk_bin = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    fs::read_dir(&sdk_bin)
        .ok()?
        .flatten()
        .map(|e| e.path().join(r"x64\signtool.exe"))
        .filter(|p| p.exists())
        .max()
}

pub(crate) fn locate_iscc() -> Option<PathBuf> {
    if let Ok(p) = which("ISCC.exe") {
        return Some(p);
    }
    for c in [
        r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        r"C:\Program Files\Inno Setup 6\ISCC.exe",
    ] {
        let p = PathBuf::from(c);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub(crate) fn locate_wraptool() -> Option<PathBuf> {
    if let Ok(p) = which("wraptool.exe") {
        return Some(p);
    }
    None
}

fn which(name: &str) -> Result<PathBuf, std::io::Error> {
    let path = std::env::var_os("PATH")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "PATH not set"))?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        name.to_string(),
    ))
}

// ---------------------------------------------------------------------------
// PACE / iLok signing (AAX)
// ---------------------------------------------------------------------------

fn pace_sign_aax(bundle: &Path) -> Res {
    let Some(wraptool) = locate_wraptool() else {
        eprintln!(
            "  wraptool.exe not found - AAX bundle is unsigned for PACE. \
             Pro Tools Developer will still load it; release builds need PACE."
        );
        return Ok(());
    };
    let Ok(pace_account) = std::env::var("PACE_ACCOUNT") else {
        eprintln!(
            "  PACE_ACCOUNT env var not set - skipping PACE signing. \
             Pro Tools Developer will still load the bundle."
        );
        return Ok(());
    };
    let Ok(pace_signid) = std::env::var("PACE_SIGN_ID") else {
        eprintln!("  PACE_SIGN_ID env var not set - skipping PACE signing.");
        return Ok(());
    };

    eprintln!("  wraptool: PACE-signing {}", bundle.display());
    let status = Command::new(&wraptool)
        .args([
            "sign",
            "--account",
            &pace_account,
            "--signid",
            &pace_signid,
            "--allowsigningservice",
            "--in",
            bundle.to_str().unwrap(),
            "--out",
            bundle.to_str().unwrap(),
        ])
        .status()?;
    if !status.success() {
        return Err("wraptool failed".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Inno Setup
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_iss(
    config: &Config,
    p: &PluginDef,
    formats: &[PkgFormat],
    archs: &[TargetArch],
    staging: &Path,
    version: &str,
    dist_dir: &Path,
    scope: PkgScope,
    presets: WindowsPresets,
) -> String {
    let publisher = config
        .windows
        .packaging
        .publisher
        .as_deref()
        .unwrap_or(&config.vendor.name);
    let publisher_url = config
        .windows
        .packaging
        .publisher_url
        .clone()
        .or_else(|| config.vendor.url.clone())
        .unwrap_or_default();

    let app_id = config
        .windows
        .packaging
        .app_id
        .clone()
        .unwrap_or_else(|| format!("{}.{}", config.vendor.id, p.bundle_id));

    let root = project_root();

    let installer_icon = config
        .windows
        .packaging
        .installer_icon
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let welcome_bmp = config
        .windows
        .packaging
        .welcome_bmp
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let license_rtf = config
        .windows
        .packaging
        .license_rtf
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());

    let universal = archs.len() > 1;

    let mut setup = String::new();
    setup.push_str("[Setup]\r\n");
    let _ = write!(setup, "AppId={{{{{}}}}}\r\n", iss_escape_directive(&app_id));
    let _ = write!(setup, "AppName={}\r\n", iss_escape_directive(&p.name));
    let _ = write!(setup, "AppVersion={}\r\n", iss_escape_directive(version));
    let _ = write!(
        setup,
        "AppPublisher={}\r\n",
        iss_escape_directive(publisher)
    );
    if !publisher_url.is_empty() {
        let _ = write!(
            setup,
            "AppPublisherURL={}\r\n",
            iss_escape_directive(&publisher_url)
        );
    }
    // `{autopf}` resolves to `{commonpf}` in admin install mode and
    // `{userpf}` (`%LOCALAPPDATA%\Programs`) in non-admin mode - right
    // for `--ask`. `--user` pins to `{userpf}` directly: AAX/VST2 in
    // the same package force `PrivilegesRequired=admin`, which would
    // otherwise re-resolve `{autopf}` to `{commonpf}` and land the
    // standalone .exe system-wide despite `--user`.
    let pf_const = scoped_pf(scope);
    // `DefaultDirName` is a real path - any `/` in `p.name` would be
    // parsed as a directory separator by Inno (and downstream Windows
    // file APIs reject literal `/` in a leaf name), so route through
    // the same `file_stem` the install side uses. `AppName` /
    // `UninstallDisplayName` above still show the raw display name.
    let _ = write!(
        setup,
        "DefaultDirName={}\\{}\\{}\r\n",
        pf_const,
        iss_escape_directive(publisher),
        iss_escape_directive(&p.file_stem()),
    );
    setup.push_str("DisableDirPage=yes\r\n");
    let _ = write!(setup, "OutputDir={}\r\n", iss_escape_path(dist_dir));
    // Output filename uses `crate_name` so plugins-vs-suites + the
    // three OSes all line up on a single slug-style basename - see
    // matching note in `macos.rs::run_productbuild` for the
    // reasoning. The wizard UI still shows the display `p.name`
    // (set above as the `AppName`); only the .exe filename changes.
    let _ = write!(
        setup,
        "OutputBaseFilename={}-{}-windows\r\n",
        iss_escape_directive(&p.crate_name),
        iss_escape_directive(version),
    );
    setup.push_str("Compression=lzma2\r\n");
    setup.push_str("SolidCompression=yes\r\n");
    if universal {
        // x64compatible includes both x64 and ARM64 hosts; that's what we want
        // for a universal installer. Inno Setup 6.3+ exposes IsArm64 so [Files]
        // entries can split on arch.
        setup.push_str("ArchitecturesInstallIn64BitMode=x64compatible\r\n");
        setup.push_str("ArchitecturesAllowed=x64compatible\r\n");
    } else {
        // Single-arch x64 installer. Explicitly rule out ARM64 so the installer
        // doesn't run on machines where none of its binaries would work.
        setup.push_str("ArchitecturesInstallIn64BitMode=x64compatible\r\n");
        setup.push_str("ArchitecturesAllowed=x64compatible and not arm64\r\n");
    }
    write_privileges_required(&mut setup, scope, formats);
    setup.push_str("WizardStyle=modern\r\n");
    setup.push_str("UninstallDisplayName=");
    setup.push_str(&iss_escape_directive(&p.name));
    setup.push_str("\r\n");
    if let Some(icon) = &installer_icon {
        let _ = write!(setup, "SetupIconFile={}\r\n", iss_escape_path(icon));
    }
    if let Some(bmp) = &welcome_bmp {
        let _ = write!(setup, "WizardImageFile={}\r\n", iss_escape_path(bmp));
    }
    if let Some(rtf) = &license_rtf {
        let _ = write!(setup, "LicenseFile={}\r\n", iss_escape_path(rtf));
    }
    setup.push_str("\r\n");

    // [Types] - full vs custom
    setup.push_str("[Types]\r\n");
    setup.push_str("Name: \"full\"; Description: \"Full installation\"\r\n");
    setup.push_str(
        "Name: \"custom\"; Description: \"Custom installation\"; Flags: iscustom\r\n\r\n",
    );

    // [Components] - one per format. ExtraDiskSpaceRequired drives the size
    // shown on the Components wizard page: Inno Setup excludes [Files] entries
    // with a `Check:` from that auto-sum, so without this only VST3 (the one
    // unconditional format) would display a size. We compute the install
    // footprint per component from staging and emit it explicitly.
    setup.push_str("[Components]\r\n");
    for fmt in formats {
        let (name, desc, types) = iss_component_spec(fmt);
        let size = component_install_size(fmt, p, staging, archs, universal, scope);
        let _ = write!(
            setup,
            "Name: \"{name}\"; Description: \"{desc}\"; Types: {types}; ExtraDiskSpaceRequired: {size}\r\n"
        );
    }
    setup.push_str("\r\n");

    // [Files] - one block per format × arch.
    setup.push_str("[Files]\r\n");
    for fmt in formats {
        for &arch in archs {
            let block = iss_files_block(
                fmt, p, staging, arch, universal, scope, /* component_prefix = */ None,
            );
            setup.push_str(&block);
        }
    }
    // Factory presets (arch-independent): CLAP sibling + VST3 tree.
    setup.push_str(&iss_preset_files(
        p, staging, scope, presets, /* component_prefix = */ None,
    ));
    setup.push_str("\r\n");

    // [Icons] - Start Menu shortcut for the standalone host. Other
    // formats install into DAW plug-in directories with no `.exe` to
    // launch directly, so they don't get an icon. Skip when the
    // component isn't selected - Inno honours the `Components:` clause
    // and won't write the shortcut on a custom install that drops it.
    if formats.contains(&PkgFormat::Standalone) {
        let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
            .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
        // `[Icons] Name:` is a Start Menu path under `{programs}` -
        // a `/` in `p.name` would split into a "Truce Dry" subfolder
        // with a "Wet" shortcut inside. Use the sanitised stem to
        // match the on-disk install layout.
        write_icons_section(
            &mut setup,
            &iss_escape_quoted(&p.file_stem()),
            &bin_stem,
            "standalone",
            scope,
        );
    }

    // [UninstallDelete] - per-format (bundle dirs get wholesale cleanup).
    setup.push_str("[UninstallDelete]\r\n");
    for fmt in formats {
        for line in iss_uninstall_lines(fmt, &p.name, scope, /* component_prefix = */ None) {
            setup.push_str(&line);
            setup.push_str("\r\n");
        }
    }

    setup
}

/// Emit the `PrivilegesRequired=…` line(s) for an Inno `[Setup]`
/// section. Centralises the scope/admin matrix so the per-plugin and
/// per-suite renderers stay in sync.
///
///   --user   → `lowest` if no system-only payloads (AAX, VST2);
///              `admin` otherwise - AAX / VST2 still need to write
///              under %COMMONPROGRAMFILES%/%PROGRAMFILES% so the
///              whole installer escalates once for them while
///              CLAP / VST3 still target user paths.
///   --system → `admin`. UAC on launch, lands under system paths.
///   --ask    → `admin` + `PrivilegesRequiredOverridesAllowed=...`
///              shows the "Select Setup Install Mode" page with
///              "Install for all users" pre-selected. UAC fires only
///              when the end user keeps the default; picking "for me
///              only" skips elevation entirely.
///
/// Mixing admin elevation with `{usercf}` (per-user CLAP/VST3 dest)
/// is intentional under `--user` with system-only payloads - the
/// elevation hosts the AAX/VST2 install; CLAP/VST3 still go to
/// user paths. Suppress ISCC's `UsedUserAreasWarning` when that mix
/// or the `--ask` admin-default + user-area combination occurs.
fn write_privileges_required(setup: &mut String, scope: PkgScope, formats: &[PkgFormat]) {
    let has_system_only_format = formats
        .iter()
        .any(|f| matches!(f, PkgFormat::Aax | PkgFormat::Vst2));
    match scope {
        PkgScope::User if has_system_only_format => {
            setup.push_str("PrivilegesRequired=admin\r\n");
            setup.push_str("UsedUserAreasWarning=no\r\n");
        }
        PkgScope::User => setup.push_str("PrivilegesRequired=lowest\r\n"),
        PkgScope::System => setup.push_str("PrivilegesRequired=admin\r\n"),
        PkgScope::Ask => {
            setup.push_str("PrivilegesRequired=admin\r\n");
            setup.push_str("PrivilegesRequiredOverridesAllowed=commandline dialog\r\n");
            setup.push_str("UsedUserAreasWarning=no\r\n");
        }
    }
}

/// Emit an `[Icons]` section with one Start Menu shortcut for the
/// plugin's standalone host. `component` is the qualified Inno
/// component name (`"standalone"` per-plugin, `"<plugin>\standalone"`
/// inside a suite installer) so the shortcut is gated to the same
/// custom-install slot as the `.exe`.
fn write_icons_section(
    setup: &mut String,
    plugin_name: &str,
    bin_stem: &str,
    component: &str,
    scope: PkgScope,
) {
    let programs = scoped_programs(scope);
    setup.push_str("[Icons]\r\n");
    let _ = write!(
        setup,
        "Name: \"{programs}\\{plugin_name}\"; Filename: \"{{app}}\\{bin_stem}.exe\"; \
         Components: {component}\r\n\r\n"
    );
}

// ---------------------------------------------------------------------------
// Suite installer (Inno [Components] tree wrapping multiple plugins)
// ---------------------------------------------------------------------------

/// Build one suite installer: render an Inno `.iss` whose `[Components]`
/// tree exposes each member plugin as a parent group with per-format
/// children, then run ISCC to produce a single `.exe` covering every
/// member's bundles. Member plugins must already be staged on disk
/// (per-plugin loop or `--no-per-plugin` staging path).
///
/// Reads from `<plugins_root>/<bundle_id>/` for each member's staging,
/// and writes the `.iss` to `<suite_root>/<suite.bundle_id>/`. The two
/// roots are sibling directories under `target/package/windows/` so
/// suites and per-plugin installers don't collide on disk.
#[allow(clippy::too_many_arguments)]
fn package_one_suite(
    config: &Config,
    suite: &crate::config::ResolvedSuite<'_>,
    formats: &PluginFormats,
    archs: &[TargetArch],
    plugins_root: &Path,
    suite_root: &Path,
    workspace_version: &str,
    dist_dir: &Path,
    scope: PkgScope,
    no_sign: bool,
) -> Res {
    let suite_name = &suite.def.name;
    eprintln!(
        "\n  → {} ({} plugins, {})",
        suite_name,
        suite.plugins.len(),
        archs_label(archs)
    );

    // Check every member plugin's staging dir exists. Without this we'd
    // hand ISCC a Source path that doesn't exist and get a less-clear
    // error far from the cause.
    for plugin in &suite.plugins {
        let plugin_staging = plugins_root.join(&plugin.bundle_id);
        if !plugin_staging.exists() {
            return Err(format!(
                "suite '{}': missing staging for {} at {}. \
                 Run `cargo truce package` without --no-per-plugin first, \
                 or omit --no-per-plugin so the suite flow stages it.",
                suite_name,
                plugin.name,
                plugin_staging.display()
            )
            .into());
        }
    }

    let suite_version = suite.def.version.as_deref().unwrap_or(workspace_version);
    let suite_staging = suite_root.join(&suite.def.bundle_id);
    let _ = fs::remove_dir_all(&suite_staging);
    fs::create_dir_all(&suite_staging)?;

    let iss = render_suite_iss(
        config,
        suite,
        formats,
        archs,
        plugins_root,
        suite_version,
        dist_dir,
        scope,
    );
    let iss_path = suite_staging.join("installer.iss");
    fs::write(&iss_path, &iss)?;
    run_iscc(&iss_path)?;

    let installer = dist_dir.join(format!(
        "{}-{}-windows{}.exe",
        suite.def.bundle_id,
        suite_version,
        scope.dist_suffix()
    ));
    if !installer.exists() {
        return Err(format!(
            "ISCC reported success but suite installer is missing: {}",
            installer.display()
        )
        .into());
    }

    super::verify::assert_min_size(&installer)?;

    if !no_sign {
        sign_files(std::slice::from_ref(&installer))?;
    }
    eprintln!("    Suite installer: {}", installer.display());
    Ok(())
}

/// Render an `.iss` for a multi-plugin suite installer. The
/// `[Components]` tree is hierarchical (`Name: "<plugin>"; ...`
/// parent + `Name: "<plugin>\<fmt>"; ...` children) and `[Files]` /
/// `[UninstallDelete]` aggregate every member.
#[allow(clippy::too_many_arguments)]
fn render_suite_iss(
    config: &Config,
    suite: &crate::config::ResolvedSuite<'_>,
    formats: &PluginFormats,
    archs: &[TargetArch],
    staging_root: &Path,
    version: &str,
    dist_dir: &Path,
    scope: PkgScope,
) -> String {
    let universal = archs.len() > 1;
    // Every format a member ships; each member's own list decides its
    // components, files and shortcut.
    let suite_formats: Vec<PkgFormat> = formats
        .all()
        .iter()
        .copied()
        .filter(|f| suite.plugins.iter().any(|p| formats.of(p).contains(f)))
        .collect();

    let mut setup = String::new();
    write_suite_setup_section(
        &mut setup,
        config,
        suite,
        &suite_formats,
        version,
        dist_dir,
        scope,
    );
    setup.push_str("\r\n");

    setup.push_str("[Types]\r\n");
    setup.push_str("Name: \"full\"; Description: \"Full installation\"\r\n");
    setup.push_str(
        "Name: \"custom\"; Description: \"Custom installation\"; Flags: iscustom\r\n\r\n",
    );

    write_suite_components_section(&mut setup, suite, formats, archs, staging_root, scope);
    setup.push_str("\r\n");

    // [Files] - aggregate every plugin × format × arch under its
    // `<plugin>\<fmt>` component name.
    setup.push_str("[Files]\r\n");
    for plugin in &suite.plugins {
        let prefix = sanitize_component_name(&plugin.name);
        let plugin_staging = staging_root.join(&plugin.bundle_id);
        for fmt in formats.of(plugin) {
            for &arch in archs {
                let block = iss_files_block(
                    fmt,
                    plugin,
                    &plugin_staging,
                    arch,
                    universal,
                    scope,
                    Some(&prefix),
                );
                setup.push_str(&block);
            }
        }
        // Factory presets staged for this member (CLAP sibling + VST3
        // tree); an external format's presets ride inside the bundle
        // its helper staged above.
        let presets = detect_windows_presets(plugin, formats.of(plugin), &plugin_staging);
        setup.push_str(&iss_preset_files(
            plugin,
            &plugin_staging,
            scope,
            presets,
            Some(&prefix),
        ));
    }
    setup.push_str("\r\n");

    // [Icons] - one Start Menu shortcut per member plugin's standalone
    // host. The component clause keeps each shortcut tied to its
    // `<plugin>\standalone` component, so a partial install only emits
    // shortcuts for the plugins the user actually picked.
    if suite_formats.contains(&PkgFormat::Standalone) {
        let prefixed_components: Vec<(String, String, String)> = suite
            .plugins
            .iter()
            .filter(|plugin| formats.of(plugin).contains(&PkgFormat::Standalone))
            .map(|plugin| {
                let prefix = sanitize_component_name(&plugin.name);
                let bin_stem = crate::read_standalone_bin_name(&plugin.crate_name)
                    .unwrap_or_else(|| format!("{}-standalone", plugin.crate_name));
                // Suite-installer Start Menu shortcut: same path-vs-
                // display split as the per-plugin renderer above.
                (
                    iss_escape_quoted(&plugin.file_stem()),
                    bin_stem,
                    format!("{prefix}\\standalone"),
                )
            })
            .collect();
        let programs = scoped_programs(scope);
        setup.push_str("[Icons]\r\n");
        for (plugin_name, bin_stem, component) in &prefixed_components {
            let _ = write!(
                setup,
                "Name: \"{programs}\\{plugin_name}\"; Filename: \"{{app}}\\{bin_stem}.exe\"; \
                 Components: {component}\r\n"
            );
        }
        setup.push_str("\r\n");
    }

    // [UninstallDelete] - same iteration; per-format helpers pick up
    // the qualified component name so an uninstall with one plugin
    // deselected leaves the others alone.
    setup.push_str("[UninstallDelete]\r\n");
    for plugin in &suite.plugins {
        let prefix = sanitize_component_name(&plugin.name);
        for fmt in formats.of(plugin) {
            for line in iss_uninstall_lines(fmt, &plugin.name, scope, Some(&prefix)) {
                setup.push_str(&line);
                setup.push_str("\r\n");
            }
        }
    }

    setup
}

/// Render the `[Setup]` section of a suite installer. Same scope/admin
/// matrix as per-plugin (`render_iss`), but with a suite-specific
/// `AppId` / `OutputBaseFilename` / `DefaultDirName` so the suite's
/// upgrade lineage is independent of any per-plugin installer the
/// developer also ships.
fn write_suite_setup_section(
    setup: &mut String,
    config: &Config,
    suite: &crate::config::ResolvedSuite<'_>,
    formats: &[PkgFormat],
    version: &str,
    dist_dir: &Path,
    scope: PkgScope,
) {
    let publisher = config
        .windows
        .packaging
        .publisher
        .as_deref()
        .unwrap_or(&config.vendor.name);
    let publisher_url = config
        .windows
        .packaging
        .publisher_url
        .clone()
        .or_else(|| config.vendor.url.clone())
        .unwrap_or_default();
    let suite_app_id = format!("{}.{}", config.vendor.id, suite.def.bundle_id);
    let root = project_root();
    let installer_icon = config
        .windows
        .packaging
        .installer_icon
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let welcome_bmp = config
        .windows
        .packaging
        .welcome_bmp
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());
    let license_rtf = config
        .windows
        .packaging
        .license_rtf
        .as_ref()
        .map(|s| root.join(s))
        .filter(|p| p.exists());

    setup.push_str("[Setup]\r\n");
    let _ = write!(
        setup,
        "AppId={{{{{}}}}}\r\n",
        iss_escape_directive(&suite_app_id)
    );
    let _ = write!(
        setup,
        "AppName={}\r\n",
        iss_escape_directive(&suite.def.name)
    );
    let _ = write!(setup, "AppVersion={}\r\n", iss_escape_directive(version));
    let _ = write!(
        setup,
        "AppPublisher={}\r\n",
        iss_escape_directive(publisher)
    );
    if !publisher_url.is_empty() {
        let _ = write!(
            setup,
            "AppPublisherURL={}\r\n",
            iss_escape_directive(&publisher_url)
        );
    }
    // Same `{userpf}`/`{autopf}` matrix as per-plugin - see
    // `render_iss` for the rationale: `--user` mixed with AAX/VST2
    // forces admin elevation, and `{autopf}` would silently relocate
    // the suite's standalone .exes to `{commonpf}` in that mode.
    let pf_const = scoped_pf(scope);
    let _ = write!(
        setup,
        "DefaultDirName={}\\{}\\{}\r\n",
        pf_const,
        iss_escape_directive(publisher),
        iss_escape_directive(&suite.def.name),
    );
    setup.push_str("DisableDirPage=yes\r\n");
    let _ = write!(setup, "OutputDir={}\r\n", iss_escape_path(dist_dir));
    let _ = write!(
        setup,
        "OutputBaseFilename={}-{}-windows\r\n",
        iss_escape_directive(&suite.def.bundle_id),
        iss_escape_directive(version),
    );
    setup.push_str("Compression=lzma2\r\n");
    setup.push_str("SolidCompression=yes\r\n");
    setup.push_str("ArchitecturesInstallIn64BitMode=x64compatible\r\n");
    setup.push_str("ArchitecturesAllowed=x64compatible\r\n");
    write_privileges_required(setup, scope, formats);
    setup.push_str("WizardStyle=modern\r\n");
    let _ = write!(
        setup,
        "UninstallDisplayName={}\r\n",
        iss_escape_directive(&suite.def.name)
    );
    if let Some(icon) = &installer_icon {
        let _ = write!(setup, "SetupIconFile={}\r\n", iss_escape_path(icon));
    }
    if let Some(bmp) = &welcome_bmp {
        let _ = write!(setup, "WizardImageFile={}\r\n", iss_escape_path(bmp));
    }
    if let Some(rtf) = &license_rtf {
        let _ = write!(setup, "LicenseFile={}\r\n", iss_escape_path(rtf));
    }
}

/// Render the `[Components]` section of a suite installer: one parent
/// per member plugin and a child per format underneath, so the wizard's
/// component picker exposes a `Tremolo > CLAP` / `Tremolo > VST3` tree.
fn write_suite_components_section(
    setup: &mut String,
    suite: &crate::config::ResolvedSuite<'_>,
    formats: &PluginFormats,
    archs: &[TargetArch],
    staging_root: &Path,
    scope: PkgScope,
) {
    let universal = archs.len() > 1;
    setup.push_str("[Components]\r\n");
    for plugin in &suite.plugins {
        let prefix = sanitize_component_name(&plugin.name);
        let _ = write!(
            setup,
            "Name: \"{prefix}\"; Description: \"{}\"; Types: full custom\r\n",
            iss_escape_quoted(&plugin.name)
        );
        let plugin_staging = staging_root.join(&plugin.bundle_id);
        for fmt in formats.of(plugin) {
            let (suffix, desc, types) = iss_component_spec(fmt);
            let size =
                component_install_size(fmt, plugin, &plugin_staging, archs, universal, scope);
            let _ = write!(
                setup,
                "Name: \"{prefix}\\{suffix}\"; Description: \"{desc}\"; Types: {types}; ExtraDiskSpaceRequired: {size}\r\n"
            );
        }
    }
}

/// Inno Setup component names (the `Name:` field) accept ASCII letters,
/// digits, `_`, `\` (path separator) and a few others. Plugin display
/// names can contain spaces / Unicode / punctuation, so collapse to a
/// safe form before using as a component identifier. The `\` in
/// `<plugin>\<fmt>` paths is added by callers, not produced here.
fn sanitize_component_name(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// Bytes to add via `ExtraDiskSpaceRequired` so the wizard's per-component
/// size column reflects the install footprint.
///
/// Inno's `[Components]` page auto-sums `[Files]` entries - but excludes any
/// entry carrying a `Check:` directive (since those may not install).
/// `ExtraDiskSpaceRequired` is then *added on top* of that auto-sum. So we
/// only emit a non-zero hint when every `[Files]` entry for the component is
/// `Check:`-gated; otherwise the auto-sum already covers it and a hint would
/// double-count (e.g. universal VST3 was reading ~3× actual install size).
///
/// For multi-arch components we report one arch's worth (max-of-arches). The
/// host loads only the matching arch, so reporting the sum makes the entry
/// look 2× larger than its peers for no reason a user cares about. AAX is
/// host-arch-only so its bundle already reflects a single arch.
fn component_install_size(
    fmt: &PkgFormat,
    p: &PluginDef,
    staging: &Path,
    archs: &[TargetArch],
    universal: bool,
    scope: PkgScope,
) -> u64 {
    if !files_all_check_gated(fmt, universal, scope) {
        // Inno's `[Files]` auto-sum already counts this component correctly.
        return 0;
    }
    match fmt {
        PkgFormat::Clap => archs
            .iter()
            .filter_map(|a| {
                let f = staging
                    .join("clap")
                    .join(a.tag())
                    .join(format!("{}.clap", p.file_stem()));
                fs::metadata(&f).ok().map(|m| m.len())
            })
            .max()
            .unwrap_or(0),
        PkgFormat::Vst2 => archs
            .iter()
            .filter_map(|a| {
                let f = staging
                    .join("vst2")
                    .join(a.tag())
                    .join(format!("{}.dll", p.file_stem()));
                fs::metadata(&f).ok().map(|m| m.len())
            })
            .max()
            .unwrap_or(0),
        PkgFormat::External(e) => archs
            .iter()
            .map(|a| {
                dir_size_recursive(
                    &staging
                        .join(&e.format)
                        .join(a.tag())
                        .join(e.bundle_name_for(p)),
                )
            })
            .max()
            .unwrap_or(0),
        PkgFormat::Vst3 => {
            let contents = staging
                .join("vst3")
                .join(format!("{}.vst3", p.file_stem()))
                .join("Contents");
            archs
                .iter()
                .map(|a| dir_size_recursive(&contents.join(a.vst3_bundle_subdir())))
                .max()
                .unwrap_or(0)
        }
        PkgFormat::Aax => dir_size_recursive(
            &staging
                .join("aax")
                .join(format!("{}.aaxplugin", p.file_stem())),
        ),
        PkgFormat::Standalone => {
            let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
                .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
            archs
                .iter()
                .filter_map(|a| {
                    let f = staging
                        .join("standalone")
                        .join(a.tag())
                        .join(format!("{bin_stem}.exe"));
                    fs::metadata(&f).ok().map(|m| m.len())
                })
                .max()
                .unwrap_or(0)
        }
        PkgFormat::Au2 | PkgFormat::Au3 => 0,
    }
}

/// Whether every `[Files]` entry this component will emit carries a `Check:`
/// directive. Inno excludes such entries from the per-component size auto-sum
/// (since they may not install), so we have to supply the size ourselves via
/// `ExtraDiskSpaceRequired:`. When this returns `false` the auto-sum is
/// already correct and we must not emit a hint, or it will double-count.
///
/// The gating predicate is what `iss_files_block` and `iss_admin_only`
/// also encode; if any of the three drifts apart, the others must
/// follow or the installer's size hint goes wrong.
// CLAP / VST3 share `=> universal` but the arms are kept split so each
// format's gating rationale stays adjacent to its variant.
#[allow(clippy::match_same_arms)]
fn files_all_check_gated(fmt: &PkgFormat, universal: bool, scope: PkgScope) -> bool {
    match fmt {
        // Single-file: arch-gated (`Check: not IsArm64` etc.) only when universal.
        PkgFormat::Clap => universal,
        // Bundle, but only the matching arch's sub-dir installs - same arch
        // gating as CLAP/VST2 when universal.
        PkgFormat::Vst3 => universal,
        // System-rooted; gated on `IsAdminInstallMode` in `--ask`, plus
        // arch-gated when universal. In `--system`/`--user` the iss_admin_only
        // emitter drops the IsAdminInstallMode check, so single-arch is bare.
        PkgFormat::Vst2 => universal || matches!(scope, PkgScope::Ask),
        // An external format's bundle is a directory, arch-gated when
        // universal. Whether it is *also* admin-gated depends on what
        // its helper declares, so ask the emitter rather than restate
        // its rule here - the two drifting apart is exactly what makes
        // the installer's size hint wrong.
        PkgFormat::External(e) => {
            let dests = iss_external_dests(e, "", scope);
            universal || (!dests.is_empty() && dests.iter().all(|(_, gate)| gate.is_some()))
        }
        // Host-arch only (single arch dir staged), so no per-arch Check.
        // Only gated in `--ask` (on IsAdminInstallMode).
        PkgFormat::Aax => matches!(scope, PkgScope::Ask),
        // Standalone is single-file like CLAP - universal mode arch-gates.
        PkgFormat::Standalone => universal,
        PkgFormat::Au2 | PkgFormat::Au3 => false,
    }
}

fn dir_size_recursive(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        match fs::metadata(&p) {
            Ok(md) if md.is_dir() => total += dir_size_recursive(&p),
            Ok(md) => total += md.len(),
            Err(_) => {}
        }
    }
    total
}

fn iss_component_spec(fmt: &PkgFormat) -> (&'static str, &'static str, &'static str) {
    // Every format is in `Types: full` so the default install pre-checks
    // it; users who want a subset switch the wizard's Setup Type radio
    // to "Custom" and pick. VST2 stays in `full` despite being legacy -
    // packaging it at all is opt-in upstream (the plugin crate's
    // Cargo.toml has to declare the format), so if the developer chose
    // to ship VST2 they want it checked by default too.
    match fmt {
        PkgFormat::Clap => ("clap", "CLAP", "full"),
        PkgFormat::Vst3 => ("vst3", "VST3", "full"),
        PkgFormat::Vst2 => ("vst2", "VST2 (legacy)", "full"),
        // A helper's strings are leaked once at discovery, so its own
        // token and label are `'static` like the compiled-in ones.
        PkgFormat::External(e) => (&e.format, &e.label, "full"),
        PkgFormat::Aax => ("aax", "AAX", "full"),
        PkgFormat::Standalone => ("standalone", "Standalone app", "full"),
        PkgFormat::Au2 | PkgFormat::Au3 => unreachable!("AU is filtered out on Windows"),
    }
}

/// Build the `[Files]` entries for one format × arch. For single-file formats
/// (CLAP, VST2) we gate with a `Check:` directive so only the matching arch's
/// DLL is installed on a given machine. Bundle formats (VST3, AAX) install
/// both archs side-by-side; the host picks at load time.
///
/// Scope-driven destinations:
/// - `--system` pins to `{commoncf}` (admin-only install mode).
/// - `--user` pins to `{usercf}` (`%LOCALAPPDATA%\Programs\Common`), even
///   when the installer is running elevated to host AAX/VST2 alongside.
/// - `--ask` uses `{autocf}` so Inno picks per the runtime install mode.
///   AAX/VST2 stay system-rooted with `Check: IsAdminInstallMode` - end
///   users who pick "for me only" simply don't get AAX (per the
///   install-scope doc).
fn iss_files_block(
    fmt: &PkgFormat,
    p: &PluginDef,
    staging: &Path,
    arch: TargetArch,
    universal: bool,
    scope: PkgScope,
    component_prefix: Option<&str>,
) -> String {
    // For single-arch installers the Check: directive is unnecessary - drop it
    // so the output .iss stays simple.
    let arch_check = if universal {
        Some(arch.iss_check())
    } else {
        None
    };

    let comp = |suffix: &str| -> String {
        match component_prefix {
            Some(prefix) => format!("{prefix}\\{suffix}"),
            None => suffix.to_string(),
        }
    };
    let staged = Staged { dir: staging, p };

    match fmt {
        PkgFormat::Clap => {
            let src_quoted = iss_escape_path(&staged.clap(arch));
            let dest = format!("{}\\CLAP", scoped_cf(scope));
            iss_dual_dest(
                &src_quoted,
                &dest,
                &comp("clap"),
                arch_check,
                /* is_dir= */ false,
            )
        }
        PkgFormat::Vst3 => {
            // Bundle: install only the matching arch's sub-directory. The
            // staging tree carries both, but we arch-gate at install time so
            // an ARM64 machine doesn't waste ~9MB on an x86_64-win sub-bundle
            // it won't load (x64 hosts running on ARM64 via emulation are not
            // a use case we're optimizing for here).
            let src_glob = staged.vst3_arch_dir(arch).join("*");
            let src_quoted = iss_escape_path(&src_glob);
            // Dest is a real path - reuse the same `file_stem` the
            // source side (`format!("{}.vst3", p.file_stem())` above)
            // and the per-plugin install go through, so "Truce Dry/
            // Wet.vst3" doesn't land as a nested `Truce Dry\Wet.vst3`.
            let name = iss_escape_quoted(&p.file_stem());
            let subdir = arch.vst3_bundle_subdir();
            let dest = format!(
                "{}\\VST3\\{name}.vst3\\Contents\\{subdir}",
                scoped_cf(scope)
            );
            iss_dual_dest(
                &src_quoted,
                &dest,
                &comp("vst3"),
                arch_check,
                /* is_dir = */ true,
            )
        }
        PkgFormat::Vst2 => {
            // Windows VST2 has no settled per-user path; in `--ask` mode
            // the doc keeps it system-only with `Check: IsAdminInstallMode`,
            // so end users in for-me-only mode simply don't receive VST2.
            // `--user` already filtered it out before render_iss is called.
            let src_quoted = iss_escape_path(&staged.vst2(arch));
            iss_admin_only(
                scope,
                &src_quoted,
                "{commonpf}\\Steinberg\\VstPlugins",
                &comp("vst2"),
                arch_check,
                /* is_dir = */ false,
            )
        }
        PkgFormat::External(e) => {
            let bundle = e.bundle_name_for(p);
            let src_glob = staged.external(e, arch).join("*");
            let src_quoted = iss_escape_path(&src_glob);
            let component = comp(&e.format);
            iss_external_dests(e, &iss_escape_quoted(&bundle), scope)
                .into_iter()
                .map(|(dest, admin_gate)| {
                    // Combine the install-mode gate with the per-arch
                    // `Check:` (if any) so a universal install still
                    // drops only the matching arch.
                    let check = match (admin_gate, arch_check) {
                        (Some(g), Some(a)) => Some(format!("{g} and {a}")),
                        (Some(g), None) => Some(g.to_string()),
                        (None, Some(a)) => Some(a.to_string()),
                        (None, None) => None,
                    };
                    iss_dual_dest(
                        &src_quoted,
                        &dest,
                        &component,
                        check.as_deref(),
                        /* is_dir = */ true,
                    )
                })
                .collect()
        }
        PkgFormat::Aax => {
            // AAX bundle: arch subdir + arch-tagged resource DLL. Non-host
            // arches are skipped at stage time (see stage_aax); if the arch
            // subdir doesn't exist in staging, don't emit an .iss reference
            // to it - ISCC would fail on a missing Source otherwise.
            let src_arch_dir = staged.aax_arch_dir(arch);
            if !src_arch_dir.exists() {
                return String::new();
            }
            let src_arch_glob = src_arch_dir.join("*");
            let resource_dll = staged.aax_resource_dll(arch);
            // Same path-component fix as VST3 above - AAX bundles
            // live at `{commoncf}\Avid\Audio\Plug-Ins\<stem>.aaxplugin`
            // and the install side uses `p.file_stem()`, so the
            // packager has to too.
            let name = iss_escape_quoted(&p.file_stem());
            let subdir = arch.aax_bundle_subdir();
            let bundle_root = format!("{{commoncf}}\\Avid\\Audio\\Plug-Ins\\{name}.aaxplugin");
            let mut out = String::new();
            out.push_str(&iss_admin_only(
                scope,
                &iss_escape_path(&src_arch_glob),
                &format!("{bundle_root}\\Contents\\{subdir}"),
                &comp("aax"),
                /* arch_check = */ None,
                /* is_dir = */ true,
            ));
            out.push_str(&iss_admin_only(
                scope,
                &iss_escape_path(&resource_dll),
                &format!("{bundle_root}\\Contents\\Resources"),
                &comp("aax"),
                /* arch_check = */ None,
                /* is_dir = */ false,
            ));
            out
        }
        PkgFormat::Standalone => {
            // Single .exe installed under DefaultDirName ({autopf}\<Vendor>\<Plugin>).
            // Like CLAP/VST2 it's a single-file format, so universal mode
            // arch-gates with `Check: not IsArm64` / `Check: IsArm64` to
            // pick the right binary at install time. The {app} constant
            // resolves to the Inno-Setup-managed install dir, which is
            // also where the uninstaller lives - keeping the .exe there
            // means the user can right-click → "Open file location" and
            // see the standalone alongside the uninstaller.
            let bin_stem = crate::read_standalone_bin_name(&p.crate_name)
                .unwrap_or_else(|| format!("{}-standalone", p.crate_name));
            let src = staging
                .join("standalone")
                .join(arch.tag())
                .join(format!("{bin_stem}.exe"));
            let src_quoted = iss_escape_path(&src);
            iss_dual_dest(
                &src_quoted,
                "{app}",
                &comp("standalone"),
                arch_check,
                /* is_dir = */ false,
            )
        }
        PkgFormat::Au2 | PkgFormat::Au3 => unreachable!(),
    }
}

/// Inno Setup "common files" constant for the requested scope.
/// `{autocf}` does the right thing under `--ask` (resolves per the
/// runtime install mode picked by the user); `--system` and `--user`
/// pin to fixed constants so the destination doesn't depend on whether
/// the installer happened to escalate for a sibling system-only format.
fn scoped_cf(scope: PkgScope) -> &'static str {
    match scope {
        PkgScope::System => "{commoncf}",
        PkgScope::User => "{usercf}",
        PkgScope::Ask => "{autocf}",
    }
}

/// Inno Setup "program files" constant for the requested scope. Used
/// for `DefaultDirName` (the standalone .exe lives there). Same logic
/// as `scoped_cf`: pin `--user` and `--system` to fixed constants so
/// AAX/VST2-driven admin escalation doesn't silently relocate the
/// install dir to `{commonpf}`.
fn scoped_pf(scope: PkgScope) -> &'static str {
    match scope {
        PkgScope::System => "{commonpf}",
        PkgScope::User => "{userpf}",
        PkgScope::Ask => "{autopf}",
    }
}

/// Inno Setup Start-Menu Programs constant for the requested scope.
/// Under `--user` the shortcut belongs in the installing user's
/// Start Menu, even when the installer is elevated to drop AAX/VST2
/// into system paths.
fn scoped_programs(scope: PkgScope) -> &'static str {
    match scope {
        PkgScope::System => "{commonprograms}",
        PkgScope::User => "{userprograms}",
        PkgScope::Ask => "{autoprograms}",
    }
}

/// Translate a helper's `%VAR%`-rooted Windows directory into the
/// equivalent Inno Setup constant, or `None` when it is rooted at
/// something this table doesn't know.
///
/// The mapping is spelled out per variable rather than derived,
/// because Inno's `{auto*}` pairing crosses the one plugin hosts
/// actually use: `%APPDATA%` is `{userappdata}`, whose admin
/// counterpart `{commonappdata}` is `C:\ProgramData` - a location no
/// host scans. `None` makes the caller skip the format instead of
/// writing an installer entry to a guessed-at destination.
fn iss_root_constant(raw: &str) -> Option<String> {
    const ROOTS: &[(&str, &str)] = &[
        ("APPDATA", "{userappdata}"),
        ("LOCALAPPDATA", "{localappdata}"),
        ("COMMONPROGRAMFILES", "{commoncf}"),
        ("PROGRAMFILES", "{commonpf}"),
        ("PROGRAMDATA", "{commonappdata}"),
        ("USERPROFILE", "{userprofile}"),
    ];
    let path = raw.replace('/', "\\");
    let (var, tail) = path.strip_prefix('%')?.split_once('%')?;
    let root = ROOTS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(var))?
        .1;
    let tail = tail.trim_matches('\\');
    Some(if tail.is_empty() {
        root.to_string()
    } else {
        format!("{root}\\{tail}")
    })
}

/// Where an external format's `bundle` installs to, as
/// `(destination, install-mode gate)` pairs.
///
/// One pair for the pinned scopes. Under `--ask` a helper that
/// declares both a user and a machine-wide root gets two
/// `IsAdminInstallMode`-gated entries rather than a single `{auto*}`
/// constant, since the roots plugin hosts scan don't line up with
/// Inno's auto pairing (see [`iss_root_constant`]). A helper with no
/// machine-wide root installs to its user root in every mode, which
/// is how [`crate::external::ExternalFormat::dir`] resolves the same
/// question for `install` and `uninstall`.
///
/// Empty means "this format can't be expressed as an installer
/// destination" - no Windows row at all, or one rooted somewhere
/// unrecognised. [`files_all_check_gated`] and [`iss_uninstall_lines`]
/// both read these same pairs, so the `[Files]`, `[UninstallDelete]`,
/// and per-component size entries can't disagree about where a bundle
/// went.
fn iss_external_dests(
    e: &ExternalFormat,
    bundle: &str,
    scope: PkgScope,
) -> Vec<(String, Option<&'static str>)> {
    let Some(dirs) = e.install_dir.windows.as_ref() else {
        return Vec::new();
    };
    let Some(user) = iss_root_constant(&dirs.user) else {
        return Vec::new();
    };
    let system = dirs
        .system
        .as_deref()
        .and_then(iss_root_constant)
        .unwrap_or_else(|| user.clone());
    let dest = |root: &str| format!("{root}\\{bundle}");
    match scope {
        PkgScope::System => vec![(dest(&system), None)],
        PkgScope::User => vec![(dest(&user), None)],
        PkgScope::Ask if system == user => vec![(dest(&user), None)],
        PkgScope::Ask => vec![
            (dest(&system), Some("IsAdminInstallMode")),
            (dest(&user), Some("not IsAdminInstallMode")),
        ],
    }
}

fn iss_dual_dest(
    src_quoted: &str,
    dest: &str,
    component: &str,
    arch_check: Option<&str>,
    is_dir: bool,
) -> String {
    let dir_flags = if is_dir {
        " recursesubdirs createallsubdirs"
    } else {
        ""
    };
    let arch = arch_check
        .map(|c| format!(" Check: {c};"))
        .unwrap_or_default();
    format!(
        "Source: \"{src_quoted}\"; DestDir: \"{dest}\"; \
         Components: {component};{arch} \
         Flags: ignoreversion overwritereadonly{dir_flags}\r\n"
    )
}

/// Emit the `[Files]` line for a payload that is always system-rooted
/// (AAX, Windows VST2). `--system` and `--user` (which has already
/// bumped `PrivilegesRequired` to admin in the caller) both copy
/// unconditionally; `--ask` gates on `IsAdminInstallMode` so end users
/// who pick "for me only" see CLAP/VST3 land in user paths and AAX /
/// VST2 simply skip.
fn iss_admin_only(
    scope: PkgScope,
    src_quoted: &str,
    system_dest: &str,
    component: &str,
    arch_check: Option<&str>,
    is_dir: bool,
) -> String {
    let dir_flags = if is_dir {
        " recursesubdirs createallsubdirs"
    } else {
        ""
    };
    let arch_clause = arch_check.map(|c| format!(" and {c}")).unwrap_or_default();
    match scope {
        PkgScope::System | PkgScope::User => {
            let arch = arch_check
                .map(|c| format!(" Check: {c};"))
                .unwrap_or_default();
            format!(
                "Source: \"{src_quoted}\"; DestDir: \"{system_dest}\"; \
                 Components: {component};{arch} \
                 Flags: ignoreversion overwritereadonly{dir_flags}\r\n"
            )
        }
        PkgScope::Ask => format!(
            "Source: \"{src_quoted}\"; DestDir: \"{system_dest}\"; \
             Components: {component}; Check: IsAdminInstallMode{arch_clause}; \
             Flags: ignoreversion overwritereadonly{dir_flags}\r\n"
        ),
    }
}

fn iss_uninstall_lines(
    fmt: &PkgFormat,
    plugin_name: &str,
    scope: PkgScope,
    component_prefix: Option<&str>,
) -> Vec<String> {
    // VST3 / AAX path components must match what the install side
    // wrote, which goes through `PluginDef::file_stem()` → here we
    // mirror that with the same `safe_filename` so a display name
    // like "Truce Dry/Wet" lands and unlands on the same on-disk
    // `Truce Dry-Wet.vst3` / `.aaxplugin`. Bypassing this produced
    // an uninstaller that ran cleanly but left the bundle in place
    // (Windows file APIs reject literal `/` in a leaf name, so the
    // mismatched delete silently no-op'd).
    let safe_stem = iss_escape_quoted(&truce_utils::safe_filename(plugin_name));
    let comp = |suffix: &str| -> String {
        match component_prefix {
            Some(prefix) => format!("{prefix}\\{suffix}"),
            None => suffix.to_string(),
        }
    };
    match fmt {
        PkgFormat::Vst3 => {
            // Mirror the install destination: `{autocf}` under `--ask`
            // matches whichever mode the user picked at install time, so
            // the uninstall hits the same path the bundle was written to.
            let path = format!("{}\\VST3\\{safe_stem}.vst3", scoped_cf(scope));
            let component = comp("vst3");
            vec![format!(
                "Type: filesandordirs; Name: \"{path}\"; Components: {component}"
            )]
        }
        PkgFormat::External(e) => {
            // The bundle is a directory; the files inside it are
            // tracked by Inno's `[Files]` block and removed on
            // uninstall, but the now-empty bundle dir would be left
            // behind. Sweep every root the install could have written
            // to - under `--ask` that is both, since a non-existent
            // path is a harmless no-op and it spares us threading
            // `IsAdminInstallMode` through `[UninstallDelete]`.
            //
            // `spell` is how `bundle_name_for` derives the same name
            // at install time (LV2's is slug-cased), so matching and
            // generating stay in step by construction.
            let bundle = iss_escape_quoted(&format!("{}{}", e.spell(plugin_name), e.bundle_suffix));
            let component = comp(&e.format);
            iss_external_dests(e, &bundle, scope)
                .into_iter()
                .map(|(path, _)| {
                    format!("Type: filesandordirs; Name: \"{path}\"; Components: {component}")
                })
                .collect()
        }
        PkgFormat::Aax => {
            // AAX is system-rooted regardless of scope (`iss_admin_only`
            // installs to `{commoncf}\Avid\…` for both `--system` and
            // `--user`, and gates on `IsAdminInstallMode` under `--ask`).
            // One line covers every case the file actually lands.
            let component = comp("aax");
            vec![format!(
                "Type: filesandordirs; Name: \"{{commoncf}}\\Avid\\Audio\\Plug-Ins\\{safe_stem}.aaxplugin\"; Components: {component}"
            )]
        }
        _ => Vec::new(),
    }
}

/// Verify Inno Setup is installed before kicking off any builds. Used
/// by `cmd_package` as a preflight; returns the same error `run_iscc`
/// would produce later, just much earlier in the pipeline so the
/// developer doesn't sit through a full dual-arch rebuild before
/// learning ISCC is missing.
fn require_iscc() -> Res {
    if locate_iscc().is_some() {
        return Ok(());
    }
    Err(ISCC_MISSING_MSG.into())
}

const ISCC_MISSING_MSG: &str = "ISCC.exe not found. Install Inno Setup 6 from https://jrsoftware.org/isinfo.php, \
     or pass --no-installer to skip installer generation. \
     (`cargo truce doctor` will confirm once it's installed.)";

fn run_iscc(iss_path: &Path) -> Res {
    let iscc = locate_iscc().ok_or(ISCC_MISSING_MSG)?;
    eprintln!("  iscc: {}", iss_path.display());
    let status = Command::new(&iscc).arg(iss_path).status()?;
    if !status.success() {
        return Err("ISCC.exe failed".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// .iss value escaping
// ---------------------------------------------------------------------------

/// Escape a value for an unquoted `[Setup]` directive (`AppName=`,
/// `AppPublisher=`, `UninstallDisplayName=`, ...), which Inno reads
/// literally to end of line. `"` is an ordinary character there, so
/// doubling it would show a spurious quote; but `{` still opens a
/// constant (`{app}`, `{sys}`), so a literal brace must be `{{` or
/// ISCC aborts on an unknown constant (or expands a known one).
fn iss_escape_directive(s: &str) -> String {
    s.replace('{', "{{")
}

/// Escape a value that sits inside a double-quoted parameter string in
/// `[Files]` / `[Icons]` / `[Components]` / `[UninstallDelete]`
/// (`Source: "..."`, `Name: "..."`, `Description: "..."`). Inside the
/// quotes Inno treats `""` as an escaped quote and still expands
/// `{...}` constants, so double both.
fn iss_escape_quoted(s: &str) -> String {
    s.replace('{', "{{").replace('"', "\"\"")
}

/// Escape a filesystem path for either context. A Windows path can't
/// contain `"` (a reserved filename char), so only `{` needs doubling -
/// correct inside a quoted `Source:` and after an unquoted `OutputDir=`
/// alike. Also normalizes `/` to `\`.
fn iss_escape_path(p: &Path) -> String {
    p.display()
        .to_string()
        .replace('/', "\\")
        .replace('{', "{{")
}

// ---------------------------------------------------------------------------
// Doctor hook
// ---------------------------------------------------------------------------

pub(crate) fn doctor() {
    match locate_iscc() {
        Some(p) => eprintln!(
            "    {} Inno Setup 6 (ISCC.exe) at {}",
            tag_ok(),
            p.display()
        ),
        None => eprintln!(
            "    {} ISCC.exe not found - install Inno Setup 6 to produce installers",
            tag_warn()
        ),
    }
    match locate_signtool() {
        Some(p) => eprintln!("    {} signtool.exe at {}", tag_ok(), p.display()),
        None => eprintln!(
            "    {} signtool.exe not found - install Windows 10/11 SDK for Authenticode",
            tag_warn()
        ),
    }
    match locate_wraptool() {
        Some(p) => eprintln!("    {} wraptool.exe (PACE) at {}", tag_ok(), p.display()),
        None => eprintln!(
            "    {} wraptool.exe not found - only needed for signed AAX builds",
            tag_info()
        ),
    }

    // ARM64 readiness. Universal is the default, so missing ARM64 toolchain
    // downgrades to a warning (packages with `--host-only` still work).
    let has_rust_arm64 = rustup_has_target("aarch64-pc-windows-msvc");
    let has_msvc_arm64 = has_arm64_msvc_toolchain();
    match (has_rust_arm64, has_msvc_arm64) {
        (true, true) => eprintln!(
            "    {} ARM64 cross-compile available - `cargo truce package` will produce dual-arch installers by default",
            tag_ok()
        ),
        (true, false) => eprintln!(
            "    {} Rust has aarch64-pc-windows-msvc but VS is missing the ARM64 MSVC toolchain - C++ shims won't cross-compile. Install \"MSVC v143 - VS 2022 C++ ARM64/ARM64EC build tools\" via the VS Installer, or pass `--host-only` to skip ARM64.",
            tag_warn()
        ),
        (false, true) => eprintln!(
            "    {} VS has ARM64 MSVC but the Rust target isn't installed - run: rustup target add aarch64-pc-windows-msvc (or pass `--host-only` to skip)",
            tag_warn()
        ),
        (false, false) => eprintln!(
            "    {} ARM64 cross-compile not set up. `cargo truce package` defaults to universal and will fail without it - add the Rust target and the VS ARM64 toolchain, or pass `--host-only` to skip ARM64.",
            tag_warn()
        ),
    }
}

/// Look for a *complete* ARM64 cross-compile toolchain under any VS MSVC
/// version. The Clang/LLVM and sanitizer components both drop sparse
/// `lib\arm64\` and `bin\HostArm64\arm64\` directories that contain only
/// `clang_rt.*-aarch64.lib` and `llvm-symbolizer.exe` - so a
/// dir-existence check alone reports "ARM64 ready" on a machine that
/// can't actually cross-compile a single C call (no `msvcrt.lib`, no
/// `cl.exe`, link fails with `LNK1104 cannot open file 'msvcrt.lib'`).
///
/// The real signal is either:
/// - `bin\Hostx64\arm64\cl.exe` (x64 → arm64 cross-compiler), or
/// - `lib\arm64\msvcrt.lib` (the ARM64 CRT import lib)
///
/// Both are dropped by the proper "MSVC v143/v145 - C++ ARM64/ARM64EC
/// build tools" component and absent without it.
fn has_arm64_msvc_toolchain() -> bool {
    for vs_root in crate::vs_install_paths() {
        let msvc_root = vs_root.join(r"VC\Tools\MSVC");
        let Ok(versions) = fs::read_dir(&msvc_root) else {
            continue;
        };
        for v in versions.flatten() {
            let root = v.path();
            if root.join(r"bin\Hostx64\arm64\cl.exe").is_file()
                || root.join(r"lib\arm64\msvcrt.lib").is_file()
            {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{iss_escape_directive, iss_escape_path, iss_escape_quoted};
    use std::path::Path;

    #[test]
    fn directive_doubles_brace_leaves_quote() {
        // Inno reads `[Setup]` directive values literally to EOL: `{`
        // opens a constant (must be `{{` for a literal), `"` is plain.
        assert_eq!(iss_escape_directive("Acme {Labs}"), "Acme {{Labs}");
        assert_eq!(
            iss_escape_directive("Acme {sys} Audio"),
            "Acme {{sys} Audio"
        );
        assert_eq!(iss_escape_directive("Acme \"Audio\""), "Acme \"Audio\"");
        assert_eq!(iss_escape_directive("Plain Name"), "Plain Name");
    }

    #[test]
    fn quoted_doubles_brace_and_quote() {
        // Inside a `"..."` parameter, `""` is an escaped quote and
        // `{...}` still expands, so both double.
        assert_eq!(iss_escape_quoted("Acme {Labs}"), "Acme {{Labs}");
        assert_eq!(iss_escape_quoted("Comp \"X\""), "Comp \"\"X\"\"");
        assert_eq!(iss_escape_quoted("{app}\"x\""), "{{app}\"\"x\"\"");
    }

    #[test]
    fn path_doubles_brace_and_normalizes_separators() {
        // A Windows path can't hold `"`, so only `{` needs doubling.
        assert_eq!(
            iss_escape_path(Path::new("C:/Users/{weird}/x")),
            r"C:\Users\{{weird}\x"
        );
        assert_eq!(
            iss_escape_path(Path::new("C:/plain/path")),
            r"C:\plain\path"
        );
    }
}
