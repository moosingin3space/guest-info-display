//! `theme { fireworks }`: rockets that climb and burst behind everything else,
//! either all the time or as a show that goes off at a set moment.
//!
//! Like the ghosts, one canvas covers the root and repaints only while there
//! is something in the air. Each screen launches its own rockets, but a show's
//! opening volley bursts on the stroke of `at` on all of them.

use std::cell::RefCell;
use std::f32::consts::TAU;
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Local, TimeDelta, TimeZone};
use freya::engine::prelude::{
    Paint, PaintStyle, PathBuilder, SkBlurStyle, SkColor, SkMaskFilter, SkPath,
};
use freya::prelude::*;
use skia_safe::PaintCap;
use tokio::time::{Instant, sleep};

use super::countdown;
use super::schema::{Fireworks, Rgba};

const FRAME: Duration = Duration::from_millis(16);
/// How often to look at the clock with nothing in the air.
const IDLE: Duration = Duration::from_millis(250);
/// The show is noticed this long before it starts, so that the first rockets
/// have time to climb. Longer than any [`Rocket::rise`] plus [`IDLE`].
const LEAD: TimeDelta = TimeDelta::seconds(2);
/// A show opens with rockets [`OPENING_RUSH`] times as thick for this long.
const OPENING: TimeDelta = TimeDelta::seconds(20);
const OPENING_RUSH: f32 = 3.;
/// Bounds the paint cost however low `every` is set.
const MAX_ROCKETS: usize = 24;

const PALETTE: [Rgba; 6] = [
    Rgba::opaque(255, 215, 106),
    Rgba::opaque(255, 107, 107),
    Rgba::opaque(110, 200, 255),
    Rgba::opaque(150, 240, 160),
    Rgba::opaque(214, 140, 255),
    Rgba::opaque(255, 244, 224),
];

/// What the fireworks should be doing at a given time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    /// Nothing to launch: before the show, or after it.
    Quiet,
    /// The show starts this soon.
    Opening(Duration),
    /// Launch rockets this many seconds apart, on average.
    Launching(f32),
}

pub fn phase<Tz: TimeZone>(fireworks: &Fireworks, now: &DateTime<Tz>) -> Phase {
    let Some(at) = fireworks.at else {
        return Phase::Launching(fireworks.every);
    };
    let Some(at) = countdown::resolve(at, &now.timezone()) else {
        return Phase::Quiet;
    };
    let since = now.clone().signed_duration_since(at);
    if since < TimeDelta::zero() {
        return match (-since).to_std() {
            Ok(until) if -since <= LEAD => Phase::Opening(until),
            _ => Phase::Quiet,
        };
    }
    if since >= TimeDelta::seconds(i64::from(fireworks.lasts)) {
        Phase::Quiet
    } else if since < OPENING {
        Phase::Launching(fireworks.every / OPENING_RUSH)
    } else {
        Phase::Launching(fireworks.every)
    }
}

/// One spark's initial velocity, in canvas heights per second.
#[derive(Clone, Copy)]
struct Spark {
    vx: f32,
    vy: f32,
    /// When it burns out, as a fraction of the burst's life.
    life: f32,
}

/// A rocket and the burst it turns into. Positions are fractions of the
/// canvas, and everything after launch is a function of time alone.
struct Rocket {
    burst_at: Instant,
    rise: Duration,
    burn: Duration,
    /// Where it leaves the bottom edge, and where it bursts.
    from_x: f32,
    x: f32,
    y: f32,
    color: Rgba,
    gravity: f32,
    sparks: Vec<Spark>,
}

/// Air resistance on the sparks: they shoot out, then hang.
const DRAG: f32 = 2.6;

impl Rocket {
    fn random(burst_at: Instant, rise: Duration, colors: &[Rgba]) -> Self {
        let colors = if colors.is_empty() { &PALETTE } else { colors };
        let x = 0.1 + fastrand::f32() * 0.8;
        let speed = 0.5 + fastrand::f32() * 0.35;
        let (sparks, burn, gravity) = match fastrand::u8(..6) {
            // A ring, tipped at a random angle.
            0 => (ring(speed), 1.9, 0.16),
            // A willow: slower, longer, and drooping.
            1 => (sphere(80, speed * 0.85), 3.4, 0.34),
            _ => (sphere(110, speed), 2.3, 0.18),
        };
        Self {
            burst_at,
            rise,
            burn: Duration::from_secs_f32(burn),
            from_x: x + (fastrand::f32() - 0.5) * 0.12,
            x,
            y: 0.14 + fastrand::f32() * 0.36,
            color: colors[fastrand::usize(..colors.len())],
            gravity,
            sparks,
        }
    }

    fn done(&self, now: Instant) -> bool {
        now >= self.burst_at + self.burn
    }
}

fn random_rise() -> Duration {
    Duration::from_millis(fastrand::u64(900..1400))
}

