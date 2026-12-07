//! The video player of one BK2 movie: surface, transport and timeline.
//!
//! A worker thread owns the decoding session and the audio device. The window
//! sends commands and renders the newest frame it was handed, so the UI thread
//! never touches the decoder and a stalled device cannot freeze the window.
//!
//! Frames are converted from limited range BT.601 4:2:0 to full range RGBA
//! because every observed payload stores that matrix. An alpha-carrying
//! payload keeps its alpha plane.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Context, Entity, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Render,
    Task, Window, div, img, prelude::*, px, rgb,
};
use lforge_bink2::{AudioFrame, VideoFrame};
use lforge_media::bink::{Info, Movie};
use lforge_rage9::kb2::Limits;

use crate::audio::{Output, Sink};
use crate::explorer::Explorer;
use crate::files::core_access::CoreAccess;
use crate::files::{self, Access};
use crate::ui;
use crate::ui::theme;

/// The largest payload the player reads. The corpus maximum is under this.
const MAX_MOVIE_BYTES: u64 = 400 << 20;
/// How often a status is published while nothing else changes.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(100);
/// Audio queued ahead of the picture, in device frames.
const AUDIO_LEAD: usize = 2;
/// Difference between the audio clock and the wall clock that re-aligns video.
const DRIFT_TOLERANCE: Duration = Duration::from_millis(120);
/// Lateness that counts as a dropped frame rather than jitter.
const LATE_TOLERANCE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Transport {
    Playing,
    Paused,
    Ended,
}

#[derive(Clone, Debug)]
struct Status {
    transport: Transport,
    frame: u32,
    total: u32,
    duration: Duration,
    tracks: usize,
    selected: usize,
    device: String,
    decoder: String,
    late: u64,
    errors: u64,
}

enum Command {
    Play,
    Pause,
    Seek(f64),
    Restart,
    Select(usize),
}

struct FrameEvent {
    image: Arc<gpui::RenderImage>,
    index: u32,
    alpha: bool,
}

struct Opened {
    info: Info,
    status: Status,
}

enum Message {
    Opened(Box<Opened>),
    Frame(Box<FrameEvent>),
    Status(Box<Status>),
    Failed(String),
}

enum State {
    Loading,
    Ready {
        status: Status,
        frame: Option<Arc<gpui::RenderImage>>,
        alpha: bool,
        info: Box<Info>,
    },
    Failed(String),
}

/// One audio track's decoding state inside the worker.
#[derive(Default)]
struct AudioTrack {
    frame: AudioFrame,
    pending: Vec<f32>,
    channels: u16,
}

pub struct VideoViewer {
    size: u64,
    state: State,
    commands: Option<Sender<Command>>,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    scrubbing: Option<f64>,
    surface: Bounds<Pixels>,
    _poll: Task<()>,
}

