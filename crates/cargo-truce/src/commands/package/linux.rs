//! `cargo truce package` on Linux: tarball + `install.sh`.
//!
//! Produces a tarball per declared `[[suite]]` (and per plugin,
//! unless `--no-per-plugin`). Each tarball contains the staged
//! plugin bundles + a generated `install.sh` that picks user vs
//! system paths and per-plugin components. Native package formats
//! (`.deb`, `.rpm`, `AppImage`, AUR) are out of scope here.
//!
//! The actual cross-compile to `x86_64-unknown-linux-gnu` is the
//! plugin author's responsibility - this code organises whatever's
//! sitting under `target/<profile>/` after a build into a tarball
//! shaped for end-user install. Running `cargo truce package` on a
//! macOS host produces a Linux tarball whose bundles are the host's
//! Mach-O binaries; that's a developer error to catch in CI, not
//! something the packager corrects automatically.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::formats::PluginFormats;
use super::{PkgFormat, SuiteSelection};
use crate::commands::install::presets;
use crate::config::{Config, PluginDef, ResolvedSuite};
use crate::{CargoTruceError, Res, load_config, project_root, read_workspace_version};
use truce_build::BundleManifest;

const INSTALL_SH_TEMPLATE: &str = include_str!("install.sh.tmpl");

/// Where a plugin tree stages its VST3 preset tree,
/// `vst3-presets/<Vendor>/<Plugin>/`, which install.sh merges into the
/// shared VST3 preset folder.
const VST3_PRESETS_DIR: &str = "vst3-presets";

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_package_linux(
    args: &[String],
    selection: &SuiteSelection,
    assemble_from: Option<&Path>,
) -> Res {
    let mut no_build = false;
    let mut no_installer = false;
    let mut targets: Vec<String> = Vec::new();
    let mut formats: Option<Vec<PkgFormat>> = None;
    let mut plugin_filter: Option<String> = None;
    let mut target_cpu_arg: Option<String> = None;
    let mut i = 0;
    let mut leftover: Vec<&str> = Vec::new();
    while i < args.len() {
        match args[i].as_str() {
            // Empty string: arg-split residue. `--no-sign` /
            // `--no-pace-sign` / `--no-notarize`: macOS-only flags
            // accepted silently here so cross-platform CI matrices
            // can pass the same `--no-sign --no-notarize` to every
            // OS without per-platform branches.
            "" | "--no-sign" | "--no-pace-sign" | "--no-notarize" => {}
            "--no-build" => no_build = true,
            "--no-installer" => no_installer = true,
            "--target" => {
                i += 1;
                let v = args.get(i).ok_or("--target requires a value")?;
                targets.push(v.clone());
            }
            "--formats" => {
                i += 1;
                let v = args.get(i).ok_or("--formats requires a value")?;
                formats = Some(PkgFormat::parse_list(v)?);
            }
            "-p" => {
                i += 1;
                let v = args.get(i).ok_or("-p requires a plugin crate name")?;
                plugin_filter = Some(v.clone());
            }
            "--target-cpu" => {
                i += 1;
                let v = args.get(i).ok_or("--target-cpu requires a value")?;
                target_cpu_arg = Some(v.clone());
            }
            other => leftover.push(other),
        }
        i += 1;
    }
    if let Some(unknown) = leftover.first() {
        return Err(format!(
            "unknown flag: {unknown}\n\
             Linux `cargo truce package` accepts -p <crate>, the \
             suite-selection flags (--suite, --no-suite, --no-per-plugin), \
             --target <triple> (repeatable), --formats <list>, --target-cpu \
             <value>, --no-build, --no-installer and --assemble-from <dir>."
        )
        .into());
    }

    if assemble_from.is_some() {
        if no_installer {
            return Err("--assemble-from makes the tarballs; drop --no-installer".into());
        }
        if no_build || target_cpu_arg.is_some() {
            return Err("--assemble-from doesn't build; drop --no-build / --target-cpu".into());
        }
        if targets.len() > 1 {
            return Err(
                "--assemble-from packages one target's trees; pass at most one --target".into(),
            );
        }
    }

    // `--formats` drives the build step (Linux doesn't have a
    // post-build filter the way macOS / Windows pkgbuild + iscc do -
    // the tarball stages whatever's in the manifest). Combining
    // `--formats` with `--no-build` is therefore a no-op at best and
    // misleading at worst: the manifest already reflects whatever the
    // prior build produced.
    if no_build && formats.is_some() {
        return Err("--formats cannot be combined with --no-build on Linux: \
                    `--formats` drives the implicit `cargo truce build`, so \
                    with `--no-build` the existing manifest is consumed as-is."
            .into());
    }

    let config = load_config()?;
    let root = project_root();
    let version = read_workspace_version(&root).unwrap_or_else(|e| {
        eprintln!("WARNING: {e}; defaulting tarball version to 0.0.0");
        "0.0.0".to_string()
    });

    if config.plugin.is_empty() {
        return Err("no [[plugin]] entries in truce.toml".into());
    }

    // `-p <crate>` narrows packaging to a single plugin. Same rule as
    // the macOS / Windows packagers: a single-plugin run can't satisfy
    // a multi-member suite, so suite tarballs are skipped in that mode.
    let wanted_suites: Vec<ResolvedSuite<'_>> = if plugin_filter.is_some() {
        if !config.suites.is_empty() {
            eprintln!("(-p set; skipping suite tarballs - they need every member plugin staged)");
        }
        Vec::new()
    } else {
        config
            .suites
            .iter()
            .filter(|s| selection.want_suite(&s.name, &s.bundle_id))
            .map(|s| s.resolve(&config.plugin))
            .collect::<Result<_, _>>()?
    };
    // With `--suite <name>`, build and package only those suites' members
    // (and their per-plugin tarballs), as on macOS and Windows.
    let narrowed = super::suite_members(selection, plugin_filter.is_some(), &wanted_suites);
    let selected_plugins = match &narrowed {
        Some(members) => members.clone(),
        None => crate::commands::pick_plugins(&config, plugin_filter.as_deref())?,
    };
    let suites = if no_installer {
        Vec::new()
    } else {
        wanted_suites
    };
    let plugin_formats =
        PluginFormats::resolve(&root, &selected_plugins, formats.as_deref(), |all| {
            Ok(linux_formats(all, formats.is_some()))
        })?;

    // Run `cargo truce build` first unless the caller opted out via
    // `--no-build`. Cargo's incremental build makes a fresh `package`
    // after a recent `build` essentially free. With `--target` flags,
    // we pass them through so each requested target gets built /
    // staged before we consume its manifest.
    if !no_build && assemble_from.is_none() {
        eprintln!("Building bundles...");
        let mut build_args: Vec<String> = Vec::new();
        for t in &targets {
            build_args.push("--target".into());
            build_args.push(t.clone());
        }
        if let Some(ref fmts) = formats {
            for f in fmts {
                if let Some(flag) = build_flag_for_format(f) {
                    build_args.push(flag.into());
                }
            }
        }
        if plugin_filter.is_some() || narrowed.is_some() {
            for p in &selected_plugins {
                build_args.push("-p".into());
                build_args.push(p.crate_name.clone());
            }
        }
        if let Some(ref v) = target_cpu_arg {
            build_args.push("--target-cpu".into());
            build_args.push(v.clone());
        }
        super::super::build::cmd_build(&build_args)?;
        eprintln!();
    }

    let dist_dir = truce_build::target_dir(&root).join("dist");
    fs::create_dir_all(&dist_dir)?;

    // Build a list of (target_triple, bundles_dir, manifest) tuples to
    // package. With no `--target`, we read the flat
    // `target/bundles/manifest.toml` (matches the historical layout);
    // with one or more `--target`, we read each
    // `target/bundles/<triple>/manifest.toml`.
    //
    // `--assemble-from` reads no manifest: its one plan is the trees
    // under `<DIR>`, for `--target`'s triple or the host's.
    let bundles_root = truce_build::target_dir(&root).join("bundles");
    let plans: Vec<(String, Source)> = if let Some(from) = assemble_from {
        let triple = targets
            .first()
            .map_or_else(|| truce_build::host_triple().to_string(), Clone::clone);
        vec![(
            triple,
            Source::Assembled {
                from: from.to_path_buf(),
                requested: formats.is_some(),
            },
        )]
    } else if targets.is_empty() {
        let manifest = BundleManifest::load(&bundles_root).map_err(CargoTruceError::from)?;
        validate_manifest_triple(&manifest, &bundles_root, truce_build::host_triple())?;
        vec![(
            manifest.target_triple.clone(),
            Source::Build {
                bundles_dir: bundles_root.clone(),
                manifest,
                built: !no_build,
                requested: formats.is_some(),
            },
        )]
    } else {
        let mut out = Vec::new();
        for t in &targets {
            let dir = bundles_root.join(t);
            let manifest = BundleManifest::load(&dir).map_err(CargoTruceError::from)?;
            validate_manifest_triple(&manifest, &dir, t)?;
            out.push((
                t.clone(),
                Source::Build {
                    bundles_dir: dir,
                    manifest,
                    built: !no_build,
                    requested: formats.is_some(),
                },
            ));
        }
        out
    };

    // The standalone host is a `[[bin]]`, not a cdylib, so the
    // `cargo truce build` in the build phase above never produces it
    // (`build_flag_for_format` returns `None` for it). macOS/Windows
    // `package` build the standalone inline; Linux historically relied on
    // a prior `cargo truce run` having staged it. Build it here too so a
    // clean `package` (CI, with no prior `run`) still ships it - but only
    // when `standalone` is *explicitly* requested, so a bare `cargo truce
    // package` over a suite of effect-only plugins doesn't error trying
    // to build a standalone bin they don't have. Without `--formats` we
    // keep the old behaviour: stage a `run`-staged binary if present.
    let build_standalone = formats
        .as_ref()
        .is_some_and(|f| f.contains(&PkgFormat::Standalone));

    for (triple, source) in &plans {
        let arch = arch_from_triple(triple);
        if plans.len() > 1 {
            eprintln!("Target: {triple}");
        }

        if let Source::Build { bundles_dir, .. } = source
            && !no_build
            && build_standalone
        {
            let cross = (triple.as_str() != truce_build::host_triple()).then_some(triple.as_str());
            for plugin in plugin_formats.plugins_with(&selected_plugins, PkgFormat::Standalone) {
                build_standalone_binary(&root, plugin, cross, bundles_dir)?;
            }
        }

        let ctx = TarballCtx {
            root: &root,
            config: &config,
            dist_dir: &dist_dir,
            version: &version,
            source,
            formats: &plugin_formats,
            arch,
            no_installer,
        };

        // `--no-installer` stages every selected plugin's tree, suite
        // members included, even with `--no-per-plugin`: the trees are
        // what a later `--assemble-from` builds every tarball from, as on
        // macOS and Windows.
        if no_installer {
            eprintln!("Staging");
            for plugin in &selected_plugins {
                build_per_plugin_tarball(&ctx, plugin)?;
            }
        } else if selection.want_per_plugin() {
            eprintln!("Per-plugin tarballs");
            for plugin in &selected_plugins {
                build_per_plugin_tarball(&ctx, plugin)?;
            }
        } else {
            eprintln!("Skipping per-plugin tarballs (--no-per-plugin).");
        }

        if !suites.is_empty() {
            eprintln!("\nSuite tarballs");
            for suite in &suites {
                build_suite_tarball(&ctx, suite)?;
            }
        }
        if plans.len() > 1 {
            eprintln!();
        }
    }

    if no_installer {
        eprintln!("\nDone. No tarballs (--no-installer): the staged trees are listed above.");
    } else {
        eprintln!("\nDone. Tarballs in {}", dist_dir.display());
    }
    Ok(())
}

