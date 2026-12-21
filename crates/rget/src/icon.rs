//! The rget icon, drawn in code so the window and the tray need no image files:
//! a white arrow over a bar on a blue disc. `data/rget.svg` is the same picture.

/// RGBA pixels of an `n`×`n` icon.
pub fn rgba(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n * n * 4];
    // Drawn on a 64-unit grid, scaled to n.
    let k = 64.0 / n as f32;
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = ((x as f32 + 0.5) * k - 32.0, (y as f32 + 0.5) * k - 32.0);
            let r = (fx * fx + fy * fy).sqrt();
            // Anti-aliased edge, one pixel wide whatever the size.
            let disc = ((31.0 - r) / k).clamp(0.0, 1.0);
            if disc == 0.0 {
                continue;
            }
            let shaft = fx.abs() < 5.0 && (-20.0..6.0).contains(&fy);
            let head = (2.0..16.0).contains(&fy) && fx.abs() < 16.0 - fy;
            let bar = (19.0..23.0).contains(&fy) && fx.abs() < 15.0;
            let rgb = if shaft || head || bar {
                [255, 255, 255]
            } else {
                [0x2f, 0x7d, 0xe1]
            };
            out[(y * n + x) * 4..][..4].copy_from_slice(&[
                rgb[0],
                rgb[1],
                rgb[2],
                (disc * 255.0) as u8,
            ]);
        }
    }
    out
}

/// The same icon as ARGB in network byte order, as the tray protocol wants it.
pub fn argb(n: usize) -> Vec<u8> {
    let mut px = rgba(n);
    for p in px.as_chunks_mut::<4>().0 {
        p.rotate_right(1);
    }
    px
}

#[cfg(test)]
mod tests {
    #[test]
    fn shapes() {
        for n in [16, 22, 32, 64] {
            let px = super::rgba(n);
            assert_eq!(px.len(), n * n * 4);
            // Corners are transparent, the centre column has the white arrow.
            assert_eq!(px[3], 0);
            let mid = (n / 2 * n + n / 2) * 4;
            assert_eq!(&px[mid..mid + 3], &[255, 255, 255]);
        }
        let argb = super::argb(8);
        let rgba = super::rgba(8);
        assert_eq!(argb.len(), rgba.len());
    }
}
