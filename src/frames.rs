//! Frame layout and CPU composition into XRGB8888 (little-endian BGRX) buffers.
//!
//! Frames are never upscaled here: the compositor scales the buffer to the
//! output through wp_viewporter while compositing, so small media stays small
//! in memory and no extra GPU pass is spent by this process.

use image::RgbaImage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Buffer size presented to the compositor.
    pub frame: (u32, u32),
    /// Source size after scaling, before cropping (fill) or padding (fit).
    pub scaled: (u32, u32),
}

fn even(value: f64, round_even: bool) -> u32 {
    let v = value.round().max(1.0) as u32;
    if round_even { (v + 1) & !1 } else { v }
}

/// `source` and `output` are pixel sizes; `scaling` is fill, fit or stretch.
pub fn layout(source: (u32, u32), output: (u32, u32), scaling: &str, round_even: bool) -> Layout {
    let (sw, sh) = (source.0.max(1) as f64, source.1.max(1) as f64);
    let (w, h) = (output.0.max(1) as f64, output.1.max(1) as f64);
    match scaling {
        "stretch" => {
            let frame = (even(w.min(sw), round_even), even(h.min(sh), round_even));
            Layout { frame, scaled: frame }
        }
        mode => {
            let s = if mode == "fit" { (w / sw).min(h / sh) } else { (w / sw).max(h / sh) };
            let shrink = (1.0 / s).min(1.0);
            let k = s.min(1.0);
            let frame = (even(w * shrink, round_even), even(h * shrink, round_even));
            let mut scaled = (even(sw * k, round_even), even(sh * k, round_even));
            if mode != "fit" {
                // Rounding must never leave the cover smaller than the frame.
                scaled = (scaled.0.max(frame.0), scaled.1.max(frame.1));
            } else {
                scaled = (scaled.0.min(frame.0), scaled.1.min(frame.1));
            }
            Layout { frame, scaled }
        }
    }
}

/// ffmpeg filter chain producing exactly `layout.frame` BGRX frames.
pub fn ffmpeg_filter(layout: &Layout, scaling: &str, fps: u32, vaapi: bool) -> String {
    let (fw, fh) = layout.frame;
    let (sw, sh) = layout.scaled;
    let place = match scaling {
        "stretch" => String::new(),
        "fit" => format!(",pad={fw}:{fh}:(ow-iw)/2:(oh-ih)/2:black"),
        _ => format!(",crop={fw}:{fh}"),
    };
    if vaapi {
        format!("fps={fps},scale_vaapi=w={sw}:h={sh}:format=bgr0,hwdownload,format=bgr0{place}")
    } else {
        format!("fps={fps},scale={sw}:{sh}:flags=bilinear,format=bgr0{place}")
    }
}

/// Compose an RGBA image into `out` (frame-sized BGRX) following `layout`.
pub fn compose(image: &RgbaImage, layout: &Layout, scaling: &str, out: &mut [u8]) {
    let (fw, fh) = layout.frame;
    let scaled_owned;
    let scaled: &RgbaImage = if image.dimensions() == layout.scaled {
        image
    } else if scaling == "stretch" || layout.scaled.0 > image.width() || layout.scaled.1 > image.height() {
        scaled_owned = image::imageops::resize(image, layout.scaled.0, layout.scaled.1, image::imageops::FilterType::Triangle);
        &scaled_owned
    } else {
        // Area-averaging downscale: fast and alias-free for photos.
        scaled_owned = image::imageops::thumbnail(image, layout.scaled.0, layout.scaled.1);
        &scaled_owned
    };
    let (sw, sh) = scaled.dimensions();
    out[..(fw * fh * 4) as usize].fill(0);
    // Offsets of the visible region in the source (crop) and destination (pad).
    let (src_x, dst_x, width) = if sw >= fw { ((sw - fw) / 2, 0, fw) } else { (0, (fw - sw) / 2, sw) };
    let (src_y, dst_y, height) = if sh >= fh { ((sh - fh) / 2, 0, fh) } else { (0, (fh - sh) / 2, sh) };
    let raw = scaled.as_raw();
    for row in 0..height {
        let src = (((src_y + row) * sw + src_x) * 4) as usize;
        let dst = (((dst_y + row) * fw + dst_x) * 4) as usize;
        let src = &raw[src..src + (width * 4) as usize];
        let dst = &mut out[dst..dst + (width * 4) as usize];
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            // Premultiply against black: wallpapers have no transparency.
            let a = s[3] as u16;
            d[0] = ((s[2] as u16 * a + 127) / 255) as u8;
            d[1] = ((s[1] as u16 * a + 127) / 255) as u8;
            d[2] = ((s[0] as u16 * a + 127) / 255) as u8;
            d[3] = 0xff;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_upscales_small_media() {
        let l = layout((480, 270), (1920, 1200), "fill", false);
        assert_eq!(l.scaled, (480, 270));
        assert_eq!(l.frame, (432, 270));
        let l = layout((480, 270), (1920, 1200), "fit", false);
        assert_eq!((l.frame, l.scaled), ((480, 300), (480, 270)));
    }

    #[test]
    fn downscales_large_media_to_output() {
        let l = layout((3840, 2160), (1920, 1080), "fill", true);
        assert_eq!((l.frame, l.scaled), ((1920, 1080), (1920, 1080)));
        let l = layout((4000, 3000), (1920, 1080), "fill", true);
        assert_eq!(l.frame, (1920, 1080));
        assert_eq!(l.scaled, (1920, 1440));
        let l = layout((4000, 3000), (1920, 1080), "stretch", true);
        assert_eq!(l.frame, (1920, 1080));
    }

    #[test]
    fn composes_centered_crop_and_pad() {
        let mut image = RgbaImage::new(4, 2);
        image.put_pixel(1, 0, image::Rgba([255, 0, 0, 255]));
        let l = Layout { frame: (2, 2), scaled: (4, 2) };
        let mut out = vec![0u8; 16];
        compose(&image, &l, "fill", &mut out);
        assert_eq!(&out[0..4], &[0, 0, 255, 255], "red becomes BGRX");
        let l = Layout { frame: (4, 4), scaled: (4, 2) };
        let mut out = vec![9u8; 64];
        compose(&image, &l, "fit", &mut out);
        assert_eq!(&out[0..4], &[0, 0, 0, 0], "letterbox is black");
        assert_eq!(&out[16 + 4..16 + 8], &[0, 0, 255, 255]);
    }

    #[test]
    fn filters_match_scaling_mode() {
        let l = layout((3840, 2160), (1920, 1200), "fill", true);
        let f = ffmpeg_filter(&l, "fill", 30, true);
        assert!(f.starts_with("fps=30,scale_vaapi=w=2134:h=1200:format=bgr0"));
        assert!(f.ends_with(",crop=1920:1200"));
        assert!(ffmpeg_filter(&l, "fit", 24, false).contains("pad="));
    }
}
