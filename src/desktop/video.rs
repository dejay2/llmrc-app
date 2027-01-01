//! The live picture: capture, compress as H.264, and never run ahead of what
//! the viewer has received, so the delay stays short on a slow link.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use image::{RgbaImage, imageops};
use openh264::{
    OpenH264API,
    encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode, UsageType,
        VuiConfig,
    },
    formats::{BgraSliceU8, RgbaSliceU8, YUVBuffer},
};
use tokio::sync::mpsc;

use super::{Frame, PATIENCE, Patience, platform::Screen};

/// Shared between the sending thread and the viewer's messages.
#[derive(Default)]
pub struct Flow {
    pub acked: AtomicU32,
    pub want_key: AtomicBool,
    pub stop: AtomicBool,
    pub rtt_ms: AtomicU32,
    /// What the viewer should be told about the picture.
    pub note: Mutex<Option<String>>,
}

const MIN_RATE: u32 = 300_000;
const MAX_RATE: u32 = 16_000_000;
/// After the picture stops moving, keep sharpening it for this many frames.
const SHARPEN: u32 = 12;
/// Start the encoder afresh after it has held back pictures for this many
/// seconds.
const MAX_SKIP: u32 = 5;

fn encoder(rate: u32, fps: u32) -> Result<Encoder> {
    let cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(rate))
        .max_frame_rate(FrameRate::from_hz(fps as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::ScreenContentRealTime)
        // Without this the encoder ignores the bitrate for screen content.
        .skip_frames(true)
        .adaptive_quantization(false)
        .background_detection(false)
        .vui(VuiConfig::bt601());
    Ok(Encoder::with_api_config(OpenH264API::from_source(), cfg)?)
}

/// Shrink to the wanted width; H.264 also needs even sizes.
fn fit(f: Frame, max_width: u32) -> Frame {
    let max = max_width.clamp(320, 3840) as usize;
    let even = |n: usize| n & !1;
    if f.width > max {
        let h = even(f.height * even(max) / f.width).max(2);
        let (w, bgr) = (even(max), f.bgr);
        if let Some(img) = RgbaImage::from_raw(f.width as u32, f.height as u32, f.data) {
            let small = imageops::thumbnail(&img, w as u32, h as u32);
            return Frame {
                width: w,
                height: h,
                data: small.into_raw(),
                bgr,
            };
        }
        unreachable!("a frame always holds four bytes per pixel");
    }
    let (w, h) = (even(f.width), even(f.height));
    if (w, h) == (f.width, f.height) {
        return f;
    }
    let data = f
        .data
        .chunks_exact(f.width * 4)
        .take(h)
        .flat_map(|r| &r[..w * 4])
        .copied()
        .collect();
    Frame {
        width: w,
        height: h,
        data,
        bgr: f.bgr,
    }
}

/// Runs on its own thread until told to stop. Sends ready-made messages:
/// 'v', number, is-keyframe, width, height, video data.
pub fn stream(max_width: u32, fps: u32, flow: &Flow, tx: &mpsc::Sender<Vec<u8>>) -> Result<()> {
    let mut screen = Screen::open()?;
    let mut patience = Patience {
        soon: PATIENCE,
        let_go: PATIENCE * 5,
    };
    let mut note = None;
    let look = || {
        // Nothing new is sent meanwhile, so the viewer keeps the last picture.
        let wanted = || !flow.stop.load(Relaxed);
        let mut frame = super::look(&mut screen, patience, &wanted)?;
        // Signing in can take a while, and they have a picture to look at.
        patience = Patience {
            soon: PATIENCE * 5,
            let_go: Duration::MAX,
        };
        let now = screen.note();
        if now != note {
            note.clone_from(&now);
            *flow.note.lock().unwrap() = now;
        }
        screen.draw_pointer(&mut frame)?;
        Ok(fit(frame, max_width))
    };
    send(look, 5_000_000, fps, flow, tx)
}