/// Validate that a loaded manifest's `target_triple` matches what we
/// expected from its containing directory (or the host fallback for
/// the flat layout). Catches the case where someone manually edits
/// the manifest or copies a target/ tree across hosts.
fn validate_manifest_triple(manifest: &BundleManifest, bundles_dir: &Path, expected: &str) -> Res {
    if manifest.target_triple != expected {
        return Err(format!(
            "build manifest at {} is for target {} but expected {}. \
             Re-run `cargo truce build` for the matching target.",
            BundleManifest::manifest_path(bundles_dir).display(),
            manifest.target_triple,
            expected,
        )
        .into());
    }
    Ok(())
}

/// Map a cargo target triple to the short arch label embedded in the
/// tarball stem (`aarch64`, `x86_64`). Falls back to the first dash-
/// separated segment for triples we don't recognise - same shape as
/// `uname -m` on Linux.
fn arch_from_triple(triple: &str) -> &str {
    triple.split('-').next().unwrap_or("unknown")
}

/// Where a target's tarballs take their payload from.
enum Source {
    /// A build's bundles: `target/bundles[/<triple>]/` and its manifest.
    /// `built` is whether this run built them; the manifest also keeps
    /// earlier builds' entries, so then only each plugin's formats are
    /// taken from it (with `--no-build`, everything it lists). `requested`
    /// is whether `--formats` chose them, which also decides whether a
    /// standalone staged there ships (see [`Wanted::standalone`]).
    Build {
        bundles_dir: PathBuf,
        manifest: BundleManifest,
        built: bool,
        requested: bool,
    },
    /// `--assemble-from <DIR>`: per-plugin trees an earlier run staged
    /// (`--no-installer` leaves them in
    /// `target/package/linux/<arch>/plugin/`), read from
    /// `<DIR>/<bundle_id>/`. Each tree must hold its plugin's formats
    /// ([`PluginFormats`]); `requested` is whether `--formats` chose them,
    /// in which case only those are packaged, rather than everything the
    /// tree has.
    Assembled { from: PathBuf, requested: bool },
}

/// Context shared by every tarball build: per-target directories plus
/// the payload source. Bundled into one struct so the per-plugin and
/// per-suite builders stay under the workspace argument-count cap.
struct TarballCtx<'a> {
    root: &'a Path,
    config: &'a Config,
    dist_dir: &'a Path,
    version: &'a str,
    source: &'a Source,
    /// Each plugin's formats.
    formats: &'a PluginFormats,
    arch: &'a str,
    /// `--no-installer`: stage each plugin's tree and stop.
    no_installer: bool,
}

/// Stage `plugin`'s payload into `staging` from the context's source.
fn stage_plugin(
    ctx: &TarballCtx<'_>,
    plugin: &PluginDef,
    staging: &Path,
) -> Result<PluginSummary, CargoTruceError> {
    match ctx.source {
        Source::Build {
            bundles_dir,
            manifest,
            built,
            requested,
        } => {
            let mine = ctx.formats.of(plugin);
            let wanted = Wanted {
                bundles: built.then_some(mine),
                standalone: !requested || mine.contains(&PkgFormat::Standalone),
            };
            stage_plugin_payload(
                ctx.root,
                ctx.config,
                plugin,
                staging,
                bundles_dir,
                manifest,
                &wanted,
            )
        }
        Source::Assembled { from, requested } => {
            let mine = ctx.formats.of(plugin);
            let selected = requested.then_some(mine);
            assemble_plugin(ctx.root, plugin, from, selected, mine, staging)
        }
    }
}

