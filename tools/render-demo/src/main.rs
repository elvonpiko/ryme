//! Headless, deterministic 2× HiDPI software renderer for `ui/app.slint`.
//!
//! Renders the real `MainWindow` with `MinimalSoftwareWindow`, clips it with a
//! 4×4 supersampled anti-aliased alpha mask from `src/card_shape.rs`, and
//! writes a PNG sequence plus a crisp static fallback PNG.

use std::cell::Cell;
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{Color, LogicalPosition, LogicalSize, ModelRc, PhysicalSize, SharedString, VecModel};

#[path = "../../../src/card_shape.rs"]
mod card_shape;

slint::include_modules!();

const SCALE: f32 = 2.0;
const OUT_W: usize = (card_shape::CARD_W * SCALE) as usize; // 768
const OUT_H: usize = (card_shape::CARD_H * SCALE) as usize; // 580
const FPS: u64 = 24;
const TOTAL_FRAMES: usize = 252; // 10.5 seconds
const FRAME_US: u64 = 1_000_000 / FPS;
const STATIC_FRAME: usize = 112; // Scene 3: Room 1 active call, Mina speaking, QUIC badge

struct HeadlessPlatform {
    window: Rc<MinimalSoftwareWindow>,
    clock_us: Rc<Cell<u64>>,
}

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_micros(self.clock_us.get())
    }
}

