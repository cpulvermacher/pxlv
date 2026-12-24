//! Generates the sample pictures for the README screenshot (see
//! util/screenshot.sh): `cargo run --release --example sample_pictures DIR`.

use std::path::Path;

use rayon::prelude::*;

const W: u32 = 1800;
const H: u32 = 1200;

type Rgb = [f64; 3];

fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

fn add(c: Rgb, d: Rgb, f: f64) -> Rgb {
    std::array::from_fn(|i| c[i] + d[i] * f)
}

fn hash(n: i32) -> f64 {
    let x = (n as u32).wrapping_mul(374761393).wrapping_add(668265263);
    let x = (x ^ (x >> 13)).wrapping_mul(1274126177);
    f64::from((x ^ (x >> 16)) & 0xffffff) / 16777216.0
}

/// Smooth noise in 0..1.
fn noise(x: f64, seed: i32) -> f64 {
    let (i, f) = (x.floor() as i32, x - x.floor());
    let f = f * f * (3.0 - 2.0 * f);
    let at = |i: i32| hash(i.wrapping_add(seed * 7919));
    at(i) * (1.0 - f) + at(i + 1) * f
}

fn fbm(x: f64, seed: i32, octaves: i32) -> f64 {
    (0..octaves)
        .map(|i| 0.5f64.powi(i + 1) * noise(x * 2.03f64.powi(i), seed + i * 31))
        .sum()
}

fn clouds(x: f64, y: f64, seed: i32) -> f64 {
    (0..5)
        .map(|i| {
            let (x, y, s) = (x * 2f64.powi(i), y * 2f64.powi(i), seed + i * 101);
            let (j, f) = (y.floor() as i32, y - y.floor());
            let f = f * f * (3.0 - 2.0 * f);
            let n = noise(x, s + j * 13) * (1.0 - f) + noise(x, s + (j + 1) * 13) * f;
            0.5f64.powi(i + 1) * n
        })
        .sum()
}

#[rustfmt::skip]
const PALETTES: [[Rgb; 5]; 5] = [
    [[0., 7., 100.], [32., 107., 203.], [237., 255., 255.], [255., 170., 0.], [0., 2., 20.]],
    [[40., 5., 50.], [190., 30., 90.], [255., 190., 160.], [40., 160., 150.], [10., 10., 40.]],
    [[4., 40., 20.], [30., 130., 60.], [220., 240., 150.], [180., 110., 30.], [20., 20., 10.]],
    [[20., 10., 40.], [90., 40., 160.], [240., 200., 255.], [250., 120., 90.], [30., 5., 20.]],
    [[5., 30., 50.], [20., 140., 160.], [250., 250., 220.], [230., 90., 60.], [25., 8., 25.]],
];

fn palette(k: usize, t: f64) -> Rgb {
    const STOPS: [f64; 6] = [0.0, 0.16, 0.42, 0.6425, 0.8575, 1.0];
    let t = t.rem_euclid(1.0);
    let i = (0..4).find(|&i| t <= STOPS[i + 1]).unwrap_or(4);
    let f = (t - STOPS[i]) / (STOPS[i + 1] - STOPS[i]);
    mix(PALETTES[k][i], PALETTES[k][(i + 1) % 5], f)
}

struct Julia {
    c: (f64, f64),
    width: f64,
    center: (f64, f64),
    palette: usize,
    /// Color cycles per sqrt(iteration), and offset.
    color: (f64, f64),
}

fn julia(j: &Julia, x: f64, y: f64) -> Rgb {
    let scale = j.width / f64::from(W);
    let mut zx = (x - f64::from(W) / 2.0) * scale + j.center.0;
    let mut zy = (y - f64::from(H) / 2.0) * scale + j.center.1;
    for i in 0..700 {
        let r2 = zx * zx + zy * zy;
        if r2 > 1e4 {
            let s = f64::from(i) + 1.0 - (r2.ln() / 2.0).log2();
            return palette(j.palette, s.max(0.0).sqrt() * j.color.0 + j.color.1);
        }
        (zx, zy) = (zx * zx - zy * zy + j.c.0, 2.0 * zx * zy + j.c.1);
    }
    [0.0, 0.0, 5.0]
}

fn dunes(seed: i32, x: f64, y: f64) -> Rgb {
    let (top, bottom, sand) = [
        ([110., 165., 220.], [235., 225., 205.], [214., 160., 100.]),
        ([75., 50., 110.], [240., 130., 100.], [190., 95., 60.]),
        ([150., 190., 215.], [240., 235., 220.], [222., 190., 140.]),
    ][seed as usize % 3];
    let (u, v) = (x / f64::from(W), y / f64::from(H));
    let mut c = mix(top, bottom, v / 0.5);
    for l in 0..5 {
        let lf = f64::from(l);
        let wave = u * (5.0 + lf) + f64::from(seed) + lf * 2.1;
        let edge =
            0.42 + lf * 0.12 + 0.2 * (fbm(u * (2.2 + lf * 0.3) + lf * 5.0, seed * 17 + l, 2) - 0.5)
                - 0.05 * wave.sin().abs();
        if v > edge {
            let shade = 0.5 + 0.5 * (wave * 2.0 - (v - edge) * 12.5).sin();
            let f = (0.62 + 0.09 * lf) * (0.72 + 0.4 * shade);
            let ripple = 3.0 * (v * 220.0 + fbm(u * 8.0, seed, 3) * 14.0).sin();
            c = add([25.0 - lf * 5.0 + ripple; 3], sand, f);
        }
    }
    c
}