/// Sparks thrown evenly over a sphere, seen flat: denser towards the rim, as
/// a real shell looks.
fn sphere(count: usize, speed: f32) -> Vec<Spark> {
    (0..count)
        .map(|_| {
            let angle = fastrand::f32() * TAU;
            let depth = fastrand::f32() * 2. - 1.;
            let speed = speed * (1. - depth * depth).sqrt() * (0.85 + fastrand::f32() * 0.15);
            Spark {
                vx: angle.cos() * speed,
                vy: angle.sin() * speed,
                life: 0.6 + fastrand::f32() * 0.4,
            }
        })
        .collect()
}

fn ring(speed: f32) -> Vec<Spark> {
    const COUNT: usize = 44;
    let (tilt_sin, tilt_cos) = (fastrand::f32() * TAU).sin_cos();
    let squash = 0.35 + fastrand::f32() * 0.65;
    (0..COUNT)
        .map(|i| {
            let (sin, cos) = (i as f32 / COUNT as f32 * TAU).sin_cos();
            let (a, b) = (cos * speed, sin * speed * squash);
            Spark {
                vx: a * tilt_cos - b * tilt_sin,
                vy: a * tilt_sin + b * tilt_cos,
                life: 0.85 + fastrand::f32() * 0.15,
            }
        })
        .collect()
}

#[derive(PartialEq)]
pub struct FireworksLayer {
    pub fireworks: Fireworks,
}

impl Component for FireworksLayer {
    fn render(&self) -> impl IntoElement {
        let rockets = use_hook(|| Rc::new(RefCell::new(Vec::<Rocket>::new())));
        // Shared with the task, so a reload applies from the next rocket on.
        let current = use_hook(|| Rc::new(RefCell::new(self.fireworks.clone())));
        *current.borrow_mut() = self.fireworks.clone();

        let mut frames = use_state(|| 0u64);
        use_hook({
            let rockets = rockets.clone();
            let current = current.clone();
            move || {
                spawn(async move {
                    let mut next = Instant::now();
                    // The `at` whose opening volley is already in the air.
                    let mut opened = None;
                    loop {
                        let was_empty = rockets.borrow().is_empty();
                        sleep(if was_empty { IDLE } else { FRAME }).await;

                        let now = Instant::now();
                        let fireworks = current.borrow();
                        let mut rockets = rockets.borrow_mut();
                        rockets.retain(|r| !r.done(now));
                        match phase(&fireworks, &Local::now()) {
                            Phase::Quiet => {}
                            Phase::Opening(until) => {
                                if opened != fireworks.at {
                                    opened = fireworks.at;
                                    volley(&mut rockets, now + until, &fireworks.colors);
                                    next = now + until + Duration::from_millis(700);
                                }
                            }
                            Phase::Launching(every) => {
                                if now >= next && rockets.len() < MAX_ROCKETS {
                                    let rise = random_rise();
                                    rockets.push(Rocket::random(
                                        now + rise,
                                        rise,
                                        &fireworks.colors,
                                    ));
                                    next = now + gap(every);
                                }
                            }
                        }
                        // Also once after the last one fades, so the canvas is
                        // repainted empty.
                        let repaint = !(was_empty && rockets.is_empty());
                        drop(rockets);
                        if repaint {
                            *frames.write() += 1;
                        }
                    }
                });
            }
        });

        let opacity = self.fireworks.opacity;
        rect()
            .position(Position::new_absolute().top(0.).left(0.))
            .expanded()
            .child(
                canvas(RenderCallback::new(move |ctx: &mut CanvasContext| {
                    let now = Instant::now();
                    for rocket in rockets.borrow().iter() {
                        paint(ctx, rocket, now, opacity);
                    }
                }))
                // A new key per frame forces the repaint, as in `ghosts`.
                .key(*frames.read())
                .expanded(),
            )
    }
}

/// The opening: five shells spread over the sky, the middle one bursting
/// exactly at `start` and the rest rippling outwards from it.
fn volley(rockets: &mut Vec<Rocket>, start: Instant, colors: &[Rgba]) {
    for (x, delay) in [(0.5, 0), (0.3, 120), (0.7, 120), (0.12, 260), (0.88, 260)] {
        let mut rocket = Rocket::random(
            start + Duration::from_millis(delay),
            Duration::from_millis(1200),
            colors,
        );
        rocket.x = x;
        rocket.from_x = 0.5 + (x - 0.5) * 0.7;
        rockets.push(rocket);
    }
}

/// From half to one and a half times `every`.
fn gap(every: f32) -> Duration {
    Duration::from_secs_f32(every * (0.5 + fastrand::f32()))
}

