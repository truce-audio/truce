//! Proc macros for truce plugins.
//!
//! Two distinct macro families live here:
//!
//! - `plugin_info!()` reads `truce.toml` at compile time and expands
//!   to a `PluginInfo` struct literal. Uses toml + serde at
//!   proc-macro compile time.
//! - `#[derive(Params)]`, `#[derive(ParamEnum)]`, `#[derive(State)]`
//!   generate the parameter-discovery / state-roundtrip glue every
//!   plugin needs. Pure syn + quote.

#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, quote};
use std::collections::HashSet;
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, Expr, Fields, Lit, Type, TypePath, UnOp};
use truce_build::{Config, PluginDef};
use truce_params::METER_ID_BASE;

mod meta_sidecar;

/// Resolve `truce.toml` and pull out the `[[plugin]]` entry for the
/// current crate. Routes every failure mode through `Result<…, String>`
/// so callers can convert errors into `compile_error!` tokens with a
/// span - `panic!`-ing from a proc macro produces a span-less,
/// multi-line error frame instead of the clean compiler diagnostic the
/// caller actually wants.
pub(crate) fn try_resolve_plugin() -> Result<(Config, String, std::path::PathBuf), String> {
    let path = truce_build::find_truce_toml()?;
    let config = truce_build::load_config(&path)?;

    let pkg_name =
        std::env::var("CARGO_PKG_NAME").map_err(|_| "CARGO_PKG_NAME not set".to_string())?;
    if !config.plugin.iter().any(|p| p.crate_name == pkg_name) {
        let available: Vec<_> = config
            .plugin
            .iter()
            .map(|p| p.crate_name.as_str())
            .collect();
        return Err(format!(
            "No [[plugin]] entry with crate = \"{pkg_name}\" in {}. \
             Available: {}",
            path.display(),
            available.join(", ")
        ));
    }
    // Canonicalize so the embedded `include_bytes!` reference is stable
    // across `cargo check` / `cargo build` invocations (both resolve
    // CARGO_MANIFEST_DIR identically, but a future caller might run the
    // proc-macro from a symlinked path - canonicalizing pins the literal
    // to the realpath).
    let canonical = path.canonicalize().unwrap_or(path);
    Ok((config, pkg_name, canonical))
}

/// `aax_category` strings `truce.toml` may use. Must stay in sync with
/// the `info.aax_category` match in `truce-aax`. Validated at macro
/// expansion because the wrapper's runtime fallback for an unrecognized
/// string is EQ (the always-visible category), which silently
/// miscategorizes the plugin in Pro Tools.
const AAX_CATEGORIES: &[&str] = &[
    "EQ",
    "Dynamics",
    "PitchShift",
    "Reverb",
    "Delay",
    "Modulation",
    "Harmonic",
    "NoiseReduction",
    "Dither",
    "SoundField",
    "Effect",
];

fn find_plugin<'a>(config: &'a Config, pkg_name: &str) -> &'a PluginDef {
    // try_resolve_plugin already verified the entry exists.
    config
        .plugin
        .iter()
        .find(|p| p.crate_name == pkg_name)
        .expect("try_resolve_plugin verified this entry exists")
}

/// Generate a `PluginInfo` struct literal from `truce.toml`.
///
/// Reads the `[[plugin]]` entry matching the current crate's package name
/// and the `[vendor]` section. No build.rs needed.
///
/// ```ignore
/// fn info() -> PluginInfo {
///     truce::plugin_info!()
/// }
/// ```
/// Resolve the plugin's MIDI wiring and per-direction 2.0 dialects,
/// or the `compile_error!` tokens for a contradictory truce.toml
/// (capability vs port count, or a `midi2*` opt-in on a port-less
/// direction).
fn resolve_midi(
    plugin: &truce_build::PluginDef,
) -> Result<(truce_build::MidiWiring, bool, bool), TokenStream> {
    let to_tokens = |msg: String| -> TokenStream {
        syn::Error::new(proc_macro2::Span::call_site(), msg)
            .to_compile_error()
            .into()
    };
    let wiring = truce_build::midi_wiring(
        &plugin.category,
        plugin.midi_input,
        plugin.midi_output,
        plugin.midi_input_ports,
        plugin.midi_output_ports,
    )
    .map_err(to_tokens)?;
    let (midi2_in, midi2_out) = truce_build::midi2_dialects(
        &wiring,
        plugin.midi2,
        plugin.midi2_input,
        plugin.midi2_output,
    )
    .map_err(to_tokens)?;
    Ok((wiring, midi2_in, midi2_out))
}

/// Validate 4-ASCII-byte fourccs for `plugin_info!`. `Some(message)` on
/// the first bad code. `info::fourcc` asserts this at runtime (during the
/// host scan), so an invalid code otherwise compiles clean and the plugin
/// never loads in any DAW.
fn fourcc_error(codes: &[(&str, &str)]) -> Option<String> {
    for (label, code) in codes {
        if code.len() != 4 || !code.is_ascii() {
            return Some(format!(
                "`{label}` must be exactly 4 ASCII characters (a VST3/AU fourcc); \
                 got {code:?} ({} bytes)",
                code.len(),
            ));
        }
    }
    None
}