/// The staging dir kind for per-plugin trees. Assembled ones get their
/// own, so a `<DIR>` that is a previous `--no-installer` run's `plugin/`
/// staging is never the copy's target.
fn plugin_kind(ctx: &TarballCtx<'_>) -> &'static str {
    match ctx.source {
        Source::Build { .. } => "plugin",
        Source::Assembled { .. } => "assemble",
    }
}

/// One tarball per plugin: `{crate_name}-{version}-linux-{arch}.tar.gz`.
/// Uses `crate_name` (not `bundle_id`) so the dist filename matches
/// the macOS `.pkg` / Windows `.exe` produced for the same plugin.
fn build_per_plugin_tarball(ctx: &TarballCtx<'_>, plugin: &PluginDef) -> Res {
    let stem = format!("{}-{}-linux-{}", plugin.crate_name, ctx.version, ctx.arch);
    let staging = stage_dir(ctx.root, plugin_kind(ctx), &plugin.bundle_id, ctx.arch);
    fresh_stage_dir(ctx.source, &[plugin], &staging)?;

    let plugin_summary = stage_plugin(ctx, plugin, &staging)?;
    if ctx.no_installer {
        eprintln!(
            "  {} staged at {} (--no-installer)",
            plugin.name,
            staging.display()
        );
        return Ok(());
    }
    let install_paths = expected_tarball_paths(&stem, &[&plugin_summary]);
    write_install_sh(&staging, ctx.config, &[plugin_summary], None)?;
    write_readme(&staging, ctx.config, ctx.version, &[plugin], None)?;

    let out = ctx.dist_dir.join(format!("{stem}.tar.gz"));
    create_tarball(&staging, &out, &stem)?;

    // Sanity-check the tarball: must contain install.sh and every
    // bundle filename listed by the manifest under its format dir.
    // Catches the case where `tar` reports success but staging
    // silently produced no files.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let expected: Vec<&str> = install_paths.iter().map(String::as_str).collect();
        super::verify::assert_tarball_contains(&out, &expected)?;
    }
    let _ = install_paths; // unused on macOS/Windows verify-skip path

    eprintln!("  {} → {}", plugin.name, out.display());
    Ok(())
}

/// One tarball per suite: `{suite.bundle_id}-{version}-linux-{arch}.tar.gz`.
fn build_suite_tarball(ctx: &TarballCtx<'_>, suite: &ResolvedSuite<'_>) -> Res {
    let suite_version = suite.def.version.as_deref().unwrap_or(ctx.version);
    let stem = format!(
        "{}-{}-linux-{}",
        suite.def.bundle_id, suite_version, ctx.arch
    );
    let staging = stage_dir(ctx.root, "suite", &suite.def.bundle_id, ctx.arch);
    fresh_stage_dir(ctx.source, &suite.plugins, &staging)?;

    let mut summaries = Vec::with_capacity(suite.plugins.len());
    for plugin in &suite.plugins {
        summaries.push(stage_plugin(ctx, plugin, &staging)?);
    }
    let summary_refs: Vec<&PluginSummary> = summaries.iter().collect();
    let install_paths = expected_tarball_paths(&stem, &summary_refs);
    write_install_sh(&staging, ctx.config, &summaries, Some(suite))?;
    write_readme(
        &staging,
        ctx.config,
        suite_version,
        &suite.plugins,
        Some(suite),
    )?;

    let out = ctx.dist_dir.join(format!("{stem}.tar.gz"));
    create_tarball(&staging, &out, &stem)?;

    // Suite tarball must contain install.sh + every bundle the manifest
    // listed for any member plugin, under its format-grouped path.
    // The check catches a staging silent-skip that would otherwise
    // ship a partial suite archive.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let expected: Vec<&str> = install_paths.iter().map(String::as_str).collect();
        super::verify::assert_tarball_contains(&out, &expected)?;
    }
    let _ = install_paths;

    eprintln!("  {} → {}", suite.def.name, out.display());
    Ok(())
}

/// Compute the substrings the verify step expects to find in the
/// produced `.tar.gz`: `install.sh` plus every staged bundle path
/// under its format-grouped directory. Standalone binaries appear
/// under the top-level `standalone/` dir.
fn expected_tarball_paths(stem: &str, summaries: &[&PluginSummary]) -> Vec<String> {
    let mut paths = vec![format!("{stem}/install.sh")];
    for s in summaries {
        for b in &s.bundles {
            paths.push(format!("{stem}/{}/{}", b.format, b.name));
        }
        if let Some(bin) = &s.standalone {
            paths.push(format!("{stem}/standalone/{bin}"));
        }
    }
    paths
}

/// Per-plugin payload - what the install.sh sees. Captures per-plugin
/// metadata the script needs for the user-vs-system + per-plugin
/// selection logic.
struct PluginSummary {
    bundle_id: String,
    /// Display name from `[[plugin]].name`.
    display_name: String,
    /// Bundle directory/file names that the script needs to know about,
    /// e.g. `["My Gain.clap", "My Gain.vst3"]`. Each entry's `format`
    /// names the format-grouped directory in the tarball
    /// (`clap/`, `vst3/`, `vst/`, and one per helper format).
    bundles: Vec<BundleEntry>,
    /// Standalone executable name relative to the tarball's
    /// `standalone/` directory, if any.
    standalone: Option<String>,
    /// Tarball-relative path of the CLAP `<stem>.presets/` sibling
    /// directory, when the plugin ships factory presets and CLAP is
    /// staged. install.sh copies it next to the `.clap`.
    clap_presets: Option<String>,
    /// Tarball-relative path of this plugin's VST3 preset tree
    /// (`vst3-presets/<Vendor>/<Plugin>`), when staged. install.sh
    /// *merges* it into the shared `~/.vst3/presets` folder.
    vst3_presets: Option<String>,
    /// Tarball-relative path of the standalone `<bin>.presets/` sibling
    /// (`standalone/<bin>.presets`), when the plugin ships factory
    /// presets and a standalone is staged. install.sh copies it next to
    /// the installed binary - where the standalone resolves factory
    /// presets at runtime.
    standalone_presets: Option<String>,
}

impl PluginSummary {
    /// Every tree-relative path this summary refers to: bundles, the
    /// standalone, and their staged presets.
    fn paths(&self) -> Vec<String> {
        self.bundles
            .iter()
            .map(|b| format!("{}/{}", b.format, b.name))
            .chain(
                self.standalone
                    .iter()
                    .map(|bin| format!("standalone/{bin}")),
            )
            .chain(self.clap_presets.iter().cloned())
            .chain(self.vst3_presets.iter().cloned())
            .chain(self.standalone_presets.iter().cloned())
            .collect()
    }
}

struct BundleEntry {
    /// Format slug for install path AND for the format-grouped
    /// directory in the tarball: `"clap"`, `"vst3"`, `"vst"`, or an
    /// external format's own token.
    format: &'static str,
    /// Filename inside the tarball's `<format>/` directory.
    name: String,
}

/// Which of what a build left in `target/bundles/` a run packages for one
/// plugin. Both it and `cargo truce run` add to that directory without
/// clearing it, so anything a previous run left there is stale unless
/// this run asks for it.
struct Wanted<'a> {
    /// The manifest bundles to keep, or `None` for everything it lists
    /// (`--no-build`).
    bundles: Option<&'a [PkgFormat]>,
    /// Whether a staged standalone ships: when `--formats` names the
    /// formats, only if it names the standalone; without it, whatever
    /// `cargo truce run` left, as `cargo truce build` never makes one.
    standalone: bool,
}