fn send(
    mut look: impl FnMut() -> Result<Frame>,
    mut rate: u32,
    fps: u32,
    flow: &Flow,
    tx: &mpsc::Sender<Vec<u8>>,
) -> Result<()> {
    let fps = fps.clamp(1, 60);
    let tick = Duration::from_secs(1) / fps;
    let mut enc = encoder(rate, fps)?;
    let mut last: Option<Frame> = None;
    let mut yuv: Option<YUVBuffer> = None;
    let mut sharpen = 0;
    let (mut sent, mut skipped) = (0u32, 0u32);
    let (mut ticks, mut held, mut good) = (0u32, 0u32, 0u32);
    let mut next = Instant::now();

    while !flow.stop.load(Relaxed) && !tx.is_closed() {
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        next = (next + tick).max(Instant::now());

        // Allow only as many frames on the way as the distance needs.
        let window = 2 + flow.rtt_ms.load(Relaxed) * fps / 1000;
        let full = sent.wrapping_sub(flow.acked.load(Relaxed)) > window;
        ticks += 1;
        held += u32::from(full);
        if ticks >= fps {
            // Adjust quality once a second to what the link can carry.
            let old = rate;
            if held * 3 > ticks {
                rate = (rate / 10 * 6).max(MIN_RATE);
                good = 0;
            } else if held == 0 {
                good += 1;
                if good >= 5 {
                    rate = (rate / 4 * 5).min(MAX_RATE);
                    good = 0;
                }
            }
            (ticks, held) = (0, 0);
            if rate != old {
                enc = encoder(rate, fps)?;
            }
        }
        if full {
            continue;
        }

        let frame = look()?;
        let same = last
            .as_ref()
            .is_some_and(|l| l.width == frame.width && l.data == frame.data);
        let key = flow.want_key.swap(false, Relaxed);
        if same {
            if sharpen == 0 && !key {
                continue;
            }
        } else {
            sharpen = SHARPEN;
        }
        if key {
            enc.force_intra_frame();
        }
        let dims = (frame.width, frame.height);
        let buf = match &mut yuv {
            Some(b) if openh264::formats::YUVSource::dimensions(b) == dims => b,
            slot => slot.insert(YUVBuffer::new(dims.0, dims.1)),
        };
        if frame.bgr {
            buf.read_bgra8(BgraSliceU8::new(&frame.data, dims));
        } else {
            buf.read_rgba8(RgbaSliceU8::new(&frame.data, dims));
        }
        let out = enc.encode(buf)?;
        let is_key = matches!(out.frame_type(), FrameType::IDR);
        let mut msg = vec![b'v'];
        msg.extend((sent.wrapping_add(1)).to_be_bytes());
        msg.push(u8::from(is_key));
        msg.extend((dims.0 as u16).to_be_bytes());
        msg.extend((dims.1 as u16).to_be_bytes());
        let head = msg.len();
        out.write_vec(&mut msg);
        last = Some(frame);
        if msg.len() == head {
            // Skipped to stay within the bitrate. Nothing was shown, so this
            // picture, and a full one if asked for, are still owed.
            if key {
                flow.want_key.store(true, Relaxed);
            }
            skipped += 1;
            if skipped >= fps * MAX_SKIP {
                // A new one always starts with a picture, so this ends.
                enc = encoder(rate, fps)?;
                skipped = 0;
            }
            continue;
        }
        skipped = 0;
        if same {
            sharpen = u32::saturating_sub(sharpen, 1);
        }
        sent = sent.wrapping_add(1);
        if tx.blocking_send(msg).is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::{decoder::Decoder, formats::YUVSource};

    const SIZE: (usize, usize) = (1920, 1080);

    /// Blocks of made-up colours, as hard to compress as a busy page.
    fn page(seed: u32) -> Frame {
        let mut data = Vec::with_capacity(SIZE.0 * SIZE.1 * 4);
        for y in 0..SIZE.1 {
            for x in 0..SIZE.0 {
                let n =
                    ((x / 12 + y / 12 * 977) as u32 ^ (seed * 7919)).wrapping_mul(2_654_435_761);
                let v = (n >> 24) as u8;
                data.extend([v, v, v, 255]);
            }
        }
        Frame {
            width: SIZE.0,
            height: SIZE.1,
            data,
            bgr: true,
        }
    }

    /// Shows a few pages and then stays on the last one. At the lowest rate
    /// most of them are skipped, and the last one must not be.
    #[test]
    fn a_slow_link_still_ends_up_with_the_last_picture() {
        let pages: Vec<Frame> = (0..8).map(page).collect();
        let (flow, (tx, mut rx)) = (Flow::default(), mpsc::channel(2));
        let mut seen = 0;
        let look = || {
            let p = &pages[seen.min(pages.len() - 1)];
            seen += 1;
            Ok(Frame {
                data: p.data.clone(),
                ..*p
            })
        };
        let mut dec = Decoder::new().unwrap();
        let mut want = YUVBuffer::new(SIZE.0, SIZE.1);
        want.read_bgra8(BgraSliceU8::new(&pages[7].data, SIZE));
        // How far the picture is from the last page, per pixel.
        let mut off = f64::MAX;
        let start = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| send(look, MIN_RATE, 30, &flow, &tx).unwrap());
            while off >= 8.0 && start.elapsed() < Duration::from_secs(60) {
                let Ok(m) = rx.try_recv() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let id = u32::from_be_bytes(m[1..5].try_into().unwrap());
                flow.acked.store(id, Relaxed);
                if let Some(p) = dec.decode(&m[10..]).unwrap() {
                    let rows = p.y().chunks(p.strides().0);
                    let shown = rows.flat_map(|r| &r[..SIZE.0]);
                    let all = want.y().iter().zip(shown);
                    let sum: u64 = all.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
                    off = sum as f64 / (SIZE.0 * SIZE.1) as f64;
                }
            }
            flow.stop.store(true, Relaxed);
            rx.close();
        });
        assert!(off < 8.0, "the picture is {off} off per pixel");
    }
}
