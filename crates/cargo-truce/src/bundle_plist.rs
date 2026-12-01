//! `Info.plist` contents for the macOS plug-in bundles: CLAP, VST3,
//! VST2, AAX and AU v2.
//!
//! Shared by the packaging (`package/stage.rs`) and local-install
//! (`install/`) paths so the two can't drift apart. Every bundle gets:
//!
//! - the format's display name ([`PluginDef::display_name`]: its
//!   `<format>_name` override, else `name`) - the same name its wrapper
//!   registers, so the plist and the binary agree. For AU v2 this
//!   matters most: hosts list the component under the plist's
//!   `AudioComponents` `name` before ever loading the binary.
//! - the plugin version (see [`crate::plugin_version`]) into
//!   `CFBundleVersion` / `CFBundleShortVersionString` and, for AU v2,
//!   packed into the `AudioComponents` `version`, matching what the AU
//!   reports at runtime. Hosts key their AU validation cache on it.
//! - every value XML-escaped.
//!
//! Plain string builders (no filesystem access), so they're testable on
//! every host even though only macOS consumes them.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::PluginDef;
use crate::commands::package::PkgFormat;
use crate::config::Config;
use crate::preset_codec::xml_escape;

/// The macOS plug-in bundles that carry an `Info.plist` of this shape.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Bundle {
    Clap,
    Vst3,
    Vst2,
    Aax,
    Au2,
}

impl Bundle {
    fn format(self) -> PkgFormat {
        match self {
            Self::Clap => PkgFormat::Clap,
            Self::Vst3 => PkgFormat::Vst3,
            Self::Vst2 => PkgFormat::Vst2,
            Self::Aax => PkgFormat::Aax,
            Self::Au2 => PkgFormat::Au2,
        }
    }

    /// Appended to `<vendor id>.<bundle id>` for `CFBundleIdentifier`.
    fn id_suffix(self) -> &'static str {
        match self {
            Self::Clap | Self::Vst3 => "",
            Self::Vst2 => ".vst2",
            Self::Aax => ".aax",
            Self::Au2 => ".component",
        }
    }

    /// `CFBundlePackageType`: AAX bundles are `TDMw`, the rest `BNDL`.
    fn package_type(self) -> &'static str {
        match self {
            Self::Aax => "TDMw",
            _ => "BNDL",
        }
    }
}

/// `Info.plist` for `p`'s macOS `bundle`.
pub(crate) fn info_plist(p: &PluginDef, config: &Config, version: &str, bundle: Bundle) -> String {
    let display_name = xml_escape(p.display_name(bundle.format()));
    let audio_components = match bundle {
        Bundle::Au2 => au2_audio_components(p, config, version, &display_name),
        _ => String::new(),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>{exec_name}</string>
    <key>CFBundleIdentifier</key>
    <string>{vendor_id}.{bundle_id}{id_suffix}</string>
    <key>CFBundleName</key>
    <string>{display_name}</string>
    <key>CFBundlePackageType</key>
    <string>{package_type}</string>
{version_keys}
{audio_components}</dict>
</plist>"#,
        // CFBundleExecutable must match the on-disk filename, which
        // follows `name`, sanitized; the display name is only shown.
        exec_name = xml_escape(&p.file_stem()),
        vendor_id = xml_escape(&config.vendor.id),
        bundle_id = xml_escape(&p.bundle_id),
        id_suffix = bundle.id_suffix(),
        package_type = bundle.package_type(),
        version_keys = crate::plist_version_keys(version),
    )
}

