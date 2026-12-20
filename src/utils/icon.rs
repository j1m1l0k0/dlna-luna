//! Programmatically generated application icon.
//!
//! Keeping the icon in code avoids a binary asset build step and guarantees the
//! window icon is always present. A matching `.ico` can be produced by
//! `cargo run --example make_icon` (see `examples/make_icon.rs`).

/// Render a 64x64 RGBA icon: dark blue rounded square, white play triangle and
/// two DLNA-style signal arcs.
pub fn rgba_icon(size: u32) -> (Vec<u8>, u32, u32) {
    let mut pixels = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let radius = s * 0.22;
    let cx = s / 2.0;
    let cy = s / 2.0;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let idx = ((y * size + x) * 4) as usize;

            // Rounded rectangle mask.
            let dx = (fx - cx).abs() - (s / 2.0 - radius);
            let dy = (fy - cy).abs() - (s / 2.0 - radius);
            let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt()
                + dx.max(dy).min(0.0)
                - radius;
            if outside > 0.0 {
                continue;
            }

            // Vertical gradient background.
            let t = fy / s;
            let r = (18.0 + 18.0 * t) as u8;
            let g = (52.0 + 48.0 * t) as u8;
            let b = (104.0 + 70.0 * t) as u8;
            let a = 255;

            // Play triangle.
            let tri_left = cx - s * 0.17;
            let tri_right = cx + s * 0.22;
            let tri_top = cy - s * 0.20;
            let tri_bottom = cy + s * 0.20;
            let inside_tri = fx >= tri_left
                && fx <= tri_right
                && fy >= tri_top
                && fy <= tri_bottom
                && (fx - tri_left) / (tri_right - tri_left)
                    >= ((fy - cy).abs() / (tri_bottom - cy));

            // Two arcs to suggest streaming.
            let arc = |radius_px: f32| {
                let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                (d - radius_px).abs() < s * 0.035 && fx > cx + s * 0.02
            };
            let is_arc = arc(s * 0.34) || arc(s * 0.42);

            if inside_tri || is_arc {
                pixels[idx] = 245;
                pixels[idx + 1] = 250;
                pixels[idx + 2] = 255;
                pixels[idx + 3] = 255;
            } else {
                pixels[idx] = r;
                pixels[idx + 1] = g;
                pixels[idx + 2] = b;
                pixels[idx + 3] = a;
            }
        }
    }

    (pixels, size, size)
}

/// Window icon data for eframe.
pub fn window_icon() -> eframe::egui::IconData {
    let (rgba, width, height) = rgba_icon(64);
    eframe::egui::IconData {
        rgba,
        width,
        height,
    }
}

/// Encode the generated icon as a PNG file. Used by the icon generator example.
pub fn png_bytes(size: u32) -> Option<Vec<u8>> {
    let (rgba, w, h) = rgba_icon(size);
    // Minimal PNG encoder (no compression: stored deflate blocks).
    let mut raw = Vec::with_capacity((w * h * 4 + h) as usize);
    for y in 0..h {
        raw.push(0); // filter type none
        let start = (y * w * 4) as usize;
        raw.extend_from_slice(&rgba[start..start + (w * 4) as usize]);
    }
    let zlib = zlib_stored(&raw);
    let mut png = Vec::new();
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    Some(png)
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_data = Vec::with_capacity(4 + data.len());
    crc_data.extend_from_slice(kind);
    crc_data.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    out.push(0x78);
    out.push(0x01);
    let mut offset = 0;
    while offset < data.len() {
        let chunk_len = (data.len() - offset).min(65_535);
        let final_block = offset + chunk_len == data.len();
        out.push(if final_block { 1 } else { 0 });
        out.extend_from_slice(&(chunk_len as u16).to_le_bytes());
        out.extend_from_slice(&(!(chunk_len as u16)).to_le_bytes());
        out.extend_from_slice(&data[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    // Adler-32 of the uncompressed data.
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_visible_pixels() {
        let (rgba, w, h) = rgba_icon(32);
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        assert!(rgba.chunks(4).any(|p| p[3] == 255));
    }

    #[test]
    fn png_has_signature() {
        let png = png_bytes(16).unwrap();
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    }
}
