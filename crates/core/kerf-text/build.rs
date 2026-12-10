//! Writes `CRAFT_FONTS`, the fonts of an optional craft-fonts checkout (storytold/craft-fonts
//! `docs/integration.md`; craftrules `standards/fonts.md`).
//!
//! `CRAFT_FONTS_DIR` names the checkout, best as an absolute path (a relative one is taken from
//! `crates/core/kerf-text`). Each font its `fonts/manifest.txt` lists is embedded as a
//! [`CraftFont`](crate::fonts::CraftFont) in [`CRAFT_FONTS`](crate::fonts::CRAFT_FONTS). Without
//! it the list is empty and the build is otherwise the same. A directory that is not a checkout
//! gives a warning; with `CRAFT_FONTS_REQUIRED=1`, as release builds set, it is an error, and so is
//! leaving `CRAFT_FONTS_DIR` unset or empty.
//!
//! A web (wasm32) build embeds only the UI font, BIZ UDPGothic Regular (about 4.5 MB), to keep
//! within the web size budget (Cloudflare serves files of at most 25 MiB); native builds embed
//! them all. Nothing but the local directory is read.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const DIR_VAR: &str = "CRAFT_FONTS_DIR";
const REQUIRED_VAR: &str = "CRAFT_FONTS_REQUIRED";
/// The one font the web build embeds, as `(family, style)`.
const WEB_FONT: (&str, &str) = ("BIZ UDPGothic", "Regular");

fn cargo(directive: &str, value: impl std::fmt::Display) {
    println!("cargo::{directive}={value}");
}

fn main() {
    cargo("rerun-if-changed", "build.rs");
    for var in [DIR_VAR, REQUIRED_VAR] {
        cargo("rerun-if-env-changed", var);
    }
    let strict = std::env::var_os(REQUIRED_VAR).is_some_and(|v| v == "1");
    let dir = std::env::var_os(DIR_VAR)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from);
    let entries = match &dir {
        None => {
            if strict {
                cargo(
                    "error",
                    format_args!(
                        "{REQUIRED_VAR}=1 but {DIR_VAR} is unset or empty: point it at a \
                         craft-fonts checkout (absolute path)"
                    ),
                );
            }
            String::new()
        }
        Some(dir) => manifest_entries(dir).unwrap_or_else(|why| {
            let shown = dir.display();
            if strict {
                cargo("error", format_args!("{DIR_VAR}={shown}: {why}"));
            } else {
                let msg = format_args!("building without craft-fonts: {DIR_VAR}={shown}: {why}");
                cargo("warning", msg);
            }
            String::new()
        }),
    };
    let generated = format!("pub static CRAFT_FONTS: &[CraftFont] = &[\n{entries}];\n");
    let target = Path::new(&std::env::var_os("OUT_DIR").unwrap_or_default()).join("craft_fonts.rs");
    if let Err(e) = std::fs::write(&target, generated) {
        cargo("error", format_args!("writing {}: {e}", target.display()));
    }
}

/// The `CraftFont { .. }` initialisers for the fonts `dir`'s manifest lists, one line each. Each
/// manifest line reads `family | style | file | scripts[ | ...]`; blank lines and `#` comments
/// are skipped.
fn manifest_entries(dir: &Path) -> Result<String, String> {
    let manifest = dir.join("fonts/manifest.txt");
    cargo("rerun-if-changed", manifest.display());
    let listing =
        std::fs::read_to_string(&manifest).map_err(|e| format!("{}: {e}", manifest.display()))?;
    let web = std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|arch| arch == "wasm32");
    let mut code = String::new();
    for entry in listing.lines().map(str::trim) {
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = entry.split(" | ").map(str::trim).collect();
        let &[family, style, file, scripts, ..] = fields.as_slice() else {
            return Err(format!("malformed manifest line: {entry}"));
        };
        if web && (family, style) != WEB_FONT {
            continue;
        }
        let path = font_path(dir, file)?;
        cargo("rerun-if-changed", path.display());
        let script_list = scripts
            .split(',')
            .map(|s| format!("{:?}", s.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let bytes = format!("include_bytes!({:?})", path.display().to_string());
        // Formatting into a String cannot fail.
        let _ = writeln!(
            code,
            "    CraftFont {{ family: {family:?}, style: {style:?}, scripts: &[{script_list}], bytes: {bytes} }},"
        );
    }
    Ok(code)
}

/// The full, symlink-free path of a manifest's `file`, as `include_bytes!` is given it.
fn font_path(dir: &Path, file: &str) -> Result<PathBuf, String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "only include_bytes! and cargo read this path, and both take a verbatim one"
    )]
    let resolved = dir.join(file).canonicalize();
    resolved.map_err(|e| format!("{file}: {e}"))
}
