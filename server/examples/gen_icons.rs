use anyhow::Result;
use resvg::{tiny_skia, usvg};
use std::{fs, path::Path};

fn render_svg_png(tree: &usvg::Tree, size: u32, opaque_bg: Option<tiny_skia::Color>) -> Result<Vec<u8>> {
    let mut pixmap = tiny_skia::Pixmap::new(size, size)
        .ok_or_else(|| anyhow::anyhow!("No se pudo asignar pixmap {}x{}", size, size))?;
    if let Some(bg) = opaque_bg {
        pixmap.fill(bg);
    }
    let tree_size = tree.size();
    let sx = size as f32 / tree_size.width();
    let sy = size as f32 / tree_size.height();
    let transform = tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(tree, transform, &mut pixmap.as_mut());
    Ok(pixmap.encode_png()?)
}

fn write_asset(path: &str, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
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
        out.push(dim);
        out.push(dim);
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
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

    // 1. Desktop Windows (.ico) + Linux/GPUI (.png) + macOS high-res source (1024x1024)
    let sizes = [16u32, 32, 48, 64, 128, 256];
    let mut frames = Vec::with_capacity(sizes.len());
    for size in sizes {
        let png = render_svg_png(&tree, size, None)?;
        if size == 256 {
            write_asset("assets/icon.png", &png)?;
        }
        frames.push((size, png));
    }
    let ico = build_ico(&frames);
    write_asset("assets/icon.ico", &ico)?;

    let png_1024 = render_svg_png(&tree, 1024, None)?;
    write_asset("assets/icon_1024.png", &png_1024)?;

    // 2. Android launcher mipmaps + notification icon
    let android_densities = [
        ("mipmap-mdpi", 48u32),
        ("mipmap-hdpi", 72u32),
        ("mipmap-xhdpi", 96u32),
        ("mipmap-xxhdpi", 144u32),
        ("mipmap-xxxhdpi", 192u32),
    ];
    for (dir, px) in android_densities {
        let png = render_svg_png(&tree, px, None)?;
        write_asset(
            &format!("mobile/android/app/src/main/res/{}/ic_launcher.png", dir),
            &png,
        )?;
        write_asset(
            &format!(
                "mobile/android/app/src/main/res/{}/ic_launcher_round.png",
                dir
            ),
            &png,
        )?;
    }
    let notif_png = render_svg_png(&tree, 72, None)?;
    write_asset(
        "mobile/android/app/src/main/res/drawable/ic_notification.png",
        &notif_png,
    )?;

    // 3. iOS 1024x1024 opaque AppIcon (for both xtool iconPath and Xcode Assets.xcassets)
    let ios_bg = tiny_skia::Color::from_rgba8(0x09, 0x09, 0x0b, 0xff);
    let ios_icon = render_svg_png(&tree, 1024, Some(ios_bg))?;
    write_asset("mobile/ios/AppIcon.png", &ios_icon)?;
    write_asset(
        "mobile/ios/Sources/RemoteBridgeMobile/Assets.xcassets/AppIcon.appiconset/AppIcon.png",
        &ios_icon,
    )?;
    write_asset(
        "mobile/ios/Sources/RemoteBridgeMobile/Assets.xcassets/Contents.json",
        br#"{
  "info" : {
    "author" : "xcode",
    "version" : 1
  }
}
"#,
    )?;
    write_asset(
        "mobile/ios/Sources/RemoteBridgeMobile/Assets.xcassets/AppIcon.appiconset/Contents.json",
        br#"{
  "images" : [
    {
      "filename" : "AppIcon.png",
      "idiom" : "universal",
      "platform" : "ios",
      "size" : "1024x1024"
    }
  ],
  "info" : {
    "author" : "xcode",
    "version" : 1
  }
}
"#,
    )?;

    println!("Generated icons for Windows (.ico), macOS (1024px), Linux (256px), Android (mipmaps), and iOS (AppIcon.png + Assets.xcassets)");
    Ok(())
}