fn mountains(seed: i32, night: bool, x: f64, y: f64) -> Rgb {
    let (top, bottom, near) = if night {
        ([6., 8., 28.], [25., 45., 80.], [4., 6., 14.])
    } else {
        [
            ([70., 130., 200.], [225., 232., 240.], [25., 50., 75.]),
            ([60., 40., 100.], [255., 150., 90.], [30., 18., 45.]),
            ([90., 160., 190.], [245., 225., 190.], [20., 55., 50.]),
            ([120., 90., 150.], [250., 190., 170.], [50., 30., 65.]),
        ][seed as usize % 4]
    };
    let (u, v) = (x / f64::from(W), y / f64::from(H));
    let sf = f64::from(seed);
    let mut c = mix(top, bottom, v / 0.65);
    if night {
        // Stars, then an aurora with a sharp lower edge.
        let (gx, gy) = ((x / 9.0).floor(), (y / 9.0).floor());
        let cell = gx as i32 * 7 + gy as i32 * 4013 + seed;
        if hash(cell) > 0.985 {
            let d = (x - gx * 9.0 - 4.5).hypot(y - gy * 9.0 - 4.5);
            c = add(c, [255.0; 3], (-d * d / (1.2 + 2.0 * hash(cell + 1))).exp());
        }
        let d = v - fbm(u * 3.0 + sf, seed * 5, 4) * 0.55 + 0.05;
        let rays = 0.35 + 0.65 * fbm(u * 45.0 + sf, seed * 9, 3);
        let glow = rays * (if d > 0.0 { -22.0 * d } else { 4.0 * d }).exp();
        c = add(
            c,
            mix([60., 255., 150.], [150., 70., 230.], -d * 3.0),
            glow * 0.8,
        );
    } else {
        let d = ((u - 0.2 - 0.6 * hash(seed * 3)) * 1.5).hypot(v - 0.26);
        c = add(c, [110., 99., 77.], (-d * d * 30.0).exp());
        c = mix(c, [255., 250., 235.], (0.045 - d) * 600.0);
        let cloud = clouds(u * 4.0, v * 14.0, seed * 3);
        c = mix(
            c,
            [255., 250., 245.],
            (cloud - 0.52) * 2.2 * (1.0 - v * 1.4),
        );
    }
    for l in 0..6 {
        let lf = f64::from(l);
        let ridge = fbm(u * (2.5 + lf * 0.8) + lf * 9.0, seed * 23 + l * 3, 8);
        let edge = 0.40 + lf * 0.095 + (0.34 - lf * 0.035) * (0.5 - ridge);
        if v > edge {
            let t = (lf + 1.0) / 6.0;
            let haze = if night { 0.05 } else { 0.28 };
            c = mix(bottom, near, 0.25 + 0.75 * t);
            c = mix(c, bottom, haze * (v - edge) / 0.16 * (1.0 - t));
        }
    }
    c
}

fn save(path: &Path, color: impl Fn(f64, f64) -> Rgb + Sync) {
    let mut buf = vec![0u8; (W * H * 3) as usize];
    buf.par_chunks_mut(W as usize * 3)
        .enumerate()
        .for_each(|(y, row)| {
            for (x, px) in row.chunks_mut(3).enumerate() {
                let mut sum = [0.0; 3];
                for s in 0..9 {
                    let sub = |i: i32| (f64::from(i) + 0.5) / 3.0;
                    let c = color(x as f64 + sub(s % 3), y as f64 + sub(s / 3));
                    sum = add(sum, c.map(|v| v.clamp(0.0, 255.0)), 1.0 / 9.0);
                }
                px.copy_from_slice(&sum.map(|v| v as u8));
            }
        });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    image::codecs::jpeg::JpegEncoder::new_with_quality(file, 92)
        .encode(&buf, W, H, image::ExtendedColorType::Rgb8)
        .unwrap();
}

fn main() {
    let dir = std::env::args_os()
        .nth(1)
        .expect("usage: sample_pictures DIR");
    let dir = Path::new(&dir);
    #[rustfmt::skip]
    let fractals = [
        // c, width, center, palette, color
        ((-0.8, 0.156), 3.3, (0.0, 0.0), 0, (0.13, 0.74)),
        ((0.285, 0.01), 1.7, (0.0, 0.0), 1, (0.12, 0.0)),
        ((-0.7269, 0.1889), 1.0, (0.1, 0.1), 2, (0.1, 0.0)),
        ((-0.4, 0.6), 2.6, (0.0, 0.0), 4, (0.13, 0.0)),
        ((-0.70176, -0.3842), 1.3, (0.2, 0.0), 3, (0.12, 0.0)),
        ((-0.835, -0.2321), 1.2, (0.0, 0.0), 0, (0.12, 0.1)),
        ((0.355, 0.355), 1.2, (0.0, 0.0), 4, (0.11, 0.1)),
        ((-0.75, 0.11), 2.8, (0.0, 0.0), 1, (0.12, 0.1)),
    ];
    for (i, (c, width, center, palette, color)) in (1..).zip(fractals) {
        let j = Julia {
            c,
            width,
            center,
            palette,
            color,
        };
        save(&dir.join(format!("Fractals/julia_{i:02}.jpg")), |x, y| {
            julia(&j, x, y)
        });
    }
    for i in 1..=3 {
        save(&dir.join(format!("Desert/dunes_{i:02}.jpg")), |x, y| {
            dunes(i - 1, x, y)
        });
    }
    for i in 1..=6 {
        save(
            &dir.join(format!("Landscapes/mountains_{i:02}.jpg")),
            |x, y| mountains(i, false, x, y),
        );
    }
    for i in 1..=5 {
        save(&dir.join(format!("Night/aurora_{i:02}.jpg")), |x, y| {
            mountains(i, true, x, y)
        });
    }
}
