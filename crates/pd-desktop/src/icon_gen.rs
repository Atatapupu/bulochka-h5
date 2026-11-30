// Programmatic warm gold-on-graphite Hand2Note 5 emblem renderer.
// Shared between `build.rs` (Windows PE `.ico` resource) and `src/icon.rs` (runtime RGBA window/taskbar icon).

/// Renders a crisp `size x size` RGBA8 icon with 4x4 supersampled anti-aliasing.
///
/// Palette matches the warm graphite & gold theme:
/// - Background badge: warm graphite `#1e2227` -> `#111315` subtle vertical gradient
/// - Hairline rim: warm antique gold `#e8b873`
/// - Left emblem: geometric poker spade in warm gold
/// - Right numeral: bold champagne-gold `"5"` for Hand2Note 5
pub fn render_pokerdesk_icon_rgba(size: u32) -> Vec<u8> {
    let w = size as usize;
    let h = size as usize;
    let mut out = vec![0u8; w * h * 4];
    const SS: usize = 4;
    let inv_ss = 1.0 / (SS * SS) as f32;

    for py in 0..h {
        for px in 0..w {
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;

            for sy in 0..SS {
                for sx in 0..SS {
                    let u = ((px as f32 + (sx as f32 + 0.5) / SS as f32) / w as f32) * 2.0 - 1.0;
                    let v = ((py as f32 + (sy as f32 + 0.5) / SS as f32) / h as f32) * 2.0 - 1.0;
                    let (r, g, b, a) = sample_icon(u, v);
                    acc_r += r * a;
                    acc_g += g * a;
                    acc_b += b * a;
                    acc_a += a;
                }
            }

            let a = (acc_a * inv_ss).clamp(0.0, 1.0);
            let idx = (py * w + px) * 4;
            if a > 1e-4 {
                let r = (acc_r * inv_ss / a).clamp(0.0, 1.0);
                let g = (acc_g * inv_ss / a).clamp(0.0, 1.0);
                let b = (acc_b * inv_ss / a).clamp(0.0, 1.0);
                out[idx] = (r * 255.0 + 0.5) as u8;
                out[idx + 1] = (g * 255.0 + 0.5) as u8;
                out[idx + 2] = (b * 255.0 + 0.5) as u8;
                out[idx + 3] = (a * 255.0 + 0.5) as u8;
            }
        }
    }

    out
}

