include!("src/icon_render.rs");

use std::env;
use std::fs;
use std::path::PathBuf;

/// Builds a 32-bit RGBA DIB (BITMAPINFOHEADER + bottom-up BGRA + AND mask) for an RT_ICON resource.
fn build_rt_icon_dib(size: usize, compact: bool) -> Vec<u8> {
    let top_down = render_icon_bgra(size, compact);
    let mask_stride = ((size + 31) / 32) * 4;
    let xor_size = size * size * 4;
    let and_size = mask_stride * size;
    let mut buf = Vec::with_capacity(40 + xor_size + and_size);

    // BITMAPINFOHEADER (40 bytes)
    buf.extend_from_slice(&40u32.to_le_bytes()); // biSize
    buf.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    buf.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    buf.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    buf.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    buf.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    buf.extend_from_slice(&(xor_size as u32).to_le_bytes()); // biSizeImage
    buf.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    buf.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Bottom-up BGRA pixels
    for y in (0..size).rev() {
        for x in 0..size {
            buf.extend_from_slice(&top_down[y * size + x].to_le_bytes());
        }
    }

    // AND mask (1 bit per pixel, bottom-up, 1 = transparent where alpha == 0)
    for y in (0..size).rev() {
        let mut row = vec![0u8; mask_stride];
        for x in 0..size {
            if (top_down[y * size + x] >> 24) == 0 {
                row[x / 8] |= 0x80 >> (x % 8);
            }
        }
        buf.extend_from_slice(&row);
    }

    buf
}

fn push_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    let data_size = data.len() as u32;
    let header_size: u32 = 32; // fixed size for numeric type + numeric id
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    // Type: 0xFFFF + ordinal
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    // Name: 0xFFFF + ordinal
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    // DataVersion, MemoryFlags (MOVEABLE | PURE = 0x0030), LanguageId (en-US = 0x0409), Version, Characteristics
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0x0030u16.to_le_bytes());
    out.extend_from_slice(&0x0409u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn main() {
    println!("cargo:rerun-if-changed=src/icon_render.rs");
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let sizes: &[(usize, bool)] = &[
        (16, true),
        (24, true),
        (32, false),
        (48, false),
        (64, false),
    ];

    let mut res = Vec::new();
    // 32-byte Win32 .res file signature (empty resource header)
    res.extend_from_slice(&0u32.to_le_bytes()); // DataSize = 0
    res.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize = 32
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    // Build RT_ICON entries (type 3) + GRPICONDIR (type 14, id 1)
    let mut group = Vec::with_capacity(6 + sizes.len() * 14);
    group.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (icon)
    group.extend_from_slice(&(sizes.len() as u16).to_le_bytes()); // idCount

    for (idx, &(sz, compact)) in sizes.iter().enumerate() {
        let icon_id = (idx + 1) as u16;
        let dib = build_rt_icon_dib(sz, compact);
        push_res_entry(&mut res, 3, icon_id, &dib); // RT_ICON = 3

        // GRPICONDIRENTRY (14 bytes)
        group.push(if sz >= 256 { 0 } else { sz as u8 }); // bWidth
        group.push(if sz >= 256 { 0 } else { sz as u8 }); // bHeight
        group.push(0); // bColorCount
        group.push(0); // bReserved
        group.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        group.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        group.extend_from_slice(&(dib.len() as u32).to_le_bytes()); // dwBytesInRes
        group.extend_from_slice(&icon_id.to_le_bytes()); // nId
    }

    push_res_entry(&mut res, 14, 1, &group); // RT_GROUP_ICON = 14, ID = 1

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let res_path = out_dir.join("nvctl_icon.res");
    fs::write(&res_path, &res).expect("Failed to write nvctl_icon.res");

    println!("cargo:rustc-link-arg-bin=nvctl={}", res_path.display());
}