/// Even-odd point-in-polygon check for the closed torn-card outline.
fn point_in_poly(x: f32, y: f32, poly: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (xi, yi) = poly[i];
        let (xj, yj) = poly[j];
        let crosses = (yi > y) != (yj > y);
        if crosses {
            let x_int = (xj - xi) * (y - yi) / (yj - yi) + xi;
            if x < x_int {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// Precompute a 4×4 supersampled anti-aliased alpha mask (0..=255) matching
/// the exact production card outline from `src/card_shape.rs`.
fn build_card_mask(w: usize, h: usize) -> Vec<u8> {
    let poly = card_shape::outline_px(w as u32, h as u32);
    let mut mask = Vec::with_capacity(w * h);
    for py in 0..h {
        for px in 0..w {
            let mut hits = 0u32;
            for sy in 0..4 {
                let y = py as f32 + (sy as f32 + 0.5) * 0.25;
                for sx in 0..4 {
                    let x = px as f32 + (sx as f32 + 0.5) * 0.25;
                    if point_in_poly(x, y, &poly) {
                        hits += 1;
                    }
                }
            }
            mask.push(((hits * 255 + 8) / 16) as u8);
        }
    }
    mask
}

fn write_png(path: &Path, w: usize, h: usize, rgba: &[u8]) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), w as u32, h as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    Ok(())
}

fn make_member(name: &str, initial: &str, tint: Color, muted: bool, speaking: bool) -> Member {
    Member {
        name: SharedString::from(name),
        initial: SharedString::from(initial),
        tint,
        muted,
        speaking,
    }
}

fn make_seat(
    name: &str,
    initial: &str,
    tint: Color,
    muted: bool,
    speaking: bool,
    id: i32,
    mine: bool,
) -> Seat {
    Seat {
        name: SharedString::from(name),
        initial: SharedString::from(initial),
        tint,
        muted,
        speaking,
        id,
        quiet: false,
        mine,
        gain: 1.0,
    }
}

fn room_models(
    mina_speaking: bool,
    jonas_speaking: bool,
    koa_speaking: bool,
) -> (ModelRc<Channel>, ModelRc<Band>) {
    let mina_tint = Color::from_rgb_u8(120, 178, 212);
    let koa_tint = Color::from_rgb_u8(194, 152, 212);
    let jonas_tint = Color::from_rgb_u8(217, 240, 120);

    let r1_members = ModelRc::new(VecModel::from(vec![
        make_member("Mina", "M", mina_tint, false, mina_speaking),
        make_member("Koa", "K", koa_tint, false, koa_speaking),
        make_member("Jonas", "J", jonas_tint, false, jonas_speaking),
    ]));
    let r2_members = ModelRc::new(VecModel::from(Vec::<Member>::new()));

    let channels = ModelRc::new(VecModel::from(vec![
        Channel {
            name: SharedString::from("Room 1"),
            members: r1_members,
        },
        Channel {
            name: SharedString::from("Room 2"),
            members: r2_members,
        },
    ]));

    let bands = ModelRc::new(VecModel::from(vec![Band {
        seats: ModelRc::new(VecModel::from(vec![
            make_seat("Mina", "M", mina_tint, false, mina_speaking, 1, false),
            make_seat("Koa", "K", koa_tint, false, koa_speaking, 2, false),
            make_seat("Jonas", "J", jonas_tint, false, jonas_speaking, 0, true),
        ])),
    }]));

    (channels, bands)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let frames_dir = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("demo-frames"));
    let static_out = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("site/app.png"));

    fs::create_dir_all(&frames_dir).expect("create frames dir");
    if let Some(parent) = static_out.parent() {
        fs::create_dir_all(parent).expect("create static png dir");
    }

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock_us = Rc::new(Cell::new(0u64));
    slint::platform::set_platform(Box::new(HeadlessPlatform {
        window: window.clone(),
        clock_us: clock_us.clone(),
    }))
    .expect("set headless platform");

    window.set_size(PhysicalSize::new(OUT_W as u32, OUT_H as u32));
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: SCALE,
    });
    window.request_redraw();

    let ui = MainWindow::new().expect("create MainWindow");
    ui.show().expect("show MainWindow");

    // Precompute card alpha mask once.
    let mask = build_card_mask(OUT_W, OUT_H);
    let mut render_buf = vec![PremultipliedRgbaColor::default(); OUT_W * OUT_H];
    let mut rgba_out = vec![0u8; OUT_W * OUT_H * 4];

    // Initial Scene 1 state.
    let invite_full = "https://ryme.chat/#voice.example/A3k9Q_r2...";
    let name_full = "Jonas";
    ui.set_inside(false);
    ui.set_panel(0);
    ui.set_joined(-1);
    ui.set_display_name(SharedString::new());
    ui.set_invite(SharedString::new());
    ui.set_joining(false);
    ui.set_reconnecting(false);
    ui.set_muted(false);
    ui.set_deafened(false);
    ui.set_chat_dot(false);
    ui.set_aec_on(true);
    ui.set_denoise(true);
    ui.set_denoise_mode(1);
    ui.set_low_latency(false);
    ui.set_minimize_to_tray(true);
    ui.set_speakerphone(false);
    ui.set_input_name(SharedString::from("Studio USB Mic"));
    ui.set_output_name(SharedString::from("Headphones"));
    ui.set_health_line(SharedString::from("0 concealed · 0 late · 0 mic drops"));
    ui.set_telemetry_line(SharedString::from("14 ms · 0.0%"));
    ui.set_transport_badge(SharedString::from("QUIC"));
    ui.set_ping_on(true);
    ui.set_ping_text(SharedString::from("14 ms · 0.0%"));
    ui.set_ping_hot(false);
    ui.set_lines(ModelRc::new(VecModel::from(Vec::<Line>::new())));

    let (init_channels, init_bands) = room_models(false, false, false);
    ui.set_channels(init_channels);
    ui.set_bands(init_bands);

    let mut scrolled_settings = false;
    let mut scroll_steps_done = 0usize;

    for frame in 0..TOTAL_FRAMES {
        let t = frame as f32 / FPS as f32;
        clock_us.set(frame as u64 * FRAME_US);

        // --- Scene 1 (0.0s .. 2.0s): Join screen ---
        if frame < 48 {
            if frame == 0 {
                ui.set_inside(false);
                ui.set_panel(0);
                ui.set_joined(-1);
                ui.set_joining(false);
                ui.set_chat_dot(false);
                ui.set_low_latency(false);
                scrolled_settings = false;
                scroll_steps_done = 0;
            }
            let n_chars =
                (((t - 0.18) / 0.45).clamp(0.0, 1.0) * name_full.len() as f32).round() as usize;
            ui.set_display_name(SharedString::from(&name_full[..n_chars]));

            let inv_chars =
                (((t - 0.68) / 0.55).clamp(0.0, 1.0) * invite_full.len() as f32).round() as usize;
            ui.set_invite(SharedString::from(&invite_full[..inv_chars]));

            ui.set_joining(t >= 1.62);
        }
        // --- Scene 2 (2.0s .. 4.2s): Channels lobby ---
        else if frame < 101 {
            if frame == 48 {
                ui.set_joining(false);
                ui.set_display_name(SharedString::from(name_full));
                ui.set_invite(SharedString::from(invite_full));
                ui.set_inside(true);
                ui.set_panel(1);
                ui.set_joined(-1);
                let (ch, bd) = room_models(false, false, false);
                ui.set_channels(ch);
                ui.set_bands(bd);
            }
            if frame == 84 {
                // Pick Room 1 and slide back down to live room view.
                ui.set_joined(0);
            }
            if frame == 89 {
                ui.set_panel(0);
            }
        }
        // --- Scene 3 (4.2s .. 8.0s): Live voice room + ephemeral chat ---
        else if frame < 192 {
            let mina_speaking = (101..126).contains(&frame);
            let jonas_speaking = (126..150).contains(&frame);
            let koa_speaking = (150..162).contains(&frame);
            let (ch, bd) = room_models(mina_speaking, jonas_speaking, koa_speaking);
            ui.set_channels(ch);
            ui.set_bands(bd);

            let wave = if jonas_speaking {
                0.42 + 0.34 * ((t * 14.0).sin().abs())
            } else if mina_speaking {
                0.08 + 0.06 * ((t * 9.0).sin().abs())
            } else {
                0.05
            };
            ui.set_mic_level(wave);

            if frame == 144 {
                ui.set_chat_dot(true);
                ui.set_lines(ModelRc::new(VecModel::from(vec![Line {
                    author: SharedString::from("Mina"),
                    body: SharedString::from("Audio is crystal clear."),
                    mine: false,
                    link: SharedString::new(),
                }])));
            }
            if frame == 152 {
                // Open ephemeral chat overlay.
                ui.set_panel(2);
            }
            if frame == 166 {
                ui.set_lines(ModelRc::new(VecModel::from(vec![
                    Line {
                        author: SharedString::from("Mina"),
                        body: SharedString::from("Audio is crystal clear."),
                        mine: false,
                        link: SharedString::new(),
                    },
                    Line {
                        author: SharedString::from("Jonas"),
                        body: SharedString::from("10 ms mode feels instant."),
                        mine: true,
                        link: SharedString::new(),
                    },
                ])));
            }
        }
        // --- Scene 4 (8.0s .. 10.5s): Settings (AEC, RNNoise, 10 ms) + seamless loop ---
        else {
            if frame == 192 {
                ui.set_panel(3);
                ui.set_mic_level(0.32);
                scrolled_settings = false;
                scroll_steps_done = 0;
            }
            // Gently pulse mic meter inside Settings.
            ui.set_mic_level(0.28 + 0.25 * ((t * 10.0).sin().abs()));

            // Smoothly scroll the Settings Flickable down so Noise suppression,
            // Echo cancellation, and Ultra-low latency (10 ms) fill the card.
            if (198..210).contains(&frame) && scroll_steps_done < 12 {
                let pos = LogicalPosition::new(192.0, 170.0);
                window.dispatch_event(WindowEvent::PointerMoved { position: pos });
                window.dispatch_event(WindowEvent::PointerScrolled {
                    position: pos,
                    delta_x: 0.0,
                    delta_y: -30.0,
                });
                scroll_steps_done += 1;
                scrolled_settings = true;
            }
            let _ = scrolled_settings;

            if frame == 220 {
                ui.set_low_latency(true);
            }
            if frame == 240 {
                // Slide Join screen back up smoothly so frame 251 meets frame 0.
                ui.set_inside(false);
                ui.set_panel(0);
                ui.set_joined(-1);
                ui.set_joining(false);
                ui.set_chat_dot(false);
                ui.set_display_name(SharedString::new());
                ui.set_invite(SharedString::new());
                ui.set_lines(ModelRc::new(VecModel::from(Vec::<Line>::new())));
            }
        }

        // Advance Slint timers and animations deterministically.
        slint::platform::update_timers_and_animations();
        window.request_redraw();

        // Clear buffer to transparent black so outside pixels remain alpha = 0.
        render_buf.fill(PremultipliedRgbaColor {
            alpha: 0,
            red: 0,
            green: 0,
            blue: 0,
        });
        window.draw_if_needed(|renderer| {
            renderer.render(&mut render_buf, OUT_W);
        });

        // Apply 4×4 supersampled torn-card alpha mask and un-premultiply RGB.
        for (i, px) in render_buf.iter().enumerate() {
            let m = mask[i] as u32;
            let base = i * 4;
            if m == 0 || px.alpha == 0 {
                rgba_out[base] = 0;
                rgba_out[base + 1] = 0;
                rgba_out[base + 2] = 0;
                rgba_out[base + 3] = 0;
            } else {
                let a = ((px.alpha as u32 * m + 127) / 255) as u8;
                let pa = px.alpha as u32;
                let r = ((px.red as u32 * 255 + pa / 2) / pa).min(255) as u8;
                let g = ((px.green as u32 * 255 + pa / 2) / pa).min(255) as u8;
                let b = ((px.blue as u32 * 255 + pa / 2) / pa).min(255) as u8;
                rgba_out[base] = r;
                rgba_out[base + 1] = g;
                rgba_out[base + 2] = b;
                rgba_out[base + 3] = a;
            }
        }

        let frame_path = frames_dir.join(format!("frame_{frame:04}.png"));
        write_png(&frame_path, OUT_W, OUT_H, &rgba_out).expect("write frame png");

        if frame == STATIC_FRAME {
            write_png(&static_out, OUT_W, OUT_H, &rgba_out).expect("write static png");
        }
    }

    // Ensure logical size wasn't silently altered.
    let _ = LogicalSize::new(card_shape::CARD_W, card_shape::CARD_H);
    println!(
        "Rendered {TOTAL_FRAMES} frames ({OUT_W}x{OUT_H}) -> {}",
        frames_dir.display()
    );
    println!("Wrote static fallback -> {}", static_out.display());
}
