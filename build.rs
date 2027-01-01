//! Embeds the icon and the product name into `clearclip.exe`.

#[path = "src/icon.rs"]
mod icon;

/// An `.ico` file with uncompressed 32-bit images.
fn ico(sizes: &[u32]) -> Vec<u8> {
    let (mut dir, mut body) = (vec![0u8, 0, 1, 0, sizes.len() as u8, 0], Vec::new());
    for &n in sizes {
        let rgba = icon::rgba(n, icon::BLUE);
        let mask = (n.div_ceil(32) * 4 * n) as usize;
        let len = 40 + rgba.len() + mask;
        let side = if n == 256 { 0 } else { n as u8 };
        dir.extend([side, side, 0, 0, 1, 0, 32, 0]);
        dir.extend((len as u32).to_le_bytes());
        dir.extend(((6 + 16 * sizes.len() + body.len()) as u32).to_le_bytes());
        // BITMAPINFOHEADER; the height counts the colour image and the mask.
        for v in [40, n, n * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
            body.extend(v.to_le_bytes());
        }
        for row in rgba.chunks((n * 4) as usize).rev() {
            body.extend(row.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]));
        }
        body.extend(std::iter::repeat_n(0u8, mask)); // the alpha channel does the masking
    }
    dir.extend(body);
    dir
}

fn main() {
    // Take system DLLs from System32 only. A fake one next to the executable, say in the downloads folder,
    // would otherwise be loaded, even into the helper that runs as administrator.
    println!("cargo::rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let path = std::path::Path::new(&std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("clearclip.ico");
    std::fs::write(&path, ico(&[16, 20, 24, 32, 48, 64, 128, 256])).expect("write the icon");
    let mut r = winresource::WindowsResource::new();
    r.set_icon(&path.display().to_string());
    r.set("ProductName", "ClearClip").set("FileDescription", "ClearClip");
    r.compile().expect("embed the icon (needs rc.exe from the Windows SDK)");
}
