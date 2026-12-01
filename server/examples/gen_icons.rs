use anyhow::Result;
use resvg::{tiny_skia, usvg};
use std::fs;

fn render_svg_png(tree: &usvg::Tree, size: u32) -> Result<Vec<u8>> {
    let mut pixmap = tiny_skia::Pixmap::new(size, size)
        .ok_or_else(|| anyhow::anyhow!("No se pudo asignar pixmap {}x{}", size, size))?;
    let tree_size = tree.size();
    let sx = size as f32 / tree_size.width();
    let sy = size as f32 / tree_size.height();
    let transform = tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(tree, transform, &mut pixmap.as_mut());
    Ok(pixmap.encode_png()?)
}

fn build_ico(frames: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = frames.len() as u16;
    let header_size = 6usize + 16usize * frames.len();
    let total_data: usize = frames.iter().map(|(_, png)| png.len()).sum();
    let mut out = Vec::with_capacity(header_size + total_data);

    // ICONDIR header: reserved=0, type=1 (ICO), count
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_size as u32;
    for (size, png) in frames {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color palette
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes()); // image size
        out.extend_from_slice(&offset.to_le_bytes()); // image offset
        offset += png.len() as u32;
    }

    for (_, png) in frames {
        out.extend_from_slice(png);
    }
    out
}

fn main() -> Result<()> {
    let svg_bytes = fs::read("assets/icon.svg")?;
    let opt = usvg::Options::default();
    let tree = usvg::Tree::from_data(&svg_bytes, &opt)?;

    let sizes = [16u32, 32, 48, 64, 128, 256];
    let mut frames = Vec::with_capacity(sizes.len());
    for size in sizes {
        let png = render_svg_png(&tree, size)?;
        if size == 256 {
            fs::write("assets/icon.png", &png)?;
        }
        frames.push((size, png));
    }

    let ico = build_ico(&frames);
    fs::write("assets/icon.ico", ico)?;

    println!("✅ Iconos generados desde assets/icon.svg:");
    println!("   -> assets/icon.ico (16, 32, 48, 64, 128, 256)");
    println!("   -> assets/icon.png (256x256)");
    Ok(())
}
