//! Map points in the client's video view to pixels of the remote monitor.

/// Rectangle (x, y, w, h) that a `src_w` x `src_h` image occupies when scaled
/// to fit `view_w` x `view_h` with its aspect ratio kept and centred.
pub fn fit_rect(view_w: f64, view_h: f64, src_w: f64, src_h: f64) -> (f64, f64, f64, f64) {
    if view_w <= 0.0 || view_h <= 0.0 || src_w <= 0.0 || src_h <= 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let scale = (view_w / src_w).min(view_h / src_h);
    let (w, h) = (src_w * scale, src_h * scale);
    ((view_w - w) / 2.0, (view_h - h) / 2.0, w, h)
}

/// Convert a view point to stream pixels. Points in the letterbox bars are
/// clamped to the nearest edge and reported as outside.
pub fn to_stream(
    px: f64,
    py: f64,
    view_w: f64,
    view_h: f64,
    src_w: u32,
    src_h: u32,
) -> (f64, f64, bool) {
    let (sw, sh) = (f64::from(src_w), f64::from(src_h));
    let (x0, y0, w, h) = fit_rect(view_w, view_h, sw, sh);
    if w == 0.0 || h == 0.0 {
        return (0.0, 0.0, false);
    }
    let sx = (px - x0) * sw / w;
    let sy = (py - y0) * sh / h;
    let inside = (0.0..sw).contains(&sx) && (0.0..sh).contains(&sy);
    // Mutter treats the right and bottom edges as part of the next monitor.
    (sx.clamp(0.0, sw - 0.001), sy.clamp(0.0, sh - 0.001), inside)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn same_size_is_identity() {
        let (x, y, inside) = to_stream(100.0, 200.0, 1920.0, 1080.0, 1920, 1080);
        assert!(close(x, 100.0) && close(y, 200.0) && inside);
    }

    #[test]
    fn letterboxed() {
        // 4:3 stream in a 16:9 view: bars left and right.
        let (x0, y0, w, h) = fit_rect(1920.0, 1080.0, 1440.0, 1080.0);
        assert!(close(x0, 240.0) && close(y0, 0.0) && close(w, 1440.0) && close(h, 1080.0));
        let (x, _, inside) = to_stream(100.0, 10.0, 1920.0, 1080.0, 1440, 1080);
        assert!(close(x, 0.0) && !inside);
        let (x, _, inside) = to_stream(1900.0, 10.0, 1920.0, 1080.0, 1440, 1080);
        assert!(x < 1440.0 && x > 1439.9 && !inside);
    }

    #[test]
    fn scaled_down() {
        let (x, y, inside) = to_stream(480.0, 270.0, 960.0, 540.0, 1920, 1080);
        assert!(close(x, 960.0) && close(y, 540.0) && inside);
    }

    #[test]
    fn empty_view() {
        assert_eq!(to_stream(1.0, 1.0, 0.0, 0.0, 1920, 1080), (0.0, 0.0, false));
    }
}