fn paint(ctx: &mut CanvasContext, r: &Rocket, now: Instant, opacity: f32) {
    let (w, h) = (ctx.size.width, ctx.size.height);
    let canvas = ctx.canvas;
    let color = |alpha: f32, c: Rgba| {
        let alpha = alpha.clamp(0., 1.) * opacity * f32::from(c.a);
        SkColor::from_argb(alpha as u8, c.r, c.g, c.b)
    };
    let mut paint = Paint::default();
    paint.set_anti_alias(true);
    paint.set_stroke_cap(PaintCap::Round);

    let Some(since) = now.checked_duration_since(r.burst_at) else {
        // Still climbing, slowing towards the top, with a short tail.
        let until = (r.burst_at - now).as_secs_f32() / r.rise.as_secs_f32();
        if until > 1. {
            return;
        }
        let at = |left: f32| {
            let left = left.min(1.);
            (
                (r.x + (r.from_x - r.x) * left) * w,
                (r.y + (1.02 - r.y) * left * left) * h,
            )
        };
        paint.set_style(PaintStyle::Stroke);
        paint.set_stroke_width(h * 0.003);
        paint.set_color(color(0.35, Rgba::opaque(255, 226, 170)));
        canvas.draw_line(at(until + 0.09), at(until), &paint);
        paint.set_color(color(0.9, Rgba::opaque(255, 240, 210)));
        canvas.draw_line(at(until + 0.025), at(until), &paint);
        return;
    };

    let t = since.as_secs_f32();
    let age = t / r.burn.as_secs_f32();
    if age >= 1. {
        return;
    }
    let origin = (r.x * w, r.y * h);

    // The flash that lights the sky as it goes off.
    let flash = 1. - t / 0.35;
    if flash > 0. {
        paint.set_color(color(flash * 0.45, r.color));
        paint.set_mask_filter(SkMaskFilter::blur(SkBlurStyle::Normal, h * 0.05, true));
        canvas.draw_circle(origin, h * 0.07, &paint);
        paint.set_mask_filter(None);
    }

    // Every spark's streak in one path: a wide faint stroke for the glow, a
    // thin bright one over it, and a white-hot start.
    let streaks = streaks(r, t, age, origin, h);
    let fade = 1. - age * age;
    paint.set_style(PaintStyle::Stroke);
    paint.set_stroke_width(h * 0.009);
    paint.set_color(color(fade * 0.22, r.color));
    canvas.draw_path(&streaks, &paint);
    paint.set_stroke_width(h * 0.0032);
    paint.set_color(color(fade, r.color));
    canvas.draw_path(&streaks, &paint);
    let heat = 1. - t / 0.5;
    if heat > 0. {
        paint.set_color(color(heat, Rgba::opaque(255, 255, 255)));
        canvas.draw_path(&streaks, &paint);
    }
}

fn streaks(r: &Rocket, t: f32, age: f32, origin: (f32, f32), h: f32) -> SkPath {
    // Closed form of motion under drag and gravity.
    let at = |s: &Spark, t: f32| {
        let reach = (1. - (-DRAG * t).exp()) / DRAG;
        let fall = r.gravity * (t - reach) / DRAG;
        (
            origin.0 + s.vx * reach * h,
            origin.1 + (s.vy * reach + fall) * h,
        )
    };
    let mut path = PathBuilder::new();
    for spark in r.sparks.iter().filter(|s| age < s.life) {
        path.move_to(at(spark, (t - 0.13).max(0.)));
        path.line_to(at(spark, t));
    }
    path.detach()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn phase_at(now: &str) -> Phase {
        let now: DateTime<FixedOffset> = now.parse().expect("test time");
        let show = Fireworks {
            at: countdown::parse_target("2027-01-01"),
            every: 3.,
            lasts: 60,
            ..Fireworks::default()
        };
        phase(&show, &now)
    }

    #[test]
    fn a_show_opens_on_time_and_ends() {
        assert_eq!(phase_at("2026-12-31T23:59:57-08:00"), Phase::Quiet);
        assert_eq!(
            phase_at("2026-12-31T23:59:58.500-08:00"),
            Phase::Opening(Duration::from_millis(1500))
        );
        assert_eq!(
            phase_at("2027-01-01T00:00:00-08:00"),
            Phase::Launching(3. / OPENING_RUSH)
        );
        assert_eq!(phase_at("2027-01-01T00:00:59-08:00"), Phase::Launching(3.));
        assert_eq!(phase_at("2027-01-01T00:01:00-08:00"), Phase::Quiet);
    }

    #[test]
    fn without_a_moment_they_go_off_all_the_time() {
        let fireworks = Fireworks::default();
        assert_eq!(
            phase(&fireworks, &Local::now()),
            Phase::Launching(fireworks.every)
        );
    }

    #[test]
    fn the_opening_is_noticed_in_time_for_the_first_rockets_to_climb() {
        assert!(LEAD.to_std().unwrap() > IDLE + Duration::from_millis(1400));
    }
}
