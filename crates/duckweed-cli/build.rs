//! Embeds the product icon and version fields into the Windows executable.
//!
//! Only Windows targets need this: the icon is a PE resource, and the Mach-O or
//! ELF formats used by macOS and Linux have no icon slot at all. The resource is
//! a checked-in `.ico`; the version fields are generated from `Cargo.toml` so
//! they cannot drift from `duckweed --version`.
//!
//! `scripts/build_icons.py` regenerates the `.ico` when the mark changes.

use std::env;
use std::fs;
use std::path::PathBuf;

/// Relative to the package root, which is the working directory of a build
/// script. Keeping the resource script ASCII-only matters because `rc.exe`
/// decodes it with the ANSI code page: an absolute icon path would fail for
/// people whose checkout lives under a non-ASCII directory.
const ICON: &str = "assets/duckweed.ico";

fn main() {
    println!("cargo:rerun-if-changed={ICON}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by Cargo"),
    );
    if !manifest_dir.join(ICON).is_file() {
        panic!("missing Windows executable icon {ICON}; run scripts/build_icons.py");
    }

    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION is set by Cargo");
    let resource =
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo")).join("duckweed.rc");
    fs::write(&resource, resource_script(&version)).expect("write the generated resource script");

    // A debug build may go without a resource compiler (the icon is cosmetic
    // there), but a release build is what users download: it must carry it.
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
        r#"1 ICON "{ICON}"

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
      VALUE "LegalCopyright", "MIT License"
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