/// Stage one plugin's bundles + standalone into `<staging>/` and
/// return a summary for install.sh generation.
///
/// Reads the build manifest written by `cargo truce build` to find
/// what bundles to copy, keeping only what `wanted` asks for;
/// if the manifest lists nothing for this
/// plugin and the plugin has no standalone either, that's a hard
/// error rather than a silent skip - empty plugin payloads ship
/// broken tarballs.
fn stage_plugin_payload(
    root: &Path,
    config: &Config,
    plugin: &PluginDef,
    staging: &Path,
    bundles_dir: &Path,
    manifest: &BundleManifest,
    wanted: &Wanted<'_>,
) -> Result<PluginSummary, CargoTruceError> {
    let mut bundles = Vec::new();

    // Tarball layout mirrors the Linux install destinations: bundles
    // get grouped by format (`clap/`, `vst3/`, `vst/`, …) at the
    // tarball root rather than nested under `plugins/<bundle_id>/`.
    // This makes `tar xf … -C ~/.config/...` viable as a manual
    // alternative to `install.sh` and keeps install.sh's per-plugin
    // case bodies short (one path component to copy from).
    for entry in manifest.bundles_for_plugin(&plugin.crate_name) {
        // An entry a previous build left for a format this run doesn't
        // package for the plugin.
        if wanted.bundles.is_some_and(|only| {
            !only
                .iter()
                .any(|f| manifest_slug(f) == Some(entry.format.as_str()))
        }) {
            continue;
        }
        let Some(slug) = linux_install_slug(&entry.format)? else {
            // AU2/AU3/AAX would never appear in a host-Linux manifest
            // because they're macOS-only; if one slips in via a copied
            // target/ from another host, the host_triple check above
            // already rejected it. Skip defensively here.
            continue;
        };
        let src = bundles_dir.join(&entry.filename);
        if !src.exists() {
            return Err(format!(
                "build manifest lists {} for {} but {} is missing on disk. \
                 Re-run `cargo truce build`.",
                entry.filename,
                plugin.name,
                src.display(),
            )
            .into());
        }
        let format_dir = staging.join(slug);
        fs::create_dir_all(&format_dir)?;
        let dst = format_dir.join(&entry.filename);
        if src.is_dir() {
            copy_dir_all(&src, &dst)?;
        } else {
            fs::copy(&src, &dst)?;
        }
        bundles.push(BundleEntry {
            format: slug,
            name: entry.filename.clone(),
        });
    }

    // Factory presets, emitted at stage time (the build manifest only
    // tracks the bundles themselves). CLAP gets a `<stem>.presets/`
    // sibling and VST3 presets stage as a loose tree install.sh
    // merges into the shared `~/.vst3/presets` folder. An external
    // format's presets are already inside the bundle we just copied -
    // its helper wrote them during `cargo truce build`.
    let mut clap_presets = None;
    let mut vst3_presets = None;
    if let Some(fp) = presets::load_factory_presets(root, plugin, config)? {
        for b in &bundles {
            match b.format {
                "clap" => {
                    let dir = format!("{}.presets", plugin.file_stem());
                    presets::emit_trucepreset_tree(
                        &fp,
                        &staging.join("clap").join(&dir),
                        false,
                        &format!("{}-clap", plugin.bundle_id),
                    )?;
                    clap_presets = Some(format!("clap/{dir}"));
                }
                "vst3" => {
                    let payload = presets::vst3_preset_payload(&fp, plugin, config);
                    if let Some((first, _)) = payload.first() {
                        // All entries share the `<Vendor>/<Plugin>` prefix.
                        let plugin_dir: PathBuf = first.iter().take(2).collect();
                        for (rel, bytes) in &payload {
                            let dst = staging.join(VST3_PRESETS_DIR).join(rel);
                            if let Some(parent) = dst.parent() {
                                fs::create_dir_all(parent)?;
                            }
                            fs::write(&dst, bytes)?;
                        }
                        vst3_presets = Some(format!("{VST3_PRESETS_DIR}/{}", plugin_dir.display()));
                    }
                }
                _ => {}
            }
        }
    }

    // Standalone - when the plugin has the `standalone` feature in
    // its default features, `cargo truce run` stages a binary or
    // .app under `target/bundles/<Plugin>.standalone[.app]`. On
    // Linux it's a bare ELF; pick that up if present.
    let standalone = if wanted.standalone {
        stage_standalone_payload(plugin, staging, bundles_dir)?
    } else {
        None
    };

    // Factory presets for the standalone ride as a sibling
    // `<bin>.presets/` next to the staged binary - the same path the
    // installed standalone resolves at runtime (`standalone_factory_root`,
    // shared with macOS and `cargo truce run`). `emit_standalone_factory`
    // is a no-op when the plugin ships no library.
    let standalone_presets = if let Some(bin) = &standalone {
        let exe = staging.join("standalone").join(bin);
        presets::emit_standalone_factory(root, plugin, config, &exe)?;
        let dir = staging.join("standalone").join(format!("{bin}.presets"));
        dir.is_dir().then(|| format!("standalone/{bin}.presets"))
    } else {
        None
    };

    if bundles.is_empty() && standalone.is_none() {
        return Err(format!(
            "no bundles or standalone for {} in {}. \
             The build manifest doesn't list this plugin's formats - \
             re-run `cargo truce build` (optionally with `-p {}`).",
            plugin.name,
            bundles_dir.display(),
            plugin.crate_name,
        )
        .into());
    }

    Ok(PluginSummary {
        bundle_id: plugin.bundle_id.clone(),
        display_name: plugin.name.clone(),
        bundles,
        standalone,
        clap_presets,
        vst3_presets,
        standalone_presets,
    })
}

/// `--assemble-from`: stage `plugin`'s tree from `<from>/<bundle_id>/`
/// into `staging` - its bundles, factory presets and standalone, as
/// found - and describe it for install.sh. Fails naming any format the
/// tree lacks (from `--formats`, else from `defaults`), and any factory
/// presets the plugin ships that the tree doesn't carry (they're never
/// regenerated here: field-name preset keys would need the build's
/// parameter metadata).
fn assemble_plugin(
    root: &Path,
    plugin: &PluginDef,
    from: &Path,
    formats: Option<&[PkgFormat]>,
    defaults: &[PkgFormat],
    staging: &Path,
) -> Result<PluginSummary, CargoTruceError> {
    // `fresh_stage_dir` refused a `src` overlapping `staging` before
    // clearing it.
    let src = super::assemble::plugin_dir(from, plugin)?;
    let summary = summarize_tree(root, plugin, &src, formats, defaults)?;
    for rel in summary.paths() {
        let (from, to) = (src.join(&rel), staging.join(&rel));
        if from.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            fs::create_dir_all(to.parent().expect("a staged path has a parent"))?;
            fs::copy(&from, &to)?;
        }
    }
    Ok(summary)
}