impl VideoViewer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root: PathBuf,
        resource: Arc<lforge_core::resource::ResourcePath>,
        _name: String,
        size: Option<u64>,
        core: Arc<CoreAccess>,
        access: Access,
        _explorer: Entity<Explorer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (outgoing, incoming) = std::sync::mpsc::channel();
        let (messages, received) = std::sync::mpsc::sync_channel(8);
        let cancel = Arc::new(AtomicBool::new(false));
        let thread = {
            let cancel = Arc::clone(&cancel);
            std::thread::Builder::new()
                .name("media-video".into())
                .spawn(move || run(root, resource, core, access, &incoming, &messages, &cancel))
                .ok()
        };

        let poll = cx.spawn(async move |this, cx| {
            loop {
                let Ok(message) = received.recv() else { break };
                let updated = this.update(cx, |viewer, cx| {
                    viewer.apply(message);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        Self {
            size: size.unwrap_or(0),
            state: State::Loading,
            commands: Some(outgoing),
            cancel,
            thread,
            scrubbing: None,
            surface: Bounds::default(),
            _poll: poll,
        }
    }

    fn apply(&mut self, message: Message) {
        match message {
            Message::Failed(reason) => self.state = State::Failed(reason),
            Message::Opened(opened) => {
                self.state = State::Ready {
                    status: opened.status,
                    frame: None,
                    alpha: false,
                    info: Box::new(opened.info),
                };
            }
            Message::Frame(event) => {
                if let State::Ready {
                    frame: shown,
                    status,
                    alpha,
                    ..
                } = &mut self.state
                {
                    status.frame = event.index;
                    *alpha = event.alpha;
                    *shown = Some(event.image);
                }
            }
            Message::Status(status) => {
                if let State::Ready { status: shown, .. } = &mut self.state {
                    *shown = *status;
                }
            }
        }
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    fn seek_to(&mut self, ratio: f64, cx: &mut Context<Self>) {
        self.scrubbing = None;
        self.send(Command::Seek(ratio.clamp(0.0, 1.0)));
        cx.notify();
    }
}

impl Drop for VideoViewer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.commands = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn time_label(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Opens the video player for one archive entry.
#[allow(clippy::too_many_arguments)]
pub fn open(
    root_file: PathBuf,
    resource: Arc<lforge_core::resource::ResourcePath>,
    label: String,
    total: Option<u64>,
    core: Arc<CoreAccess>,
    access: Access,
    explorer: Entity<Explorer>,
    cx: &mut gpui::App,
) {
    let title = label.clone();
    let options = crate::explorer::window_options(&title, gpui::size(px(960.), px(640.)), cx);
    if let Err(err) = cx.open_window(options, |window, cx| {
        ui::close_through_gpui(window, cx);
        cx.new(|cx| {
            VideoViewer::new(
                root_file, resource, label, total, core, access, explorer, cx,
            )
        })
    }) {
        log::error!("failed to open the video player: {err:#}");
    }
}

impl Render for VideoViewer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let base = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BACKGROUND))
            .text_color(rgb(theme::TEXT))
            .font_family(theme::UI_FONT)
            .text_sm();

        match &self.state {
            State::Loading => base.child(ui::centered_message("Reading the movie…", None)),
            State::Failed(reason) => base.child(ui::centered_message(
                "This movie cannot be played.",
                Some(reason.clone()),
            )),
            State::Ready {
                status,
                frame,
                info,
                alpha,
            } => {
                let aspect = f64::from(info.width) / f64::from(info.height).max(1.0);
                let (fit_width, fit_height) = fit(self.surface.size, aspect);

                let picture = match frame {
                    Some(image) => div()
                        .w(px(fit_width))
                        .h(px(fit_height))
                        .child(img(image.clone()).size_full())
                        .into_any_element(),
                    None => ui::centered_message("Decoding…", None),
                };

                let index = self.scrubbing.unwrap_or_else(|| {
                    if status.total == 0 {
                        0.0
                    } else {
                        f64::from(status.frame) / f64::from(status.total)
                    }
                });
                let position = index * status.duration.as_secs_f64();
                let play_label = match status.transport {
                    Transport::Playing => "Pause",
                    Transport::Paused => "Play",
                    Transport::Ended => "Restart",
                };
                let viewer = cx.entity();
                let bar_width = f32::from(self.surface.size.width);

                let timeline = div()
                    .id("video-timeline")
                    .flex_1()
                    .h(px(16.))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, {
                        let viewer = viewer.clone();
                        move |event: &MouseDownEvent, _, cx| {
                            let ratio = ratio_at(event.position, viewer.read(cx).surface);
                            viewer.update(cx, |viewer, cx| viewer.seek_to(ratio, cx));
                        }
                    })
                    .on_mouse_move({
                        let viewer = viewer.clone();
                        move |event: &MouseMoveEvent, _, cx| {
                            if event.pressed_button != Some(MouseButton::Left) {
                                return;
                            }
                            let ratio = ratio_at(event.position, viewer.read(cx).surface);
                            viewer.update(cx, |viewer, cx| viewer.seek_to(ratio, cx));
                        }
                    })
                    .child(
                        div().size_full().rounded_sm().bg(rgb(theme::BORDER)).child(
                            div()
                                .h_full()
                                .w(px(bar_width * index as f32))
                                .rounded_sm()
                                .bg(rgb(theme::ACCENT)),
                        ),
                    );

                let tracks: Vec<_> = (0..status.tracks)
                    .map(|track| {
                        let label = format!("Track {}", info.tracks[track].id);
                        let active = track == status.selected;
                        let viewer = viewer.clone();
                        div()
                            .id(("video-track", track))
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .when(active, |element| element.bg(rgb(theme::SELECTION)))
                            .on_click(move |_, _, cx| {
                                viewer.update(cx, |viewer, cx| {
                                    viewer.send(Command::Select(track));
                                    cx.notify();
                                });
                            })
                            .child(label)
                    })
                    .collect();

                let info_line = format!(
                    "{}×{}  │  {} frames  │  {:.0} fps  │  {} tracks  │  {}",
                    info.width,
                    info.height,
                    status.total,
                    info.rate.unwrap_or(0.0),
                    status.tracks,
                    status.decoder
                );

                base.child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(*alpha, |element| element.bg(rgb(theme::VIEWPORT)))
                        .child(picture)
                        .on_children_prepainted({
                            let viewer = cx.entity();
                            move |bounds, _, cx| {
                                if let Some(bounds) = bounds.first() {
                                    viewer.update(cx, |viewer, _| viewer.surface = *bounds);
                                }
                            }
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_3()
                        .border_t_1()
                        .border_color(rgb(theme::BORDER))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(ui::button("video-play", play_label).on_click(cx.listener(
                                    |viewer, _, _, cx| {
                                        if let State::Ready { status, .. } = &viewer.state {
                                            let command = match status.transport {
                                                Transport::Playing => Command::Pause,
                                                Transport::Paused => Command::Play,
                                                Transport::Ended => Command::Restart,
                                            };
                                            viewer.send(command);
                                        }
                                        cx.notify();
                                    },
                                )))
                                .child(ui::button("video-restart", "Restart").on_click(
                                    cx.listener(|viewer, _, _, cx| {
                                        viewer.send(Command::Restart);
                                        cx.notify();
                                    }),
                                ))
                                .child(div().w(px(80.)).child(format!(
                                    "{} / {}",
                                    time_label(position),
                                    time_label(status.duration.as_secs_f64())
                                )))
                                .child(timeline)
                                .children(tracks),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(info_line)
                                .child(format!("{} bytes", self.size))
                                .child(if status.device.is_empty() {
                                    "No audio device".to_string()
                                } else {
                                    format!("Audio: {}", status.device)
                                })
                                .when(status.late > 0, |element| {
                                    element.child(format!("{} late frames", status.late))
                                })
                                .when(status.errors > 0, |element| {
                                    element.child(format!("{} decode errors", status.errors))
                                }),
                        ),
                )
            }
        }
    }
}