// `au_name` / `au3_name` (and similar `vst2_name` / `vst3_name`)
// mirror the user-facing truce.toml keys; renaming would break the
// 1:1 with the TOML schema.
// Linear metadata assembly: one `let` per truce.toml field feeding a
// single `PluginInfo` literal - splitting it would just thread the same
// locals through helpers without aiding clarity.
#[allow(clippy::similar_names, clippy::too_many_lines)]
#[proc_macro]
pub fn plugin_info(_input: TokenStream) -> TokenStream {
    let (config, pkg_name, truce_toml_path) = match try_resolve_plugin() {
        Ok(v) => v,
        Err(msg) => {
            // Surface the problem as a compile_error with a span at
            // the macro call-site instead of an opaque proc-macro
            // `panic!` (which renders as `error: proc macro panicked`
            // followed by a multi-line backtrace and no source span).
            return syn::Error::new(proc_macro2::Span::call_site(), msg)
                .to_compile_error()
                .into();
        }
    };
    let plugin = find_plugin(&config, &pkg_name);

    let name = &plugin.name;
    let bundle_id = &plugin.bundle_id;
    // The identity key feeds `plugin_id` (host-facing ids) and every
    // bundle/install path; a malformed one is a compile error.
    if let Err(msg) = truce_build::validate_bundle_id(bundle_id) {
        return syn::Error::new(proc_macro2::Span::call_site(), msg)
            .to_compile_error()
            .into();
    }
    let vendor = &config.vendor.name;
    let url = &config.vendor.url;
    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let version = truce_build::effective_plugin_version(plugin.version.as_deref(), &pkg_version);

    // One parser for the runtime category and every format's port set
    // (`truce_build::parse_plugin_category`), so they can't disagree.
    // Note-effect plugins (`midi` / `note_effect`) map to a distinct
    // variant from `Effect` so the LV2 MIDI input decode path stays open.
    // An unknown category is an error, not a silent `effect`.
    let category = match truce_build::parse_plugin_category(&plugin.category) {
        Ok(c) => {
            use truce_build::Category as C;
            match c {
                C::Effect => quote! { ::truce::core::PluginCategory::Effect },
                C::Instrument => quote! { ::truce::core::PluginCategory::Instrument },
                C::NoteEffect => quote! { ::truce::core::PluginCategory::NoteEffect },
                C::Analyzer => quote! { ::truce::core::PluginCategory::Analyzer },
                C::Tool => quote! { ::truce::core::PluginCategory::Tool },
            }
        }
        Err(e) => {
            return syn::Error::new(
                proc_macro2::Span::call_site(),
                format!("truce.toml: [[plugin]] entry `{}`: {e}", plugin.crate_name),
            )
            .to_compile_error()
            .into();
        }
    };
    // MIDI wiring + dialects resolved together (capability is
    // `count > 0`; a port-less direction can't be 2.0) so every format
    // wrapper reads one coherent declaration. A contradictory
    // truce.toml is a compile error.
    let (wiring, midi2_in, midi2_out) = match resolve_midi(plugin) {
        Ok(v) => v,
        Err(tokens) => return tokens,
    };
    let (accepts_midi_in, emits_midi) = (wiring.accepts_midi_in, wiring.emits_midi);
    let (midi_input_ports, midi_output_ports) = (wiring.input_ports, wiring.output_ports);
    let dialect_tokens = |on: bool| {
        if on {
            quote! { ::truce::core::info::MidiDialect::Midi2 }
        } else {
            quote! { ::truce::core::info::MidiDialect::Midi1 }
        }
    };
    let midi_input_dialect = dialect_tokens(midi2_in);
    let midi_output_dialect = dialect_tokens(midi2_out);
    // NoteEffect plugins map to `aumi` (Apple's MIDI Processor type).
    // Pairs with empty `bus_layouts` at the plugin level: aumi
    // plugins must not expose audio I/O. Logic routes `aumi` to the
    // MIDI FX slot, which is where arpeggiators / transposers /
    // note-shapers belong. A mismatch with the AU-type computed at
    // install / package time causes auval to report "Class Data
    // fields ... do not match component description".
    // An audio effect that accepts MIDI input is an `aumf` MusicEffect,
    // not a plain `aufx`: AU routes MIDI to a plugin by its component
    // type, so an `aufx` would never be handed the events.
    let au_type = plugin
        .au_type
        .as_deref()
        .unwrap_or(match plugin.category.as_str() {
            "instrument" => "aumu",
            "midi" | "note_effect" => "aumi",
            _ if accepts_midi_in => "aumf",
            _ => "aufx",
        });

    let plugin_id = truce_build::plugin_id(&config.vendor.id, &plugin.bundle_id);

    let Some(resolved_fourcc) = plugin.fourcc.as_ref().or(plugin.au_subtype.as_ref()) else {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            format!(
                "truce.toml: [[plugin]] entry `{}` requires `fourcc` or `au_subtype`",
                plugin.crate_name
            ),
        )
        .to_compile_error()
        .into();
    };
    let au_manufacturer = &config.vendor.au_manufacturer;

    let aax_category = if let Some(cat) = &plugin.aax_category {
        if !AAX_CATEGORIES.contains(&cat.as_str()) {
            return syn::Error::new(
                proc_macro2::Span::call_site(),
                format!(
                    "truce.toml: [[plugin]] entry `{}` has unknown aax_category `{cat}`; \
                     expected one of {}",
                    plugin.crate_name,
                    AAX_CATEGORIES.join(", ")
                ),
            )
            .to_compile_error()
            .into();
        }
        quote! { Some(#cat) }
    } else {
        quote! { None }
    };
    let vst3_subcategory = if let Some(sub) = &plugin.vst3_subcategory {
        quote! { Some(#sub) }
    } else {
        quote! { None }
    };

    // Per-format display-name overrides. Empty strings are normalized
    // to `None` here so format wrappers don't need to repeat the
    // empty-vs-unset distinction at every call site.
    let opt_str = |s: &Option<String>| -> proc_macro2::TokenStream {
        match s.as_deref() {
            Some(v) if !v.is_empty() => quote! { Some(#v) },
            _ => quote! { None },
        }
    };
    let preset_user_dir = opt_str(&plugin.presets.as_ref().and_then(|c| c.user_dir.clone()));
    let vst3_name = opt_str(&plugin.vst3_name);
    let clap_name = opt_str(&plugin.clap_name);
    let vst2_name = opt_str(&plugin.vst2_name);
    let au_name = opt_str(&plugin.au_name);
    let au3_name = opt_str(&plugin.au3_name);
    let aax_name = opt_str(&plugin.aax_name);
    let lv2_name = opt_str(&plugin.lv2_name);
    let mute_preview_output = plugin.mute_preview_output;
    let min_subblock_samples = config.automation.min_subblock_samples;

    // `[plugin.legacy_state]` probe lists, baked as static slices.
    let str_slice = |items: &[String]| -> proc_macro2::TokenStream {
        quote! { &[#(#items),*] }
    };
    let legacy = plugin.legacy_state.as_ref();
    let legacy_au_keys = str_slice(legacy.map_or(&[][..], |l| &l.au_keys));
    let legacy_lv2_uris = str_slice(legacy.map_or(&[][..], |l| &l.lv2_uris));
    let legacy_aax_chunk_ids = str_slice(legacy.map_or(&[][..], |l| &l.aax_chunk_ids));

    // `include_bytes!` registers `truce.toml` as a build-time dependency
    // through the compiler's normal dep-info tracking. Without it, edits
    // to truce.toml don't trigger a rebuild - proc macros on stable Rust
    // have no other way to declare external file dependencies.
    // Path is canonicalized in `try_resolve_plugin` so the literal is
    // stable across invocations.
    // `info::fourcc` asserts a 4-byte code at runtime - which fires when
    // the host first scans the plugin, so a 3-char or non-ASCII code
    // compiles clean and just never loads in any DAW. These are string
    // literals here, so validate at expansion time.
    if let Some(msg) = fourcc_error(&[
        ("fourcc / au_subtype", resolved_fourcc.as_str()),
        ("au_type", au_type),
        ("vendor au_manufacturer", au_manufacturer.as_str()),
    ]) {
        return quote! { compile_error!(#msg); }.into();
    }

    let truce_toml_lit = truce_toml_path.to_string_lossy().into_owned();
    let expanded = quote! {
        {
            const _TRUCE_TOML_DEP: &[u8] = include_bytes!(#truce_toml_lit);
            ::truce::core::PluginInfo {
                name: #name,
                vendor: #vendor,
                url: #url,
                version: #version,
                category: #category,
                accepts_midi_in: #accepts_midi_in,
                emits_midi: #emits_midi,
                midi_input_dialect: #midi_input_dialect,
                midi_output_dialect: #midi_output_dialect,
                midi_input_ports: #midi_input_ports,
                midi_output_ports: #midi_output_ports,
                bundle_id: #bundle_id,
                vst3_id: #plugin_id,
                clap_id: #plugin_id,
                fourcc: ::truce::core::info::fourcc(#resolved_fourcc.as_bytes()),
                au_type: ::truce::core::info::fourcc(#au_type.as_bytes()),
                au_manufacturer: ::truce::core::info::fourcc(#au_manufacturer.as_bytes()),
                aax_id: None,
                aax_category: #aax_category,
                vst3_subcategory: #vst3_subcategory,
                preset_user_dir: #preset_user_dir,
                vst3_name: #vst3_name,
                clap_name: #clap_name,
                vst2_name: #vst2_name,
                au_name: #au_name,
                au3_name: #au3_name,
                aax_name: #aax_name,
                lv2_name: #lv2_name,
                mute_preview_output: #mute_preview_output,
                automation: ::truce::core::info::AutomationConfig {
                    min_subblock_samples: #min_subblock_samples,
                },
                legacy_au_keys: #legacy_au_keys,
                legacy_lv2_uris: #legacy_lv2_uris,
                legacy_aax_chunk_ids: #legacy_aax_chunk_ids,
            }
        }
    };

    expanded.into()
}

/// Record `<input>` as the plugin's root params type in the metadata
/// tree's `root.toml`, so `cargo truce` knows where to start resolving
/// parameters at package time. Invoked by `truce::plugin!`'s expansion;
/// expands to nothing. See [`meta_sidecar`] for the tree's shape.
///
/// Doc-hidden because plugin authors never call it directly - it's
/// part of the `truce::plugin!` machinery.
#[doc(hidden)]
#[proc_macro]
pub fn __truce_meta_root(input: TokenStream) -> TokenStream {
    meta_sidecar::write_root(input)
}

/// Recognized parameter field types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParamKind {
    Float,
    Bool,
    Int,
    Enum,
}

/// A parsed parameter field from the input struct.
pub(crate) struct ParamField {
    pub(crate) ident: syn::Ident,
    pub(crate) kind: ParamKind,
    pub(crate) attrs: ParamAttrs,
    /// For `EnumParam<T>`, the inner type `T`.
    enum_type: Option<syn::Type>,
}

impl ParamField {
    /// ID that the auto-assignment block at the top of `derive_params`
    /// has guaranteed is populated. Calling this before the auto-assign
    /// loop runs is a logic error - the `expect` message names the
    /// invariant rather than just panicking with `unwrap`'s opaque
    /// `called Option::unwrap on a None`.
    pub(crate) fn id(&self) -> u32 {
        self.attrs
            .id
            .expect("ParamField::id called before the auto-assignment block ran")
    }

    /// The inner `T` of an `EnumParam<T>`, used by the LV2 sidecar
    /// writer to record which enum a range-less enum param refers to.
    pub(crate) fn enum_type(&self) -> Option<&syn::Type> {
        self.enum_type.as_ref()
    }
}

/// A nested Params field (delegates to inner struct).
pub(crate) struct NestedField {
    pub(crate) ident: syn::Ident,
    /// Element `Params` type. For `#[nested] f: [T; N]` this is `T`
    /// (not the array), so the derive can call associated functions on
    /// it without an instance - specifically `Params::param_infos_static`
    /// for the registration-time "no temp plugin" path.
    pub(crate) ty: syn::Type,
    /// Explicit base from `#[nested(base = N)]`, the global id of this
    /// group's local id 0. `None` auto-assigns the base by packing the
    /// group right after the preceding params (own params, then each
    /// earlier nested group's span). Pin it for wire stability the same
    /// way you pin a param `id`. Arrays: under the hash scheme each
    /// element's ids are placed by `mix_nested_id` (a hashed start per
    /// child, stepped by a fixed stride) and a pinned `base` is rejected; under
    /// ordinal element `i` packs at `base + i * element_count`.
    pub(crate) base: Option<u32>,
    /// `Some(N)` for a fixed-size array `#[nested] f: [T; N]`; `None`
    /// for a single nested field. Each array element is its own group,
    /// laid out per [`Self::base`]'s rules (placed per element by `mix_nested_id`, or packed
    /// contiguously under ordinal).
    pub(crate) array_len: Option<ArrayLen>,
    /// Label prefixed onto this group's param names where they need
    /// disambiguating (array elements, groups inside them, and a group's
    /// names that come from an array below it): the
    /// `#[nested(label = "...")]` override, else the field name in title
    /// case (`bands` -> `Bands`).
    pub(crate) label: String,
}

/// A `#[nested]` array's length, as written: `[T; 8]` or `[T; MAX_BANDS]`.
///
/// The derive can't evaluate a const, so the generated code never needs
/// the number at expansion time: every site reads [`Self::tokens`], which
/// rustc evaluates. Only the package-time metadata walk needs a number up
/// front, so the sidecar records a const length as written and the walk
/// refuses it there (see `truce_build::meta`).
pub(crate) enum ArrayLen {
    Literal(usize),
    Const(syn::Expr),
}

impl ArrayLen {
    /// The length as a `usize` expression in generated code.
    fn tokens(&self) -> proc_macro2::TokenStream {
        match self {
            Self::Literal(n) => quote! { #n },
            Self::Const(e) => quote! { (#e) },
        }
    }

    /// Whether the array is known to have no elements.
    fn is_empty_literal(&self) -> bool {
        matches!(self, Self::Literal(0))
    }

    /// The length as written, for docs and the sidecar.
    fn display(&self) -> String {
        match self {
            Self::Literal(n) => n.to_string(),
            // `quote` spaces every token; keep paths readable.
            Self::Const(e) => quote! { #e }.to_string().replace(" :: ", "::"),
        }
    }
}

/// A meter slot field.
pub(crate) struct MeterField {
    ident: syn::Ident,
    pub(crate) id: Option<u32>,
}

impl MeterField {
    /// ID that the auto-assignment block at the top of `derive_params`
    /// has guaranteed is populated. Same invariant as
    /// [`ParamField::id`].
    fn id(&self) -> u32 {
        self.id
            .expect("MeterField::id called before the auto-assignment block ran")
    }
}

/// A resolved `default = ...` expression plus the tokens to emit
/// for it. `value` is `Some` when the default is a known literal (or a
/// whitelisted `std::f64::consts::*`), which drives the derive's
/// compile-time range / shape checks; it is `None` for an arbitrary
/// user const, whose value the derive can't see (the range check is
/// deferred to a generated `const` assertion). `path_tokens` carries
/// the original path through to the generated `ParamInfo` so the const
/// resolves in context (and clippy lints like `approx_constant` see the
/// path, not a resolved literal). For numeric literals `path_tokens`
/// stays `None` and the f64 value gets quoted in the usual way.
#[derive(Clone)]
pub(crate) struct DefaultExpr {
    pub(crate) value: Option<f64>,
    pub(crate) path_tokens: Option<TokenStream2>,
}

/// Parsed `#[param(...)]` attributes.
#[derive(Default)]
pub(crate) struct ParamAttrs {
    pub(crate) id: Option<u32>,
    pub(crate) name: Option<String>,
    short_name: Option<String>,
    group: Option<String>,
    pub(crate) range: Option<String>,
    pub(crate) default: Option<DefaultExpr>,
    pub(crate) unit: Option<String>,
    pub(crate) flags: Option<String>,
    /// Set by `#[param(chunk = false)]` on parameters too expensive
    /// to retarget mid-block (FFT sizes, oversampling factors,
    /// lookahead spans). `None` means "use the default" (`true`).
    /// Drives the `ParamFlags::CHUNKED` bit in
    /// `gen_param_info_literal`. See the
    /// `parameter-dependent-chunking.md` design doc.
    pub(crate) chunk: Option<bool>,
    /// Default host MIDI-learn binding source, set by `midi_cc = N`
    /// or `midi_source = "pitchbend" | "pressure" | "program"` (at
    /// most one). Baked onto `ParamInfo::midi_map`.
    pub(crate) midi_map: Option<MidiBindKind>,
    /// Channel scope for `midi_map`, stored as the wire channel
    /// `0..=15` (the attribute is the user-facing `1..=16`).
    pub(crate) midi_channel: Option<u8>,
    smooth: Option<String>,
    format_fn: Option<String>,
    parse_fn: Option<String>,
    /// Compile-error tokens collected during parsing - emitted by
    /// the derive output so unknown keys and unexpected literal
    /// kinds surface at compile time instead of as silent default
    /// values.
    errors: Vec<proc_macro2::TokenStream>,
}

/// Derive-side mirror of `truce_params::MidiSource`, used to validate
/// bindings across params and emit the `ParamInfo::midi_map` tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MidiBindKind {
    Cc(u8),
    PitchBend,
    ChannelPressure,
    ProgramChange,
}

const MIDI_BOTH_SET: &str = "set only one of `midi_cc` / `midi_source` on a parameter";

impl MidiBindKind {
    /// The `Some(::truce::params::MidiSource::…)` tokens for a binding,
    /// or `None`. CC values are emitted unsuffixed (`Cc(74)`) to keep
    /// the macro output rust-analyzer-friendly.
    fn to_tokens(self) -> proc_macro2::TokenStream {
        match self {
            MidiBindKind::Cc(n) => {
                let lit = proc_macro2::Literal::u8_unsuffixed(n);
                quote! { ::truce::params::MidiSource::Cc(#lit) }
            }
            MidiBindKind::PitchBend => quote! { ::truce::params::MidiSource::PitchBend },
            MidiBindKind::ChannelPressure => {
                quote! { ::truce::params::MidiSource::ChannelPressure }
            }
            MidiBindKind::ProgramChange => quote! { ::truce::params::MidiSource::ProgramChange },
        }
    }
}

fn type_last_segment(ty: &Type) -> Option<String> {
    let Type::Path(TypePath { path, .. }) = ty else {
        return None;
    };
    path.segments.last().map(|seg| seg.ident.to_string())
}

/// Extract the generic type argument from `EnumParam<T>`.
fn extract_enum_type_arg(ty: &Type) -> Option<syn::Type> {
    if let Type::Path(TypePath { path, .. }) = ty {
        let seg = path.segments.last()?;
        if seg.ident == "EnumParam"
            && let syn::PathArguments::AngleBracketed(args) = &seg.arguments
            && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
        {
            return Some(inner.clone());
        }
    }
    None
}

fn classify_param_type(ty: &Type) -> Option<ParamKind> {
    let name = type_last_segment(ty)?;
    match name.as_str() {
        "FloatParam" => Some(ParamKind::Float),
        "BoolParam" => Some(ParamKind::Bool),
        "IntParam" => Some(ParamKind::Int),
        "EnumParam" => Some(ParamKind::Enum),
        _ => None,
    }
}

/// Parse the `midi_cc` / `midi_source` / `midi_channel` keys. Split out
/// of [`parse_param_attrs`]'s loop to keep it under the line limit;
/// errors are pushed onto `attrs.errors` like the other arms.
fn parse_midi_attr(
    key: &str,
    meta: &syn::meta::ParseNestedMeta,
    attrs: &mut ParamAttrs,
) -> syn::Result<()> {
    let push = |attrs: &mut ParamAttrs, e: syn::Error| attrs.errors.push(e.to_compile_error());
    let value: Lit = meta.value()?.parse()?;
    match (key, value) {
        ("midi_cc", Lit::Int(lit)) => match lit.base10_parse::<u16>() {
            Ok(cc) if cc <= 127 => {
                let cc = u8::try_from(cc).expect("checked <= 127");
                if attrs.midi_map.is_some() {
                    push(attrs, meta.error(MIDI_BOTH_SET));
                } else {
                    attrs.midi_map = Some(MidiBindKind::Cc(cc));
                }
            }
            _ => push(
                attrs,
                syn::Error::new_spanned(lit, "`#[param(midi_cc = …)]` must be 0..=127"),
            ),
        },
        ("midi_source", Lit::Str(s)) => {
            let kind = match s.value().as_str() {
                "pitchbend" => Some(MidiBindKind::PitchBend),
                "pressure" => Some(MidiBindKind::ChannelPressure),
                "program" => Some(MidiBindKind::ProgramChange),
                _ => None,
            };
            match kind {
                _ if attrs.midi_map.is_some() => push(attrs, meta.error(MIDI_BOTH_SET)),
                Some(k) => attrs.midi_map = Some(k),
                None => push(
                    attrs,
                    syn::Error::new_spanned(
                        s,
                        "`#[param(midi_source = …)]` expects \"pitchbend\", \"pressure\", \
                         or \"program\"",
                    ),
                ),
            }
        }
        ("midi_channel", Lit::Int(lit)) => match lit.base10_parse::<u16>() {
            Ok(ch) if (1..=16).contains(&ch) => {
                attrs.midi_channel = Some(u8::try_from(ch - 1).expect("checked 1..=16"));
            }
            _ => push(
                attrs,
                syn::Error::new_spanned(lit, "`#[param(midi_channel = …)]` must be 1..=16"),
            ),
        },
        ("midi_source", other) => push(
            attrs,
            syn::Error::new_spanned(
                other,
                "`#[param(midi_source = …)]` expects a string literal",
            ),
        ),
        (k, other) => push(
            attrs,
            syn::Error::new_spanned(
                other,
                format!("`#[param({k} = …)]` expects an integer literal"),
            ),
        ),
    }
    Ok(())
}

/// Parse `#[param(...)]` attributes from a field. Errors carried in
/// `attrs.errors` instead of bubbling out so the caller can keep
/// collecting (each malformed attribute should produce a separate
/// `compile_error!` rather than the first one short-circuiting).
fn parse_param_attrs(field: &syn::Field) -> ParamAttrs {
    let mut attrs = ParamAttrs::default();
    // Helper: turn a `syn::Error` into a `compile_error!` token stream
    // and stash it. Used both by the explicit "unknown key" / "wrong
    // literal kind" arms and by `parse_nested_meta`'s own bubbled
    // errors below.
    let push_err = |attrs: &mut ParamAttrs, e: syn::Error| {
        attrs.errors.push(e.to_compile_error());
    };
    for attr in &field.attrs {
        if !attr.path().is_ident("param") {
            continue;
        }
        // `parse_nested_meta`'s closure can only return one error per
        // call (it short-circuits the *current* attribute group on
        // first Err), so route per-key errors through `attrs.errors`
        // instead - each malformed key generates a `compile_error!`
        // and parsing continues.
        let parse_result = attr.parse_nested_meta(|meta| {
            let key = meta
                .path
                .get_ident()
                .map(std::string::ToString::to_string)
                .unwrap_or_default();
            // Two-step pattern for the string-typed keys: parse the
            // literal first, then either assign or stash a
            // compile_error. Avoids needing `&mut attrs` aliased with
            // `&mut attrs.<field>` inside a closure.
            let take_str_into = |slot: &mut Option<String>,
                                 errors: &mut Vec<proc_macro2::TokenStream>,
                                 key_name: &str|
             -> syn::Result<()> {
                let value: Lit = meta.value()?.parse()?;
                match value {
                    Lit::Str(lit) => {
                        *slot = Some(lit.value());
                    }
                    other => {
                        errors.push(
                            syn::Error::new_spanned(
                                other,
                                format!("`#[param({key_name} = ...)]` expects a string literal"),
                            )
                            .to_compile_error(),
                        );
                    }
                }
                Ok(())
            };
            match key.as_str() {
                "id" => {
                    let value: Lit = meta.value()?.parse()?;
                    match value {
                        Lit::Int(lit) => attrs.id = Some(lit.base10_parse()?),
                        other => push_err(
                            &mut attrs,
                            syn::Error::new_spanned(
                                other,
                                "`#[param(id = ...)]` expects an integer literal",
                            ),
                        ),
                    }
                }
                "name" => take_str_into(&mut attrs.name, &mut attrs.errors, "name")?,
                "short_name" => {
                    take_str_into(&mut attrs.short_name, &mut attrs.errors, "short_name")?;
                }
                "group" => take_str_into(&mut attrs.group, &mut attrs.errors, "group")?,
                "range" => take_str_into(&mut attrs.range, &mut attrs.errors, "range")?,
                "default" => {
                    // `meta.value()` returns the stream after `=`. Parse as
                    // an `Expr` so we accept negative literals like
                    // `default = -1` (which `Lit` alone refuses - `-1` is
                    // an `Expr::Unary(Neg, Lit::Int(1))`, not a literal).
                    let expr: Expr = meta.value()?.parse()?;
                    match parse_default_expr(&expr) {
                        Some(value) => {
                            // Preserve the original token stream when the
                            // user wrote a const path (e.g.
                            // `std::f64::consts::SQRT_2`) so clippy
                            // lints against the macro expansion see the
                            // path, not the resolved literal. Numeric
                            // literals keep the existing f64-formatting
                            // pathway.
                            let path_tokens =
                                matches!(expr, Expr::Path(syn::ExprPath { qself: None, .. }))
                                    .then(|| expr.to_token_stream());
                            attrs.default = Some(DefaultExpr {
                                value: Some(value),
                                path_tokens,
                            });
                        }
                        // An arbitrary const path whose value the derive
                        // can't resolve: emit the path verbatim (rustc
                        // resolves it) and defer the range check to the
                        // generated `const` assertion.
                        None if matches!(expr, Expr::Path(syn::ExprPath { qself: None, .. })) => {
                            attrs.default = Some(DefaultExpr {
                                value: None,
                                path_tokens: Some(expr.to_token_stream()),
                            });
                        }
                        None => push_err(
                            &mut attrs,
                            syn::Error::new_spanned(
                                &expr,
                                "expected a numeric literal or a const for `default` \
                                 (e.g. `default = 0.5`, `default = -1`, \
                                 `default = std::f64::consts::SQRT_2`, `default = MY_CONST`)",
                            ),
                        ),
                    }
                }
                "unit" => take_str_into(&mut attrs.unit, &mut attrs.errors, "unit")?,
                "flags" => take_str_into(&mut attrs.flags, &mut attrs.errors, "flags")?,
                "smooth" => take_str_into(&mut attrs.smooth, &mut attrs.errors, "smooth")?,
                "format" => take_str_into(&mut attrs.format_fn, &mut attrs.errors, "format")?,
                "parse" => take_str_into(&mut attrs.parse_fn, &mut attrs.errors, "parse")?,
                "chunk" => {
                    let value: Lit = meta.value()?.parse()?;
                    match value {
                        Lit::Bool(lit) => attrs.chunk = Some(lit.value),
                        other => push_err(
                            &mut attrs,
                            syn::Error::new_spanned(
                                other,
                                "`#[param(chunk = ...)]` expects a bool literal (e.g. \
                                 `chunk = false` for params too expensive to retarget mid-block)",
                            ),
                        ),
                    }
                }
                "midi_cc" | "midi_source" | "midi_channel" => {
                    parse_midi_attr(key.as_str(), &meta, &mut attrs)?;
                }
                other => {
                    push_err(
                        &mut attrs,
                        meta.error(format!(
                            "unknown `#[param]` key `{other}` (expected one of: id, name, \
                             short_name, group, range, default, unit, flags, smooth, format, \
                             parse, chunk, midi_cc, midi_source, midi_channel)",
                        )),
                    );
                }
            }
            Ok(())
        });
        // `parse_nested_meta` itself can fail at the tokenizer level
        // (mis-typed `=`, stray punctuation). Surface those too.
        if let Err(e) = parse_result {
            push_err(&mut attrs, e);
        }
    }
    attrs
}

/// Check if a field has `#[nested]` attribute.
fn has_nested_attr(field: &syn::Field) -> bool {
    field.attrs.iter().any(|a| a.path().is_ident("nested"))
}

/// Parse `#[nested]` / `#[nested(base = N, label = "...")]`: the optional
/// explicit base (`None` auto-assigns it) and the optional name label
/// (`None` uses the field name, title-cased). An unknown key, a mistyped
/// value or an empty / control-character label is a compile error - a
/// silently dropped `base` would move persisted ids.
fn parse_nested_attr(field: &syn::Field) -> syn::Result<(Option<u32>, Option<String>)> {
    let mut attrs = field.attrs.iter().filter(|a| a.path().is_ident("nested"));
    let Some(attr) = attrs.next() else {
        return Ok((None, None));
    };
    if let Some(dup) = attrs.next() {
        return Err(syn::Error::new_spanned(
            dup,
            "duplicate `#[nested]` attribute - put `base` / `label` in one",
        ));
    }
    if matches!(attr.meta, syn::Meta::Path(_)) {
        return Ok((None, None));
    }
    let mut base = None;
    let mut label = None;
    attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("base") {
            if base.is_some() {
                return Err(meta.error("duplicate `base`"));
            }
            let lit: syn::LitInt = meta.value()?.parse()?;
            base = Some(lit.base10_parse::<u32>()?);
        } else if meta.path.is_ident("label") {
            if label.is_some() {
                return Err(meta.error("duplicate `label`"));
            }
            let lit: syn::LitStr = meta.value()?.parse()?;
            let v = lit.value();
            if v.trim().is_empty() || v.chars().any(char::is_control) {
                return Err(syn::Error::new(
                    lit.span(),
                    "`#[nested(label)]` must be non-empty, without control characters",
                ));
            }
            label = Some(v);
        } else {
            return Err(meta.error("unknown `#[nested]` key - expected `base` or `label`"));
        }
        Ok(())
    })?;
    Ok((base, label))
}

/// Check if a field has `#[meter]` attribute.
fn has_meter_attr(field: &syn::Field) -> bool {
    field.attrs.iter().any(|a| a.path().is_ident("meter"))
}

/// Check if a field type is `MeterSlot`.
fn is_meter_slot(ty: &Type) -> bool {
    type_last_segment(ty).is_some_and(|s| s == "MeterSlot")
}

/// Check if a field has the `#[skip]` attribute. Such fields are not
/// parameters: they carry plugin-owned state the editor reaches through
/// the shared `Arc<Params>` (e.g. a lock-free queue of audio-thread
/// events). They're `Default`-initialized in the generated `new()` and
/// excluded from everything else (ids, infos, state, count).
fn has_skip_attr(field: &syn::Field) -> bool {
    field.attrs.iter().any(|a| a.path().is_ident("skip"))
}

/// A `#[persist]` field: a non-parameter value the host saves alongside
/// the param values (editor-editable config). Like a `#[skip]` field it
/// is `Default`-initialized in `new()` and excluded from ids / infos /
/// count, but its bytes are round-tripped through the generated
/// `serialize_persist` / `load_persist`.
fn has_persist_attr(field: &syn::Field) -> bool {
    field.attrs.iter().any(|a| a.path().is_ident("persist"))
}

/// The `#[persist = "key"]` string key, or the field name when the
/// attribute is bare (`#[persist]`). The key identifies the field in the
/// saved blob so add / remove / reorder stays compatible.
fn persist_key(field: &syn::Field) -> String {
    for attr in &field.attrs {
        if attr.path().is_ident("persist")
            && let syn::Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
        {
            return s.value();
        }
    }
    field
        .ident
        .as_ref()
        .map_or_else(String::new, std::string::ToString::to_string)
}

/// How auto-assigned parameter IDs are derived when `#[param(id = N)]`
/// is omitted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IdScheme {
    /// Default: a deterministic hash of the field name. Stable under
    /// reordering / inserting fields, so a host's saved automation and
    /// presets keep mapping to the right parameter across versions.
    Hash,
    /// Legacy: a sequential counter from `0` in field-declaration
    /// order. Reordering or inserting a field shifts later IDs and
    /// breaks compatibility with already-saved projects. Opt in with
    /// `#[params(id_scheme = "ordinal")]` for plugins shipped before
    /// the hash default.
    Ordinal,
}

/// Read the struct-level `#[params(id_scheme = "hash" | "ordinal")]`.
/// Defaults to [`IdScheme::Hash`]. Errors on an unknown key/value.
fn parse_id_scheme(attrs: &[syn::Attribute]) -> Result<IdScheme, syn::Error> {
    let mut scheme = IdScheme::Hash;
    for attr in attrs {
        if !attr.path().is_ident("params") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("id_scheme") {
                return Err(meta.error("unknown `#[params]` key (expected `id_scheme`)"));
            }
            let value: syn::LitStr = meta.value()?.parse()?;
            scheme = match value.value().as_str() {
                "hash" => IdScheme::Hash,
                "ordinal" => IdScheme::Ordinal,
                other => {
                    return Err(meta.error(format!(
                        "unknown `id_scheme` {other:?} (expected \"hash\" or \"ordinal\")"
                    )));
                }
            };
            Ok(())
        })?;
    }
    Ok(scheme)
}

/// Deterministic FNV-1a hash of a field name, masked into the
/// parameter id space (`0..METER_ID_BASE`). Thin alias for
/// [`truce_params::param_id_hash`] - the one definition the derive,
/// `truce-build`'s metadata aggregator, and the runtime all read, so a
/// persisted parameter id can't drift between them.
pub(crate) fn name_hash_id(name: &str) -> u32 {
    truce_params::param_id_hash(name)
}

/// How a `#[nested]` array lays out its elements' ids, for every site that
/// must agree (static table, runtime rebase, `<field>_id` helper;
/// `truce_build::meta`'s walk mirrors it). `prelude` binds what the other parts read, with
/// `__i: u32` the element index in scope.
///
/// Under the hash scheme element `i`'s salt is
/// [`truce_params::nested_elem_salt`] over the field name's full FNV-1a
/// and `i`, and each id goes through [`truce_params::mix_nested_id`] (a
/// hashed start per child, plus the index times a fixed odd stride) rather
/// than being packed at `base + index * element_count`, so growing the
/// array or `T` moves no element and a child's elements never collide.
pub(crate) struct ArrayLayout {
    prelude: proc_macro2::TokenStream,
    /// `None`: hash scheme (`__SALTS[__i]`). `Some(base)`: ordinal,
    /// element `__i` packed at `base`.
    ordinal_base: Option<proc_macro2::TokenStream>,
}

impl ArrayLayout {
    /// The id element `__i` exposes for child id `id`.
    fn map_id(&self, id: &proc_macro2::TokenStream) -> proc_macro2::TokenStream {
        match &self.ordinal_base {
            None => quote! { ::truce::params::mix_nested_id(#id, __SALTS[__i as usize]) },
            Some(base) => quote! { ((#id + #base) & (::truce::params::METER_ID_BASE - 1)) },
        }
    }

    /// Rebase a live element (bound to `elem`) to its ids.
    fn rebase(&self, elem: &proc_macro2::TokenStream) -> proc_macro2::TokenStream {
        match &self.ordinal_base {
            None => quote! { #elem.remix_ids(__SALTS[__i as usize]); },
            Some(base) => quote! { #elem.offset_ids(#base); },
        }
    }
}

/// Full 32-bit FNV-1a of a field name - the keyed `#[derive(State)]`
/// codec's per-field key. Thin alias for [`truce_params::field_hash`];
/// unmasked (unlike [`name_hash_id`], which folds into the param-id
/// space) to minimize collisions; the derive rejects a same-hash pair
/// at compile time.
fn state_field_hash(name: &str) -> u32 {
    truce_params::field_hash(name)
}

/// Coerce a `default = ...` attribute expression into an `f64`.
///
/// Accepts numeric literals (positive and `-`-prefixed) and a
/// whitelisted set of `std::f64::consts::*` paths (also
/// `core::f64::consts::*` and bare `f64::consts::*`). Range and
/// shape checks downstream want a concrete `f64`, so anything
/// outside this shape returns `None` and the caller emits a
/// `compile_error!`.
//
// `i64 as f64` is an at-compile-time literal default whose magnitude
// is bounded by IntParam ranges; large enough to lose mantissa bits
// but well-defined for the validation round-trip.
#[allow(clippy::cast_precision_loss)]
fn parse_default_expr(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::Lit(syn::ExprLit { lit, .. }) => match lit {
            Lit::Float(lit) => lit.base10_parse::<f64>().ok(),
            Lit::Int(lit) => lit.base10_parse::<i64>().ok().map(|n| n as f64),
            // `default = true` / `default = false` for BoolParam map to
            // exactly 1.0 / 0.0; `BoolParam::new` panics on anything
            // else, so this is the only path that produces a valid
            // bool default.
            Lit::Bool(lit) => Some(if lit.value { 1.0 } else { 0.0 }),
            _ => None,
        },
        Expr::Unary(syn::ExprUnary {
            op: UnOp::Neg(_),
            expr: inner,
            ..
        }) => parse_default_expr(inner).map(|v| -v),
        Expr::Path(syn::ExprPath {
            path, qself: None, ..
        }) => std_f64_const(path),
        _ => None,
    }
}

/// Resolve a `[std::|core::]?f64::consts::NAME` path to its `f64`
/// value. Returns `None` for any other shape so the caller can keep
/// using the existing `compile_error!` for unsupported expressions.
///
/// Closed whitelist so the derive's downstream range / shape checks
/// keep working with a concrete `f64` literal embedded in the
/// expansion.
fn std_f64_const(path: &syn::Path) -> Option<f64> {
    let segs: Vec<String> = path
        .segments
        .iter()
        .filter(|s| s.arguments.is_none())
        .map(|s| s.ident.to_string())
        .collect();
    if segs.len() != path.segments.len() {
        return None;
    }
    let prefix_ok = match segs.as_slice() {
        [a, b, _] => a == "f64" && b == "consts",
        [a, b, c, _] => (a == "std" || a == "core") && b == "f64" && c == "consts",
        _ => false,
    };
    if !prefix_ok {
        return None;
    }
    match segs.last()?.as_str() {
        "PI" => Some(std::f64::consts::PI),
        "TAU" => Some(std::f64::consts::TAU),
        "E" => Some(std::f64::consts::E),
        "SQRT_2" => Some(std::f64::consts::SQRT_2),
        "FRAC_1_SQRT_2" => Some(std::f64::consts::FRAC_1_SQRT_2),
        "FRAC_PI_2" => Some(std::f64::consts::FRAC_PI_2),
        "FRAC_PI_3" => Some(std::f64::consts::FRAC_PI_3),
        "FRAC_PI_4" => Some(std::f64::consts::FRAC_PI_4),
        "FRAC_PI_6" => Some(std::f64::consts::FRAC_PI_6),
        "FRAC_PI_8" => Some(std::f64::consts::FRAC_PI_8),
        "FRAC_1_PI" => Some(std::f64::consts::FRAC_1_PI),
        "FRAC_2_PI" => Some(std::f64::consts::FRAC_2_PI),
        "FRAC_2_SQRT_PI" => Some(std::f64::consts::FRAC_2_SQRT_PI),
        "LN_2" => Some(std::f64::consts::LN_2),
        "LN_10" => Some(std::f64::consts::LN_10),
        "LOG2_E" => Some(std::f64::consts::LOG2_E),
        "LOG10_E" => Some(std::f64::consts::LOG10_E),
        "LOG2_10" => Some(std::f64::consts::LOG2_10),
        "LOG10_2" => Some(std::f64::consts::LOG10_2),
        _ => None,
    }
}

/// Split a `#[nested]` field's type into its element `Params` type and
/// optional array length. `[T; N]` yields `(T, Some(N))`; any other
/// type yields `(ty, None)`. The length is a literal or any const
/// expression (`[T; MAX_BANDS]`, `[T; Self::BANDS]`); see [`ArrayLen`].
///
/// `Self` in a const length is rewritten to `struct_name`: the generated
/// code uses the length in nested items (`const`s, `static`s), where
/// `Self` doesn't name the outer impl's type.
fn nested_elem_and_len(
    ty: &syn::Type,
    struct_name: &syn::Ident,
) -> Result<(syn::Type, Option<ArrayLen>), syn::Error> {
    let syn::Type::Array(arr) = ty else {
        return Ok((ty.clone(), None));
    };
    let len = match &arr.len {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(lit),
            ..
        }) => ArrayLen::Literal(lit.base10_parse::<usize>()?),
        other => ArrayLen::Const(syn::parse2(replace_self(quote! { #other }, struct_name))?),
    };
    Ok(((*arr.elem).clone(), Some(len)))
}

/// `tokens` with every `Self` replaced by `with`, nested groups included.
fn replace_self(tokens: proc_macro2::TokenStream, with: &syn::Ident) -> proc_macro2::TokenStream {
    use proc_macro2::{Group, TokenTree};
    tokens
        .into_iter()
        .map(|tt| match tt {
            TokenTree::Ident(i) if i == "Self" => TokenTree::Ident(with.clone()),
            TokenTree::Group(g) => {
                let mut out = Group::new(g.delimiter(), replace_self(g.stream(), with));
                out.set_span(g.span());
                TokenTree::Group(out)
            }
            other => other,
        })
        .collect()
}

/// Collect parameter fields, nested fields, and meter fields from a struct.
type CollectedFields = (
    Vec<ParamField>,
    Vec<NestedField>,
    Vec<MeterField>,
    Vec<syn::Ident>,
    Vec<proc_macro2::TokenStream>,
);

fn collect_fields(fields: &Fields, struct_name: &syn::Ident) -> CollectedFields {
    let Fields::Named(named) = fields else {
        return (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    };

    let mut params = Vec::new();
    let mut nested = Vec::new();
    let mut meters = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();

    for f in &named.named {
        let Some(ident) = f.ident.clone() else {
            continue;
        };

        // Checked first: an explicit `#[skip]` opt-out (or a
        // `#[persist]` saved-config field) always wins over whatever the
        // field's type would otherwise classify as. Both are non-params,
        // `Default`-initialized in `new()`; `#[persist]` fields are also
        // collected separately for the serialize/load-persist codegen.
        if has_skip_attr(f) || has_persist_attr(f) {
            skipped.push(ident);
            continue;
        }

        if has_nested_attr(f) {
            match nested_elem_and_len(&f.ty, struct_name).and_then(|(ty, len)| {
                parse_nested_attr(f).map(|(base, label)| (ty, len, base, label))
            }) {
                Ok((ty, array_len, base, label)) => nested.push(NestedField {
                    label: label.unwrap_or_else(|| nested_field_label(&ident)),
                    ident,
                    ty,
                    base,
                    array_len,
                }),
                Err(e) => errors.push(e.to_compile_error()),
            }
            continue;
        }

        if has_meter_attr(f) || is_meter_slot(&f.ty) {
            meters.push(MeterField { ident, id: None });
            continue;
        }

        if let Some(kind) = classify_param_type(&f.ty) {
            let attrs = parse_param_attrs(f);
            let enum_type = if kind == ParamKind::Enum {
                extract_enum_type_arg(&f.ty)
            } else {
                None
            };
            params.push(ParamField {
                ident,
                kind,
                attrs,
                enum_type,
            });
        }
    }

    (params, nested, meters, skipped, errors)
}

/// Parse a range string like "linear(-60, 24)" into tokens.
/// Emit an `f64` as a decimal literal (`60.0`, `-60.0`) rather than the
/// suffixed-integer form `quote! { #f64 }` produces for whole numbers
/// (`60f64`). rustc accepts `60f64`, but rust-analyzer's proc-macro
/// expansion (reported on 1.96) rejects it with "expected Expr". The
/// decimal form round-trips cleanly and matches the hand-written
/// `0.0` / `1.0` literals the range-less default path emits.
fn f64_lit(v: f64) -> proc_macro2::TokenStream {
    if v < 0.0 {
        let abs = proc_macro2::Literal::f64_unsuffixed(-v);
        quote! { -#abs }
    } else {
        let lit = proc_macro2::Literal::f64_unsuffixed(v);
        quote! { #lit }
    }
}

/// Like [`f64_lit`] for `i64` - emits `12` / `-12`, not `12i64`.
fn i64_lit(v: i64) -> proc_macro2::TokenStream {
    let abs = proc_macro2::Literal::u64_unsuffixed(v.unsigned_abs());
    if v < 0 {
        quote! { -#abs }
    } else {
        quote! { #abs }
    }
}

/// Like [`f64_lit`] for `usize` - emits `2`, not `2usize`.
fn usize_lit(v: usize) -> proc_macro2::TokenStream {
    let lit = proc_macro2::Literal::usize_unsuffixed(v);
    quote! { #lit }
}

/// A numeric slot in a `range` / `smooth` attribute: either a literal
/// (value known at expansion, so macro-time validation and the LV2 TTL
/// can read it) or a const expression (emitted verbatim for rustc to
/// resolve, with validation deferred to a generated `const` assertion).
struct NumSlot<T> {
    /// `Some` when the slot parsed as a numeric literal of type `T`.
    lit: Option<T>,
    /// Tokens to emit into the generated code.
    tokens: proc_macro2::TokenStream,
}

/// Parse a slot as a const expression (not a literal). Rejects anything
/// `syn` can't read as an expression so typos stay loud. Referenced
/// consts must be of the slot's type (`f64` for range bounds / smoothing
/// ms), since the tokens flow straight into typed struct fields.
fn num_slot_expr(s: &str) -> Result<proc_macro2::TokenStream, String> {
    match syn::parse_str::<Expr>(s) {
        Ok(expr) => Ok(expr.to_token_stream()),
        Err(_) => Err(format!("`{s}` is not a number or a valid const expression")),
    }
}

/// Display label for a `#[nested]` field, prefixed onto its params' names
/// where they need disambiguating (see `gen_infos_appends`): `step` ->
/// `Step`, `bank_a` -> `Bank A`, `r#type` -> `Type`.
fn nested_field_label(ident: &syn::Ident) -> String {
    field_label(&ident.to_string())
}

/// [`nested_field_label`] from the field's name as written. Thin alias
/// for [`truce_utils::field_label`], which `truce-build`'s aggregator
/// reads the recorded label back through.
pub(crate) fn field_label(raw: &str) -> String {
    truce_utils::field_label(raw)
}

/// A range / smoothing slot as a float literal, if it is one. Finite only:
/// `str::parse::<f64>` also accepts `inf`, `infinity` and `NaN` in any
/// case, so a const named `INF` or `NAN` would read as a non-finite
/// literal - and `proc_macro2` asserts a float literal is finite, panicking
/// the derive. Anything that isn't a finite number is a const expression.
fn parse_f64_literal(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Parse an `f64` range / smoothing slot, falling back to a const expr.
fn num_slot_f64(s: &str) -> Result<NumSlot<f64>, String> {
    let s = s.trim();
    if let Some(v) = parse_f64_literal(s) {
        return Ok(NumSlot {
            lit: Some(v),
            tokens: f64_lit(v),
        });
    }
    // A numeric literal that overflows (`1e999`) parses to infinity; it's
    // no const, so don't let it through as one.
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s);
    if digits.starts_with(|c: char| c.is_ascii_digit() || c == '.') && s.parse::<f64>().is_ok() {
        return Err(format!("`{s}` is not a finite number"));
    }
    num_slot_expr(s).map(|tokens| NumSlot { lit: None, tokens })
}

/// Why an integer slot that didn't parse as its integer type is still a
/// plain numeric literal rather than a const expression, if it is one: an
/// all-digit literal out of the type's range, or a decimal number that
/// isn't an integer (`1.5`, `1e3`). The integer slots report those clearly
/// instead of handing them to rustc as an expression (a type error).
/// Expressions (`16-1`, `2*N`), hex / octal / binary and `_`-separated
/// literals don't parse as `f64`, so they stay on the expression path.
fn plain_literal_error(s: &str, what: &str) -> Option<String> {
    // At most one sign: `--1` is `-(-1)`, an expression.
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    if !body.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return None;
    }
    // All digits: a whole number the type can't hold - unless it's a
    // negative for the unsigned slot, which the `what` message covers.
    let negative_for_unsigned = s.starts_with('-') && what.contains("non-negative");
    if body.bytes().all(|b| b.is_ascii_digit()) && !negative_for_unsigned {
        return Some(format!("`{s}` is out of range"));
    }
    s.parse::<f64>()
        .is_ok()
        .then(|| format!("`{s}` is not {what}"))
}

/// Parse an `i64` range slot (`discrete`), falling back to a const expr.
fn num_slot_i64(s: &str) -> Result<NumSlot<i64>, String> {
    let s = s.trim();
    if let Ok(v) = s.parse::<i64>() {
        return Ok(NumSlot {
            lit: Some(v),
            tokens: i64_lit(v),
        });
    }
    if let Some(e) = plain_literal_error(s, "an integer") {
        return Err(e);
    }
    num_slot_expr(s).map(|tokens| NumSlot { lit: None, tokens })
}

/// Parse a `usize` range slot (`enum` count), falling back to a const expr.
fn num_slot_usize(s: &str) -> Result<NumSlot<usize>, String> {
    let s = s.trim();
    if let Ok(v) = s.parse::<usize>() {
        return Ok(NumSlot {
            lit: Some(v),
            tokens: usize_lit(v),
        });
    }
    if let Some(e) = plain_literal_error(s, "a non-negative integer") {
        return Err(e);
    }
    num_slot_expr(s).map(|tokens| NumSlot { lit: None, tokens })
}

/// Parse the two power-law taper shapes (`skewed(min, max, factor)` and
/// `sym_skewed(min, max, factor, center)`). `None` when neither prefix
/// matches; `Some(compile_error!)` on a malformed match. Split out of
/// [`parse_range_tokens`] to keep that function under the line-length lint.
fn parse_skew_range(range: &str) -> Option<proc_macro2::TokenStream> {
    let bad = |msg: String| quote! { compile_error!(#msg) };
    // Reject non-positive and NaN factors without a `!(x > 0.0)` (which
    // clippy flags on partially-ordered floats).
    let bad_factor = |factor: f64| factor <= 0.0 || factor.is_nan();

    if let Some(inner) = range
        .strip_prefix("skewed(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 3 {
            return Some(bad(format!(
                "skewed range needs three arguments `skewed(min, max, factor)`, got `skewed({inner})`"
            )));
        }
        let min = match num_slot_f64(parts[0]) {
            Ok(s) => s,
            Err(e) => return Some(bad(format!("skewed range min {e}"))),
        };
        let max = match num_slot_f64(parts[1]) {
            Ok(s) => s,
            Err(e) => return Some(bad(format!("skewed range max {e}"))),
        };
        let factor = match num_slot_f64(parts[2]) {
            Ok(s) => s,
            Err(e) => return Some(bad(format!("skewed range factor {e}"))),
        };
        if let (Some(lo), Some(hi)) = (min.lit, max.lit)
            && lo >= hi
        {
            return Some(bad(format!(
                "skewed range needs min < max, got `skewed({lo}, {hi})`"
            )));
        }
        if let Some(f) = factor.lit
            && bad_factor(f)
        {
            return Some(bad(format!(
                "skewed range needs a strictly positive factor, got `{f}`"
            )));
        }
        let (min, max, factor) = (min.tokens, max.tokens, factor.tokens);
        return Some(quote! {
            ::truce::params::ParamRange::Skewed { min: #min, max: #max, factor: #factor }
        });
    }
    if let Some(inner) = range
        .strip_prefix("sym_skewed(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return Some(bad(format!(
                "sym_skewed range needs four arguments `sym_skewed(min, max, factor, center)`, \
                 got `sym_skewed({inner})`"
            )));
        }
        let min = match num_slot_f64(parts[0]) {
            Ok(s) => s,
            Err(e) => return Some(bad(format!("sym_skewed range min {e}"))),
        };
        let max = match num_slot_f64(parts[1]) {
            Ok(s) => s,
            Err(e) => return Some(bad(format!("sym_skewed range max {e}"))),
        };
        let factor = match num_slot_f64(parts[2]) {
            Ok(s) => s,
            Err(e) => return Some(bad(format!("sym_skewed range factor {e}"))),
        };
        let center = match num_slot_f64(parts[3]) {
            Ok(s) => s,
            Err(e) => return Some(bad(format!("sym_skewed range center {e}"))),
        };
        if let (Some(lo), Some(hi)) = (min.lit, max.lit) {
            if lo >= hi {
                return Some(bad(format!(
                    "sym_skewed range needs min < max, got `sym_skewed({lo}, {hi})`"
                )));
            }
            if let Some(c) = center.lit
                && (c <= lo || c >= hi)
            {
                return Some(bad(format!(
                    "sym_skewed center must be strictly between min and max, got center={c} \
                     for [{lo}, {hi}]"
                )));
            }
        }
        if let Some(f) = factor.lit
            && bad_factor(f)
        {
            return Some(bad(format!(
                "sym_skewed range needs a strictly positive factor, got `{f}`"
            )));
        }
        let (min, max, factor, center) = (min.tokens, max.tokens, factor.tokens, center.tokens);
        return Some(quote! {
            ::truce::params::ParamRange::SymmetricalSkewed {
                min: #min, max: #max, factor: #factor, center: #center
            }
        });
    }
    None
}

fn parse_range_tokens(range: &str) -> proc_macro2::TokenStream {
    let bad = |msg: String| quote! { compile_error!(#msg) };

    if let Some(inner) = range
        .strip_prefix("linear(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 2 {
            return bad(format!(
                "linear range needs two arguments `linear(min, max)`, got `linear({inner})`"
            ));
        }
        let min = match num_slot_f64(parts[0]) {
            Ok(s) => s,
            Err(e) => return bad(format!("linear range min {e}")),
        };
        let max = match num_slot_f64(parts[1]) {
            Ok(s) => s,
            Err(e) => return bad(format!("linear range max {e}")),
        };
        if let (Some(lo), Some(hi)) = (min.lit, max.lit)
            && lo >= hi
        {
            return bad(format!(
                "linear range needs min < max, got `linear({lo}, {hi})`"
            ));
        }
        let (min, max) = (min.tokens, max.tokens);
        return quote! { ::truce::params::ParamRange::Linear { min: #min, max: #max } };
    }
    if let Some(inner) = range.strip_prefix("log(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 2 {
            return bad(format!(
                "log range needs two arguments `log(min, max)`, got `log({inner})`"
            ));
        }
        let min = match num_slot_f64(parts[0]) {
            Ok(s) => s,
            Err(e) => return bad(format!("log range min {e}")),
        };
        let max = match num_slot_f64(parts[1]) {
            Ok(s) => s,
            Err(e) => return bad(format!("log range max {e}")),
        };
        if let (Some(lo), Some(hi)) = (min.lit, max.lit) {
            if lo <= 0.0 || hi <= 0.0 {
                return bad(format!(
                    "log range needs strictly positive bounds, got `log({lo}, {hi})`"
                ));
            }
            if lo >= hi {
                return bad(format!("log range needs min < max, got `log({lo}, {hi})`"));
            }
        }
        let (min, max) = (min.tokens, max.tokens);
        return quote! { ::truce::params::ParamRange::Logarithmic { min: #min, max: #max } };
    }
    if let Some(inner) = range
        .strip_prefix("discrete(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 2 {
            return bad(format!(
                "discrete range needs two arguments `discrete(min, max)`, got `discrete({inner})`"
            ));
        }
        let min = match num_slot_i64(parts[0]) {
            Ok(s) => s,
            Err(e) => return bad(format!("discrete range min {e}")),
        };
        let max = match num_slot_i64(parts[1]) {
            Ok(s) => s,
            Err(e) => return bad(format!("discrete range max {e}")),
        };
        if let (Some(lo), Some(hi)) = (min.lit, max.lit)
            && lo >= hi
        {
            return bad(format!(
                "discrete range needs min < max, got `discrete({lo}, {hi})`"
            ));
        }
        let (min, max) = (min.tokens, max.tokens);
        return quote! { ::truce::params::ParamRange::Discrete { min: #min, max: #max } };
    }
    if let Some(inner) = range
        .strip_prefix("enum(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let count = match num_slot_usize(inner.trim()) {
            Ok(s) => s,
            Err(e) => return bad(format!("enum count {e}")),
        };
        if let Some(c) = count.lit
            && c < 2
        {
            return bad(format!(
                "enum range needs at least 2 variants, got `enum({c})`"
            ));
        }
        let count = count.tokens;
        return quote! { ::truce::params::ParamRange::Enum { count: #count } };
    }
    if let Some(tokens) = parse_skew_range(range) {
        return tokens;
    }
    if let Some(inner) = range
        .strip_prefix("reversed(")
        .and_then(|s| s.strip_suffix(')'))
    {
        // Recursively parse the wrapped shape and flip it. The inner is a
        // const expression, so `&` promotes it to the `&'static` the
        // `Reversed` variant holds.
        let inner_tokens = parse_range_tokens(inner.trim());
        return quote! { ::truce::params::ParamRange::Reversed(&#inner_tokens) };
    }
    bad(format!(
        "unknown range `{range}` - supported: linear(min, max), log(min, max), \
         skewed(min, max, factor), sym_skewed(min, max, factor, center), \
         discrete(min, max), enum(count), reversed(<range>)"
    ))
}

/// Whether any numeric slot of a range string is a const expression
/// rather than a literal. The LV2 sidecar flags such params so the
/// install-time TTL renderer (which can't evaluate a const) rejects them
/// loudly instead of emitting a wrong port range.
pub(crate) fn range_has_const(range: &str) -> bool {
    let range = range.trim();
    if let Some(inner) = range
        .strip_prefix("reversed(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return range_has_const(inner);
    }
    let any_non_literal = |inner: &str| inner.split(',').any(|s| parse_f64_literal(s).is_none());
    for prefix in ["linear(", "log(", "skewed(", "sym_skewed(", "discrete("] {
        if let Some(inner) = range.strip_prefix(prefix).and_then(|s| s.strip_suffix(')')) {
            return any_non_literal(inner);
        }
    }
    if let Some(inner) = range
        .strip_prefix("enum(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return parse_f64_literal(inner).is_none();
    }
    false
}

/// Const-context checks for a range whose slots may be const
/// expressions. `min` / `max` are `f64` expressions (bounded as `__min` /
/// `__max`); `pre` runs before they're bound (an `enum` count, which `max`
/// reads), `post` after (shape checks that read the bounds). Together they
/// mirror the expansion-time checks [`parse_range_tokens`] applies to
/// literals - positive `log` bounds, a positive skew factor, a `sym_skewed`
/// center strictly inside the range, `enum` with at least two variants -
/// which a const slot would otherwise skip. `None` for a malformed range
/// (already a `compile_error!` from `parse_range_tokens`).
struct ConstRangeChecks {
    pre: proc_macro2::TokenStream,
    min: proc_macro2::TokenStream,
    max: proc_macro2::TokenStream,
    post: proc_macro2::TokenStream,
}

fn const_range_checks(range: &str, name: &str) -> Option<ConstRangeChecks> {
    let range = range.trim();
    if let Some(inner) = range
        .strip_prefix("reversed(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return const_range_checks(inner, name);
    }
    let args = |prefix: &str| -> Option<Vec<String>> {
        let inner = range.strip_prefix(prefix)?.strip_suffix(')')?;
        Some(inner.split(',').map(|p| p.trim().to_string()).collect())
    };
    let f64_slot = |s: &str| num_slot_f64(s).ok().map(|slot| slot.tokens);
    let empty = proc_macro2::TokenStream::new;

    if let Some(parts) = args("linear(") {
        return Some(ConstRangeChecks {
            pre: empty(),
            min: f64_slot(parts.first()?)?,
            max: f64_slot(parts.get(1)?)?,
            post: empty(),
        });
    }
    if let Some(parts) = args("log(") {
        let msg = format!("param `{name}`: log range needs strictly positive bounds");
        return Some(ConstRangeChecks {
            pre: empty(),
            min: f64_slot(parts.first()?)?,
            max: f64_slot(parts.get(1)?)?,
            post: quote! { assert!(__min > 0.0 && __max > 0.0, "{}", #msg); },
        });
    }
    if let Some(parts) = args("skewed(") {
        let factor = f64_slot(parts.get(2)?)?;
        let msg = format!("param `{name}`: skewed range needs a strictly positive factor");
        return Some(ConstRangeChecks {
            pre: empty(),
            min: f64_slot(parts.first()?)?,
            max: f64_slot(parts.get(1)?)?,
            // `> 0.0` also rejects NaN.
            post: quote! {
                let __factor: f64 = #factor;
                assert!(__factor > 0.0, "{}", #msg);
            },
        });
    }
    if let Some(parts) = args("sym_skewed(") {
        let factor = f64_slot(parts.get(2)?)?;
        let center = f64_slot(parts.get(3)?)?;
        let factor_msg =
            format!("param `{name}`: sym_skewed range needs a strictly positive factor");
        let center_msg =
            format!("param `{name}`: sym_skewed center must be strictly between min and max");
        return Some(ConstRangeChecks {
            pre: empty(),
            min: f64_slot(parts.first()?)?,
            max: f64_slot(parts.get(1)?)?,
            post: quote! {
                let __factor: f64 = #factor;
                assert!(__factor > 0.0, "{}", #factor_msg);
                let __center: f64 = #center;
                assert!(__center > __min && __center < __max, "{}", #center_msg);
            },
        });
    }
    if let Some(parts) = args("discrete(") {
        let lo = num_slot_i64(parts.first()?).ok()?.tokens;
        let hi = num_slot_i64(parts.get(1)?).ok()?.tokens;
        return Some(ConstRangeChecks {
            pre: quote! {
                let __lo: i64 = #lo;
                let __hi: i64 = #hi;
            },
            min: quote! { __lo as f64 },
            max: quote! { __hi as f64 },
            post: empty(),
        });
    }
    if let Some(parts) = args("enum(") {
        let count = num_slot_usize(parts.first()?).ok()?.tokens;
        let msg = format!("param `{name}`: enum range needs at least 2 variants");
        return Some(ConstRangeChecks {
            pre: quote! {
                let __count: usize = #count;
                assert!(__count >= 2, "{}", #msg);
            },
            min: quote! { 0.0 },
            max: quote! { (__count - 1) as f64 },
            post: empty(),
        });
    }
    None
}

/// A compile-time assertion recovering the `min < max` / default-in-range
/// checks for a param whose range or default is a const expression (the
/// expansion-time checks need literal values). Emitted as a `const`
/// block that rustc evaluates in const context, so it stays a build-time
/// error with zero runtime cost. `None` when the param is all-literal
/// (the expansion-time checks already ran) or when the shape has no float
/// bounds to assert against.
fn gen_const_range_assert(f: &ParamField) -> Option<proc_macro2::TokenStream> {
    let a = &f.attrs;
    let range_const = a.range.as_deref().is_some_and(range_has_const);
    let default_const = matches!(a.default.as_ref(), Some(DefaultExpr { value: None, .. }));
    if !range_const && !default_const {
        return None;
    }
    let name = a.name.as_deref().unwrap_or("param");
    // Every range shape - literal or const slots - yields `f64` bound
    // expressions plus the shape checks its literal form gets at expansion.
    // A Bool (no range attribute) spans `0..=1`.
    let ConstRangeChecks {
        pre,
        min,
        max,
        post,
    } = if let Some(checks) = a.range.as_deref().and_then(|r| const_range_checks(r, name)) {
        checks
    } else {
        let (lo, hi) = const_assert_bounds(f)?;
        ConstRangeChecks {
            pre: proc_macro2::TokenStream::new(),
            min: f64_lit(lo),
            max: f64_lit(hi),
            post: proc_macro2::TokenStream::new(),
        }
    };
    // The runtime default is the omitted `0.0` plain fallback when no
    // `default` is given, so check that against the range too - otherwise a
    // const range whose bounds exclude 0.0 (e.g. `linear(LO, HI)`, LO = 1.0)
    // slips the compile-time check and panics at construction in debug /
    // clamps in release, while the literal path (`default_range_error`)
    // already rejects it. `has_default` only tunes the message.
    let (default_tokens, has_default) = match a.default.as_ref() {
        Some(DefaultExpr {
            path_tokens: Some(t),
            ..
        }) => (t.clone(), true),
        Some(DefaultExpr { value: Some(v), .. }) => (f64_lit(*v), true),
        _ => (f64_lit(0.0), false),
    };
    let order_msg = format!("param `{name}`: range needs min < max");
    let finite_msg = format!("param `{name}`: range bounds must be finite");
    let default_assert = {
        let d = default_tokens;
        let range_msg = if has_default {
            format!("param `{name}`: default is outside its range")
        } else {
            format!(
                "param `{name}`: no `default` and its range doesn't contain 0.0 - \
                 add `default = <value in range>`"
            )
        };
        // Match the expansion-time round-trip the comment promises: Int /
        // Enum defaults must be whole numbers, a Bool default must be 0 or 1.
        let shape_assert = match f.kind {
            ParamKind::Int | ParamKind::Enum => {
                let msg = format!("param `{name}`: default must be an integer");
                quote! { assert!(__def as i64 as f64 == __def, "{}", #msg); }
            }
            ParamKind::Bool => {
                let msg = format!("param `{name}`: default must be 0 or 1");
                quote! { assert!(__def == 0.0 || __def == 1.0, "{}", #msg); }
            }
            ParamKind::Float => quote! {},
        };
        quote! {
            let __def: f64 = #d;
            assert!(__def >= __min && __def <= __max, "{}", #range_msg);
            #shape_assert
        }
    };
    Some(quote! {
        const _: () = {
            #pre
            let __min: f64 = #min;
            let __max: f64 = #max;
            assert!(__min.is_finite() && __max.is_finite(), "{}", #finite_msg);
            assert!(__min < __max, "{}", #order_msg);
            #post
            #default_assert
        };
    })
}

/// Literal `(min, max)` bounds for a non-float param kind, used by the
/// const default assertion when the param has no range attribute to read
/// them. Int (`discrete`) / Enum (`enum`) read the range string; a Bool
/// spans `0..=1` and carries no range attribute.
fn const_assert_bounds(f: &ParamField) -> Option<(f64, f64)> {
    match f.kind {
        ParamKind::Bool => Some((0.0, 1.0)),
        _ => range_bounds(f.attrs.range.as_deref()?),
    }
}

/// The concrete `(min, max)` a range string spans, for expansion-time
/// default validation. `None` when the bounds aren't statically known -
/// a rangeless param, or an `enum(N)` whose count comes from a
/// cross-crate sidecar rather than a literal.
fn range_bounds(range: &str) -> Option<(f64, f64)> {
    let range = range.trim();
    if let Some(inner) = range
        .strip_prefix("reversed(")
        .and_then(|s| s.strip_suffix(')'))
    {
        // Reversal flips only the mapping; the numeric bounds are the same.
        return range_bounds(inner);
    }
    let leading_pair = |inner: &str| -> Option<(f64, f64)> {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        let lo = parse_f64_literal(parts.first()?)?;
        let hi = parse_f64_literal(parts.get(1)?)?;
        Some((lo.min(hi), lo.max(hi)))
    };
    for prefix in ["linear(", "log(", "skewed(", "sym_skewed("] {
        if let Some(inner) = range.strip_prefix(prefix).and_then(|s| s.strip_suffix(')')) {
            return leading_pair(inner);
        }
    }
    if let Some(inner) = range
        .strip_prefix("discrete(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        let lo = parts.first()?.parse::<i64>().ok()?;
        let hi = parts.get(1)?.parse::<i64>().ok()?;
        #[allow(clippy::cast_precision_loss)]
        return Some((lo.min(hi) as f64, lo.max(hi) as f64));
    }
    if let Some(inner) = range
        .strip_prefix("enum(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let count = inner.trim().parse::<u32>().ok()?;
        return (count >= 1).then(|| (0.0, f64::from(count - 1)));
    }
    None
}

/// Compile-time range-containment check for a field's default. `Some`
/// message when the default (explicit, or the omitted `0.0` fallback)
/// sits outside the declared range - which panics at instantiation for
/// Int / Enum / Bool and ships mis-displayed DSP for Float. `None` for
/// enum *path* defaults (in range by construction) and shapes whose
/// bounds aren't statically known.
fn default_range_error(f: &ParamField) -> Option<String> {
    let a = &f.attrs;
    if matches!(
        a.default.as_ref(),
        Some(DefaultExpr {
            path_tokens: Some(_),
            ..
        })
    ) {
        return None;
    }
    let (lo, hi) = range_bounds(a.range.as_deref()?)?;
    // A const default has no expansion-time value; its range check is the
    // generated `const` assertion, not this one.
    let effective = a.default.as_ref().and_then(|d| d.value).unwrap_or(0.0);
    if !effective.is_finite() || (effective >= lo && effective <= hi) {
        return None;
    }
    let name = a.name.as_deref().unwrap_or("Unnamed");
    Some(if a.default.is_some() {
        format!("`{name}` default {effective} is outside its range [{lo}, {hi}]")
    } else {
        format!(
            "`{name}` has no `default` and its range [{lo}, {hi}] doesn't contain 0.0 - \
             add `default = <value in range>`"
        )
    })
}

/// Parse a unit string into `ParamUnit` tokens.
fn parse_unit_tokens(unit: &str) -> proc_macro2::TokenStream {
    match unit {
        "dB" | "Db" | "db" => quote! { ::truce::params::ParamUnit::Db },
        "Hz" | "hz" => quote! { ::truce::params::ParamUnit::Hz },
        "ms" => quote! { ::truce::params::ParamUnit::Milliseconds },
        "s" => quote! { ::truce::params::ParamUnit::Seconds },
        "%" => quote! { ::truce::params::ParamUnit::Percent },
        "st" => quote! { ::truce::params::ParamUnit::Semitones },
        "pan" => quote! { ::truce::params::ParamUnit::Pan },
        "deg" | "°" => quote! { ::truce::params::ParamUnit::Degrees },
        "" | "none" => quote! { ::truce::params::ParamUnit::None },
        // Loud compile-error rather than silent fallback - typos like
        // `"hz "` (trailing space) or `"DB"` (uppercase) shouldn't map
        // to `ParamUnit::None` and surface only as "0.5" instead of
        // "0.5 Hz" in the host.
        other => {
            let msg =
                format!("unknown unit `{other}` - supported: dB, Hz, ms, s, %, st, pan, deg, none");
            quote! { compile_error!(#msg) }
        }
    }
}

/// Parse a flags string into `ParamFlags` tokens.
fn parse_flags_tokens(flags: &str) -> proc_macro2::TokenStream {
    let mut parts = Vec::new();
    for flag in flags.split('|').map(|s| s.trim().to_lowercase()) {
        match flag.as_str() {
            "automatable" => parts.push(quote! { ::truce::params::ParamFlags::AUTOMATABLE }),
            "hidden" => parts.push(quote! { ::truce::params::ParamFlags::HIDDEN }),
            "readonly" => parts.push(quote! { ::truce::params::ParamFlags::READONLY }),
            "bypass" => parts.push(quote! { ::truce::params::ParamFlags::IS_BYPASS }),
            "modulatable" => parts.push(quote! { ::truce::params::ParamFlags::MODULATABLE }),
            // Per-note modulation implies mono modulation.
            "modulatable_per_note" => parts.push(quote! {
                ::truce::params::ParamFlags::MODULATABLE
                    | ::truce::params::ParamFlags::MODULATABLE_PER_NOTE
            }),
            // Tolerate empty segments (a trailing `|`); reject typos loudly
            // like every sibling parser, so a `read_only` -> `readonly`
            // slip can't silently ship an automatable "read-only" param.
            "" => {}
            other => {
                let msg = format!(
                    "unknown param flag `{other}` - supported: automatable, hidden, \
                     readonly, bypass, modulatable, modulatable_per_note",
                );
                return quote! { compile_error!(#msg) };
            }
        }
    }
    if parts.is_empty() {
        quote! { ::truce::params::ParamFlags::AUTOMATABLE }
    } else {
        quote! { #(#parts)|* }
    }
}

/// Parse a smoothing string into `SmoothingStyle` tokens. Same
/// loud-on-malformed contract as `parse_unit_tokens` /
/// `parse_range_tokens`: every typo emits a `compile_error!` instead
/// of silently swallowing the bad value.
fn parse_smooth_tokens(smooth: &str) -> proc_macro2::TokenStream {
    let bad = |msg: String| quote! { compile_error!(#msg) };
    if smooth == "none" {
        return quote! { ::truce::params::SmoothingStyle::None };
    }
    if let Some(inner) = smooth
        .strip_prefix("linear(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return match num_slot_f64(inner) {
            Ok(ms) => {
                let ms = ms.tokens;
                quote! { ::truce::params::SmoothingStyle::Linear(#ms) }
            }
            Err(_) => bad(format!(
                "smooth = \"linear({inner})\" expects a milliseconds value - a number or an \
                 `f64` const (e.g. `smooth = \"linear(20)\"`)",
            )),
        };
    }
    if let Some(inner) = smooth
        .strip_prefix("exp(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return match num_slot_f64(inner) {
            Ok(ms) => {
                let ms = ms.tokens;
                quote! { ::truce::params::SmoothingStyle::Exponential(#ms) }
            }
            Err(_) => bad(format!(
                "smooth = \"exp({inner})\" expects a milliseconds value - a number or an \
                 `f64` const (e.g. `smooth = \"exp(5)\"`)",
            )),
        };
    }
    if let Some(inner) = smooth
        .strip_prefix("log(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return match num_slot_f64(inner) {
            Ok(ms) => {
                let ms = ms.tokens;
                quote! { ::truce::params::SmoothingStyle::Logarithmic(#ms) }
            }
            Err(_) => bad(format!(
                "smooth = \"log({inner})\" expects a milliseconds value - a number or an \
                 `f64` const (e.g. `smooth = \"log(20)\"` for multiplicative smoothing)",
            )),
        };
    }
    bad(format!(
        "unknown smoothing style `{smooth}` - supported: \"none\", \"linear(<ms>)\", \
         \"exp(<ms>)\", \"log(<ms>)\"",
    ))
}

/// Build the `ParamInfo { ... }` literal for a `#[param(...)]` field.
///
/// Shared between [`gen_field_constructor`] (which wraps it in a
/// `FloatParam`/`BoolParam`/etc. constructor at runtime) and the
/// derive's static-metadata path
/// ([`Params::param_infos_static`](truce_params::Params::param_infos_static)),
/// which lifts the same literal into a `LazyLock<Vec<ParamInfo>>` so
/// format wrappers can read parameter metadata without constructing a
/// plugin instance. Returns `None` when a compile-time validation
/// (default-out-of-range etc.) failed; the caller's `compile_error!`
/// path handles that branch.
fn gen_param_info_literal(f: &ParamField) -> Option<proc_macro2::TokenStream> {
    let a = &f.attrs;
    let id = f.id();
    let name = a.name.as_deref().unwrap_or("Unnamed");
    let short_name = a.short_name.as_deref().unwrap_or(name);
    let group = a.group.as_deref().unwrap_or("");
    let default_plain: TokenStream2 = match a.default.as_ref() {
        Some(DefaultExpr {
            path_tokens: Some(t),
            ..
        }) => t.clone(),
        Some(DefaultExpr { value: Some(v), .. }) => f64_lit(*v),
        _ => quote! { 0.0 },
    };

    if let Some(d) = a.default.as_ref().and_then(|d| d.value) {
        // Integer round-trip exactness checks - an epsilon-based
        // comparison would silently accept fractional defaults like
        // `2.5` for an `Int` / `Enum` param. The `as i64` / `as u32`
        // truncations are the round-trip's whole point.
        #[allow(
            clippy::float_cmp,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let invalid = match f.kind {
            ParamKind::Bool => d != 0.0 && d != 1.0,
            ParamKind::Int => !d.is_finite() || (d as i64 as f64) != d,
            ParamKind::Enum => !d.is_finite() || d < 0.0 || f64::from(d as u32) != d,
            ParamKind::Float => !d.is_finite(),
        };
        if invalid {
            return None;
        }
    }

    let range = match &a.range {
        Some(r) => parse_range_tokens(r),
        None => match f.kind {
            ParamKind::Bool => quote! { ::truce::params::ParamRange::Discrete { min: 0, max: 1 } },
            ParamKind::Enum => {
                if let Some(ref enum_ty) = f.enum_type {
                    quote! { ::truce::params::ParamRange::Enum { count: <#enum_ty as ::truce::params::ParamEnum>::variant_count() } }
                } else {
                    quote! { ::truce::params::ParamRange::Enum { count: 2 } }
                }
            }
            _ => quote! { ::truce::params::ParamRange::Linear { min: 0.0, max: 1.0 } },
        },
    };

    let unit = if let Some(u) = &a.unit {
        parse_unit_tokens(u)
    } else {
        quote! { ::truce::params::ParamUnit::None }
    };

    // The explicit-flags path lets a plugin pass `flags = "hidden |
    // bypass"` to override AUTOMATABLE; OR in CHUNKED on the default
    // path (and on the explicit path unless the plugin opted out via
    // `chunk = false`) so the wrapper-side chunker treats every param
    // as a split point by default. See the
    // `parameter-dependent-chunking.md` design doc.
    let base_flags = if let Some(fl) = &a.flags {
        parse_flags_tokens(fl)
    } else {
        quote! { ::truce::params::ParamFlags::AUTOMATABLE }
    };
    let flags = if a.chunk.unwrap_or(true) {
        quote! { (#base_flags).union(::truce::params::ParamFlags::CHUNKED) }
    } else {
        base_flags
    };

    let kind = match f.kind {
        ParamKind::Float => quote! { ::truce::params::ParamValueKind::Float },
        ParamKind::Int => quote! { ::truce::params::ParamValueKind::Int },
        ParamKind::Bool => quote! { ::truce::params::ParamValueKind::Bool },
        ParamKind::Enum => quote! { ::truce::params::ParamValueKind::Enum },
    };

    let midi_map = a.midi_map.map_or_else(
        || quote! { None },
        |k| {
            let src = k.to_tokens();
            quote! { Some(#src) }
        },
    );
    let midi_channel = a.midi_channel.map_or_else(
        || quote! { None },
        |ch| {
            let lit = proc_macro2::Literal::u8_unsuffixed(ch);
            quote! { Some(#lit) }
        },
    );

    Some(quote! {
        ::truce::params::ParamInfo {
            id: #id,
            name: #name,
            short_name: #short_name,
            group: #group,
            range: #range,
            default_plain: #default_plain,
            flags: #flags,
            unit: #unit,
            kind: #kind,
            midi_map: #midi_map,
            midi_channel: #midi_channel,
        }
    })
}

/// Generate a constructor call for a field with `#[param(...)]` attributes.
///
/// `f.id()` carries the `expect`-guarded "must run after auto-assign"
/// invariant; using it here surfaces the order-of-call contract at
/// construction time instead of silently minting `id = 0`. Today every
/// caller drives this via `assign_param_ids` first, but a future
/// refactor that calls `gen_field_constructor` out of order panics
/// with a precise message rather than producing colliding id=0 params.
fn gen_field_constructor(f: &ParamField) -> proc_macro2::TokenStream {
    let a = &f.attrs;
    let name = a.name.as_deref().unwrap_or("Unnamed");

    // Compile-time sanity check on `default = ...`. Surfaces user
    // errors that would otherwise silently saturate at runtime (`as
    // u32` on a negative `default_plain`, `as i64` on a fractional
    // value). The variant-count range check for `EnumParam` still
    // runs at construction time because `variant_count()` isn't
    // visible to the macro at expansion time without per-call
    // const-eval plumbing.
    if let Some(d) = a.default.as_ref().and_then(|d| d.value) {
        // Integer round-trip exactness checks - an epsilon-based
        // comparison would silently accept fractional defaults like
        // `2.5` for an `Int` / `Enum` param. The `as i64` / `as u32`
        // truncations are the round-trip's whole point. A const default
        // (value `None`) is round-trip-checked by the generated `const`
        // assertion instead.
        #[allow(
            clippy::float_cmp,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let err = match f.kind {
            ParamKind::Bool if d != 0.0 && d != 1.0 => {
                Some(format!("BoolParam default {name} must be 0 or 1; got {d}"))
            }
            ParamKind::Int if !d.is_finite() || (d as i64 as f64) != d => Some(format!(
                "IntParam '{name}' default must be an integer literal; got {d}"
            )),
            ParamKind::Enum if !d.is_finite() || d < 0.0 || f64::from(d as u32) != d => {
                Some(format!(
                    "EnumParam '{name}' default must be a non-negative integer (variant index); got {d}"
                ))
            }
            ParamKind::Float if !d.is_finite() => Some(format!(
                "FloatParam '{name}' default must be finite; got {d}"
            )),
            _ => None,
        };
        if let Some(msg) = err {
            return quote! { compile_error!(#msg) };
        }
    }

    // Range containment - lands in `field: <expr>` position, so no `;`.
    if let Some(msg) = default_range_error(f) {
        return quote! { compile_error!(#msg) };
    }

    let Some(info) = gen_param_info_literal(f) else {
        // Validation block above already returned a `compile_error!`
        // for every shape that `gen_param_info_literal` rejects.
        // Surface a fallback diagnostic so a future divergence
        // between the two checks fails loudly instead of silently
        // emitting bad code.
        let msg = format!("invalid `#[param]` attributes on field `{name}`");
        return quote! { compile_error!(#msg) };
    };

    match f.kind {
        ParamKind::Float => {
            let smooth = if let Some(s) = &a.smooth {
                parse_smooth_tokens(s)
            } else {
                quote! { ::truce::params::SmoothingStyle::None }
            };
            quote! { ::truce::params::FloatParam::new(#info, #smooth) }
        }
        ParamKind::Bool => quote! { ::truce::params::BoolParam::new(#info) },
        ParamKind::Int => quote! { ::truce::params::IntParam::new(#info) },
        ParamKind::Enum => quote! { ::truce::params::EnumParam::new(#info) },
    }
}

// ============================================================================
// Main derive macro
// ============================================================================

/// # Panics
///
/// Panics if `syn` fails to parse the input token stream. That only
/// happens on syntactically broken input (rustc would already be
/// rejecting the same file), so the panic surfaces a derive-internal
/// regression rather than user error.
#[proc_macro_derive(Params, attributes(param, nested, meter, skip, persist, params))]
#[allow(clippy::too_many_lines)]
pub fn derive_params(input: TokenStream) -> TokenStream {
    let ast: DeriveInput = syn::parse(input).expect("Failed to parse input for Params derive");
    let struct_name = &ast.ident;

    let fields = match &ast.data {
        Data::Struct(data) => &data.fields,
        _ => {
            return syn::Error::new_spanned(&ast, "Params can only be derived on structs")
                .to_compile_error()
                .into();
        }
    };

    let (mut param_fields, nested_fields, mut meter_fields, skip_fields, nested_type_errors) =
        collect_fields(fields, struct_name);

    // `#[persist]` fields are non-params the host saves alongside param
    // values (editor-editable config). Also present in `skip_fields` so
    // `new()` `Default`-constructs them; collected here (ident + key) for
    // the serialize/load-persist codegen.
    let persist_fields: Vec<(syn::Ident, String)> = match fields {
        Fields::Named(named) => named
            .named
            .iter()
            .filter(|f| has_persist_attr(f))
            .filter_map(|f| f.ident.clone().map(|id| (id, persist_key(f))))
            .collect(),
        _ => Vec::new(),
    };

    if param_fields.is_empty() && nested_fields.is_empty() && meter_fields.is_empty() {
        // A field that failed to parse (a bad `#[nested(...)]`) is why
        // nothing was recognized: report that, not the generic error.
        if !nested_type_errors.is_empty() {
            return quote! { #(#nested_type_errors)* }.into();
        }
        return syn::Error::new_spanned(
            &ast,
            "Params derive: no recognized fields (FloatParam, BoolParam, IntParam, EnumParam, MeterSlot, or #[nested])",
        )
        .to_compile_error()
        .into();
    }

    // --- Auto-assign parameter IDs ---
    // Explicit `#[param(id = N)]` always wins. Un-pinned params get an
    // ID per the struct's `id_scheme`: a stable hash of the field name
    // (default), or a sequential counter in field order (legacy
    // `#[params(id_scheme = "ordinal")]`). See `IdScheme`.
    let scheme = match parse_id_scheme(&ast.attrs) {
        Ok(s) => s,
        Err(e) => return e.to_compile_error().into(),
    };
    // A pinned base on a hash-scheme array would still pack elements at
    // `base + i * element_count`, so growing the element type silently
    // remaps every element after the first. Reject it while arrays are
    // new; each element's placed ids are already stable.
    if scheme == IdScheme::Hash
        && let Some(n) = nested_fields
            .iter()
            .find(|n| n.base.is_some() && n.array_len.is_some())
    {
        return syn::Error::new_spanned(
            &n.ident,
            "`#[nested(base = N)]` isn't supported on an array under the hash id scheme: \
             elements would pack at `base + i * element_count`, so adding a param to the \
             element type would shift every later element's ids. Drop `base`; each \
             element's ids are already stable (placed per element).",
        )
        .to_compile_error()
        .into();
    }
    match scheme {
        IdScheme::Ordinal => {
            let explicit_ids: HashSet<u32> =
                param_fields.iter().filter_map(|f| f.attrs.id).collect();
            let mut next_auto = 0u32;
            for f in &mut param_fields {
                if f.attrs.id.is_none() {
                    while explicit_ids.contains(&next_auto) {
                        next_auto += 1;
                    }
                    f.attrs.id = Some(next_auto);
                    next_auto += 1;
                }
            }
        }
        IdScheme::Hash => {
            // Hash the field ident (not the `name =` display string,
            // which changes for UX reasons). Collisions - hash-vs-hash
            // or hash-vs-explicit - are caught by the duplicate-ID check
            // below; the author resolves by pinning one with `id = N`.
            for f in &mut param_fields {
                if f.attrs.id.is_none() {
                    f.attrs.id = Some(name_hash_id(&f.ident.to_string()));
                }
            }
        }
    }

    // --- Auto-assign meter IDs ---
    // Meters live in a dedicated high-range starting at 2^24 so they
    // can never collide with auto-assigned param IDs (which fill from
    // 0 upward). Storage indexes as `meter_array[id - METER_ID_BASE]`.
    // `METER_ID_BASE` is imported from `truce_params` at proc-macro
    // build time so the value can't drift between crates.
    for (next_meter, m) in (METER_ID_BASE..).zip(meter_fields.iter_mut()) {
        m.id = Some(next_meter);
    }

    // --- Compile-time validation: duplicate IDs + range overlap ---
    //
    // Checks:
    //  1. No two params share an ID.
    //  2. No explicit param ID lands in the meter range (≥ METER_ID_BASE).
    //     Auto-assigned params can't hit this - you'd need 16M fields.
    //  3. No param ID collides with any meter ID (follows from #2 when
    //     both checks pass, but surfaced separately for a clearer error).
    {
        let mut seen_ids = HashSet::new();
        for f in &param_fields {
            if let Some(id) = f.attrs.id {
                if id >= METER_ID_BASE {
                    let msg = format!(
                        "Parameter ID {id} is in the meter range (≥ {METER_ID_BASE}). \
                         Param IDs must be < {METER_ID_BASE}."
                    );
                    return syn::Error::new_spanned(&ast, msg).to_compile_error().into();
                }
                if !seen_ids.insert(id) {
                    let msg = format!("Duplicate parameter ID: {id}");
                    return syn::Error::new_spanned(&ast, msg).to_compile_error().into();
                }
            }
        }
        for m in &meter_fields {
            if let Some(id) = m.id
                && !seen_ids.insert(id)
            {
                let msg = format!("Meter ID {id} collides with a parameter ID.");
                return syn::Error::new_spanned(&ast, msg).to_compile_error().into();
            }
        }
    }

    // MIDI bindings must be unambiguous: two params can't claim the same
    // source on overlapping channels (an any-channel binding overlaps
    // every channel), or the host's mapping query would be
    // order-dependent.
    {
        let bound: Vec<(&str, MidiBindKind, Option<u8>)> = param_fields
            .iter()
            .filter_map(|f| {
                f.attrs.midi_map.map(|k| {
                    (
                        f.attrs.name.as_deref().unwrap_or("<unnamed>"),
                        k,
                        f.attrs.midi_channel,
                    )
                })
            })
            .collect();
        for (i, (na, ka, cha)) in bound.iter().enumerate() {
            for (nb, kb, chb) in bound.iter().skip(i + 1) {
                let overlap = cha.is_none() || chb.is_none() || cha == chb;
                if ka == kb && overlap {
                    let msg = format!(
                        "conflicting MIDI binding: parameters `{na}` and `{nb}` map the \
                         same source on overlapping channels"
                    );
                    return syn::Error::new_spanned(&ast, msg).to_compile_error().into();
                }
            }
        }
    }

    // `#[persist]` keys and `#[nested]` field names share one keyed
    // list in the saved state (`serialize_persist` / `load_persist`),
    // so a duplicate key would generate two match arms for the same
    // string and the later entry would silently never load. Bare
    // `#[persist]` uses the unique field name, so a collision needs an
    // explicit `#[persist = "key"]` - reject it here with the field
    // that introduced the duplicate.
    {
        let mut seen_keys = HashSet::new();
        let all_keys = persist_fields
            .iter()
            .map(|(ident, key)| (ident, key.clone()))
            .chain(
                nested_fields
                    .iter()
                    .map(|n| (&n.ident, n.ident.to_string())),
            );
        for (ident, key) in all_keys {
            if !seen_keys.insert(key.clone()) {
                let msg = format!(
                    "duplicate persist key `{key}`: `#[persist]` keys and `#[nested]` \
                     field names share one saved-state list and must be unique"
                );
                return syn::Error::new(ident.span(), msg).to_compile_error().into();
            }
        }
    }

    // --- Compile-time metadata sidecar ---
    //
    // Each Params struct (root or nested, plugin crate or helper)
    // writes `<target>/truce-meta/<crate>/<struct>.params.toml` with
    // its own params, meters, and #[nested] child type names. Nothing
    // is rendered here: `cargo truce` walks the tree at package time,
    // when it knows which formats it is building. Failures are silent -
    // they surface there, where the reader can name what's missing.
    let nested_for_sidecar: Vec<meta_sidecar::SidecarNested> = nested_fields
        .iter()
        .map(|n| meta_sidecar::SidecarNested {
            field: n.ident.clone(),
            ty: n.ty.clone(),
            base: n.base,
            array_len: n.array_len.as_ref(),
            label: n.label.clone(),
        })
        .collect();
    meta_sidecar::write_struct_sidecar(
        struct_name,
        scheme == IdScheme::Hash,
        &param_fields,
        &meter_fields,
        &nested_for_sidecar,
    );

    // --- Always generate new() ---
    // Nested structs need `new()` too: it constructs each child and
    // rebases its ids by the group's base, so reusing one Params type in
    // two `#[nested]` slots yields disjoint id ranges instead of a clash.
    let generate_new = !param_fields.is_empty()
        || !meter_fields.is_empty()
        || !nested_fields.is_empty()
        || !skip_fields.is_empty();

    // --- Count ---
    let own_count = param_fields.len();
    let nested_idents: Vec<_> = nested_fields.iter().map(|n| &n.ident).collect();

    // Per-nested-field delegation. A single field runs the body once on
    // `self.<field>`; an array runs it per element (`__n` bound to each
    // `&self.<field>[i]`). Keeps every delegation site (count, infos,
    // get/set, persist, ...) array-aware without repeating the branch.
    let nested_stmt = |make: &dyn Fn(&proc_macro2::TokenStream) -> proc_macro2::TokenStream| {
        nested_fields
            .iter()
            .map(|n| {
                let ident = &n.ident;
                if n.array_len.is_some() {
                    let body = make(&quote!(__n));
                    quote! { for __n in &self.#ident { #body } }
                } else {
                    make(&quote!(self.#ident))
                }
            })
            .collect::<Vec<_>>()
    };

    let count_expr = if nested_fields.is_empty() {
        quote! { #own_count }
    } else {
        let terms = nested_fields.iter().map(|n| {
            let ident = &n.ident;
            if n.array_len.is_some() {
                quote! { self.#ident.iter().map(|__n| __n.count()).sum::<usize>() }
            } else {
                quote! { self.#ident.count() }
            }
        });
        quote! { #own_count #(+ #terms)* }
    };

    // --- param_infos ---
    let own_infos: Vec<_> = param_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            quote! { self.#ident.info.clone() }
        })
        .collect();

    // Recurse via `append_param_infos` so each nested struct pushes
    // directly into the shared buffer instead of building its own `Vec`
    // that the outer call then extends - saves O(depth) intermediate
    // allocations per `param_infos()` call. `into` is the `&mut Vec`
    // buffer in both the override and the `param_infos()` body below.
    //
    // An array element's names also carry the array field's label (`Step
    // 1 Level`), so two arrays of one element type don't collide, and the
    // element is appended *qualified*: its own single nested groups prefix
    // their field label too (`Step 1 Env Level`), so a group inside an
    // element can't collide with the element's own params. A single group
    // outside any array keeps its own params raw, as in 6.x (its names feed
    // persisted LV2 port symbols), but prefixes its label onto names from
    // an array below it (`Osc A Harm 1 Level`). Short names keep the bare
    // index suffix (`Lv 1`) to stay short.
    let gen_infos_appends = |qualify: bool| -> Vec<proc_macro2::TokenStream> {
        nested_fields
            .iter()
            .map(|n| {
                let ident = &n.ident;
                let label = &n.label;
                if n.array_len.is_some() {
                    quote! {
                        for (__i, __n) in self.#ident.iter().enumerate() {
                            let __start = into.len();
                            __n.append_param_infos_qualified(into);
                            let __idx = u32::try_from(__i).unwrap_or(u32::MAX);
                            for __info in &mut into[__start..] {
                                __info.name = ::truce::params::prefixed_name(
                                    #label,
                                    ::core::option::Option::Some(__idx),
                                    __info.name,
                                );
                                __info.short_name =
                                    ::truce::params::indexed_name(__info.short_name, __idx);
                            }
                        }
                    }
                } else if qualify {
                    quote! {
                        {
                            let __start = into.len();
                            self.#ident.append_param_infos_qualified(into);
                            for __info in &mut into[__start..] {
                                __info.name = ::truce::params::prefixed_name(
                                    #label,
                                    ::core::option::Option::None,
                                    __info.name,
                                );
                            }
                        }
                    }
                } else {
                    // Unqualified (not inside an element): raw names, as in
                    // 6.x - except those that came from an array below this
                    // group, which take its label too so the same group type
                    // in two slots doesn't repeat `Harm 1 Level`.
                    let ty = &n.ty;
                    quote! {
                        if !<#ty as ::truce::params::Params>::param_infos_any_under_array() {
                            // The common 6.x shape: nothing to prefix, no
                            // flags vector to build.
                            self.#ident.append_param_infos(into);
                        } else {
                            let __start = into.len();
                            self.#ident.append_param_infos(into);
                            let __under = <#ty as ::truce::params::Params>::param_infos_under_array();
                            for (__info, __arr) in into[__start..].iter_mut().zip(__under) {
                                if __arr {
                                    __info.name = ::truce::params::prefixed_name(
                                        #label,
                                        ::core::option::Option::None,
                                        __info.name,
                                    );
                                }
                            }
                        }
                    }
                }
            })
            .collect()
    };
    let infos_appends = gen_infos_appends(false);
    let infos_appends_qualified = gen_infos_appends(true);

    let infos_expr = if nested_fields.is_empty() {
        quote! { vec![#(#own_infos),*] }
    } else {
        quote! {
            let mut infos = vec![#(#own_infos),*];
            {
                let into = &mut infos;
                #(#infos_appends)*
            }
            infos
        }
    };

    // Override `append_param_infos` so the buffer-based form
    // recurses without the extra `Vec` round-trip in nested cases.
    // Plain (non-nested) structs accept the default impl.
    let append_infos_impl = if nested_fields.is_empty() {
        quote! {}
    } else {
        quote! {
            fn append_param_infos(&self, into: &mut Vec<::truce::params::ParamInfo>) {
                #(into.push(#own_infos);)*
                #(#infos_appends)*
            }

            fn append_param_infos_qualified(&self, into: &mut Vec<::truce::params::ParamInfo>) {
                #(into.push(#own_infos);)*
                #(#infos_appends_qualified)*
            }
        }
    };

    // --- param_infos_static ---
    // Same shape as `param_infos`, but each entry is the raw
    // `ParamInfo { ... }` literal (built by
    // `gen_param_info_literal`) rather than a runtime `self.<f>.info`
    // read. Lifted into a `LazyLock<Vec<ParamInfo>>` so format
    // wrappers' `register_*` paths can read parameter metadata
    // without constructing a plugin instance. AAX's `Describe` runs
    // at C++ static-init time and can't safely allocate a plugin
    // there, so the static path is mandatory for that format.
    let own_info_literals: Vec<proc_macro2::TokenStream> = param_fields
        .iter()
        .filter_map(gen_param_info_literal)
        .collect();
    // Group base (global id of the group's - or an array's element 0's -
    // local id 0) in the static / no-instance context. An explicit
    // `#[nested(base=N)]` pins it; otherwise, by scheme:
    //  - ordinal: packed right after the own params and every earlier
    //    nested group's full span (`element_count * array_len`), so
    //    ranges stay contiguous.
    //  - hash: a stable hash of the slot field name, so ids don't shift
    //    when nested groups reorder.
    // The child's ids are then folded in additively and masked back into
    // the param range; the constructor's `offset_ids` does the same fold,
    // so both paths agree.
    let static_group_base = |i: usize, n: &NestedField| -> proc_macro2::TokenStream {
        if let Some(b) = n.base {
            return quote! { #b };
        }
        match scheme {
            IdScheme::Ordinal => {
                let prev = nested_fields[..i].iter().map(|p| {
                    let pty = &p.ty;
                    if let Some(len) = &p.array_len {
                        let len = len.tokens();
                        quote! {
                            (u32::try_from(#len).unwrap_or(0)
                                * <#pty as ::truce::params::Params>::param_infos_static().len() as u32)
                        }
                    } else {
                        quote! {
                            (<#pty as ::truce::params::Params>::param_infos_static().len() as u32)
                        }
                    }
                });
                quote! { (#own_count as u32) #(+ #prev)* }
            }
            IdScheme::Hash => {
                let salt = name_hash_id(&n.ident.to_string());
                quote! { #salt }
            }
        }
    };
    // An array's element layout (see `ArrayLayout`). Hash scheme: a const
    // table of per-element salts; `mix_nested_id` puts element `i` of each
    // child at a hashed start + `i` * a fixed odd stride, so growing the
    // array or the element type moves no element and a child's elements
    // never collide. Ordinal: contiguous from `group_base`, `count` being
    // one element's param count in the caller's context (static table vs.
    // live instance).
    let array_elem_base = |n: &NestedField,
                           group_base: proc_macro2::TokenStream,
                           count: proc_macro2::TokenStream|
     -> ArrayLayout {
        let len = n
            .array_len
            .as_ref()
            .expect("array_elem_base called on a non-array field")
            .tokens();
        if scheme == IdScheme::Hash {
            let field_hash = state_field_hash(&n.ident.to_string());
            ArrayLayout {
                // Filled by rustc rather than listed here, so a const
                // length the derive can't evaluate works too.
                prelude: quote! {
                    #[allow(clippy::cast_possible_truncation)]
                    const __SALTS: [u64; #len] = {
                        let mut __s = [0u64; #len];
                        let mut __k = 0usize;
                        while __k < #len {
                            __s[__k] = ::truce::params::nested_elem_salt(#field_hash, __k as u32);
                            __k += 1;
                        }
                        __s
                    };
                },
                ordinal_base: None,
            }
        } else {
            ArrayLayout {
                prelude: quote! {
                    let __group_base: u32 = #group_base;
                    let __c: u32 = #count;
                },
                ordinal_base: Some(quote! { (__group_base + __i * __c) }),
            }
        }
    };
    let static_elem_count = |ty: &syn::Type| quote! { <#ty as ::truce::params::Params>::param_infos_static().len() as u32 };
    // Mirrors the runtime `gen_infos_appends` (naming and qualification
    // included), so the static table matches the live `param_infos()`.
    let gen_nested_static_calls = |qualify: bool| -> Vec<proc_macro2::TokenStream> {
        nested_fields
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let ty = &n.ty;
                let label = &n.label;
                let base_expr = static_group_base(i, n);
                match &n.array_len {
                    None => {
                        let (src, rename) = if qualify {
                            (
                                quote! { param_infos_static_qualified },
                                quote! {
                                    __info.name = ::truce::params::prefixed_name(
                                        #label,
                                        ::core::option::Option::None,
                                        __info.name,
                                    );
                                },
                            )
                        } else {
                            // As the runtime: only names from an array below.
                            (
                                quote! { param_infos_static },
                                quote! {
                                    if __arr {
                                        __info.name = ::truce::params::prefixed_name(
                                            #label,
                                            ::core::option::Option::None,
                                            __info.name,
                                        );
                                    }
                                },
                            )
                        };
                        quote! {
                            {
                                let __base: u32 = #base_expr;
                                let __under =
                                    <#ty as ::truce::params::Params>::param_infos_under_array();
                                infos.extend(
                                    <#ty as ::truce::params::Params>::#src()
                                        .into_iter()
                                        .zip(__under.into_iter().chain(::core::iter::repeat(false)))
                                        .map(|(mut __info, __arr)| {
                                            let _ = __arr;
                                            __info.id = (__info.id + __base)
                                                & (::truce::params::METER_ID_BASE - 1);
                                            #rename
                                            __info
                                        }),
                                );
                            }
                        }
                    }
                    Some(len) if len.is_empty_literal() => quote! {},
                    Some(len) => {
                        let len = len.tokens();
                        let layout = array_elem_base(n, base_expr, static_elem_count(ty));
                        let prelude = &layout.prelude;
                        let mapped = layout.map_id(&quote! { __info.id });
                        // `take` rather than `0..len`: a const length of 0
                        // would make that a range clippy's deny-by-default
                        // `reversed_empty_ranges` flags in the user's crate.
                        quote! {
                            {
                                #prelude
                                for __i in (0u32..).take(#len) {
                                    infos.extend(
                                        <#ty as ::truce::params::Params>::param_infos_static_qualified()
                                            .into_iter()
                                            .map(|mut __info| {
                                                __info.id = #mapped;
                                                // Match the runtime path's element names
                                                // (`Step 1 Level`, short `Lv 1`), or the
                                                // static table (what VST3 / AU / VST2 /
                                                // AAX register from) would disagree.
                                                __info.name = ::truce::params::prefixed_name(
                                                    #label,
                                                    ::core::option::Option::Some(__i),
                                                    __info.name,
                                                );
                                                __info.short_name =
                                                    ::truce::params::indexed_name(__info.short_name, __i);
                                                __info
                                            }),
                                    );
                                }
                            }
                        }
                    }
                }
            })
            .collect()
    };
    let static_body = |calls: &[proc_macro2::TokenStream]| {
        if nested_fields.is_empty() {
            quote! { vec![#(#own_info_literals),*] }
        } else {
            quote! {
                {
                    let mut infos: Vec<::truce::params::ParamInfo> = vec![#(#own_info_literals),*];
                    #(#calls)*
                    infos
                }
            }
        }
    };
    let static_infos_body = static_body(&gen_nested_static_calls(false));
    let static_infos_qualified_body = static_body(&gen_nested_static_calls(true));
    // Which of `param_infos_static()`'s entries sit under a `#[nested]`
    // array (array-qualified names): a parent single group prefixes its
    // label onto exactly those (see `gen_infos_appends`).
    let own_param_count = param_fields.len();
    let under_array_parts: Vec<proc_macro2::TokenStream> = nested_fields
        .iter()
        .map(|n| {
            let ty = &n.ty;
            match &n.array_len {
                None => quote! {
                    __v.extend(<#ty as ::truce::params::Params>::param_infos_under_array());
                },
                Some(len) => {
                    let len = len.tokens();
                    quote! {
                        __v.extend(::core::iter::repeat_n(
                            true,
                            #len * <#ty as ::truce::params::Params>::param_infos_static_qualified().len(),
                        ));
                    }
                }
            }
        })
        .collect();
    let any_under_array_terms: Vec<proc_macro2::TokenStream> = nested_fields
        .iter()
        .map(|n| {
            let ty = &n.ty;
            if n.array_len.is_some() {
                quote! { true }
            } else {
                quote! { <#ty as ::truce::params::Params>::param_infos_any_under_array() }
            }
        })
        .collect();
    let under_array_impl = if nested_fields.is_empty() {
        quote! {}
    } else {
        quote! {
            fn param_infos_any_under_array() -> bool
            where
                Self: ::std::marker::Sized,
            {
                false #(|| #any_under_array_terms)*
            }

            fn param_infos_under_array() -> Vec<bool>
            where
                Self: ::std::marker::Sized,
            {
                static FLAGS: ::std::sync::LazyLock<Vec<bool>> = ::std::sync::LazyLock::new(|| {
                    let mut __v = vec![false; #own_param_count];
                    #(#under_array_parts)*
                    __v
                });
                FLAGS.clone()
            }
        }
    };
    let qualified_static_impl = if nested_fields.is_empty() {
        quote! {}
    } else {
        quote! {
            fn param_infos_static_qualified() -> Vec<::truce::params::ParamInfo>
            where
                Self: ::std::marker::Sized,
            {
                static INFOS: ::std::sync::LazyLock<Vec<::truce::params::ParamInfo>> =
                    ::std::sync::LazyLock::new(|| #static_infos_qualified_body);
                INFOS.clone()
            }
        }
    };
    let param_infos_static_impl = quote! {
        fn param_infos_static() -> Vec<::truce::params::ParamInfo>
        where
            Self: ::std::marker::Sized,
        {
            // `LazyLock` so the first call computes the metadata and
            // every later registration reads the cache. `clone()` is
            // a single Vec allocation - cheap relative to the avoided
            // plugin construction. (`ParamInfo` is `Clone`.)
            static INFOS: ::std::sync::LazyLock<Vec<::truce::params::ParamInfo>> =
                ::std::sync::LazyLock::new(|| #static_infos_body);
            INFOS.clone()
        }

        #qualified_static_impl

        #under_array_impl
    };

    // --- meter_ids ---
    let own_meter_ids: Vec<_> = meter_fields
        .iter()
        .map(|m| {
            let ident = &m.ident;
            quote! { self.#ident.id() }
        })
        .collect();
    let meter_ids_expr = if nested_fields.is_empty() {
        quote! { vec![#(#own_meter_ids),*] }
    } else {
        let extends = nested_stmt(&|i| quote! { ids.extend(#i.meter_ids()); });
        quote! {
            let mut ids = vec![#(#own_meter_ids),*];
            #(#extends)*
            ids
        }
    };

    // --- get_plain ---
    let get_plain_arms: Vec<_> = param_fields.iter().map(|f| {
        let ident = &f.ident;
        match f.kind {
            ParamKind::Float => quote! { x if x == self.#ident.id() => Some(self.#ident.raw_target()), },
            // `i64 as f64` is precision-lossy by spec (mantissa 53 < 63);
            // no `From<i64> for f64` exists, so the cast is the idiom.
            ParamKind::Int => quote! { x if x == self.#ident.id() => {
                #[allow(clippy::cast_precision_loss)]
                let v = self.#ident.value() as f64;
                Some(v)
            }, },
            ParamKind::Bool => quote! { x if x == self.#ident.id() => Some(if self.#ident.value() { 1.0 } else { 0.0 }), },
            // `u32 → f64` is lossless (u32::MAX < 2^53); use `From` for
            // consistency with the rest of the derive output.
            ParamKind::Enum => quote! { x if x == self.#ident.id() => Some(f64::from(self.#ident.index())), },
        }
    }).collect();

    let get_plain_fallthrough = if nested_fields.is_empty() {
        quote! { _ => None, }
    } else {
        let probes =
            nested_stmt(&|i| quote! { if let Some(v) = #i.get_plain(id) { return Some(v); } });
        quote! {
            _ => {
                #(#probes)*
                None
            }
        }
    };

    // --- get_normalized ---
    //
    // Per-id match arms reach into the matching param's `info.range`
    // and call `normalize` / `denormalize` directly. Dispatching
    // through `self.param_infos()` would allocate a `Vec<ParamInfo>`
    // on every host-driven `set_normalized` / `get_normalized` round
    // trip and every `EditorBridge` paint frame.
    let get_normalized_arms: Vec<_> = param_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            let plain_expr = match f.kind {
                ParamKind::Float => quote! { self.#ident.raw_target() },
                // i64 → f64 has no `From`; `as` with an explicit
                // allow is the idiom.
                ParamKind::Int => quote! {{
                    #[allow(clippy::cast_precision_loss)]
                    let v = self.#ident.value() as f64;
                    v
                }},
                ParamKind::Bool => quote! { if self.#ident.value() { 1.0 } else { 0.0 } },
                // u32 → f64 is lossless: use `From`.
                ParamKind::Enum => quote! { f64::from(self.#ident.index()) },
            };
            quote! {
                x if x == self.#ident.id() => Some(self.#ident.info.range.normalize(#plain_expr)),
            }
        })
        .collect();

    let get_normalized_fallthrough = if nested_fields.is_empty() {
        quote! { _ => None, }
    } else {
        let probes =
            nested_stmt(&|i| quote! { if let Some(v) = #i.get_normalized(id) { return Some(v); } });
        quote! {
            _ => {
                #(#probes)*
                None
            }
        }
    };

    // --- set_plain ---
    let set_plain_arms: Vec<_> = param_fields.iter().map(|f| {
        let ident = &f.ident;
        match f.kind {
            ParamKind::Float => quote! { x if x == self.#ident.id() => self.#ident.set_value(value), },
            ParamKind::Bool => quote! { x if x == self.#ident.id() => self.#ident.set_value(value > 0.5), },
            ParamKind::Int => quote! { x if x == self.#ident.id() => self.#ident.set_value(value.round() as i64), },
            ParamKind::Enum => quote! { x if x == self.#ident.id() => self.#ident.set_index(value.round() as u32), },
        }
    }).collect();

    let set_plain_fallthrough = if nested_fields.is_empty() {
        quote! { _ => {} }
    } else {
        let sets = nested_stmt(&|i| quote! { #i.set_plain(id, value); });
        quote! {
            _ => {
                #(#sets)*
            }
        }
    };

    // --- set_normalized ---
    //
    // Per-id arms denormalize through the matching param's range, then
    // commit through the kind-specific atomic write. Same allocation
    // motivation as `get_normalized` above.
    let set_normalized_arms: Vec<_> = param_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            let commit = match f.kind {
                ParamKind::Float => quote! { self.#ident.set_value(plain) },
                ParamKind::Bool => quote! { self.#ident.set_value(plain > 0.5) },
                ParamKind::Int => quote! { self.#ident.set_value(plain.round() as i64) },
                ParamKind::Enum => quote! { self.#ident.set_index(plain.round() as u32) },
            };
            quote! {
                x if x == self.#ident.id() => {
                    let plain = self.#ident.info.range.denormalize(value);
                    #commit;
                }
            }
        })
        .collect();

    let set_normalized_fallthrough = if nested_fields.is_empty() {
        quote! { _ => {} }
    } else {
        let sets = nested_stmt(&|i| quote! { #i.set_normalized(id, value); });
        quote! {
            _ => {
                #(#sets)*
            }
        }
    };

    // --- format_value ---
    let format_value_arms: Vec<_> = param_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            if let Some(ref fmt_fn) = f.attrs.format_fn {
                let fmt_ident = syn::Ident::new(fmt_fn, ident.span());
                quote! { x if x == self.#ident.id() => Some(self.#fmt_ident(value)), }
            } else {
                match f.kind {
                    ParamKind::Bool => quote! {
                        x if x == self.#ident.id() => {
                            Some(if value > 0.5 { "On".to_string() } else { "Off".to_string() })
                        }
                    },
                    ParamKind::Enum => {
                        let enum_ty = f
                            .enum_type
                            .as_ref()
                            .expect("ParamKind::Enum field must have enum_type populated");
                        quote! {
                            x if x == self.#ident.id() => {
                                Some(::truce::params::EnumParam::<#enum_ty>::format_by_index(value))
                            }
                        }
                    }
                    _ => quote! {
                        x if x == self.#ident.id() => {
                            Some(::truce::params::format_param_value(&self.#ident.info, value))
                        }
                    },
                }
            }
        })
        .collect();

    let format_fallthrough = if nested_fields.is_empty() {
        quote! { _ => None, }
    } else {
        let probes = nested_stmt(
            &|i| quote! { if let Some(v) = #i.format_value(id, value) { return Some(v); } },
        );
        quote! {
            _ => {
                #(#probes)*
                None
            }
        }
    };

    // --- parse_value ---
    let parse_value_arms: Vec<_> = param_fields
        .iter()
        .filter_map(|f| {
            let parse_fn = f.attrs.parse_fn.as_ref()?;
            let ident = &f.ident;
            let parse_ident = syn::Ident::new(parse_fn, ident.span());
            Some(quote! { x if x == self.#ident.id() => self.#parse_ident(text), })
        })
        .collect();

    let parse_value_impl = if parse_value_arms.is_empty() && nested_fields.is_empty() {
        quote! { None }
    } else {
        let nested_parse = if nested_fields.is_empty() {
            quote! { _ => None, }
        } else {
            let probes = nested_stmt(
                &|i| quote! { if let Some(v) = #i.parse_value(id, text) { return Some(v); } },
            );
            quote! {
                _ => {
                    #(#probes)*
                    None
                }
            }
        };
        quote! {
            match id {
                #(#parse_value_arms)*
                #nested_parse
            }
        }
    };

    // --- snap_smoothers ---
    let snap_stmts: Vec<_> = param_fields
        .iter()
        .filter(|f| f.kind == ParamKind::Float)
        .map(|f| {
            let ident = &f.ident;
            quote! { self.#ident.smoother.snap(self.#ident.raw_target()); }
        })
        .collect();

    // --- set_sample_rate ---
    let sr_stmts: Vec<_> = param_fields
        .iter()
        .filter(|f| f.kind == ParamKind::Float)
        .map(|f| {
            let ident = &f.ident;
            quote! { self.#ident.smoother.set_sample_rate(sample_rate); }
        })
        .collect();

    // --- collect_values ---
    let collect_ids: Vec<_> = param_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            quote! { self.#ident.id() }
        })
        .collect();

    // Nested delegation for the trait methods that fan out unconditionally.
    let nested_snap = nested_stmt(&|i| quote! { #i.snap_smoothers(); });
    let nested_sr = nested_stmt(&|i| quote! { #i.set_sample_rate(sample_rate); });
    let nested_collect = nested_stmt(&|i| {
        quote! {
            let (nids, nvals) = #i.collect_values();
            ids.extend(nids);
            values.extend(nvals);
        }
    });

    // --- Generate new() ---
    let new_impl = if generate_new {
        let param_inits: Vec<_> = param_fields
            .iter()
            .map(|f| {
                let ident = &f.ident;
                let constructor = gen_field_constructor(f);
                quote! { #ident: #constructor }
            })
            .collect();

        let nested_inits: Vec<_> = nested_fields
            .iter()
            .map(|f| {
                let ident = &f.ident;
                if f.array_len.is_some() {
                    // `[T; N]: Default` only exists for `N <= 32` (and fails
                    // with an unhelpful trait error past that), so build each
                    // element explicitly - `from_fn` infers `N` from the type.
                    quote! {
                        #ident: ::core::array::from_fn(|_| ::core::default::Default::default())
                    }
                } else {
                    quote! { #ident: ::core::default::Default::default() }
                }
            })
            .collect();

        let meter_inits: Vec<_> = meter_fields
            .iter()
            .map(|m| {
                let ident = &m.ident;
                let id = m.id();
                quote! { #ident: ::truce::params::MeterSlot { id: #id } }
            })
            .collect();

        // `#[skip]` fields aren't parameters - default-construct them
        // so the struct literal is complete. Everything else (ids,
        // infos, state, count) ignores them.
        let skip_inits: Vec<_> = skip_fields
            .iter()
            .map(|ident| quote! { #ident: ::core::default::Default::default() })
            .collect();

        // Rebase each nested group by its base, after construction (the
        // child built itself at its own local ids). The base is explicit
        // or auto-assigned by scheme. An array rebases each element by
        // `array_elem_base` (placed per element by `mix_nested_id`, or contiguous under
        // ordinal), mirroring the static table's layout.
        let offset_stmts: Vec<_> = nested_fields
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let ident = &n.ident;
                let base_expr = if let Some(b) = n.base {
                    quote! { #b }
                } else {
                    match scheme {
                        IdScheme::Ordinal => {
                            let prev = nested_fields[..i].iter().map(|p| {
                                let pid = &p.ident;
                                if p.array_len.is_some() {
                                    quote! {
                                        (me.#pid.iter().map(|__e| ::truce::params::Params::count(__e)).sum::<usize>() as u32)
                                    }
                                } else {
                                    quote! { (::truce::params::Params::count(&me.#pid) as u32) }
                                }
                            });
                            quote! { (#own_count as u32) #(+ #prev)* }
                        }
                        IdScheme::Hash => {
                            let salt = name_hash_id(&n.ident.to_string());
                            quote! { #salt }
                        }
                    }
                };
                match &n.array_len {
                    None => quote! { me.#ident.offset_ids(#base_expr); },
                    Some(len) if len.is_empty_literal() => quote! {},
                    Some(_) => {
                        let layout = array_elem_base(
                            n,
                            base_expr,
                            quote! {
                                me.#ident
                                    .first()
                                    .map_or(0, |__e| ::truce::params::Params::count(__e) as u32)
                            },
                        );
                        let prelude = &layout.prelude;
                        let rebase = layout.rebase(&quote! { __elem });
                        quote! {
                            {
                                #prelude
                                for (__i, __elem) in (0u32..).zip(&mut me.#ident) {
                                    #rebase
                                }
                            }
                        }
                    }
                }
            })
            .collect();
        let me_binding = if nested_fields.is_empty() {
            quote! { let me }
        } else {
            quote! { let mut me }
        };

        quote! {
            impl #struct_name {
                pub fn new() -> Self {
                    #me_binding = Self {
                        #(#param_inits,)*
                        #(#nested_inits,)*
                        #(#meter_inits,)*
                        #(#skip_inits,)*
                    };
                    #(#offset_stmts)*
                    // The per-struct compile-time ID check can't see
                    // across nested types; a parent id matching a
                    // (rebased) nested id would silently corrupt state
                    // round-trip. Surface it as a construction panic.
                    <Self as ::truce::params::Params>::assert_no_id_collisions(&me);
                    me
                }
            }

            impl Default for #struct_name {
                fn default() -> Self {
                    Self::new()
                }
            }
        }
    } else {
        quote! {}
    };

    // Fold `id_base` into every parameter id in this subtree: own
    // params directly, nested groups by recursing with the same base
    // (their own local spans were already applied at construction).
    // The fold is `(id + base) & (METER_ID_BASE - 1)` - additive so the
    // ordinal scheme's contiguous ranges are preserved exactly (sums
    // stay well under `METER_ID_BASE`), masked so the hash scheme's
    // wide ids and salts wrap back into the param range. Meters keep
    // their dedicated id range and aren't shifted. Always emitted so a
    // parent can rebase any nested child, leaf or not.
    let own_param_idents: Vec<_> = param_fields.iter().map(|f| &f.ident).collect();
    let nested_offset_recurse: Vec<_> = nested_fields
        .iter()
        .map(|n| {
            let ident = &n.ident;
            if n.array_len.is_some() {
                quote! { for __n in &mut self.#ident { __n.offset_ids(id_base); } }
            } else {
                quote! { self.#ident.offset_ids(id_base); }
            }
        })
        .collect();
    // `remix_ids`: what a parent's hash-scheme `#[nested]` array applies to
    // each element - every leaf id in this subtree (own params, and nested
    // groups already rebased by their own bases) goes through
    // `mix_nested_id` with the element's salt, matching the static table.
    let nested_remix_recurse: Vec<_> = nested_fields
        .iter()
        .map(|n| {
            let ident = &n.ident;
            if n.array_len.is_some() {
                quote! { for __n in &mut self.#ident { __n.remix_ids(salt); } }
            } else {
                quote! { self.#ident.remix_ids(salt); }
            }
        })
        .collect();
    let offset_ids_impl = quote! {
        impl #struct_name {
            #[doc(hidden)]
            pub fn offset_ids(&mut self, id_base: u32) {
                #(self.#own_param_idents.info.id =
                    (self.#own_param_idents.info.id + id_base)
                        & (::truce::params::METER_ID_BASE - 1);)*
                #(#nested_offset_recurse)*
            }

            #[doc(hidden)]
            pub fn remix_ids(&mut self, salt: u64) {
                #(self.#own_param_idents.info.id =
                    ::truce::params::mix_nested_id(self.#own_param_idents.info.id, salt);)*
                #(#nested_remix_recurse)*
            }
        }
    };

    // For each `#[nested] f: [T; N]`, a static id resolver so element
    // params are addressable without a live instance:
    // `MyParams::f_id(i, TParamId::X)`. Mirrors the static table's
    // layout exactly (`array_elem_base` + local), so the id it returns
    // is the one the running plugin exposes.
    let nested_array_helpers: Vec<proc_macro2::TokenStream> = nested_fields
        .iter()
        .enumerate()
        // `[T; 0]` has no element to address.
        .filter(|(_, n)| {
            n.array_len
                .as_ref()
                .is_some_and(|len| !len.is_empty_literal())
        })
        .map(|(i, n)| {
            let ty = &n.ty;
            let array_len = n.array_len.as_ref().expect("filtered to array fields");
            let len = array_len.tokens();
            let len_doc = array_len.display();
            let base_expr = static_group_base(i, n);
            let fn_name = syn::Ident::new(&format!("{}_id", n.ident.unraw()), n.ident.span());
            let layout = array_elem_base(n, base_expr, static_elem_count(ty));
            let prelude = layout.prelude.clone();
            let mapped = layout.map_id(&quote! { sub.into() });
            // Ordinal needs element counts from `param_infos_static()` (a
            // `Vec` clone each); compute the layout once and cache it so
            // later calls are a load. Hash bases are a const table already.
            let (prelude, alloc_note) = if scheme == IdScheme::Hash {
                (
                    prelude,
                    "Allocation-free; safe to call on the audio thread.",
                )
            } else {
                (
                    quote! {
                        static __LAYOUT: ::std::sync::LazyLock<(u32, u32)> =
                            ::std::sync::LazyLock::new(|| {
                                #prelude
                                (__group_base, __c)
                            });
                        let (__group_base, __c) = *__LAYOUT;
                    },
                    "The first call computes and caches the layout (allocating once); \
                     later calls are allocation-free. To use it on the audio thread, call \
                     it once beforehand (e.g. at plugin construction).",
                )
            };
            let doc = format!(
                "Parameter id of element `index`'s `sub` param in the `{field}` array, in \
                 `{struct_name}`'s own id space.\n\n\
                 That's the id hosts see when `{struct_name}` is the plug-in's root params. \
                 When `{struct_name}` is itself `#[nested]` in another struct, the parent \
                 folds its own layout on top (a group base, or an array element's salt), so \
                 this is not the host-facing id - read the live param's `id()` instead.\n\n\
                 {alloc_note}\n\n\
                 # Panics\n\n\
                 If `index >= {len_doc}` (the array length).",
                field = n.ident,
            );
            let oob_field = n.ident.to_string();
            quote! {
                impl #struct_name {
                    #[doc = #doc]
                    #[must_use]
                    // `index` is bounded by the array length (small); the
                    // cast cannot truncate in practice.
                    #[allow(clippy::cast_possible_truncation)]
                    pub fn #fn_name(index: usize, sub: impl ::core::convert::Into<u32>) -> u32 {
                        assert!(
                            index < #len,
                            "{}: index {} out of bounds for array of length {}",
                            #oob_field,
                            index,
                            #len,
                        );
                        #prelude
                        let __i = index as u32;
                        #mapped
                    }
                }
            }
        })
        .collect();

    // --- Generate ParamId enum (includes both params and meters) ---
    let param_id_enum = if !param_fields.is_empty() || !meter_fields.is_empty() {
        let enum_name = syn::Ident::new(&format!("{struct_name}ParamId"), struct_name.span());

        let param_variants: Vec<_> = param_fields
            .iter()
            .map(|f| {
                let variant = snake_to_pascal(&f.ident);
                let id_lit = proc_macro2::Literal::u32_unsuffixed(f.id());
                quote! { #variant = #id_lit }
            })
            .collect();

        let meter_variants: Vec<_> = meter_fields
            .iter()
            .map(|m| {
                let variant = snake_to_pascal(&m.ident);
                let id_lit = proc_macro2::Literal::u32_unsuffixed(m.id());
                quote! { #variant = #id_lit }
            })
            .collect();

        let variants: Vec<_> = param_variants
            .iter()
            .chain(meter_variants.iter())
            .cloned()
            .collect();

        let from_u32_arms: Vec<_> = param_fields
            .iter()
            .map(|f| {
                let variant = snake_to_pascal(&f.ident);
                let id_lit = proc_macro2::Literal::u32_unsuffixed(f.id());
                quote! { #id_lit => Some(#enum_name::#variant) }
            })
            .chain(meter_fields.iter().map(|m| {
                let variant = snake_to_pascal(&m.ident);
                let id_lit = proc_macro2::Literal::u32_unsuffixed(m.id());
                quote! { #id_lit => Some(#enum_name::#variant) }
            }))
            .collect();

        quote! {
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
            #[repr(u32)]
            pub enum #enum_name {
                #(#variants,)*
            }

            impl #enum_name {
                pub const fn as_u32(self) -> u32 {
                    self as u32
                }

                pub fn from_u32(id: u32) -> Option<Self> {
                    match id {
                        #(#from_u32_arms,)*
                        _ => None,
                    }
                }
            }

            impl From<#enum_name> for u32 {
                fn from(id: #enum_name) -> u32 {
                    id as u32
                }
            }
        }
    } else {
        quote! {}
    };

    // Surface every `compile_error!` collected by `parse_param_attrs`
    // (unknown keys, wrong literal kinds, malformed `default = ...`).
    // Emitted alongside the impl rather than instead of it so the
    // diagnostics are precise; downstream type errors from a malformed
    // attribute aren't masked by a missing `Params` impl.
    let attr_errors: Vec<proc_macro2::TokenStream> = param_fields
        .iter()
        .flat_map(|f| f.attrs.errors.iter().cloned())
        .chain(nested_type_errors.iter().cloned())
        .collect();

    // Compile-time `min < max` / default-in-range checks for params whose
    // range or default is a const (the expansion-time checks need literal
    // values). Evaluated by rustc in const context - still a build error.
    let const_range_asserts: Vec<proc_macro2::TokenStream> = param_fields
        .iter()
        .filter_map(gen_const_range_assert)
        .collect();

    // `#[persist]` codegen. The blob is a self-delimiting keyed list so
    // fields can be added / removed / reordered without breaking older
    // saves: a `u32` count, then per entry a `String` key and a
    // `u32`-length-prefixed value. Own `#[persist]` fields and `#[nested]`
    // sub-params share one list; a nested entry's value is that
    // sub-struct's own `serialize_persist` blob, so it recurses. Each
    // array element is its own keyed entry (`field[i]`) so loads route
    // back to the matching element.
    //
    // One keyed entry: the key, a length prefix, then what `write`
    // appends.
    let write_entry = |key: proc_macro2::TokenStream, write: proc_macro2::TokenStream| {
        quote! {
            <::std::string::String as ::truce::core::custom_state::StateField>::write_field(
                &#key, &mut __buf,
            );
            let __start = __buf.len();
            __buf.extend_from_slice(&0u32.to_le_bytes());
            #write
            #[allow(clippy::cast_possible_truncation)]
            let __len = (__buf.len() - __start - 4) as u32;
            __buf[__start..__start + 4].copy_from_slice(&__len.to_le_bytes());
        }
    };
    let persist_write_stmts: Vec<proc_macro2::TokenStream> = persist_fields
        .iter()
        .map(|(ident, key)| {
            write_entry(
                quote! { #key.to_string() },
                quote! {
                    ::truce::core::custom_state::PersistField::persist_write(&self.#ident, &mut __buf);
                },
            )
        })
        .chain(nested_fields.iter().map(|n| {
            let ident = &n.ident;
            let name = ident.to_string();
            if n.array_len.is_some() {
                let entry = write_entry(
                    quote! { ::std::format!("{}[{}]", #name, __i) },
                    quote! { __buf.extend_from_slice(&__e.serialize_persist()); },
                );
                quote! {
                    for (__i, __e) in self.#ident.iter().enumerate() {
                        #entry
                    }
                }
            } else {
                write_entry(
                    quote! { #name.to_string() },
                    quote! { __buf.extend_from_slice(&self.#ident.serialize_persist()); },
                )
            }
        }))
        .collect();

    let persist_read_arms: Vec<proc_macro2::TokenStream> = persist_fields
        .iter()
        .map(|(ident, key)| {
            quote! {
                #key => ::truce::core::custom_state::PersistField::persist_read(
                    &self.#ident,
                    &mut ::truce::core::custom_state::StateCursor::new(__value),
                ),
            }
        })
        .chain(
            nested_fields
                .iter()
                .filter(|n| n.array_len.is_none())
                .map(|n| {
                    let ident = &n.ident;
                    let key = ident.to_string();
                    quote! { #key => self.#ident.load_persist(__value), }
                }),
        )
        .collect();
    // An array element's key is `field[i]`; route it back to element `i`,
    // ignoring an index past the array's end.
    let persist_read_array_elems: Vec<proc_macro2::TokenStream> = nested_fields
        .iter()
        .filter(|n| n.array_len.is_some())
        .map(|n| {
            let ident = &n.ident;
            let prefix = format!("{ident}[");
            quote! {
                if let ::core::option::Option::Some(__e) = __key
                    .strip_prefix(#prefix)
                    .and_then(|__r| __r.strip_suffix(']'))
                    .and_then(|__r| __r.parse::<usize>().ok())
                    .and_then(|__ix| self.#ident.get(__ix))
                {
                    __e.load_persist(__value);
                    continue;
                }
            }
        })
        .collect();

    // Entries written: one per `#[persist]` field and single group, one
    // per array element.
    let persist_single_count = persist_fields.len()
        + nested_fields
            .iter()
            .filter(|n| n.array_len.is_none())
            .count();
    let persist_array_lens = nested_fields
        .iter()
        .filter_map(|n| n.array_len.as_ref().map(ArrayLen::tokens));
    let persist_count = quote! {
        u32::try_from(#persist_single_count #(+ #persist_array_lens)*).unwrap_or(u32::MAX)
    };

    // Nothing to carry: leave the empty-`Vec` trait default so a plugin
    // without persisted config adds no bytes to its saved state.
    let persist_impl = if persist_fields.is_empty() && nested_idents.is_empty() {
        quote! {}
    } else {
        quote! {
        fn serialize_persist(&self) -> ::std::vec::Vec<u8> {
            let mut __buf: ::std::vec::Vec<u8> = ::std::vec::Vec::new();
            let __count: u32 = #persist_count;
            <u32 as ::truce::core::custom_state::StateField>::write_field(&__count, &mut __buf);
            #(#persist_write_stmts)*
            __buf
        }

        fn load_persist(&self, __data: &[u8]) {
            let mut __cursor = ::truce::core::custom_state::StateCursor::new(__data);
            let ::core::option::Option::Some(__count) =
                <u32 as ::truce::core::custom_state::StateField>::read_field(&mut __cursor)
            else {
                return;
            };
            for _ in 0..__count {
                let ::core::option::Option::Some(__key) =
                    <::std::string::String as ::truce::core::custom_state::StateField>::read_field(&mut __cursor)
                else {
                    return;
                };
                let ::core::option::Option::Some(__len_bytes) = __cursor.read_bytes(4) else {
                    return;
                };
                let __len = u32::from_le_bytes(
                    __len_bytes.try_into().expect("read_bytes(4) yields 4 bytes"),
                ) as usize;
                let ::core::option::Option::Some(__value) = __cursor.read_bytes(__len) else {
                    return;
                };
                #(#persist_read_array_elems)*
                match __key.as_str() {
                    #(#persist_read_arms)*
                    _ => {}
                }
            }
        }
        }
    };

    let expanded = quote! {
        #(#attr_errors)*

        #(#const_range_asserts)*

        #new_impl

        #offset_ids_impl

        #(#nested_array_helpers)*

        #param_id_enum

        impl ::truce::params::__private::Sealed for #struct_name {}

        impl ::truce::params::Params for #struct_name {
            fn param_infos(&self) -> Vec<::truce::params::ParamInfo> {
                #infos_expr
            }

            #append_infos_impl

            #param_infos_static_impl

            fn count(&self) -> usize {
                #count_expr
            }

            fn meter_ids(&self) -> Vec<u32> {
                #meter_ids_expr
            }

            fn get_normalized(&self, id: u32) -> Option<f64> {
                match id {
                    #(#get_normalized_arms)*
                    #get_normalized_fallthrough
                }
            }

            fn set_normalized(&self, id: u32, value: f64) {
                match id {
                    #(#set_normalized_arms)*
                    #set_normalized_fallthrough
                }
            }

            fn get_plain(&self, id: u32) -> Option<f64> {
                match id {
                    #(#get_plain_arms)*
                    #get_plain_fallthrough
                }
            }

            fn set_plain(&self, id: u32, value: f64) {
                match id {
                    #(#set_plain_arms)*
                    #set_plain_fallthrough
                }
            }

            fn format_value(&self, id: u32, value: f64) -> Option<String> {
                match id {
                    #(#format_value_arms)*
                    #format_fallthrough
                }
            }

            fn parse_value(&self, id: u32, text: &str) -> Option<f64> {
                #parse_value_impl
            }

            fn snap_smoothers(&self) {
                #(#snap_stmts)*
                #(#nested_snap)*
            }

            fn set_sample_rate(&self, sample_rate: f64) {
                #(#sr_stmts)*
                #(#nested_sr)*
            }

            fn collect_values(&self) -> (Vec<u32>, Vec<f64>) {
                let mut ids: Vec<u32> = vec![#(#collect_ids),*];
                let mut values: Vec<f64> = ids
                    .iter()
                    .map(|id| self.get_plain(*id).expect("id was emitted by #[derive(Params)] and so must resolve"))
                    .collect();
                #(#nested_collect)*
                (ids, values)
            }

            fn restore_values(&self, values: &[(u32, f64)]) {
                for (id, value) in values {
                    self.set_plain(*id, *value);
                }
            }

            #persist_impl
        }
    };

    expanded.into()
}

/// Convert a `snake_case` field name to a `PascalCase` enum variant ident.
///
/// Handles the awkward edge cases the original `split('_').map(...)` form
/// would silently produce nonsense for:
///
/// - **Raw idents** (`r#type`): the `r#` prefix is stripped via
///   `Ident::unraw()` rather than string-prefix matching, so callers
///   don't need to know whether `syn` rendered the ident raw.
/// - **Leading digit after underscore strip** (`_3band` → `"3band"`):
///   `split('_')` drops the leading `_`, leaving a fragment that can't
///   start an enum variant. The guard prepends `_` to produce
///   `"_3band"`. (Pure `r#3band` is unreachable - `Ident::new_raw`
///   rejects digit-first idents - but `_3band` is a legal Rust ident
///   and is the case the test actually exercises.)
/// - **All-non-alphanumeric** (`__`, `_`): `Ident::new("", span)` would
///   panic, so we fall back to `_` as a single-char placeholder. The
///   user already wrote a degenerate field name; the variant is still a
///   valid (if ugly) ident, surfacing the cause in compile errors.
fn snake_to_pascal(ident: &syn::Ident) -> syn::Ident {
    let raw = ident.unraw().to_string();
    let mut pascal: String = raw
        .split('_')
        .filter(|w| !w.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if pascal.is_empty() {
        pascal.push('_');
    } else if pascal.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        pascal.insert(0, '_');
    }
    syn::Ident::new(&pascal, ident.span())
}

// ============================================================================
// ParamEnum derive macro
// ============================================================================

/// Derive `ParamEnum` for a C-like enum.
///
/// Generates `Clone`, `Copy`, `PartialEq`, `Eq`, and all 5 `ParamEnum`
/// methods: `from_index`, `to_index`, `name`, `variant_count`, and
/// `variant_names`.
///
/// Display names default to the variant identifier. Use `#[name = "..."]`
/// on a variant to override:
///
/// ```ignore
/// #[derive(ParamEnum)]
/// pub enum ArpPattern {
///     Up,
///     Down,
///     #[name = "Up/Down"]
///     UpDown,
///     Random,
/// }
/// ```
/// # Panics
///
/// Panics if `syn` fails to parse the input token stream - same
/// "rustc-already-rejected" condition as [`derive_params`].
#[proc_macro_derive(ParamEnum, attributes(name))]
#[allow(clippy::too_many_lines)]
pub fn derive_param_enum(input: TokenStream) -> TokenStream {
    let ast: DeriveInput = syn::parse(input).expect("Failed to parse input for ParamEnum derive");
    let enum_name = &ast.ident;

    let variants = match &ast.data {
        Data::Enum(data) => &data.variants,
        _ => {
            return syn::Error::new_spanned(&ast, "ParamEnum can only be derived on enums")
                .to_compile_error()
                .into();
        }
    };

    // Ensure all variants are unit variants (no fields)
    for v in variants {
        if !matches!(v.fields, Fields::Unit) {
            return syn::Error::new_spanned(
                v,
                "ParamEnum variants must be unit variants (no fields)",
            )
            .to_compile_error()
            .into();
        }
    }

    let count = variants.len();

    let variant_idents: Vec<_> = variants.iter().map(|v| &v.ident).collect();

    // Parse #[name = "..."] attributes, falling back to the variant ident
    let variant_names: Vec<String> = variants
        .iter()
        .map(|v| {
            for attr in &v.attrs {
                if attr.path().is_ident("name")
                    && let Ok(syn::MetaNameValue {
                        value:
                            syn::Expr::Lit(syn::ExprLit {
                                lit: Lit::Str(lit), ..
                            }),
                        ..
                    }) = attr.meta.require_name_value()
                {
                    return lit.value();
                }
            }
            v.ident.to_string()
        })
        .collect();

    // Record the variant count + display names so the package-time walk
    // can resolve `EnumParam<#enum_name>` params that carry no explicit
    // `#[param(range = "enum(N)")]`, and a format can label each value.
    // Only knowable here, at the enum's own derive; the params sidecar
    // references it by name.
    meta_sidecar::write_enum_sidecar(enum_name, &variant_names);

    // from_index match arms
    let from_index_arms: Vec<_> = variant_idents
        .iter()
        .enumerate()
        .map(|(i, ident)| {
            quote! { #i => Self::#ident, }
        })
        .collect();
    let first_variant = &variant_idents[0];

    // to_index match arms
    let to_index_arms: Vec<_> = variant_idents
        .iter()
        .enumerate()
        .map(|(i, ident)| {
            quote! { Self::#ident => #i, }
        })
        .collect();

    // name match arms
    let name_arms: Vec<_> = variant_idents
        .iter()
        .zip(variant_names.iter())
        .map(|(ident, name)| {
            quote! { Self::#ident => #name, }
        })
        .collect();

    let name_strs: Vec<_> = variant_names
        .iter()
        .map(std::string::String::as_str)
        .collect();

    let expanded = quote! {
        #[allow(clippy::expl_impl_clone_on_copy)]
        impl Clone for #enum_name {
            fn clone(&self) -> Self { *self }
        }
        impl Copy for #enum_name {}
        impl PartialEq for #enum_name {
            fn eq(&self, other: &Self) -> bool {
                ::truce::params::ParamEnum::to_index(self) == ::truce::params::ParamEnum::to_index(other)
            }
        }
        impl Eq for #enum_name {}

        impl ::truce::params::__private::Sealed for #enum_name {}

        impl ::truce::params::ParamEnum for #enum_name {
            fn from_index(index: usize) -> Self {
                match index {
                    #(#from_index_arms)*
                    _ => Self::#first_variant,
                }
            }

            fn to_index(&self) -> usize {
                match self {
                    #(#to_index_arms)*
                }
            }

            fn name(&self) -> &'static str {
                match self {
                    #(#name_arms)*
                }
            }

            fn variant_count() -> usize {
                #count
            }

            fn variant_names() -> &'static [&'static str] {
                &[#(#name_strs),*]
            }
        }
    };

    expanded.into()
}

// ---------------------------------------------------------------------------
// #[derive(State)] - binary serialization for custom plugin state
// ---------------------------------------------------------------------------

/// Derive binary serialization for a custom state struct.
///
/// The struct must also implement `Default`. The codec is **keyed by
/// field name**, so schema evolution is safe in every direction: adding,
/// removing, and reordering fields all preserve each surviving field's
/// value. A field absent from a blob loads as its `Default`; an unknown
/// stored field is ignored. Two field names that collide under the key
/// hash are a compile error. Pre-keyed blobs still load via a legacy
/// positional path (existing sessions are unaffected).
///
/// Supported field types: `u8`, `u16`, `u32`, `u64`, `i8`, `i16`, `i32`, `i64`,
/// `f32`, `f64`, `bool`, `String`, `Vec<T>`, `Option<T>`, and nested `State` types.
///
/// ```ignore
/// #[derive(State, Default)]
/// pub struct MyState {
///     pub instance_name: String,
///     pub view_mode: u8,
///     pub selected_ids: Vec<u32>,
/// }
/// ```
/// # Panics
///
/// Panics if `syn` fails to parse the input token stream - same
/// "rustc-already-rejected" condition as [`derive_params`].
#[proc_macro_derive(State)]
// One linear pass building the keyed serialize / dual-path deserialize
// codegen; splitting it would scatter the token-stream construction.
#[allow(clippy::too_many_lines)]
pub fn derive_state(input: TokenStream) -> TokenStream {
    let ast: DeriveInput = syn::parse(input).expect("Failed to parse input for State derive");
    let name = &ast.ident;

    let fields = match &ast.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(named) => &named.named,
            _ => {
                return syn::Error::new_spanned(
                    &ast,
                    "State can only be derived on structs with named fields",
                )
                .to_compile_error()
                .into();
            }
        },
        _ => {
            return syn::Error::new_spanned(&ast, "State can only be derived on structs")
                .to_compile_error()
                .into();
        }
    };

    // `fields` is the syn-parsed field list of a single struct; can't
    // overflow u32. truce-derive is a proc-macro crate so it can't
    // pull in `truce_core::cast::len_u32`.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "struct field count is bounded by syn parser limits"
    )]
    let field_count = fields.len() as u32;
    let field_idents: Vec<_> = fields
        .iter()
        .map(|f| {
            f.ident
                .as_ref()
                .expect("Fields::Named guarantees every field carries an ident")
        })
        .collect();

    // Per-field key for the keyed codec (add/remove/reorder-safe). Reject
    // a same-hash pair at compile time so a collision can never silently
    // mis-assign - the exact footgun the keyed format removes.
    let field_hashes: Vec<u32> = field_idents
        .iter()
        .map(|id| state_field_hash(&id.to_string()))
        .collect();
    {
        let mut seen: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        for (id, h) in field_idents.iter().zip(&field_hashes) {
            if let Some(prev) = seen.insert(*h, id.to_string()) {
                let msg = format!(
                    "State field name hash collision between `{prev}` and `{id}` \
                     (hash {h:#010x}); rename one field"
                );
                return syn::Error::new_spanned(&ast, msg).to_compile_error().into();
            }
        }
    }

    // Keyed field frame: `[name_hash:4][value_len:4][value bytes]`. The
    // hash lets the reader match by name regardless of declaration order.
    let write_fields: Vec<_> = field_idents
        .iter()
        .zip(&field_hashes)
        .map(|(ident, hash)| {
            quote! {
                {
                    buf.extend_from_slice(&#hash.to_le_bytes());
                    let field_start = buf.len();
                    buf.extend_from_slice(&0u32.to_le_bytes());
                    ::truce::core::custom_state::StateField::write_field(&self.#ident, buf);
                    let field_len = (buf.len() - field_start - 4) as u32;
                    buf[field_start..field_start + 4].copy_from_slice(&field_len.to_le_bytes());
                }
            }
        })
        .collect();

    // Read arm per field: match the stored key hash, read the value into
    // its slot. Unmatched stored fields (a removed field) fall through the
    // `_` arm and are skipped; declared fields with no match keep their
    // `Default`. This is what makes add / remove / reorder safe.
    let keyed_read_arms: Vec<_> = field_idents
        .iter()
        .zip(&field_hashes)
        .map(|(ident, hash)| {
            quote! {
                #hash => {
                    if let Some(val) =
                        ::truce::core::custom_state::StateField::read_field(&mut cursor)
                    {
                        result.#ident = val;
                    }
                }
            }
        })
        .collect::<Vec<_>>();

    // Legacy positional read (pre-keyed blobs): assign the i-th stored
    // field to the i-th declared field. Kept verbatim so old sessions /
    // presets still load; new saves always use the keyed format above.
    let legacy_read_fields: Vec<_> = field_idents.iter().map(|ident| {
        quote! {
            if field_idx < stored_count {
                // `cursor.read_bytes(4)` returns a 4-byte slice when
                // `Some` (or `None` if the cursor is short). The
                // `try_into` to `[u8; 4]` therefore can't fail when
                // we're inside the `if let Some(_)` arm - but
                // routing through `.ok()` instead of `.unwrap()`
                // keeps the panic path closed for the case where a
                // future change to `read_bytes` relaxes its
                // length-guarantee. Matches the `stored_count` site
                // a few lines down.
                if let Some(len_bytes) = cursor.read_bytes(4)
                    && let Ok(len_arr) = <[u8; 4]>::try_from(len_bytes)
                {
                    let field_len = u32::from_le_bytes(len_arr) as usize;
                    let pos_before = cursor.remaining();
                    if let Some(val) = ::truce::core::custom_state::StateField::read_field(&mut cursor) {
                        result.#ident = val;
                    }
                    let consumed = pos_before - cursor.remaining();
                    if consumed < field_len {
                        let _ = cursor.read_bytes(field_len - consumed);
                    }
                }
                field_idx += 1;
            }
        }
    }).collect();

    let expanded = quote! {
        impl ::truce::core::custom_state::State for #name {
            fn serialize_into(&self, buf: &mut Vec<u8>) {
                buf.clear();
                // Keyed format: a leading magic (`0xFFFFFF00 | version`)
                // that a legacy positional blob's small field-count first
                // word can never be, so `deserialize` distinguishes them.
                buf.extend_from_slice(&0xFFFF_FF01u32.to_le_bytes());
                buf.extend_from_slice(&#field_count.to_le_bytes());
                #(#write_fields)*
            }

            fn deserialize(data: &[u8]) -> Option<Self> {
                let mut cursor = ::truce::core::custom_state::StateCursor::new(data);
                let tag_bytes = cursor.read_bytes(4)?;
                let tag = u32::from_le_bytes(tag_bytes.try_into().ok()?);
                let mut result = Self::default();

                if (tag & 0xFFFF_FF00) == 0xFFFF_FF00 {
                    // Keyed format. The low byte is the frame-layout version.
                    // Field evolution (add / remove / reorder / shrink) stays
                    // on v1 - the per-field hash + length absorbs it - so the
                    // version only bumps for an incompatible change to the
                    // frame layout itself. An unknown version is therefore
                    // something this build can't parse: fail cleanly to
                    // defaults rather than misread a v2 frame as v1.
                    if (tag & 0xFF) != 1 {
                        return None;
                    }
                    // Each field is `[name_hash:4][len:4][value]`; match by
                    // hash, so add / remove / reorder are all safe.
                    let count_bytes = cursor.read_bytes(4)?;
                    // Each keyed field is >= 8 bytes (hash + len), so bound
                    // the count by remaining/8 to reject a hostile count.
                    let stored_count = (u32::from_le_bytes(count_bytes.try_into().ok()?) as usize)
                        .min(cursor.remaining() / 8 + #field_count as usize);
                    let mut kf: usize = 0;
                    while kf < stored_count {
                        let Some(hb) = cursor.read_bytes(4) else { break };
                        let Ok(harr) = <[u8; 4]>::try_from(hb) else { break };
                        let hash = u32::from_le_bytes(harr);
                        let Some(lb) = cursor.read_bytes(4) else { break };
                        let Ok(larr) = <[u8; 4]>::try_from(lb) else { break };
                        let field_len = u32::from_le_bytes(larr) as usize;
                        // Consume exactly this field's bytes from the main
                        // cursor up front, then parse them in a sub-cursor
                        // bounded to `field_len`. A field whose *type* changed
                        // (say u32 -> String) reads a garbage length; bounding
                        // it here makes that fail to Default for this field
                        // alone instead of running into - and corrupting -
                        // every field after it. A short/malformed frame stops
                        // the loop.
                        let Some(field_bytes) = cursor.read_bytes(field_len) else { break };
                        // The read arms below read from `cursor`; shadow it
                        // with the bounded sub-cursor for the match. The allow
                        // covers a zero-field struct, where no arm uses it.
                        #[allow(unused_mut, unused_variables)]
                        let mut cursor =
                            ::truce::core::custom_state::StateCursor::new(field_bytes);
                        match hash {
                            #(#keyed_read_arms)*
                            // Unknown key (a since-removed field): the frame is
                            // already consumed from the main cursor.
                            _ => {}
                        }
                        kf += 1;
                    }
                } else {
                    // Legacy positional format: `tag` is the field count.
                    // Assign the i-th stored field to the i-th declared one
                    // (append-only-safe; the keyed path above supersedes it
                    // for anything saved by this build).
                    let stored_count = (tag as usize)
                        .min(cursor.remaining() / 4 + #field_count as usize);
                    let mut field_idx: usize = 0;
                    #(#legacy_read_fields)*
                    while field_idx < stored_count {
                        if !cursor.skip_field() { break; }
                        field_idx += 1;
                    }
                }
                Some(result)
            }
        }

        // Also usable as a single length-prefixed `StateField`, so a
        // `#[derive(State)]` struct can be a `#[persist]` field's inner
        // type (`RwLock<MyState>`) or nest inside another state struct.
        impl ::truce::core::custom_state::StateField for #name {
            fn write_field(&self, buf: &mut Vec<u8>) {
                let start = buf.len();
                buf.extend_from_slice(&0u32.to_le_bytes());
                let mut inner = Vec::new();
                <Self as ::truce::core::custom_state::State>::serialize_into(self, &mut inner);
                buf.extend_from_slice(&inner);
                let len = (buf.len() - start - 4) as u32;
                buf[start..start + 4].copy_from_slice(&len.to_le_bytes());
            }
            fn read_field(
                cursor: &mut ::truce::core::custom_state::StateCursor,
            ) -> Option<Self> {
                let len_bytes = cursor.read_bytes(4)?;
                let len = u32::from_le_bytes(<[u8; 4]>::try_from(len_bytes).ok()?) as usize;
                let bytes = cursor.read_bytes(len)?;
                <Self as ::truce::core::custom_state::State>::deserialize(bytes)
            }
        }
    };

    expanded.into()
}

#[cfg(test)]
mod snake_to_pascal_tests {
    use super::snake_to_pascal;
    use proc_macro2::Span;

    fn convert(s: &str) -> String {
        // Keywords need raw-ident syntax to round-trip through `syn::Ident`.
        // Idents starting with a digit aren't constructible at all (not
        // even as `Ident::new_raw`); a leading-`_` ident like `_3band`
        // *is* valid and exercises the same branch after `split('_')`
        // strips the underscore.
        let id = if matches!(s, "type" | "fn" | "let" | "match") {
            syn::Ident::new_raw(s, Span::call_site())
        } else {
            syn::Ident::new(s, Span::call_site())
        };
        snake_to_pascal(&id).to_string()
    }

    #[test]
    fn ordinary_snake_case() {
        assert_eq!(convert("gain"), "Gain");
        assert_eq!(convert("low_pass"), "LowPass");
        assert_eq!(convert("multi_word_field"), "MultiWordField");
    }

    #[test]
    fn raw_keyword_ident() {
        assert_eq!(convert("type"), "Type");
    }

    #[test]
    fn leading_digit_prepends_underscore() {
        // `_3band` is a legal Rust ident; `split('_')` strips the leading
        // underscore and the surviving fragment "3band" starts with a
        // digit, which can't begin an enum variant. Guard prepends `_` so
        // the output `_3band` is a valid variant ident.
        assert_eq!(convert("_3band"), "_3band");
    }

    #[test]
    fn all_underscores_falls_back_to_underscore() {
        // `___` would otherwise produce "" → Ident::new("") panic.
        assert_eq!(convert("___"), "_");
    }
}

#[cfg(test)]
mod parse_default_tests {
    use super::parse_default_expr;

    fn eval(src: &str) -> Option<f64> {
        let expr: syn::Expr = syn::parse_str(src).expect("test input must parse as Expr");
        parse_default_expr(&expr)
    }

    #[test]
    fn numeric_literals() {
        assert_eq!(eval("0.5"), Some(0.5));
        assert_eq!(eval("3"), Some(3.0));
        assert_eq!(eval("-1"), Some(-1.0));
        assert_eq!(eval("-0.25"), Some(-0.25));
        assert_eq!(eval("true"), Some(1.0));
        assert_eq!(eval("false"), Some(0.0));
    }

    #[test]
    fn std_f64_const_paths() {
        // All three accepted prefixes resolve to the same value.
        let pi = std::f64::consts::PI;
        assert_eq!(eval("std::f64::consts::PI"), Some(pi));
        assert_eq!(eval("core::f64::consts::PI"), Some(pi));
        assert_eq!(eval("f64::consts::PI"), Some(pi));
        // Negation composes with `Expr::Unary`.
        assert_eq!(eval("-std::f64::consts::PI"), Some(-pi));
        // A handful of others to confirm the table.
        assert_eq!(eval("std::f64::consts::TAU"), Some(std::f64::consts::TAU));
        assert_eq!(
            eval("std::f64::consts::SQRT_2"),
            Some(std::f64::consts::SQRT_2)
        );
        assert_eq!(
            eval("std::f64::consts::FRAC_PI_2"),
            Some(std::f64::consts::FRAC_PI_2)
        );
        assert_eq!(eval("std::f64::consts::LN_2"), Some(std::f64::consts::LN_2));
    }

    #[test]
    fn rejected_shapes() {
        // Unknown const ident under an accepted prefix.
        assert_eq!(eval("std::f64::consts::DOES_NOT_EXIST"), None);
        // Bare ident: ambiguous with crate-local consts, so not accepted.
        assert_eq!(eval("PI"), None);
        // Arbitrary crate path.
        assert_eq!(eval("crate::FOO"), None);
        // `f32::consts::*` is out of scope - the macro embeds `f64`.
        assert_eq!(eval("std::f32::consts::PI"), None);
        // Function calls and arithmetic expressions are not const-evaluated.
        assert_eq!(eval("some_fn()"), None);
        assert_eq!(eval("1 + 2"), None);
    }
}

#[cfg(test)]
mod f64_slot_tests {
    use super::num_slot_f64;

    #[test]
    fn finite_literals_are_literals() {
        assert_eq!(num_slot_f64("1.5").unwrap().lit, Some(1.5));
        assert_eq!(num_slot_f64(" -20 ").unwrap().lit, Some(-20.0));
    }

    #[test]
    fn inf_and_nan_names_are_consts() {
        for name in ["INF", "NAN", "INFINITY", "inf", "-INF", "nan"] {
            let slot = num_slot_f64(name).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(slot.lit, None, "{name} must be a const expr");
        }
    }

    #[test]
    fn integer_slots_reject_non_integer_literals() {
        use super::{num_slot_i64, num_slot_usize};
        assert_eq!(
            num_slot_i64("1.5").err().unwrap(),
            "`1.5` is not an integer"
        );
        assert_eq!(
            num_slot_usize("-1").err().unwrap(),
            "`-1` is not a non-negative integer"
        );
        assert_eq!(
            num_slot_i64("1e3").err().unwrap(),
            "`1e3` is not an integer"
        );
        assert_eq!(
            num_slot_i64("99999999999999999999").err().unwrap(),
            "`99999999999999999999` is out of range"
        );
        assert_eq!(
            num_slot_i64("-99999999999999999999").err().unwrap(),
            "`-99999999999999999999` is out of range"
        );
        assert_eq!(num_slot_i64("-3").unwrap().lit, Some(-3));
        // Consts, literal-only expressions and non-decimal literals stay
        // const expressions.
        assert_eq!(num_slot_i64("MAX_STEPS").unwrap().lit, None);
        assert_eq!(num_slot_i64("16-1").unwrap().lit, None);
        assert_eq!(num_slot_i64("--1").unwrap().lit, None);
        assert_eq!(num_slot_usize("2+1").unwrap().lit, None);
        assert_eq!(num_slot_usize("0x10").unwrap().lit, None);
    }

    #[test]
    fn overflowing_literals_are_rejected() {
        for lit in ["1e999", "-1e999", "+1e400", ".1e999"] {
            assert!(num_slot_f64(lit).is_err(), "{lit} must not pass as a const");
        }
    }
}