/// Describe the plugin tree at `src`, laid out as [`stage_plugin_payload`]
/// stages it: bundles under their install slug (`clap/`, `vst3/`,
/// `vst/`, a helper's token), CLAP presets as `clap/<stem>.presets`, the
/// VST3 preset tree under `vst3-presets/<Vendor>/<Plugin>`, and the
/// standalone with its presets under `standalone/`. With `formats`, only
/// those, each required; without, every format directory present, of
/// which each of `defaults` is required - a tree missing one would
/// otherwise make an installer that quietly lacks it.
fn summarize_tree(
    root: &Path,
    plugin: &PluginDef,
    src: &Path,
    formats: Option<&[PkgFormat]>,
    defaults: &[PkgFormat],
) -> Result<PluginSummary, CargoTruceError> {
    // (what to call it in an error, install slug, required)
    let mut wanted: Vec<(String, &'static str, bool)> = Vec::new();
    if let Some(fs) = formats {
        for f in fs {
            if let Some(slug) = manifest_slug(f)
                .map(linux_install_slug)
                .transpose()?
                .flatten()
            {
                wanted.push((f.label().to_string(), slug, true));
            }
        }
    } else {
        let mut dirs: Vec<String> = fs::read_dir(src)?
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "standalone" && n != VST3_PRESETS_DIR)
            .collect();
        dirs.sort();
        for name in dirs {
            // The tree names VST2's directory by its install slug.
            let manifest = if name == "vst" { "vst2" } else { name.as_str() };
            let Some(slug) = linux_install_slug(manifest)? else {
                return Err(format!(
                    "--assemble-from: {} has a `{name}/` directory that isn't a format \
                     cargo truce knows (for a helper format, install truce-format-{name})",
                    src.display()
                )
                .into());
            };
            wanted.push((name.clone(), slug, false));
        }
        for f in defaults {
            let Some(slug) = manifest_slug(f)
                .map(linux_install_slug)
                .transpose()?
                .flatten()
            else {
                continue;
            };
            match wanted.iter_mut().find(|(_, s, _)| *s == slug) {
                Some(present) => present.2 = true,
                None => wanted.push((f.label().to_string(), slug, true)),
            }
        }
    }

    let mut bundles = Vec::new();
    for (label, slug, required) in wanted {
        let dir = src.join(slug);
        let mut names: Vec<String> = fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| !n.ends_with(".presets"))
                    .collect()
            })
            .unwrap_or_default();
        if names.is_empty() && required {
            let err = super::assemble::missing(plugin, &label, &dir);
            if formats.is_some() {
                return Err(err);
            }
            return Err(format!(
                "{err} (a plain `cargo truce build` makes it; pass --formats to package \
                 without it)"
            )
            .into());
        }
        names.sort();
        bundles.extend(
            names
                .into_iter()
                .map(|name| BundleEntry { format: slug, name }),
        );
    }

    // A staged preset path, relative to the tree; absent is only fine
    // when the plugin ships no presets.
    let staged = |rel: String| -> Result<Option<String>, CargoTruceError> {
        if src.join(&rel).is_dir() {
            Ok(Some(rel))
        } else {
            super::assemble::require_staged_presets(root, plugin, &src.join(&rel))?;
            Ok(None)
        }
    };
    let has = |slug: &str| bundles.iter().any(|b| b.format == slug);
    let clap_presets = if has("clap") {
        staged(format!("clap/{}.presets", plugin.file_stem()))?
    } else {
        None
    };
    let vst3_presets = if has("vst3") {
        // One `<Vendor>/<Plugin>` pair per plugin tree.
        let pair = first_subdir(&src.join(VST3_PRESETS_DIR)).and_then(|vendor| {
            first_subdir(&src.join(VST3_PRESETS_DIR).join(&vendor))
                .map(|name| format!("{VST3_PRESETS_DIR}/{vendor}/{name}"))
        });
        staged(pair.unwrap_or_else(|| VST3_PRESETS_DIR.to_string()))?
    } else {
        None
    };

    let bin = standalone_binary_name(plugin);
    let bin_path = src.join("standalone").join(&bin);
    let standalone_required = formats.is_some_and(|fs| fs.contains(&PkgFormat::Standalone));
    if standalone_required && !bin_path.is_file() {
        return Err(super::assemble::missing(plugin, "standalone", &bin_path));
    }
    let standalone = (formats.is_none_or(|fs| fs.contains(&PkgFormat::Standalone))
        && bin_path.is_file())
    .then_some(bin);
    let standalone_presets = match &standalone {
        Some(bin) => staged(format!("standalone/{bin}.presets"))?,
        None => None,
    };

    if bundles.is_empty() && standalone.is_none() {
        return Err(format!(
            "--assemble-from: nothing to package for {} in {}",
            plugin.name,
            src.display()
        )
        .into());
    }
    Ok(PluginSummary {
        bundle_id: plugin.bundle_id.clone(),
        display_name: plugin.name.clone(),
        bundles,
        standalone,
        clap_presets,
        vst3_presets,
        standalone_presets,
    })
}

/// The name of the first directory in `dir`, in name order.
fn first_subdir(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().next()
}

/// What a Linux tarball carries of a run's formats: the plugin formats
/// Linux builds, and the standalone only when `--formats` asks for it -
/// `cargo truce build` never makes one, so without it a staged standalone
/// is packaged as found but not required.
fn linux_formats(mut all: Vec<PkgFormat>, requested: bool) -> Vec<PkgFormat> {
    all.retain(|f| match f {
        PkgFormat::Clap | PkgFormat::Vst3 | PkgFormat::Vst2 | PkgFormat::External(_) => true,
        PkgFormat::Standalone => requested,
        PkgFormat::Au2 | PkgFormat::Au3 | PkgFormat::Aax => false,
    });
    all
}

/// The build manifest's format slug for `f`'s bundles (`"clap"`,
/// `"vst2"`, a helper's own token). `None` for the standalone, which
/// isn't a manifest bundle, and for the formats Linux never builds.
fn manifest_slug(f: &PkgFormat) -> Option<&str> {
    match f {
        PkgFormat::Clap => Some("clap"),
        PkgFormat::Vst3 => Some("vst3"),
        PkgFormat::Vst2 => Some("vst2"),
        PkgFormat::External(e) => Some(&e.format),
        PkgFormat::Au2 | PkgFormat::Au3 | PkgFormat::Aax | PkgFormat::Standalone => None,
    }
}

/// Map a `PkgFormat` to its `cargo truce build` flag, or `None` for
/// formats that aren't a build target (the standalone host binary
/// is staged by `cargo truce run`, not `build`). `Au2`/`Au3`/`Aax`
/// map to their build flags even though those formats are no-ops on
/// Linux; `cargo truce build` already emits a single skip line and
/// returns cleanly, so passing them is harmless.
fn build_flag_for_format(f: &PkgFormat) -> Option<&'static str> {
    match f {
        PkgFormat::Clap => Some("--clap"),
        PkgFormat::Vst3 => Some("--vst3"),
        PkgFormat::Vst2 => Some("--vst2"),
        PkgFormat::Au2 => Some("--au2"),
        PkgFormat::Au3 => Some("--au3"),
        PkgFormat::Aax => Some("--aax"),
        PkgFormat::Standalone => None,
        // A helper format answers to `--<its token>`, which is exactly
        // how `cargo truce build` reads it back.
        PkgFormat::External(e) => Some(&e.format),
    }
}

/// Map a manifest format slug (`"vst2"`, `"clap"`, …) to the install
/// path slug used by `install.sh`'s `dest_dir()` (`"vst"`, `"clap"`,
/// …). Returns `None` for formats that have no Linux install path
/// (AU, AAX), which the caller skips.
///
/// An external format files its bundles under its own token and gets a
/// matching `dest_dir` arm from [`external_dest_dirs`], so the two
/// stay in step by construction.
///
/// # Errors
///
/// A helper on `PATH` answered `describe` with something unreadable.
fn linux_install_slug(format: &str) -> Result<Option<&'static str>, CargoTruceError> {
    Ok(match format {
        "clap" => Some("clap"),
        "vst3" => Some("vst3"),
        "vst2" => Some("vst"),
        other => crate::external::describe(other)?.map(|e| e.format.as_str()),
    })
}

