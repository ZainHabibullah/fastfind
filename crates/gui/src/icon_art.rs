//! The fastfind icon, drawn in code so no image file ships with the source: a blue rounded square with a
//! white magnifier, anti-aliased from distance fields. Used for the window icon at run time and, through
//! `build.rs`, for the icon embedded in the exe file. Depends on nothing but `std` for that reason.

/// The icon as `size` x `size` RGBA pixels (straight alpha), top row first.
pub fn rgba(size: usize) -> Vec<u8> {
    // The shapes are laid out on a 64 x 64 canvas; `scale` converts canvas units to pixels.
    let scale = size as f32 / 64.0;
    let cover = |d: f32| (0.5 - d * scale).clamp(0.0, 1.0);
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let (px, py) = ((x as f32 + 0.5) / scale, (y as f32 + 0.5) / scale);
            // Rounded square, radius 14, inset 2.
            let (hx, hy) = ((px - 32.0).abs() - 16.0, (py - 32.0).abs() - 16.0);
            let outside = hx.max(0.0).hypot(hy.max(0.0)) + hx.max(hy).min(0.0) - 14.0;
            let a_bg = cover(outside);
            // Magnifier: ring centred (28, 28) radius 11, stroke 5; handle
            // from the ring to (46, 46), stroke 6.
            let ring = ((px - 28.0).hypot(py - 28.0) - 11.0).abs() - 2.5;
            let (ax, ay, bx, by) = (37.0, 37.0, 46.0, 46.0);
            let t = (((px - ax) * (bx - ax) + (py - ay) * (by - ay)) / 162.0).clamp(0.0, 1.0);
            let handle = (px - (ax + t * (bx - ax))).hypot(py - (ay + t * (by - ay))) - 3.0;
            let a_fg = cover(ring.min(handle));
            // Vertical gradient for the background.
            let g = py / 64.0;
            let bg = [96.0 - 46.0 * g, 160.0 - 52.0 * g, 255.0 - 20.0 * g];
            let i = (y * size + x) * 4;
            for c in 0..3 {
                rgba[i + c] = (bg[c] * (1.0 - a_fg) + 255.0 * a_fg) as u8;
            }
            rgba[i + 3] = (a_bg * 255.0) as u8;
        }
    }
    rgba
}
