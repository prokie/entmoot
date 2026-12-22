//! Embeds the Entmoot application icon into the Windows app and its launcher (shipped as
//! `Entmoot.exe` and `entmoot-app.exe`).
//!
//! Compiles `assets/entmoot.ico` directly into a Win32 `.res` resource file without requiring
//! external resource compilers (`rc.exe` / `windres`) or build-dependency crates.

use std::env;
use std::fs;
use std::path::PathBuf;

/// Standard 32-byte Win32 `.res` file header (empty null resource).
const RES_FILE_HEADER: [u8; 32] = [
    0x00, 0x00, 0x00, 0x00, // DataSize
    0x20, 0x00, 0x00, 0x00, // HeaderSize (32)
    0xFF, 0xFF, 0x00, 0x00, // TYPE = 0
    0xFF, 0xFF, 0x00, 0x00, // NAME = 0
    0x00, 0x00, 0x00, 0x00, // DataVersion
    0x00, 0x00, // MemoryFlags
    0x00, 0x00, // LanguageId
    0x00, 0x00, 0x00, 0x00, // Version
    0x00, 0x00, 0x00, 0x00, // Characteristics
];

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
/// `MOVEABLE | PURE | DISCARDABLE`, matching `rc.exe` defaults for icon resources.
const ICON_MEMORY_FLAGS: u16 = 0x1030;
/// Neutral language ID so Windows displays the icon under any locale.
const LANG_NEUTRAL: u16 = 0x0000;

fn main() {
    println!("cargo:rerun-if-changed=assets/entmoot.ico");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" && env::var_os("CARGO_FEATURE_FFMPEG_RS_SOFTWARE").is_some() {
        // Hides the dav1d and OpenH264 functions of `ffmpeg_rs`, which FFmpeg would otherwise call
        // instead of its own.
        println!("cargo:rustc-link-arg=-Wl,--exclude-libs,ALL");
    }
    if target_os != "windows" {
        return;
    }

    let ico = fs::read("assets/entmoot.ico").expect("failed to read assets/entmoot.ico");
    let res = build_ico_res(&ico);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("entmoot-icon.res");
    fs::write(&res_path, res).expect("failed to write entmoot-icon.res");

    // The launcher too, so shortcuts to it keep the app's icon.
    for bin in ["entmoot-app", "entmoot-launcher"] {
        println!("cargo:rustc-link-arg-bin={bin}={}", res_path.display());
    }
}

/// Converts a Windows `.ico` file into a compiled Win32 `.res` resource object containing
/// `RT_ICON` entries (`1..=N`) and a single `RT_GROUP_ICON` (`1`).
fn build_ico_res(ico: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6, "invalid .ico file: truncated header");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let img_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert!(
        reserved == 0 && img_type == 1 && count > 0,
        "invalid .ico header"
    );
    assert!(
        ico.len() >= 6 + count * 16,
        "invalid .ico file: truncated directory"
    );

    let mut res = Vec::with_capacity(ico.len() + 256);
    res.extend_from_slice(&RES_FILE_HEADER);

    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&ico[..6]);

    for idx in 0..count {
        let dir_offset = 6 + idx * 16;
        let entry = &ico[dir_offset..dir_offset + 16];
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let img_end = img_offset
            .checked_add(bytes_in_res)
            .expect(".ico image offset overflow");
        assert!(
            img_end <= ico.len(),
            "invalid .ico file: image out of bounds"
        );

        let icon_id = u16::try_from(idx + 1).expect("too many icon entries");
        append_res_entry(&mut res, RT_ICON, icon_id, &ico[img_offset..img_end]);

        // `GRPICONDIRENTRY` is the first 12 bytes of `ICONDIRENTRY` plus the 2-byte resource ID.
        group_dir.extend_from_slice(&entry[..12]);
        group_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    append_res_entry(&mut res, RT_GROUP_ICON, 1, &group_dir);
    res
}

fn append_res_entry(out: &mut Vec<u8>, res_type: u16, res_name: u16, data: &[u8]) {
    let data_size = u32::try_from(data.len()).expect("resource too large");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&ICON_MEMORY_FLAGS.to_le_bytes());
    out.extend_from_slice(&LANG_NEUTRAL.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
