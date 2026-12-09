//! Embeds the product icon and version fields into the Windows executable.
//!
//! Only Windows targets need this: the icon is a PE resource, and the Mach-O or
//! ELF formats used by macOS and Linux have no icon slot at all. The resource is
//! a checked-in `.ico`; the version fields come from Cargo's package version so
//! they cannot drift from `duckweed --version`.
//!
//! The generated resource script and a copy of the icon live together in
//! `OUT_DIR`. `embed-resource` starts LLVM-RC in `OUT_DIR` when cross-compiling
//! the MSVC target from a non-Windows host, while native `rc.exe` and `windres`
//! resolve the icon through the include directory they are given. Referring to
//! the icon by a bare ASCII filename therefore works for all three compilers and
//! keeps absolute non-ASCII checkout paths out of a script that native `rc.exe`
//! decodes with the ANSI code page.
//!
//! `scripts/build_icons.py` regenerates the `.ico` when the mark changes.

use std::env;
use std::fs;
use std::path::PathBuf;

/// Relative to the package root, which is the working directory of a build
/// script. The source icon is copied to [`RESOURCE_ICON`] in `OUT_DIR` before
/// the resource script is compiled.
const ICON: &str = "assets/duckweed.ico";

/// The ASCII name written into the resource script and resolved in `OUT_DIR`.
const RESOURCE_ICON: &str = "duckweed.ico";

fn main() {
    // Rebuild the resource when the source icon changes. Cargo passes the
    // package version as an environment variable, but `rerun-if-env-changed`
    // cannot track variables that Cargo sets for the build script.
    println!("cargo:rerun-if-changed={ICON}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by Cargo"),
    );
    let icon = manifest_dir.join(ICON);
    if !icon.is_file() {
        panic!("missing Windows executable icon {ICON}; run scripts/build_icons.py");
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let resource = out_dir.join("duckweed.rc");
    let resource_icon = out_dir.join(RESOURCE_ICON);

    // LLVM-RC runs with `OUT_DIR` as its working directory during an MSVC
    // cross-build, so the icon has to sit next to the script. Native `rc.exe`
    // and `windres` find the same bare filename through their include path.
    fs::copy(&icon, &resource_icon).unwrap_or_else(|error| {
        panic!(
            "copy the Windows executable icon to {}: {error}",
            resource_icon.display()
        )
    });

    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION is set by Cargo");
    fs::write(&resource, resource_script(&version)).expect("write the generated resource script");

    // `manifest_optional` ignores only `NotAttempted` (for example, a cross
    // build without a resource compiler); `Failed` is always fatal. Native MSVC
    // reports `Failed` when `rc.exe` is missing, so debug builds there need a
    // resource compiler as well. Release builds require the resource outright.
    let outcome = if env::var("PROFILE").as_deref() == Ok("release") {
        embed_resource::compile(&resource, embed_resource::NONE).manifest_required()
    } else {
        embed_resource::compile(&resource, embed_resource::NONE).manifest_optional()
    };
    if let Err(error) = outcome {
        panic!("could not embed the Windows executable icon: {error}");
    }
}

/// The numeric `x.y.z` triple for VERSIONINFO. Pre-release tags (e.g. `0.1.4-rc.1`)
/// keep their leading digits so a tagged release still reports the right numbers.
fn version_numbers(version: &str) -> (u16, u16, u16) {
    let mut numbers = [0_u16; 3];
    for (slot, part) in numbers.iter_mut().zip(version.split('.')) {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        *slot = digits.parse().unwrap_or(0);
    }
    (numbers[0], numbers[1], numbers[2])
}

fn resource_script(version: &str) -> String {
    let (major, minor, patch) = version_numbers(version);
    format!(
        r#"1 ICON "{RESOURCE_ICON}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Duckweed contributors"
      VALUE "FileDescription", "Duckweed - AI red-team terminal"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "duckweed"
      VALUE "LegalCopyright", "AGPL-3.0-only"
      VALUE "OriginalFilename", "duckweed.exe"
      VALUE "ProductName", "Duckweed"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}