fn fit(available: gpui::Size<Pixels>, aspect: f64) -> (f32, f32) {
    let width = f32::from(available.width);
    let height = f32::from(available.height);
    if width <= 0.0 || height <= 0.0 {
        return (0.0, 0.0);
    }
    let candidate = (width, width / aspect as f32);
    if candidate.1 <= height {
        candidate
    } else {
        (height * aspect as f32, height)
    }
}

fn ratio_at(position: Point<Pixels>, surface: Bounds<Pixels>) -> f64 {
    let width = f32::from(surface.size.width);
    if width <= 0.0 {
        return 0.0;
    }
    let offset = f32::from(position.x) - f32::from(surface.origin.x);
    f64::from((offset / width).clamp(0.0, 1.0))
}

/// Converts one limited range BT.601 4:2:0 frame to RGBA, packed to the visible
/// width. The alpha plane of a payload that carries one is kept.
///
/// Integer coefficients keep the conversion off the float units: chroma is
/// resolved once per 2×2 group, which is where half the work goes at 1080p.
fn frame_to_rgba(frame: &VideoFrame, out: &mut Vec<u8>) -> (u32, u32) {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let planes = frame.planes();
    if planes.len() < 3 || width == 0 || height == 0 {
        out.clear();
        return (0, 0);
    }
    let (luma, chroma_u, chroma_v) = (&planes[0], &planes[1], &planes[2]);
    let alpha = planes.get(3);
    out.clear();
    out.resize(width * height * 4, 0);
    for row in 0..height {
        let luma_row = &luma.data[row * luma.stride..row * luma.stride + width];
        let chroma_row = row / 2;
        let output = &mut out[row * width * 4..(row + 1) * width * 4];
        for group in 0..width.div_ceil(2) {
            let u = i32::from(chroma_u.data[chroma_row * chroma_u.stride + group]) - 128;
            let v = i32::from(chroma_v.data[chroma_row * chroma_v.stride + group]) - 128;
            let red = 409 * v;
            let green = -100 * u - 208 * v;
            let blue = 516 * u;
            for half in 0..2 {
                let column = group * 2 + half;
                if column >= width {
                    break;
                }
                let y = 298 * (i32::from(luma_row[column]) - 16);
                let at = column * 4;
                output[at] = clamp((y + red + 128) >> 8);
                output[at + 1] = clamp((y + green + 128) >> 8);
                output[at + 2] = clamp((y + blue + 128) >> 8);
                output[at + 3] = alpha.map_or(255, |plane| plane.data[row * plane.stride + column]);
            }
        }
    }
    (width as u32, height as u32)
}

