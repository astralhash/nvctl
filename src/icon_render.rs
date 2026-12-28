use std::f32::consts::{PI, TAU};

#[derive(Clone, Copy)]
struct Rgba {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

impl Rgba {
    const TRANSPARENT: Self = Self {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    const fn from_hex(hex: u32, a: f32) -> Self {
        Self {
            r: ((hex >> 16) & 0xff) as f32 / 255.0,
            g: ((hex >> 8) & 0xff) as f32 / 255.0,
            b: (hex & 0xff) as f32 / 255.0,
            a,
        }
    }

    fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        Self {
            r: self.r + (other.r - self.r) * t,
            g: self.g + (other.g - self.g) * t,
            b: self.b + (other.b - self.b) * t,
            a: self.a + (other.a - self.a) * t,
        }
    }

    /// Standard Porter-Duff "over" blend (`self` over `dst`).
    fn over(self, dst: Self) -> Self {
        let out_a = self.a + dst.a * (1.0 - self.a);
        if out_a <= 1e-5 {
            return Self::TRANSPARENT;
        }
        Self {
            r: (self.r * self.a + dst.r * dst.a * (1.0 - self.a)) / out_a,
            g: (self.g * self.a + dst.g * dst.a * (1.0 - self.a)) / out_a,
            b: (self.b * self.a + dst.b * dst.a * (1.0 - self.a)) / out_a,
            a: out_a,
        }
    }
}

fn rounded_box_sdf(x: f32, y: f32, half_extent: f32, radius: f32) -> f32 {
    let qx = x.abs() - (half_extent - radius);
    let qy = y.abs() - (half_extent - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

/// Evaluates the procedural `nvctl` GPU turbine icon at normalized coordinates `[-1, 1] x [-1, 1]`.
/// When `compact_tray` is true, uses a higher-contrast 3-blade silhouette tuned for 16–24px icons.
fn sample_icon(nx: f32, ny: f32, compact_tray: bool) -> Rgba {
    let box_sdf = rounded_box_sdf(nx, ny, 0.94, 0.28);
    if box_sdf > 0.0 {
        return Rgba::TRANSPARENT;
    }

    // 1. Dark rounded squircle base with subtle vertical gradient
    let grad_t = ((ny + 1.0) * 0.5).clamp(0.0, 1.0);
    let mut col = Rgba::from_hex(0x181e2a, 1.0).lerp(Rgba::from_hex(0x0b0e14, 1.0), grad_t);

    // Subtle outer bevel border
    let border_w = if compact_tray { 0.11 } else { 0.065 };
    if box_sdf > -border_w {
        let rim = Rgba::from_hex(0x364152, 1.0).lerp(Rgba::from_hex(0x76b900, 1.0), 0.35);
        col = rim.over(col);
    }

    let r = (nx * nx + ny * ny).sqrt();
    let angle = ny.atan2(nx);

    // 2. Recessed circular fan shroud
    let shroud_r = if compact_tray { 0.78 } else { 0.74 };
    if r < shroud_r {
        let well = Rgba::from_hex(0x090c11, 1.0);
        col = well.over(col);
    }

    // Outer shroud ring + cyan telemetry accent arc (top-right quadrant)
    let ring_w = if compact_tray { 0.07 } else { 0.045 };
    if (r - shroud_r).abs() < ring_w {
        let is_cyan_arc = !compact_tray && (-PI * 0.65..=-PI * 0.08).contains(&angle);
        let ring_col = if is_cyan_arc {
            Rgba::from_hex(0x38bdf8, 0.95)
        } else {
            Rgba::from_hex(0x273040, 0.95)
        };
        col = ring_col.over(col);
    }

    // 3. Swept green turbine blades
    let hub_r = if compact_tray { 0.24 } else { 0.20 };
    let blade_outer_r = shroud_r - if compact_tray { 0.05 } else { 0.04 };
    if r >= hub_r * 0.85 && r <= blade_outer_r {
        let num_blades = if compact_tray { 3.0 } else { 5.0 };
        let twist = if compact_tray { 1.35 } else { 1.55 };
        let swept = (angle + r * twist).rem_euclid(TAU);
        let sector = TAU / num_blades;
        let phase = (swept % sector) / sector;

        let r_norm = ((r - hub_r) / (blade_outer_r - hub_r)).clamp(0.0, 1.0);
        let blade_width = if compact_tray {
            0.54 - 0.10 * r_norm
        } else {
            0.50 - 0.12 * r_norm
        };
        if phase < blade_width {
            let edge_t = (phase / blade_width).clamp(0.0, 1.0);
            let inner_green = Rgba::from_hex(0x5ea300, 1.0);
            let bright_green = Rgba::from_hex(0x88d800, 1.0);
            let highlight = Rgba::from_hex(0xc2ff4d, 1.0);
            let mut blade_col = inner_green.lerp(bright_green, r_norm);
            if edge_t < 0.25 {
                blade_col = blade_col.lerp(highlight, (1.0 - edge_t / 0.25) * 0.55);
            }
            col = blade_col.over(col);
        }
    }

    // 4. Center hub cap
    if r < hub_r {
        let hub_ring = hub_r * 0.72;
        if r > hub_ring {
            col = Rgba::from_hex(0x1f2735, 1.0).over(col);
        } else {
            let dot =
                Rgba::from_hex(0xe6edf3, 1.0).lerp(Rgba::from_hex(0x94a3b8, 1.0), r / hub_ring);
            col = dot.over(col);
        }
    }

    col
}

/// Renders the `nvctl` icon into top-down 32-bit BGRA pixels with 4x4 supersampled anti-aliasing.
pub fn render_icon_bgra(size: usize, compact_tray: bool) -> Vec<u32> {
    let mut out = vec![0u32; size * size];
    const SS: usize = 4;
    let inv_ss = 1.0 / SS as f32;
    let inv_samples = 1.0 / (SS * SS) as f32;

    for y in 0..size {
        for x in 0..size {
            let mut sum_r = 0.0f32;
            let mut sum_g = 0.0f32;
            let mut sum_b = 0.0f32;
            let mut sum_a = 0.0f32;

            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = (x as f32 + (sx as f32 + 0.5) * inv_ss) / size as f32;
                    let fy = (y as f32 + (sy as f32 + 0.5) * inv_ss) / size as f32;
                    let nx = fx * 2.0 - 1.0;
                    let ny = fy * 2.0 - 1.0;
                    let s = sample_icon(nx, ny, compact_tray);
                    sum_r += s.r * s.a;
                    sum_g += s.g * s.a;
                    sum_b += s.b * s.a;
                    sum_a += s.a;
                }
            }

            let a = (sum_a * inv_samples).clamp(0.0, 1.0);
            let (r, g, b) = if a > 1e-4 {
                (
                    (sum_r * inv_samples / a).clamp(0.0, 1.0),
                    (sum_g * inv_samples / a).clamp(0.0, 1.0),
                    (sum_b * inv_samples / a).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };

            let a8 = (a * 255.0).round() as u32;
            let r8 = (r * 255.0).round() as u32;
            let g8 = (g * 255.0).round() as u32;
            let b8 = (b * 255.0).round() as u32;
            out[y * size + x] = (a8 << 24) | (r8 << 16) | (g8 << 8) | b8;
        }
    }
    out
}