/// Render one `dest_dir` case arm per installed external format that
/// declares a Linux install location, for the generated `install.sh`.
///
/// Paths come from the helper's `describe` output, so `install.sh`
/// never carries a hard-coded location for a format this tool doesn't
/// compile in. A helper with no system path reuses its user one -
/// `--system` then still installs, just not where root would.
///
/// # Errors
///
/// A helper on `PATH` answered `describe` with something unreadable.
fn external_dest_dirs() -> Result<String, CargoTruceError> {
    use std::fmt::Write as _;

    let mut out = String::new();
    for e in crate::external::installed()? {
        let Some(dirs) = e.install_dir.linux.as_ref() else {
            continue;
        };
        let user = shell_home_path(&dirs.user);
        let system = dirs
            .system
            .as_deref()
            .map_or_else(|| user.clone(), shell_home_path);
        let _ = write!(
            out,
            "        {})
                         [ \"$SCOPE\" = \"system\" ] && echo {system} || echo {user}
                         ;;
",
            e.format,
        );
    }
    Ok(out)
}

/// Quote a helper-declared install path for `install.sh`, rebasing a
/// leading `~` onto the script's own `USER_BASE_HOME` so the path
/// follows the end user's home rather than the build machine's.
fn shell_home_path(raw: &str) -> String {
    match raw.strip_prefix("~/") {
        Some(rest) => format!("\"${{USER_BASE_HOME}}/{}\"", rest.replace('"', "")),
        None => sh_quote(raw),
    }
}

fn stage_standalone_payload(
    plugin: &PluginDef,
    staging: &Path,
    bundles_dir: &Path,
) -> Result<Option<String>, CargoTruceError> {
    // On Linux, `cargo truce run` stages a bare binary at
    // `target/bundles/<Plugin>.standalone`. macOS uses `.app`,
    // Windows uses `.exe`. We're producing a Linux tarball, so the
    // ELF is the canonical case.
    let candidate = bundles_dir.join(format!("{}.standalone", plugin.file_stem()));
    if !candidate.exists() {
        return Ok(None);
    }
    let bin_name = standalone_binary_name(plugin);
    // All standalones in a suite tarball share the top-level
    // `standalone/` directory. Crate-derived names keep filenames
    // unique across plugins; an explicit `[[plugin]].standalone_bin`
    // override is the user's responsibility to keep distinct.
    let dst_dir = staging.join("standalone");
    fs::create_dir_all(&dst_dir)?;
    fs::copy(&candidate, dst_dir.join(&bin_name))?;
    // Mark executable. Tar will preserve the mode through the
    // archive; the install.sh's `cp -p` keeps it on the user's host.
    set_executable(&dst_dir.join(&bin_name))?;
    Ok(Some(bin_name))
}

fn standalone_binary_name(plugin: &PluginDef) -> String {
    crate::read_standalone_bin_name(&plugin.crate_name)
        .unwrap_or_else(|| format!("{}-standalone", plugin.crate_name))
}

/// Build `plugin`'s standalone `[[bin]]` (`--features standalone`) and
/// drop the release ELF where [`stage_standalone_payload`] looks for it
/// (`<bundles_dir>/<file_stem>.standalone`). Mirrors what `cargo truce
/// run` builds, but without launching anything - so `package` ships the
/// standalone on a clean checkout the same way macOS/Windows do.
/// `cross` is the target triple for a `--target` build, or `None` for a
/// host build (the CI / common case).
fn build_standalone_binary(
    root: &Path,
    plugin: &PluginDef,
    cross: Option<&str>,
    bundles_dir: &Path,
) -> Res {
    let bin_stem = standalone_binary_name(plugin);
    eprintln!("Building {} standalone...", plugin.name);

    let mut args: Vec<String> = vec![
        "-p".into(),
        plugin.crate_name.clone(),
        "--features".into(),
        "standalone".into(),
    ];
    if let Some(triple) = cross {
        args.push("--target".into());
        args.push(triple.to_string());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    // `package` always builds release (it never flips the debug flag).
    crate::cargo_build(&[], &arg_refs, "")?;

    // Cargo writes the bin under `target/release/` (host) or
    // `target/<triple>/release/` (cross).
    let release = match cross {
        Some(triple) => truce_build::target_dir(root).join(triple).join("release"),
        None => truce_build::target_dir(root).join("release"),
    };
    let built = release.join(&bin_stem);
    if !built.exists() {
        return Err(format!(
            "standalone binary not found at {} after build. Does {} declare \
             a [[bin]] named '{bin_stem}' gated on the `standalone` feature?",
            built.display(),
            plugin.crate_name,
        )
        .into());
    }

    fs::create_dir_all(bundles_dir)?;
    let dst = bundles_dir.join(format!("{}.standalone", plugin.file_stem()));
    fs::copy(&built, &dst)?;
    set_executable(&dst)?;
    Ok(())
}

/// Render `install.sh` from the embedded template.
///
/// Template variables are simple `{{key}}` substitutions; we don't
/// pull in `tinytemplate` or `handlebars` for ten lines of bash.
fn write_install_sh(
    staging: &Path,
    config: &Config,
    summaries: &[PluginSummary],
    suite: Option<&ResolvedSuite<'_>>,
) -> Res {
    let project_label = match suite {
        Some(s) => s.def.name.clone(),
        None if summaries.len() == 1 => summaries[0].display_name.clone(),
        None => config.vendor.name.clone(),
    };

    let plugin_cases = summaries
        .iter()
        .map(format_plugin_case)
        .collect::<Vec<_>>()
        .join("\n\n");

    let plugin_names = summaries
        .iter()
        .map(|s| s.bundle_id.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    // `{{PROJECT}}` lands in an unquoted `cat <<EOF` heredoc (and
    // comments); `{{VENDOR}}` in comments. Both still expand `$` /
    // backticks there, so escape. `{{PLUGIN_NAMES}}` is a space-joined
    // list of validated bundle ids (no shell metachars); `{{PLUGIN_CASES}}`
    // is already shell-quoted by `format_plugin_case`.
    let rendered = INSTALL_SH_TEMPLATE
        .replace("{{PROJECT}}", &heredoc_escape(&project_label))
        .replace("{{VENDOR}}", &heredoc_escape(&config.vendor.name))
        .replace("{{PLUGIN_NAMES}}", &plugin_names)
        .replace("{{PLUGIN_CASES}}", &plugin_cases)
        .replace("{{EXTERNAL_DEST_DIRS}}", &external_dest_dirs()?);

    let path = staging.join("install.sh");
    fs::write(&path, rendered)?;
    set_executable(&path)?;
    Ok(())
}

/// Single-quote a value for safe interpolation into the generated
/// `install.sh`. Inside single quotes the shell treats everything
/// literally; an embedded `'` is closed, escaped, and reopened
/// (`'\''`). Neutralizes `$(...)`, backticks, `$var`, and quotes in a
/// display name / bundle filename that would otherwise run on the end
/// user's machine at `./install.sh` time.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Escape a value for an *unquoted* `cat <<EOF` heredoc, where the
/// shell still expands `$`, backticks, and `\`. Backslash first so the
/// escapes it emits aren't themselves re-escaped.
fn heredoc_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('$', "\\$")
        .replace('`', "\\`")
}

/// One case-block per plugin in the install.sh's main loop.
/// Source paths reference the format-grouped tarball layout
/// (`clap/<filename>` etc.); destination paths come from the
/// template's `dest_dir()` helper. `bundle_id` is validated
/// (lowercase `a-z0-9` + `-_.`), so the `case` label is safe raw; the
/// free-text display name and filenames are single-quoted.
fn format_plugin_case(p: &PluginSummary) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "    {})", p.bundle_id);
    let _ = writeln!(
        s,
        "        echo \"  Installing \"{}\" ...\"",
        sh_quote(&p.display_name)
    );
    for b in &p.bundles {
        let _ = writeln!(
            s,
            "        install_bundle \"{format}\" \"{format}/\"{name}",
            format = b.format,
            name = sh_quote(&b.name),
        );
    }
    if let Some(src) = &p.clap_presets {
        let _ = writeln!(s, "        install_clap_presets {}", sh_quote(src));
    }
    if let Some(src) = &p.vst3_presets {
        let _ = writeln!(s, "        install_vst3_presets {}", sh_quote(src));
    }
    if let Some(bin) = &p.standalone {
        let q = sh_quote(bin);
        let _ = writeln!(s, "        install_standalone \"standalone/\"{q} {q}");
        if let Some(src) = &p.standalone_presets {
            let _ = writeln!(
                s,
                "        install_standalone_presets {} {q}",
                sh_quote(src)
            );
        }
    }
    s.push_str("        ;;");
    s
}

