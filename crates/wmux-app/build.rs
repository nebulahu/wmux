//! Build script that compiles `assets/wmux.ico` into a native Win32 `.res` resource file
//! (`RT_GROUP_ICON` ID = 1) and links it into the `wmux` binary without external tools or crates.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/wmux.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("assets").join("wmux.ico");
    let ico_bytes = fs::read(&ico_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", ico_path.display()));

    let res_bytes = build_win32_icon_res(&ico_bytes);
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("wmux_icon.res");
    fs::write(&res_path, &res_bytes)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", res_path.display()));

    // Link directly into the `wmux` binary target (supported natively by MSVC link.exe / lld-link).
    println!("cargo:rustc-link-arg-bin=wmux={}", res_path.display());
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    // Standard 32-bit Windows .res header (32 bytes for numeric type + numeric name):
    // DataSize (4), HeaderSize (4), Type (0xFFFF, type_id) (4), Name (0xFFFF, res_id) (4),
    // DataVersion (4), MemoryFlags (2), LanguageId (2), Version (4), Characteristics (4)
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030u16.to_le_bytes()); // MOVEABLE | PURE | DISCARDABLE
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // LANG_ENGLISH / SUBLANG_ENGLISH_US
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    pad4(out);
}

fn build_win32_icon_res(ico: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6, "wmux.ico too small");
    let reserved = read_u16_le(ico, 0);
    let icon_type = read_u16_le(ico, 2);
    let count = read_u16_le(ico, 4) as usize;
    assert_eq!(reserved, 0, "invalid ICO reserved header");
    assert_eq!(icon_type, 1, "invalid ICO type header");
    assert!(count > 0 && ico.len() >= 6 + count * 16, "truncated ICO directory");

    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;

    let mut res = Vec::with_capacity(ico.len() + 512);
    // Required 32-byte empty resource header identifying a 32-bit .res file.
    res.extend_from_slice(&0u32.to_le_bytes()); // DataSize = 0
    res.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize = 32
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());

    // GRPICONDIR header (6 bytes) + N * GRPICONDIRENTRY (14 bytes each).
    let mut grp = Vec::with_capacity(6 + count * 14);
    grp.extend_from_slice(&0u16.to_le_bytes());
    grp.extend_from_slice(&1u16.to_le_bytes());
    grp.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let dir_off = 6 + i * 16;
        let bytes_in_res = read_u32_le(ico, dir_off + 8) as usize;
        let image_offset = read_u32_le(ico, dir_off + 12) as usize;
        let image_end = image_offset + bytes_in_res;
        assert!(image_end <= ico.len(), "ICO image #{i} out of bounds");

        let icon_id = (i + 1) as u16;
        push_res_entry(&mut res, RT_ICON, icon_id, &ico[image_offset..image_end]);

        // Copy first 12 bytes of ICONDIRENTRY (width, height, colors, reserved, planes, bpp, bytes_in_res)
        // followed by 2-byte numeric RT_ICON resource ID.
        grp.extend_from_slice(&ico[dir_off..dir_off + 12]);
        grp.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_entry(&mut res, RT_GROUP_ICON, 1, &grp);
    res
}
