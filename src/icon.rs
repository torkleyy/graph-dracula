//! The logo: three traces that form the face of a vampire. Drawn here to avoid shipping an image decoder.

use eframe::egui::{IconData, Pos2, lerp, pos2, vec2};

const EYES: &str = "M40 47.5 L61 58 C58 69 42 67.5 40 47.5 Z M88 47.5 L67 58 C70 69 86 67.5 88 47.5 Z";
const FANGS: &str = "M39 92 L48 114 L57 92 Z M71 92 L80 114 L89 92 Z";
const EARS: &str = "M0 52 L12 52 C23 52 28 43 32 31 C35 43 40 47 44 45 L47 17 L58 39 C61 41 67 41 70 39 \
                    L81 17 L84 45 C88 47 93 43 96 31 C100 43 105 52 116 52 L128 52";
const SNOUT: &str = "M0 74 L22 74 C32 74 36 70 44 70 C54 70 58 78 64 78 C70 78 74 70 84 70 C92 70 96 74 106 74 L128 74";
const JAW: &str = "M0 92 L39 92 L48 114 L57 92 L71 92 L80 114 L89 92 L128 92";

type Shape = (&'static str, u32, f32);

/// The SVG paths from back to front, on a square of 128, each with its colour and the width of its line, or 0 if it
/// is filled. `web/icon.svg` is a simpler version for browser tabs.
const SHAPES: [Shape; 5] = [
    (EYES, 0xf38ba8, 0.0),
    (FANGS, 0xeff1f5, 0.0),
    (EARS, 0xcba6f7, 6.0),
    (SNOUT, 0x89b4fa, 6.0),
    (JAW, 0xfab387, 6.0),
];

/// The colours at the top and the bottom of the tile.
const TILE: [u32; 2] = [0x313244, 0x11111b];

pub fn draw(size: usize) -> IconData {
    paint(size, SHAPES)
}

fn paint<const N: usize>(size: usize, shapes: [Shape; N]) -> IconData {
    let scale = size as f32 / 128.0;
    let shapes = shapes.map(|(path, ink, width)| (lines(path), rgb(ink), width));
    let [top, bottom] = TILE.map(rgb);
    let mut rgba = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        let v = (y as f32 + 0.5) / scale;
        // Only the lines near this row can touch it: half the width of a trace, and a pixel for the soft edge.
        let reach = 4.0 + 1.0 / scale;
        let near = |[a, b]: &[Pos2; 2]| a.y.min(b.y) - reach < v && v < a.y.max(b.y) + reach;
        let row = shapes
            .each_ref()
            .map(|(lines, ink, width)| (lines.iter().copied().filter(near).collect::<Vec<_>>(), *ink, *width));
        for x in 0..size {
            let p = pos2((x as f32 + 0.5) / scale, v);
            // How much of the pixel is covered, from the distance to the edge, which is positive inside.
            let cover = |inside: f32| (inside * scale + 0.5).clamp(0.0, 1.0);
            let corner = vec2(((p.x - 64.0).abs() - 32.0).max(0.0), ((p.y - 64.0).abs() - 32.0).max(0.0));
            let tile = cover(27.0 - corner.length());
            let mut c = mix(top, bottom, ((p.y - 5.0) / 118.0).clamp(0.0, 1.0));
            for (lines, ink, width) in &row {
                let d = lines.iter().map(|&[a, b]| distance(p, a, b)).fold(f32::INFINITY, f32::min);
                let filled = *width == 0.0 && lines.iter().filter(|&&[a, b]| crosses(p, a, b)).count() % 2 == 1;
                c = mix(c, *ink, cover(if filled { d } else { width / 2.0 - d }));
            }
            rgba.extend(c.map(|v| v.round() as u8));
            rgba.push((tile * 255.0).round() as u8);
        }
    }
    IconData { rgba, width: size as u32, height: size as u32 }
}

fn rgb(v: u32) -> [f32; 3] {
    [16, 8, 0].map(|shift| (v >> shift & 255) as f32)
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [0, 1, 2].map(|k| lerp(a[k]..=b[k], t))
}

fn distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let t = (p - a).dot(b - a) / (b - a).length_sq();
    p.distance(a + (b - a) * t.clamp(0.0, 1.0))
}

/// Whether a line to the right of `p` crosses the one from `a` to `b`.
fn crosses(p: Pos2, a: Pos2, b: Pos2) -> bool {
    (a.y > p.y) != (b.y > p.y) && p.x < lerp(a.x..=b.x, (p.y - a.y) / (b.y - a.y))
}