/// The AU v2 `AudioComponents` entry, already-escaped `display_name`
/// included.
fn au2_audio_components(
    p: &PluginDef,
    config: &Config,
    version: &str,
    display_name: &str,
) -> String {
    format!(
        r"    <key>AudioComponents</key>
    <array>
        <dict>
            <key>type</key>
            <string>{au_type}</string>
            <key>subtype</key>
            <string>{au_subtype}</string>
            <key>manufacturer</key>
            <string>{au_mfr}</string>
            <key>name</key>
            <string>{vendor}: {display_name}</string>
            <key>description</key>
            <string>{display_name}</string>
            <key>version</key>
            <integer>{au_version}</integer>
            <key>factoryFunction</key>
            <string>TruceAUFactory</string>
            <key>sandboxSafe</key>
            <true/>
            <key>tags</key>
            <array>
                <string>{au_tag}</string>
            </array>
        </dict>
    </array>
",
        au_type = xml_escape(p.resolved_au_type()),
        au_subtype = xml_escape(p.resolved_fourcc()),
        au_mfr = xml_escape(&config.vendor.au_manufacturer),
        vendor = xml_escape(&config.vendor.name),
        au_version = truce_utils::version_word(version),
        au_tag = xml_escape(&p.au_tag),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(plugin_extra: &str) -> Config {
        toml::from_str(&format!(
            r#"
[vendor]
name = "Acme Audio"
id = "com.acme"
au_manufacturer = "Acme"

[[plugin]]
name = "acme-tremolo"
bundle_id = "tremolo"
crate = "acme-tremolo"
category = "effect"
fourcc = "Trem"
{plugin_extra}
"#
        ))
        .expect("test truce.toml parses")
    }

    fn plist(plugin_extra: &str, bundle: Bundle) -> String {
        let c = config(plugin_extra);
        info_plist(&c.plugin[0], &c, "1.0.0", bundle)
    }

    fn bundle_name(name: &str) -> String {
        format!("<key>CFBundleName</key>\n    <string>{name}</string>")
    }

    #[test]
    fn au2_uses_au_name_override() {
        let plist = plist(r#"au_name = "Acme Tremolo""#, Bundle::Au2);
        assert!(plist.contains("<string>Acme Audio: Acme Tremolo</string>"));
        assert!(
            plist.contains("<key>description</key>\n            <string>Acme Tremolo</string>")
        );
        assert!(plist.contains(&bundle_name("Acme Tremolo")));
        // The bundle file / executable keep following `name`.
        assert!(plist.contains("<string>acme-tremolo</string>"));
        assert!(plist.contains("<string>com.acme.tremolo.component</string>"));
    }

    #[test]
    fn au2_falls_back_to_name() {
        let plist = plist("", Bundle::Au2);
        assert!(plist.contains("<string>Acme Audio: acme-tremolo</string>"));
    }

    /// An empty override means "not set", as the wrappers read it.
    #[test]
    fn an_empty_override_falls_back_to_name() {
        let plist = plist(r#"au_name = """#, Bundle::Au2);
        assert!(plist.contains("<string>Acme Audio: acme-tremolo</string>"));
        assert!(plist.contains(&bundle_name("acme-tremolo")));
    }

    #[test]
    fn au2_stamps_version() {
        let c = config("");
        let plist = info_plist(&c.plugin[0], &c, "26.9.1-rc.2", Bundle::Au2);
        assert!(plist.contains("<key>CFBundleVersion</key>\n    <string>26.9.1</string>"));
        assert!(
            plist.contains("<key>CFBundleShortVersionString</key>\n    <string>26.9.1</string>")
        );
        // (26 << 16) | (9 << 8) | 1
        assert!(plist.contains("<integer>1706241</integer>"));
    }

    /// Each format reads its own override, falls back to `name` without
    /// one, and only AU v2 gets `AudioComponents`.
    #[test]
    fn each_bundle_uses_its_own_name() {
        let overrides = r#"
clap_name = "Clap Name"
vst3_name = "Vst3 Name"
vst2_name = "Vst2 Name"
aax_name = "Aax Name"
au_name = "Au Name"
"#;
        for (bundle, name, id) in [
            (Bundle::Clap, "Clap Name", "com.acme.tremolo"),
            (Bundle::Vst3, "Vst3 Name", "com.acme.tremolo"),
            (Bundle::Vst2, "Vst2 Name", "com.acme.tremolo.vst2"),
            (Bundle::Aax, "Aax Name", "com.acme.tremolo.aax"),
            (Bundle::Au2, "Au Name", "com.acme.tremolo.component"),
        ] {
            let with = plist(overrides, bundle);
            assert!(with.contains(&bundle_name(name)), "{bundle:?}");
            assert!(
                with.contains(&format!("<string>{id}</string>")),
                "{bundle:?}"
            );
            assert_eq!(
                with.contains("AudioComponents"),
                matches!(bundle, Bundle::Au2),
                "{bundle:?}"
            );
            assert!(
                plist("", bundle).contains(&bundle_name("acme-tremolo")),
                "{bundle:?}"
            );
        }
        assert!(plist("", Bundle::Aax).contains("<string>TDMw</string>"));
        assert!(plist("", Bundle::Clap).contains("<string>BNDL</string>"));
    }

    #[test]
    fn vst3_stamps_version() {
        let c = config("");
        let plist = info_plist(&c.plugin[0], &c, "2.10.5", Bundle::Vst3);
        assert!(plist.contains("<key>CFBundleVersion</key>\n    <string>2.10.5</string>"));
    }

    #[test]
    fn escapes_xml_metachars() {
        for bundle in [Bundle::Clap, Bundle::Vst2, Bundle::Aax, Bundle::Au2] {
            let plist = plist(
                r#"clap_name = "Tom & Jerry"
vst2_name = "Tom & Jerry"
aax_name = "Tom & Jerry"
au_name = "Tom & Jerry""#,
                bundle,
            );
            assert!(plist.contains("Tom &amp; Jerry"), "{bundle:?}");
            assert!(!plist.contains("Tom & Jerry"), "{bundle:?}");
        }
    }
}