fn write_readme(
    staging: &Path,
    config: &Config,
    version: &str,
    plugins: &[&PluginDef],
    suite: Option<&ResolvedSuite<'_>>,
) -> Res {
    let title = match suite {
        Some(s) => format!("{} {}", s.def.name, version),
        None if plugins.len() == 1 => format!("{} {}", plugins[0].name, version),
        None => format!("{} {}", config.vendor.name, version),
    };
    let mut readme = String::new();
    readme.push_str(&title);
    readme.push('\n');
    readme.push_str(&"=".repeat(title.len()));
    readme.push_str("\n\n");
    if let Some(s) = suite
        && let Some(d) = &s.def.description
    {
        readme.push_str(d);
        readme.push_str("\n\n");
    }
    readme.push_str("Contents:\n");
    for p in plugins {
        let _ = writeln!(readme, "  - {} ({})", p.name, p.category);
    }
    readme.push_str(
        "\nInstall:\n  ./install.sh                   # interactive\n  \
         ./install.sh --plugin <name>     # one plugin (repeatable)\n  \
         ./install.sh --all               # everything, user scope\n  \
         ./install.sh --system            # system-wide install\n  \
         ./install.sh --help              # full options\n",
    );
    fs::write(staging.join("README.txt"), readme)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// A Linux staging dir, `target/package/linux/<arch>/<kind>/<id>/`:
/// `plugin` for a plugin's tree (what `--no-installer` leaves and
/// `--assemble-from` reads), `assemble` for one copied back out of such
/// a tree, `suite` for a suite's. Namespaced by arch so dual-target
/// packaging in one invocation doesn't have the second target wipe the
/// first. The in-archive layout uses the version-tagged stem via
/// `create_tarball`'s `--transform`, so the on-disk path stays
/// internal-only. Only the path: [`fresh_stage_dir`] clears it.
fn stage_dir(root: &Path, kind: &str, bundle_id: &str, arch: &str) -> PathBuf {
    truce_build::target_dir(root)
        .join("package/linux")
        .join(arch)
        .join(kind)
        .join(bundle_id)
}

/// Empty `staging` for `plugins` to be staged into. With
/// `--assemble-from`, first refuse any plugin whose source tree overlaps
/// it: clearing would delete the very bundles being assembled.
fn fresh_stage_dir(source: &Source, plugins: &[&PluginDef], staging: &Path) -> Res {
    if let Source::Assembled { from, .. } = source {
        for plugin in plugins {
            let src = super::assemble::plugin_dir(from, plugin)?;
            super::assemble::ensure_disjoint(&src, staging)?;
        }
    }
    let _ = fs::remove_dir_all(staging);
    fs::create_dir_all(staging)?;
    Ok(())
}

fn create_tarball(staging: &Path, out: &Path, stem: &str) -> Res {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(out);
    // Use the system `tar`. Every Unix and modern Windows ships one;
    // Rust-side `tar` crates add a heavyweight dep for ten lines of
    // shell-out. The `--transform` swap renames the staging dir's
    // basename to `stem` so the archive's top-level directory name
    // is stable regardless of where we staged.
    let parent = staging
        .parent()
        .ok_or_else(|| CargoTruceError::from("staging dir has no parent"))?;
    let basename = staging
        .file_name()
        .ok_or_else(|| CargoTruceError::from("staging dir has no name"))?
        .to_string_lossy()
        .into_owned();
    let status = Command::new("tar")
        .arg("-czf")
        .arg(out)
        .arg("-C")
        .arg(parent)
        .arg("--transform")
        .arg(format!("s,^{basename},{stem},"))
        .arg(&basename)
        .status();
    let status = match status {
        Ok(s) => s,
        Err(e) => {
            return Err(format!("failed to spawn tar: {e}").into());
        }
    };
    if !status.success() {
        // BSD tar (default on macOS) doesn't support GNU `--transform`.
        // Fall back: rename the staging dir to `stem` first, then tar.
        let renamed = parent.join(stem);
        let _ = fs::remove_dir_all(&renamed);
        fs::rename(staging, &renamed)?;
        let status2 = Command::new("tar")
            .arg("-czf")
            .arg(out)
            .arg("-C")
            .arg(parent)
            .arg(stem)
            .status()?;
        if !status2.success() {
            return Err(format!("tar failed for {}", out.display()).into());
        }
        // Restore the staging dir name so the next build doesn't
        // collide on the renamed path.
        fs::rename(&renamed, staging)?;
    }
    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn set_executable(_path: &Path) -> std::io::Result<()> {
    // Windows: no chmod. The tarball preserves the mode from the
    // archive metadata (set explicitly in the archive entry by
    // `tar`'s default behaviour on Unix); on Windows there's nothing
    // meaningful to do. Result-typed so the cfg(unix) caller path
    // doesn't need a parallel branch.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{heredoc_escape, sh_quote};

    #[test]
    fn sh_quote_wraps_and_neutralizes() {
        assert_eq!(sh_quote("plain"), "'plain'");
        // Inside single quotes only `'` is special; it closes, escapes,
        // and reopens. `$`, `(`, backticks stay literal.
        assert_eq!(sh_quote("$(x)`y`"), "'$(x)`y`'");
        assert_eq!(sh_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn heredoc_escape_neutralizes_expansion() {
        // Backslash first so the escapes it emits aren't re-escaped.
        assert_eq!(heredoc_escape("$"), "\\$");
        assert_eq!(heredoc_escape("`"), "\\`");
        assert_eq!(heredoc_escape("\\"), "\\\\");
        assert_eq!(heredoc_escape("a$(x)`y`b"), "a\\$(x)\\`y\\`b");
    }
}

/// What a build left in `target/bundles/` that a run doesn't ask for.
#[cfg(test)]
mod stale_tests {
    use super::{PkgFormat, Wanted, stage_plugin_payload};
    use crate::config::{Config, test_plugin};
    use std::fs;
    use truce_build::manifest::{BundleEntry, BundleManifest};

    /// A CLAP build plus a standalone a previous `cargo truce run` left.
    #[test]
    fn a_leftover_standalone_ships_only_when_wanted() {
        let dir = std::env::temp_dir().join(format!("truce-linux-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bundles = dir.join("bundles");
        fs::create_dir_all(&bundles).unwrap();
        fs::write(bundles.join("Gain.clap"), b"clap").unwrap();
        fs::write(bundles.join("Gain.standalone"), b"elf").unwrap();
        let p = test_plugin("Gain", "gain");
        let mut manifest = BundleManifest::new(truce_build::host_triple(), "release");
        manifest.bundles.push(BundleEntry {
            plugin_crate: "Gain".into(),
            plugin_name: "Gain".into(),
            plugin_bundle_id: "gain".into(),
            format: "clap".into(),
            filename: "Gain.clap".into(),
        });
        let config: Config = toml::from_str(
            "plugin = []\n[vendor]\nname = \"Truce\"\nid = \"com.truce\"\nau_manufacturer = \"Trce\"\n",
        )
        .unwrap();
        let stage = |standalone: bool| {
            let staging = dir.join(format!("staging-{standalone}"));
            fs::create_dir_all(&staging).unwrap();
            let wanted = Wanted {
                bundles: Some(&[PkgFormat::Clap]),
                standalone,
            };
            stage_plugin_payload(&dir, &config, &p, &staging, &bundles, &manifest, &wanted).unwrap()
        };

        let clap_only = stage(false);
        assert!(
            clap_only.standalone.is_none(),
            "--formats clap shipped the standalone"
        );
        assert!(!dir.join("staging-false/standalone").exists());
        assert!(stage(true).standalone.is_some());
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// `--assemble-from` reading plugin trees.
#[cfg(test)]
mod assemble_tests {
    use super::{
        PkgFormat, Source, assemble_plugin, fresh_stage_dir, standalone_binary_name, summarize_tree,
    };
    use crate::config::test_plugin;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("truce-linux-asm-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// A plugin tree as `--no-installer` stages it: CLAP with its presets
    /// sibling, a VST3 bundle and preset tree, and the standalone with its
    /// presets.
    fn staged_tree(from: &Path, bin: &str) {
        let t = from.join("gain");
        write(&t.join("clap/Gain.clap"), b"clap");
        write(&t.join("clap/Gain.presets/Init.trucepreset"), b"p");
        write(
            &t.join("vst3/Gain.vst3/Contents/x86_64-linux/Gain.so"),
            b"vst3",
        );
        write(&t.join("vst3-presets/Truce/Gain/Init.vstpreset"), b"vp");
        write(&t.join("standalone").join(bin), b"elf");
        write(
            &t.join(format!("standalone/{bin}.presets/Init.trucepreset")),
            b"sp",
        );
        write(&t.join("install.sh"), b"stale");
    }

    #[test]
    fn a_staged_tree_is_described_and_copied_as_found() {
        let dir = scratch("tree");
        let p = test_plugin("Gain", "gain");
        let bin = standalone_binary_name(&p);
        staged_tree(&dir.join("from"), &bin);
        let staging = dir.join("staging");
        fs::create_dir_all(&staging).unwrap();

        let s = assemble_plugin(&dir, &p, &dir.join("from"), None, &[], &staging).unwrap();

        let bundles: Vec<(&str, &str)> = s
            .bundles
            .iter()
            .map(|b| (b.format, b.name.as_str()))
            .collect();
        assert_eq!(bundles, [("clap", "Gain.clap"), ("vst3", "Gain.vst3")]);
        assert_eq!(s.clap_presets.as_deref(), Some("clap/Gain.presets"));
        assert_eq!(s.vst3_presets.as_deref(), Some("vst3-presets/Truce/Gain"));
        assert_eq!(s.standalone.as_deref(), Some(bin.as_str()));
        let presets = format!("standalone/{bin}.presets");
        assert_eq!(s.standalone_presets.as_deref(), Some(presets.as_str()));
        for rel in [
            "clap/Gain.clap",
            "clap/Gain.presets/Init.trucepreset",
            "vst3/Gain.vst3/Contents/x86_64-linux/Gain.so",
            "vst3-presets/Truce/Gain/Init.vstpreset",
        ] {
            assert!(staging.join(rel).is_file(), "{rel} not staged");
        }
        // Only what the summary names is copied: the tree's old
        // install.sh is regenerated, not carried over.
        assert!(!staging.join("install.sh").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn formats_select_from_the_tree_and_a_missing_one_fails() {
        let dir = scratch("formats");
        let p = test_plugin("Gain", "gain");
        staged_tree(&dir.join("from"), &standalone_binary_name(&p));
        let src = dir.join("from/gain");

        let only_clap = summarize_tree(&dir, &p, &src, Some(&[PkgFormat::Clap]), &[]).unwrap();
        assert_eq!(only_clap.bundles.len(), 1);
        assert!(only_clap.vst3_presets.is_none() && only_clap.standalone.is_none());

        let err = summarize_tree(
            &dir,
            &p,
            &src,
            Some(&[PkgFormat::Clap, PkgFormat::Vst2]),
            &[],
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("no VST2 bundle"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A plugin that ships factory presets can't be assembled from a tree
    /// without its staged presets: they'd silently drop out.
    #[test]
    fn presets_the_plugin_ships_must_be_staged() {
        let dir = scratch("presets");
        write(
            &dir.join("Cargo.toml"),
            b"[package]\nname = \"asm-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&dir.join("src/lib.rs"), b"");
        write(&dir.join("presets/init.preset"), b"name = \"Init\"\n");
        let p = test_plugin("asm-fixture", "gain");
        write(&dir.join("from/gain/clap/asm-fixture.clap"), b"clap");

        let err = summarize_tree(&dir, &p, &dir.join("from/gain"), None, &[])
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("ships factory presets"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Without `--formats`, a tree must hold every format a plain build
    /// makes: one missing fails, pointing at `--formats`, rather than
    /// packaging an installer that quietly lacks it. Formats beyond the
    /// defaults are still packaged as found.
    #[test]
    fn default_formats_are_required_without_formats() {
        let dir = scratch("defaults");
        let p = test_plugin("Gain", "gain");
        staged_tree(&dir.join("from"), &standalone_binary_name(&p));
        let src = dir.join("from/gain");

        let err = summarize_tree(
            &dir,
            &p,
            &src,
            None,
            &[PkgFormat::Clap, PkgFormat::Vst3, PkgFormat::Vst2],
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("no VST2 bundle"), "{err}");
        assert!(err.contains("--formats"), "{err}");

        let s = summarize_tree(&dir, &p, &src, None, &[PkgFormat::Clap]).unwrap();
        let formats: Vec<&str> = s.bundles.iter().map(|b| b.format).collect();
        assert_eq!(formats, ["clap", "vst3"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A source tree inside the staging dir about to be cleared is
    /// refused before the clear, so it survives.
    #[test]
    fn an_overlapping_source_is_refused_before_staging_is_cleared() {
        let dir = scratch("overlap");
        let p = test_plugin("Gain", "gain");
        let staging = dir.join("assemble/gain");
        staged_tree(&dir.join("assemble"), &standalone_binary_name(&p));
        let source = Source::Assembled {
            from: dir.join("assemble"),
            requested: false,
        };

        let err = fresh_stage_dir(&source, &[&p], &staging)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("overlaps"), "{err}");
        assert!(
            staging.join("clap/Gain.clap").is_file(),
            "source was cleared"
        );

        let elsewhere = dir.join("elsewhere/gain");
        fresh_stage_dir(&source, &[&p], &elsewhere).unwrap();
        assert!(elsewhere.is_dir() && fs::read_dir(&elsewhere).unwrap().next().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }
}