/// The straight lines of an SVG path of absolute M, L, C and Z commands, with the curves split up.
fn lines(path: &str) -> Vec<[Pos2; 2]> {
    let mut lines = Vec::new();
    let (mut start, mut at) = (Pos2::ZERO, Pos2::ZERO);
    let mut words = path.split([' ', 'M', 'L', 'C']).filter(|w| !w.is_empty() && *w != "Z").map(|w| w.parse().unwrap());
    let mut point = || pos2(words.next().unwrap(), words.next().unwrap());
    for command in path.chars().filter(char::is_ascii_uppercase) {
        let from = at;
        match command {
            'M' => {
                (start, at) = {
                    let p = point();
                    (p, p)
                }
            }
            'C' => {
                const STEPS: usize = 10;
                let (b, c, d) = (point(), point(), point());
                for k in 1..=STEPS {
                    let t = k as f32 / STEPS as f32;
                    let [ab, bc, cd] = [(from, b), (b, c), (c, d)].map(|(a, b)| a.lerp(b, t));
                    let next = ab.lerp(bc, t).lerp(bc.lerp(cd, t), t);
                    lines.push([at, next]);
                    at = next;
                }
            }
            _ => {
                at = if command == 'Z' { start } else { point() };
                // A curve may already have closed the shape.
                if at != from {
                    lines.push([from, at]);
                }
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The icon that Windows shows for the program, see start/build.rs.
    const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icon.ico");

    /// The same as in `web/icon.svg`, for sizes at which the traces would blur.
    const SMALL: [Shape; 3] = [
        ("M12 14 L58 38 C52 64 14 60 12 14 Z M116 14 L70 38 C76 64 114 60 116 14 Z", 0xf38ba8, 0.0),
        ("M14 76 L34 116 L54 76 Z M74 76 L94 116 L114 76 Z", 0xeff1f5, 0.0),
        ("M0 76 L14 76 L34 116 L54 76 L74 76 L94 116 L114 76 L128 76", 0xfab387, 8.0),
    ];

    /// The sizes that Windows picks from, for screens with different scales.
    const SIZES: [usize; 7] = [16, 20, 24, 32, 40, 48, 256];

    /// One size as a bitmap, which all versions of Windows and all tools can read.
    fn bitmap(icon: &IconData) -> Vec<u8> {
        let (w, h) = (icon.width, icon.height);
        let mut out = Vec::new();
        // The height counts the mask, too, which nothing uses next to the alpha.
        for v in [40, w, h * 2, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
            out.extend(v.to_le_bytes());
        }
        for row in icon.rgba.chunks(w as usize * 4).rev() {
            out.extend(row.chunks(4).flat_map(|c| [c[2], c[1], c[0], c[3]]));
        }
        out.resize(out.len() + (w.div_ceil(32) * 4 * h) as usize, 0);
        out
    }

    fn packed(icon: &IconData) -> Vec<u8> {
        let mut out = Vec::new();
        let mut png = png::Encoder::new(&mut out, icon.width, icon.height);
        png.set_color(png::ColorType::Rgba);
        png.set_compression(png::Compression::High);
        png.write_header().unwrap().write_image_data(&icon.rgba).unwrap();
        out
    }

    /// The head of an icon file, and the images that follow it.
    fn ico(sizes: &[usize]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let of = |size: usize| if size < 32 { paint(size, SMALL) } else { draw(size) };
        let images: Vec<_> = sizes.iter().map(|s| if *s < 256 { bitmap(&of(*s)) } else { packed(&of(*s)) }).collect();
        let mut head = [0u16, 1, sizes.len() as u16].map(u16::to_le_bytes).concat();
        let mut at = 6 + 16 * sizes.len();
        for (size, image) in sizes.iter().zip(&images) {
            // Zero stands for 256.
            head.extend([*size as u8, *size as u8, 0, 0, 1, 0, 32, 0]);
            head.extend([image.len() as u32, at as u32].map(u32::to_le_bytes).concat());
            at += image.len();
        }
        (head, images)
    }

    #[test]
    #[ignore = "writes assets/icon.ico"]
    fn write_the_icon_for_windows() {
        let (head, images) = ico(&SIZES);
        std::fs::write(FILE, [head, images.concat()].concat()).unwrap();
    }

    #[test]
    fn windows_shows_the_same_logo() {
        let file = std::fs::read(FILE).unwrap();
        let (head, images) = ico(&SIZES[..6]);
        let hint = "run `cargo test -p app icon -- --ignored` after changing the logo";
        assert_eq!(file[4], SIZES.len() as u8, "{hint}");
        // Behind the entry of the largest size, whose bytes depend on the version of the encoder.
        let bitmaps = &file[head.len() + 16..];
        // Rounding may differ a little between processors.
        let close = |a: &[u8], b: &[u8]| a.len() <= b.len() && a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= 2);
        assert!(close(&images.concat(), bitmaps), "{hint}");
    }

    #[test]
    fn draws_the_face_on_a_tile() {
        let icon = draw(128);
        let at = |x: usize, y: usize| &icon.rgba[(y * 128 + x) * 4..][..4];
        assert_eq!(at(0, 0)[3], 0, "outside the tile");
        assert_eq!(at(64, 78), [137, 180, 250, 255].as_slice(), "snout");
        assert_eq!(at(48, 60), [243, 139, 168, 255].as_slice(), "eye");
        assert_eq!(at(48, 98), [239, 241, 245, 255].as_slice(), "fang");
    }
}