/// Signed distance to a rounded box centered at origin with half-extents `(bx, by)` and corner radius `r`.
#[inline]
fn sd_rounded_box(x: f32, y: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = x.abs() - (bx - r);
    let qy = y.abs() - (by - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Returns `true` if local coordinates `(lx, ly)` lie inside a unit poker spade centered at `(0, 0)`.
#[inline]
fn inside_unit_spade(lx: f32, ly: f32) -> bool {
    let x = lx.abs();

    // Upper pointed crown (`ly` from -0.64 apex down to +0.08 lobe equator)
    if (-0.64..=0.08).contains(&ly) {
        let t = (ly + 0.64) / (0.08 + 0.64);
        let half_w = 0.50 * (t.powf(1.22) * (1.0 - 0.14 * (t - 0.55).max(0.0)));
        if x <= half_w {
            return true;
        }
    }

    // Two symmetric circular bottom lobes
    let cx = x - 0.235;
    let cy = ly - 0.115;
    if cx * cx + cy * cy <= 0.255 * 0.255 {
        return true;
    }

    // Center bridge joining lobes
    if x <= 0.24 && (-0.06..=0.22).contains(&ly) {
        return true;
    }

    // Flared stem & pedestal foot
    if (0.20..=0.62).contains(&ly) {
        let s = (ly - 0.20) / 0.42;
        let stem_w = 0.072 + 0.22 * s * s;
        if x <= stem_w {
            return true;
        }
    }

    false
}

/// Positioned left-side gold spade emblem.
#[inline]
fn inside_spade(u: f32, v: f32) -> bool {
    let lx = (u + 0.31) / 0.68;
    let ly = (v - 0.01) / 0.78;
    inside_unit_spade(lx, ly)
}

/// Bold geometric `"5"` on the right half (`u` in `[0.06, 0.66]`, `v` in `[-0.48, +0.48]`).
#[inline]
fn inside_five(u: f32, v: f32) -> bool {
    // 1. Top horizontal bar
    if (0.12..=0.62).contains(&u) && (-0.48..=-0.31).contains(&v) {
        return true;
    }

    // 2. Left vertical stem connecting top bar down into belly shoulder
    if (0.12..=0.29).contains(&u) && (-0.48..=0.02).contains(&v) {
        return true;
    }

    // 3. Smooth circular lower belly (`center = (0.35, 0.17)`, outer R = 0.31, inner R = 0.145)
    let dx = u - 0.35;
    let dy = v - 0.17;
    let dist2 = dx * dx + dy * dy;
    let outer_r = 0.315;
    let inner_r = 0.148;
    if dist2 <= outer_r * outer_r && dist2 >= inner_r * inner_r {
        // Open mouth on the mid-left side of the "5" (`dx < -0.06` and `dy` in `(-0.10, +0.08)`)
        let in_opening = dx < -0.04 && dy > -0.03 && dy < 0.11;
        if !in_opening {
            return true;
        }
    }

    // 4. Clean left-shoulder bridge joining vertical stem to top of belly curve
    if (0.12..=0.35).contains(&u) && (-0.145..=0.02).contains(&v) {
        return true;
    }

    // 5. Rounded bottom-left terminal cap of the "5"
    let tx = u - 0.19;
    let ty = v - 0.34;
    if tx * tx + ty * ty <= 0.088 * 0.088 {
        return true;
    }

    false
}

#[inline]
fn inside_emblem(u: f32, v: f32) -> bool {
    inside_spade(u, v) || inside_five(u, v)
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

#[inline]
fn sample_icon(u: f32, v: f32) -> (f32, f32, f32, f32) {
    // Rounded warm-graphite badge with slight outer breathing margin
    let d_outer = sd_rounded_box(u, v, 0.90, 0.90, 0.26);
    if d_outer > 0.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    // Subtle vertical graphite gradient (#1e2227 top -> #111315 bottom)
    let bg_t = (v + 0.90) / 1.80;
    let mut r = lerp(0.122, 0.067, bg_t);
    let mut g = lerp(0.137, 0.075, bg_t);
    let mut b = lerp(0.157, 0.082, bg_t);

    // Subtle warm radial ambient glow behind emblem
    let radial = (u * u + v * v).sqrt();
    let glow = (1.0 - radial / 0.90).clamp(0.0, 1.0).powi(2) * 0.055;
    r += glow * 0.91;
    g += glow * 0.72;
    b += glow * 0.45;

    // Outer hairline gold border (#e8b873 -> #b78946)
    let border_w = 0.055;
    if d_outer > -border_w {
        let bt = ((v + 0.90) / 1.80).clamp(0.0, 1.0);
        r = lerp(0.95, 0.76, bt);
        g = lerp(0.79, 0.56, bt);
        b = lerp(0.52, 0.30, bt);
        return (r, g, b, 1.0);
    }

    // Thin dark inner inset ring for depth
    if d_outer > -(border_w + 0.032) {
        r *= 0.65;
        g *= 0.65;
        b *= 0.65;
    }

    // Subtle drop shadow underneath emblem
    if inside_emblem(u, v - 0.035) && !inside_emblem(u, v) {
        r *= 0.42;
        g *= 0.42;
        b *= 0.42;
    }

    // Spade in rich warm antique gold, numeral "5" in slightly brighter champagne gold
    if inside_spade(u, v) {
        let gt = ((v + 0.52) / 1.04).clamp(0.0, 1.0);
        let facet = if u < -0.31 { 0.04 } else { -0.025 };
        r = (lerp(0.95, 0.76, gt) + facet).clamp(0.0, 1.0);
        g = (lerp(0.79, 0.55, gt) + facet * 0.85).clamp(0.0, 1.0);
        b = (lerp(0.54, 0.29, gt) + facet * 0.55).clamp(0.0, 1.0);
    } else if inside_five(u, v) {
        let gt = ((v + 0.48) / 0.96).clamp(0.0, 1.0);
        r = lerp(0.985, 0.85, gt).clamp(0.0, 1.0);
        g = lerp(0.870, 0.66, gt).clamp(0.0, 1.0);
        b = lerp(0.655, 0.40, gt).clamp(0.0, 1.0);
    }

    (r, g, b, 1.0)
}
