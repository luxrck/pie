//! Shared cursor artwork and motion. The helper owns its UI thread and exits
//! on pipe EOF, including when the host is interrupted.
use super::platform::cursor::Overlay;
#[cfg(target_os = "macos")]
pub use super::platform::cursor::set_window_id;
use std::{
    io::{self, BufRead, Write},
    sync::mpsc,
    time::{Duration, Instant},
};

pub(crate) const SIZE: usize = 40;
pub(crate) const TIP: i32 = 18;
pub(crate) type Pixels = [u8; SIZE * SIZE * 4];

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Arrow,
    Text,
    Hand,
    Busy,
}

struct Update {
    point: (i32, i32),
    shape: Shape,
    action: String,
}

impl Update {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split_whitespace();
        let point = (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
        let shape = match fields.next()? {
            "arrow" => Shape::Arrow,
            "text" => Shape::Text,
            "hand" => Shape::Hand,
            "busy" => Shape::Busy,
            _ => return None,
        };
        let action = fields.next()?.to_owned();
        Some(Self {
            point,
            shape,
            action,
        })
    }
}

// Signed distance from the cursor outline, in pixels relative to the hotspot.
fn distance(shape: Shape, x: f64, y: f64) -> f64 {
    match shape {
        Shape::Text => {
            (x.abs().max(y.abs() - 8.) - 0.95).min((x.abs() - 3.).max(0.).hypot(y.abs() - 8.) - 1.)
        }
        Shape::Hand => {
            let finger = x.hypot(y - y.clamp(1., 11.)) - 1.65;
            let palm = ((x - 4.).abs() - 3.)
                .max(0.)
                .hypot(((y - 12.).abs() - 2.).max(0.))
                - 3.;
            let thumb =
                (x + 4. - (y - 9.).clamp(0., 4.)).hypot((9. - y).max(y - 13.).max(0.)) - 1.6;
            [(3., 6.), (6., 7.), (9., 8.)]
                .into_iter()
                .fold(finger.min(palm).min(thumb), |d, (i, top)| {
                    d.min((x - i).hypot((top - y).max(y - 12.).max(0.)) - 1.55)
                })
        }
        Shape::Busy => (x.hypot(y) - 6.).abs() - 1.5,
        Shape::Arrow => {
            let along = (x + y) * std::f64::consts::FRAC_1_SQRT_2;
            let across = (x - y).abs() * std::f64::consts::FRAC_1_SQRT_2;
            let len = 9_f64.hypot(9.);
            let sin = 6. / len;
            let cos = (1. - sin * sin).sqrt();
            let edge = along * cos + across * sin;
            if edge <= 0. {
                x.hypot(y)
            } else if edge < len * cos {
                across * cos - along * sin
            } else {
                (x - 9.).hypot(y - 9.) - 6.
            }
        }
    }
}

/// Premultiplied RGBA for both platforms. Windows swaps R/B at the DIB boundary.
fn render(shape: Shape, pulse: u8) -> Pixels {
    let mut pixels = [0; SIZE * SIZE * 4];
    let coverage = |d: f64| (0.5 - d).clamp(0., 1.);
    let step = f64::from(pulse);
    for (i, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (i % SIZE) as f64 - f64::from(TIP);
        let y = (i / SIZE) as f64 - f64::from(TIP);
        let d = distance(shape, x, y);
        let fill = coverage(d);
        let rim = coverage(d - 1.1) - fill;
        let clear = 1. - fill - rim;
        let shadow = 0.22 * (-(d - 1.).max(0.).powi(2) / 7.).exp();
        let wave = step / 22. * coverage((x.hypot(y) - (16. - 0.75 * step)).abs() - 0.8);
        let glow = (-((x - 7.).powi(2) + (y - 6.).powi(2)) / 13.).exp();
        let color = [246. + 9. * glow, 85. + 65. * glow, 45. + 65. * glow];
        for (k, ink) in [250., 95., 45.].into_iter().enumerate() {
            pixel[k] = (fill * color[k] + rim * 255. + clear * wave * ink).round() as u8;
        }
        pixel[3] = ((fill + rim + clear * (wave + (1. - wave) * shadow)) * 255.).round() as u8;
    }
    pixels
}

pub fn run() -> Result<(), String> {
    let (mut overlay, mut point) = Overlay::new()?;
    let mut shape = Shape::Arrow;
    overlay.show(point, &render(shape, 0))?;
    println!("{} {} {}", overlay.id(), point.0, point.1);
    io::stdout().flush().map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            if let Some(event) = Update::parse(&line)
                && tx.send(event).is_err()
            {
                break;
            }
        }
    });
    let mut from = point;
    let mut dest = point;
    let mut moved = Instant::now();
    let mut clicked = None::<Instant>;
    loop {
        let delay = if point != dest || clicked.is_some() {
            16
        } else {
            50
        };
        let mut dirty = false;
        match rx.recv_timeout(Duration::from_millis(delay)) {
            Ok(update) => {
                shape = update.shape;
                dest = update.point;
                from = if matches!(update.action.as_str(), "move" | "drag") {
                    point
                } else {
                    dest
                };
                moved = Instant::now();
                if update.action == "click" {
                    clicked = Some(moved);
                }
                dirty = true;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if dirty || point != dest || clicked.is_some() {
            let t = (moved.elapsed().as_secs_f64() / 0.08).min(1.);
            let k = t * t * (3. - 2. * t);
            let lerp = |a, b| (f64::from(a) * (1. - k) + f64::from(b) * k).round() as i32;
            point = (lerp(from.0, dest.0), lerp(from.1, dest.1));
            let pulse = clicked.map_or(0, |start| {
                (16. - start.elapsed().as_secs_f64() * 40.).round() as u8
            });
            if pulse == 0 {
                clicked = None;
            }
            overlay.show(point, &render(shape, pulse))?;
        }
        overlay.pump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_has_transparent_edges_and_premultiplied_colors() {
        for shape in [Shape::Arrow, Shape::Hand, Shape::Text, Shape::Busy] {
            for pulse in 0..=16 {
                let image = render(shape, pulse);
                assert_eq!(&image[..4], &[0; 4]);
                assert!(image.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
                assert!(
                    image
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| p[..3].iter().all(|v| *v <= p[3]))
                );
            }
        }
    }
    #[test]
    fn accepts_negative_monitor_coordinates() {
        assert_eq!(
            Update::parse("-100 120 hand click").unwrap().point,
            (-100, 120)
        );
        assert!(Update::parse("2 3 unknown move").is_none());
    }
}