fn clamp(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

fn run(
    root: PathBuf,
    resource: Arc<lforge_core::resource::ResourcePath>,
    core: Arc<CoreAccess>,
    access: Access,
    commands: &Receiver<Command>,
    messages: &SyncSender<Message>,
    cancel: &AtomicBool,
) {
    let _ = &access;
    let bytes = match core
        .read(&root, resource.as_ref(), MAX_MOVIE_BYTES, cancel)
        .map_err(|error| error.to_string())
    {
        Ok(bytes) => bytes,
        Err(reason) => {
            let _ = messages.send(Message::Failed(reason));
            return;
        }
    };
    let mut movie = match Movie::open(&bytes, &Limits::default()) {
        Ok(movie) => movie,
        Err(reason) => {
            let _ = messages.send(Message::Failed(reason.to_string()));
            return;
        }
    };
    let info = movie.info().clone();
    let decoder = if lforge_bink2::is_available() {
        format!("Bink {}", lforge_bink2::version())
    } else {
        "Bink decoder unavailable".to_string()
    };

    let mut sink: Option<Box<dyn Sink>> = None;
    let mut selected = 0usize;
    let mut audio = AudioTrack::default();
    if let Some(track) = info.tracks.first()
        && let Ok(output) = Output::open(u32::from(track.rate))
    {
        output.set_playing(true);
        audio.channels = track.channels;
        sink = Some(Box::new(output));
    }

    let mut status = Status {
        transport: Transport::Paused,
        frame: 0,
        total: info.frame_count,
        duration: info.duration(),
        tracks: info.tracks.len(),
        selected,
        device: sink
            .as_ref()
            .map(|sink| sink.name().to_string())
            .unwrap_or_default(),
        decoder,
        late: 0,
        errors: 0,
    };
    let announce = |status: &Status| {
        let _ = messages.send(Message::Status(Box::new(status.clone())));
    };
    let _ = messages.send(Message::Opened(Box::new(Opened {
        info: info.clone(),
        status: status.clone(),
    })));

    let mut frame = VideoFrame::default();
    let mut scratch = VideoFrame::default();
    let mut rgba = Vec::new();
    let mut base = Instant::now();
    let mut published = Instant::now() - PUBLISH_INTERVAL;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut seek_to: Option<f64> = None;
        loop {
            match commands.try_recv() {
                Ok(Command::Play) => {
                    if status.transport != Transport::Playing {
                        status.transport = Transport::Playing;
                        base = Instant::now();
                        if let Some(sink) = &sink {
                            sink.set_playing(true);
                            sink.reset_played();
                        }
                    }
                }
                Ok(Command::Pause) => {
                    status.transport = Transport::Paused;
                    if let Some(sink) = &sink {
                        sink.set_playing(false);
                    }
                }
                Ok(Command::Restart) => {
                    seek_to = Some(0.0);
                    status.transport = Transport::Playing;
                }
                Ok(Command::Seek(ratio)) => seek_to = Some(ratio),
                Ok(Command::Select(track)) => {
                    if track < info.tracks.len() {
                        selected = track;
                        status.selected = track;
                        audio.pending.clear();
                        audio.frame = AudioFrame::default();
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        if let Some(ratio) = seek_to {
            let target = ((ratio * f64::from(info.frame_count)).round() as u32)
                .min(info.frame_count.saturating_sub(1));
            match movie.seek(target, &mut scratch) {
                Ok(target) => status.frame = target,
                Err(reason) => {
                    status.errors += 1;
                    announce(&status);
                    let _ = messages.send(Message::Failed(reason.to_string()));
                    return;
                }
            }
            if let Some(sink) = &sink {
                sink.clear();
                sink.reset_played();
            }
            audio.pending.clear();
            base = Instant::now();
            announce(&status);
        }

        if status.transport != Transport::Playing {
            announce(&status);
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        if movie.position() >= info.frame_count {
            status.transport = Transport::Ended;
            if let Some(sink) = &sink {
                sink.set_playing(false);
            }
            announce(&status);
            continue;
        }

        // Queue this frame's audio ahead of the picture it belongs to.
        if !info.tracks.is_empty()
            && let Ok(samples) = movie.decode_audio(selected, movie.position(), &mut audio.frame)
            && samples > 0
        {
            audio.pending.extend_from_slice(&audio.frame.data);
        }
        if let Some(sink) = &sink {
            if audio.pending.len() >= audio.channels as usize * AUDIO_LEAD {
                let accepted = sink.push(&audio.pending);
                let consumed = (accepted * audio.channels as usize).min(audio.pending.len());
                audio.pending.drain(..consumed);
            }
            if sink.queued() >= sink.capacity() / 2 {
                std::thread::sleep(Duration::from_millis(2));
                announce(&status);
                continue;
            }
        }

        let index = movie.position();
        if let Err(reason) = movie.decode_next(&mut frame) {
            status.errors += 1;
            announce(&status);
            let _ = messages.send(Message::Failed(reason.to_string()));
            return;
        }
        let (width, height) = frame_to_rgba(&frame, &mut rgba);
        match files::images::render_rgba(std::mem::take(&mut rgba), width, height) {
            Ok(image) => {
                let _ = messages.send(Message::Frame(Box::new(FrameEvent {
                    image,
                    index,
                    alpha: frame.has_alpha(),
                })));
            }
            Err(reason) => {
                status.errors += 1;
                announce(&status);
                let _ = messages.send(Message::Failed(reason));
                return;
            }
        }

        // Presentation: follow the audio clock when a device consumes samples,
        // otherwise the monotonic clock.
        if let Some(sink) = &sink {
            let played = Duration::from_secs_f64(sink.played() as f64 / f64::from(sink.rate()));
            if played + DRIFT_TOLERANCE < base.elapsed() {
                base = Instant::now() - played;
            }
        }
        let target = info.time_of(index + 1);
        let elapsed = base.elapsed();
        if target > elapsed {
            let wait = target - elapsed;
            if wait > Duration::from_millis(1) {
                std::thread::sleep(wait.min(Duration::from_millis(50)));
            }
        } else if elapsed - target > LATE_TOLERANCE {
            status.late += 1;
        }
        if published.elapsed() >= PUBLISH_INTERVAL {
            published = Instant::now();
            announce(&status);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lforge_bink2::Plane;

    fn frame(luma: &[u8], chroma: (u8, u8)) -> VideoFrame {
        let planes = vec![
            Plane {
                rows: 2,
                stride: 2,
                data: luma.to_vec(),
            },
            Plane {
                rows: 1,
                stride: 1,
                data: vec![chroma.0],
            },
            Plane {
                rows: 1,
                stride: 1,
                data: vec![chroma.1],
            },
        ];
        VideoFrame::from_planes(2, 2, planes).expect("planes")
    }

    #[test]
    fn black_and_white_land_on_the_full_range_ends() {
        let mut rgba = Vec::new();
        let black = frame(&[16, 16, 16, 16], (128, 128));
        frame_to_rgba(&black, &mut rgba);
        assert_eq!(&rgba[..4], &[0, 0, 0, 255]);
        let white = frame(&[235, 235, 235, 235], (128, 128));
        frame_to_rgba(&white, &mut rgba);
        assert_eq!(&rgba[..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn a_aspect_fit_keeps_the_picture_inside_the_surface() {
        let (width, height) = fit(gpui::size(px(1000.), px(1000.)), 16.0 / 9.0);
        assert!((width - 1000.0).abs() < 0.01);
        assert!((height - 562.5).abs() < 0.01);
        let (width, height) = fit(gpui::size(px(1000.), px(400.)), 16.0 / 9.0);
        assert!((width - 711.11).abs() < 0.02);
        assert!((height - 400.0).abs() < 0.01);
    }

    #[test]
    fn the_timeline_ratio_clamps_to_the_surface() {
        let surface = Bounds {
            origin: Point {
                x: px(10.),
                y: px(0.),
            },
            size: gpui::size(px(200.), px(20.)),
        };
        assert!(
            (ratio_at(
                Point {
                    x: px(110.),
                    y: px(5.)
                },
                surface
            ) - 0.5)
                .abs()
                < 1e-9
        );
        assert!(
            ratio_at(
                Point {
                    x: px(0.),
                    y: px(5.)
                },
                surface
            ) == 0.0
        );
        assert!(
            ratio_at(
                Point {
                    x: px(400.),
                    y: px(5.)
                },
                surface
            ) == 1.0
        );
    }
}
