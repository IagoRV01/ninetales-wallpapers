//! Native Wayland wallpaper player: layer-shell background surfaces fed from
//! shared memory. Replaces the Qt Quick/Quickshell player.
//!
//! * Images are composed once; afterwards the process idles with no GPU work.
//! * GIFs are decoded frame by frame in-process (no ffmpeg, no frame cache).
//! * Videos are decoded by ffmpeg (VA-API on the integrated GPU when possible)
//!   straight into raw frames, never upscaled; the compositor scales them.
//! * The official renderer's private Xvfb screen is copied with MIT-SHM into
//!   the very memory the compositor reads, replacing an x264 encode/decode.

use crate::config::Config;
use crate::frames::{self, Layout};
use crate::library;
use crate::util;
use anyhow::{anyhow, bail, Context, Result};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::channel::{self, Channel, Event as ChannelEvent};
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{EventLoop, LoopHandle};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use std::collections::VecDeque;
use std::io::Read;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_buffer, wl_output, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

const NAMESPACE: &str = "ninetales-wallpaper";

pub enum Source {
    Image(PathBuf),
    Gif(PathBuf),
    Video { path: PathBuf, audio: bool },
    /// Mirror a private X11 screen (official renderer bridge).
    X11 { display: String },
}

pub struct Options {
    pub source: Source,
    pub output: String,
    pub scaling: String,
    pub fps: u32,
}

impl Options {
    pub fn from_config(config: &Config) -> Result<Options> {
        let wall = config.selection.as_ref().context("Selecciona un fondo.")?;
        let wall = library::wallpaper_from_path(Path::new(&wall.path))?;
        let media = PathBuf::from(&wall.media);
        let source = match wall.kind.as_str() {
            "image" => Source::Image(media),
            "gif" => Source::Gif(media),
            "video" => Source::Video { path: media, audio: !config.muted },
            other => bail!("Tipo de proyecto no compatible: {other}"),
        };
        Ok(Options { source, output: config.output.clone(), scaling: config.scaling.clone(), fps: config.fps })
    }
}

// ---------------------------------------------------------------- shared memory

struct Pool {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    pool: wl_shm_pool::WlShmPool,
}

impl Pool {
    fn new(shm: &Shm, len: usize, qh: &QueueHandle<State>) -> Result<Pool> {
        let name = std::ffi::CString::new("ninetales-wallpaper")?;
        let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        if raw < 0 {
            bail!("memfd_create: {}", std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { libc::ftruncate(raw, len as libc::off_t) } != 0 {
            bail!("ftruncate: {}", std::io::Error::last_os_error());
        }
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, raw, 0) };
        if ptr == libc::MAP_FAILED {
            bail!("mmap: {}", std::io::Error::last_os_error());
        }
        let pool = shm.wl_shm().create_pool(fd.as_fd(), len as i32, qh, ());
        Ok(Pool { fd, ptr: ptr as *mut u8, len, pool })
    }

    fn slice(&mut self, offset: usize, len: usize) -> &mut [u8] {
        assert!(offset + len <= self.len);
        unsafe { std::slice::from_raw_parts_mut(self.ptr.add(offset), len) }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.pool.destroy();
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

/// A raw pointer handed to a producer thread together with slot ownership.
#[derive(Clone, Copy)]
struct SlotPtr(usize);
unsafe impl Send for SlotPtr {}

// ---------------------------------------------------------------- streams

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Free,
    Producing,
    Ready,
    Shown,
}

enum Message {
    Frame { stream: usize, slot: usize, delay: Duration },
    Failed(String),
}

struct Stream {
    frame: (u32, u32),
    pool: Pool,
    slots: Vec<Slot>,
    busy: Vec<u32>,
    ready: VecDeque<(usize, Duration)>,
    shown: Option<usize>,
    animated: bool,
    outputs: Vec<usize>,
    free_tx: Option<mpsc::Sender<(usize, SlotPtr)>>,
    timer_active: bool,
    capture: Option<Capture>,
}

impl Stream {
    fn frame_bytes(&self) -> usize {
        (self.frame.0 * self.frame.1 * 4) as usize
    }

    fn release_slot(&mut self, slot: usize) {
        self.slots[slot] = Slot::Free;
        if let Some(tx) = &self.free_tx {
            let ptr = SlotPtr(self.pool.ptr as usize + slot * self.frame_bytes());
            if tx.send((slot, ptr)).is_ok() {
                self.slots[slot] = Slot::Producing;
            }
        }
    }
}

struct Output {
    wl_output: wl_output::WlOutput,
    name: String,
    physical: (u32, u32),
    layer: LayerSurface,
    viewport: wp_viewport::WpViewport,
    logical: Option<(u32, u32)>,
    stream: usize,
    buffers: Vec<wl_buffer::WlBuffer>,
    announced: bool,
    awaiting_frame: bool,
}

pub struct BufferData {
    stream: usize,
    slot: usize,
}

// ---------------------------------------------------------------- state

pub struct State {
    registry_state: RegistryState,
    output_state: OutputState,
    shm: Shm,
    outputs: Vec<Output>,
    streams: Vec<Stream>,
    scaling: String,
    handle: LoopHandle<'static, State>,
    exit: Option<i32>,
}

impl State {
    fn present(&mut self, qh: &QueueHandle<State>, stream_index: usize, slot: usize) {
        let mut attached = 0;
        let stream = &self.streams[stream_index];
        for &index in &stream.outputs {
            let output = &mut self.outputs[index];
            let Some((lw, lh)) = output.logical else { continue };
            let surface = output.layer.wl_surface();
            let (sx, sy, sw, sh) = viewport_source(stream.frame, (lw, lh), &self.scaling);
            output.viewport.set_source(sx, sy, sw, sh);
            output.viewport.set_destination(lw as i32, lh as i32);
            surface.attach(Some(&output.buffers[slot]), 0, 0);
            surface.damage_buffer(0, 0, stream.frame.0 as i32, stream.frame.1 as i32);
            if !output.announced && !output.awaiting_frame {
                surface.frame(qh, surface.clone());
                output.awaiting_frame = true;
            }
            surface.commit();
            attached += 1;
        }
        let stream = &mut self.streams[stream_index];
        stream.busy[slot] += attached;
        let previous = stream.shown.replace(slot);
        stream.slots[slot] = Slot::Shown;
        if let Some(previous) = previous.filter(|&p| p != slot) {
            stream.slots[previous] = Slot::Ready; // retired, waiting for release
            if stream.busy[previous] == 0 {
                stream.release_slot(previous);
            }
        }
    }

    /// Present the next queued frame and schedule the one after it.
    fn advance(&mut self, qh: &QueueHandle<State>, stream: usize) -> Option<Duration> {
        let (slot, delay) = self.streams[stream].ready.pop_front()?;
        self.present(qh, stream, slot);
        Some(delay)
    }

    fn schedule(&mut self, qh: &QueueHandle<State>, stream: usize, delay: Duration) {
        self.streams[stream].timer_active = true;
        let qh = qh.clone();
        let _ = self.handle.insert_source(Timer::from_duration(delay), move |_, _, state: &mut State| {
            match state.advance(&qh, stream) {
                Some(delay) => TimeoutAction::ToDuration(delay),
                None => {
                    state.streams[stream].timer_active = false;
                    TimeoutAction::Drop
                }
            }
        });
    }

    fn on_message(&mut self, qh: &QueueHandle<State>, message: Message) {
        match message {
            Message::Frame { stream, slot, delay } => {
                self.streams[stream].slots[slot] = Slot::Ready;
                self.streams[stream].ready.push_back((slot, delay));
                if !self.streams[stream].timer_active {
                    if let Some(delay) = self.advance(qh, stream) {
                        if self.streams[stream].animated {
                            self.schedule(qh, stream, delay);
                        }
                    }
                }
            }
            Message::Failed(error) => {
                println!("NW_ERROR:{error}");
                self.exit = Some(1);
            }
        }
    }

    fn capture_tick(&mut self, qh: &QueueHandle<State>, stream_index: usize) -> Result<()> {
        let stream = &mut self.streams[stream_index];
        let bytes = stream.frame_bytes();
        let free = stream.slots.iter().position(|s| *s == Slot::Free);
        let Some(capture) = stream.capture.as_mut() else { return Ok(()) };
        if !capture.pending()? {
            return Ok(());
        }
        let Some(slot) = free else { return Ok(()) };
        capture.grab((slot * bytes) as u32)?;
        stream.slots[slot] = Slot::Ready;
        self.present(qh, stream_index, slot);
        Ok(())
    }
}

/// Crop the buffer to the output's aspect ratio for "fill"; otherwise show it whole.
fn viewport_source(frame: (u32, u32), logical: (u32, u32), scaling: &str) -> (f64, f64, f64, f64) {
    let (fw, fh) = (frame.0 as f64, frame.1 as f64);
    if scaling != "fill" || logical.0 == 0 || logical.1 == 0 {
        return (0.0, 0.0, fw, fh);
    }
    let target = logical.0 as f64 / logical.1 as f64;
    if fw / fh > target + 1e-3 {
        let w = (fh * target).min(fw);
        ((fw - w) / 2.0, 0.0, w, fh)
    } else if fw / fh < target - 1e-3 {
        let h = (fw / target).min(fh);
        (0.0, (fh - h) / 2.0, fw, h)
    } else {
        (0.0, 0.0, fw, fh)
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        for output in &mut self.outputs {
            if output.layer.wl_surface() == surface && output.awaiting_frame {
                output.awaiting_frame = false;
                if !output.announced {
                    output.announced = true;
                    println!("NW_READY:{}", output.name);
                }
            }
        }
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.outputs.iter().any(|o| o.wl_output == output) {
            // The supervisor restarts playback for the new output set.
            self.exit = Some(0);
        }
    }
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = Some(0);
    }

    fn configure(&mut self, _: &Connection, qh: &QueueHandle<Self>, layer: &LayerSurface, configure: LayerSurfaceConfigure, _: u32) {
        let Some(index) = self.outputs.iter().position(|o| &o.layer == layer) else { return };
        let (w, h) = configure.new_size;
        let fallback = self.outputs[index].physical;
        let size = if w == 0 || h == 0 { fallback } else { (w, h) };
        let first = self.outputs[index].logical.is_none();
        self.outputs[index].logical = Some(size);
        let stream = self.outputs[index].stream;
        if let Some(shown) = self.streams[stream].shown {
            if first || !self.streams[stream].animated {
                self.present(qh, stream, shown);
            }
        } else if !self.streams[stream].animated && !self.streams[stream].ready.is_empty() {
            // A still image is composed before the surface exists: show it now.
            self.advance(qh, stream);
        } else {
            self.outputs[index].layer.commit();
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

impl Dispatch<wl_buffer::WlBuffer, BufferData> for State {
    fn event(state: &mut Self, _: &wl_buffer::WlBuffer, event: wl_buffer::Event, data: &BufferData, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = event {
            let stream = &mut state.streams[data.stream];
            stream.busy[data.slot] = stream.busy[data.slot].saturating_sub(1);
            let retired = stream.shown != Some(data.slot) && stream.slots[data.slot] == Slot::Ready
                && !stream.ready.iter().any(|(s, _)| *s == data.slot);
            if stream.busy[data.slot] == 0 && retired {
                stream.release_slot(data.slot);
            }
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for State {
    fn event(_: &mut Self, _: &wp_viewporter::WpViewporter, _: wp_viewporter::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wp_viewport::WpViewport, ()> for State {
    fn event(_: &mut Self, _: &wp_viewport::WpViewport, _: wp_viewport::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wayland_client::protocol::wl_callback::WlCallback, wl_surface::WlSurface> for State {
    fn event(state: &mut Self, _: &wayland_client::protocol::wl_callback::WlCallback, event: wayland_client::protocol::wl_callback::Event,
             surface: &wl_surface::WlSurface, conn: &Connection, qh: &QueueHandle<Self>) {
        if let wayland_client::protocol::wl_callback::Event::Done { callback_data } = event {
            state.frame(conn, qh, surface, callback_data);
        }
    }
}

delegate_registry!(State);
smithay_client_toolkit::delegate_dispatch2!(State);

// ---------------------------------------------------------------- producers

fn media_size(path: &Path) -> Result<(u32, u32, f64)> {
    let output = Command::new(util::which("ffprobe").context("ffprobe")?)
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height,avg_frame_rate,r_frame_rate", "-of", "json"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let stream = value.pointer("/streams/0").context("No se pudo abrir el vídeo.")?;
    let width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let rate = |key: &str| {
        let text = stream.get(key)?.as_str()?;
        let (n, d) = text.split_once('/')?;
        let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
        (n > 0.0 && d > 0.0).then_some(n / d)
    };
    let fps = rate("avg_frame_rate").or_else(|| rate("r_frame_rate")).unwrap_or(30.0);
    if width == 0 || height == 0 {
        bail!("No se pudo abrir el vídeo.");
    }
    Ok((width, height, fps))
}

/// Render node of an integrated GPU; avoids waking a discrete GPU for decoding.
pub fn vaapi_device() -> Option<PathBuf> {
    let mut candidates: Vec<(u8, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("renderD") {
            continue;
        }
        let driver = std::fs::read_link(entry.path().join("device/driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let boot_vga = std::fs::read_to_string(entry.path().join("device/boot_vga")).map(|s| s.trim() == "1").unwrap_or(false);
        let rank = match driver.as_str() {
            "amdgpu" | "i915" | "xe" | "radeon" if boot_vga => 0,
            "amdgpu" | "i915" | "xe" | "radeon" => 1,
            _ => continue,
        };
        candidates.push((rank, PathBuf::from("/dev/dri").join(name)));
    }
    candidates.sort();
    candidates.into_iter().map(|(_, p)| p).find(|p| p.exists())
}

pub fn ffmpeg_command(path: &Path, layout: &Layout, scaling: &str, fps: u32, audio: bool, vaapi: Option<&Path>) -> Vec<String> {
    let mut argv: Vec<String> = ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-threads"].iter().map(|s| s.to_string()).collect();
    argv.push(if vaapi.is_some() { "1".into() } else { "2".into() });
    if let Some(device) = vaapi {
        argv.extend(["-extra_hw_frames".into(), "0".into(), "-hwaccel".into(), "vaapi".into(), "-hwaccel_device".into(), device.to_string_lossy().into_owned(),
                     "-hwaccel_output_format".into(), "vaapi".into()]);
    }
    argv.extend(["-stream_loop".into(), "-1".into(), "-i".into(), path.to_string_lossy().into_owned()]);
    argv.extend(["-map".into(), "0:v:0".into(), "-vf".into(), frames::ffmpeg_filter(layout, scaling, fps, vaapi.is_some()),
                 "-filter_threads".into(), "1".into(), "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "bgr0".into(), "pipe:1".into()]);
    if audio {
        argv.extend(["-map".into(), "0:a:0?".into(), "-f".into(), "pulse".into(), "Ninetales Wallpapers".into()]);
    }
    argv
}

fn spawn_ffmpeg(argv: &[String]) -> Result<Child> {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(util::which("ffmpeg").context("Se necesita ffmpeg para reproducir vídeos.")?);
    command.args(&argv[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    Ok(command.spawn()?)
}


struct Producer {
    stream: usize,
    frame: (u32, u32),
    free: mpsc::Receiver<(usize, SlotPtr)>,
    sender: channel::Sender<Message>,
    spare: Option<(usize, SlotPtr)>,
}

impl Producer {
    fn frame_bytes(&self) -> usize {
        (self.frame.0 * self.frame.1 * 4) as usize
    }

    /// Wait for a slot the compositor no longer reads.
    fn next_slot(&mut self) -> Option<(usize, SlotPtr)> {
        match self.spare.take() {
            Some(slot) => Some(slot),
            None => self.free.recv().ok(),
        }
    }

    fn buffer(&self, ptr: SlotPtr) -> &'static mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(ptr.0 as *mut u8, self.frame_bytes()) }
    }

    fn send(&self, slot: usize, delay: Duration) -> bool {
        self.sender.send(Message::Frame { stream: self.stream, slot, delay }).is_ok()
    }

    fn fail(&self, error: String) {
        let _ = self.sender.send(Message::Failed(error));
    }
}

fn produce_video(mut producer: Producer, attempts: Vec<Vec<String>>, interval: Duration, children: Arc<Mutex<Vec<u32>>>) {
    let mut attempt = 0;
    let mut quick_restarts = 0;
    loop {
        let mut child = match spawn_ffmpeg(&attempts[attempt]) {
            Ok(child) => child,
            Err(error) => return producer.fail(error.to_string()),
        };
        children.lock().unwrap().push(child.id());
        let mut stdout = child.stdout.take().unwrap();
        // A larger pipe moves each frame in a few syscalls instead of hundreds.
        unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&stdout), libc::F_SETPIPE_SZ, 1 << 20) };
        let mut frames = 0u64;
        let started = Instant::now();
        loop {
            let Some((slot, ptr)) = producer.next_slot() else {
                let _ = child.kill();
                return;
            };
            if stdout.read_exact(producer.buffer(ptr)).is_err() {
                producer.spare = Some((slot, ptr));
                break;
            }
            frames += 1;
            if !producer.send(slot, interval) {
                let _ = child.kill();
                return;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        children.lock().unwrap().retain(|&pid| pid != child.id());
        if frames == 0 && attempt + 1 < attempts.len() {
            // VA-API unavailable for this codec or device: fall back to software decoding.
            eprintln!("NW_STAGE: hardware decoding unavailable; using software decoding");
            attempt += 1;
            continue;
        }
        quick_restarts = if started.elapsed() < Duration::from_secs(5) { quick_restarts + 1 } else { 0 };
        if frames == 0 || quick_restarts > 3 {
            return producer.fail("No se pudo reproducir el vídeo. Consulta renderer.log.".into());
        }
    }
}

fn gif_delay(delay: image::Delay, min_delay: Duration) -> Duration {
    let (numer, denom) = delay.numer_denom_ms();
    let mut delay = Duration::from_micros(numer as u64 * 1000 / denom.max(1) as u64);
    // Browsers treat tiny delays as 100 ms; never exceed the chosen frame rate.
    if delay < Duration::from_millis(20) {
        delay = Duration::from_millis(100);
    }
    delay.max(min_delay)
}

fn produce_gif(mut producer: Producer, path: PathBuf, layout: Layout, scaling: String, min_delay: Duration) {
    use image::AnimationDecoder;
    loop {
        let decoder = std::fs::File::open(&path)
            .ok()
            .and_then(|f| image::codecs::gif::GifDecoder::new(std::io::BufReader::new(f)).ok());
        let Some(decoder) = decoder else { return producer.fail("No se pudo abrir el GIF.".into()) };
        let mut count = 0;
        for frame in decoder.into_frames() {
            let Ok(frame) = frame else { break };
            let delay = gif_delay(frame.delay(), min_delay);
            let image = frame.into_buffer();
            let Some((slot, ptr)) = producer.next_slot() else { return };
            frames::compose(&image, &layout, &scaling, producer.buffer(ptr));
            if !producer.send(slot, delay) {
                return;
            }
            count += 1;
        }
        match count {
            0 => return producer.fail("No se pudo abrir el GIF.".into()),
            // A single-frame GIF is a still image: stop decoding.
            1 => return,
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- X11 capture

use x11rb::connection::Connection as _;
use x11rb::protocol::damage::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;

struct Capture {
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    size: (u16, u16),
    seg: u32,
    damage: u32,
    damaged: bool,
    primed: bool,
    last: Instant,
}

impl Capture {
    fn connect(display: &str) -> Result<Capture> {
        let (conn, screen) = x11rb::connect(Some(display)).map_err(|e| anyhow!("X11 {display}: {e}"))?;
        let root = &conn.setup().roots[screen];
        let (root_id, size, depth) = (root.root, (root.width_in_pixels, root.height_in_pixels), root.root_depth);
        if depth != 24 && depth != 32 {
            bail!("Profundidad de color no compatible en la pantalla virtual: {depth}");
        }
        let version = conn.shm_query_version()?.reply()?;
        if (version.major_version, version.minor_version) < (1, 2) {
            bail!("La pantalla virtual no admite MIT-SHM 1.2.");
        }
        conn.xfixes_query_version(5, 0)?.reply()?;
        conn.damage_query_version(1, 1)?.reply()?;
        let damage = conn.generate_id()?;
        conn.damage_create(damage, root_id, x11rb::protocol::damage::ReportLevel::NON_EMPTY)?;
        let seg = conn.generate_id()?;
        Ok(Capture { conn, root: root_id, size, seg, damage, damaged: true, primed: false, last: Instant::now() })
    }

    fn attach(&self, fd: &OwnedFd) -> Result<()> {
        let dup = fd.try_clone()?;
        self.conn.shm_attach_fd(self.seg, dup, false)?.check()?;
        Ok(())
    }

    /// Whether the screen changed since the last copy (or a refresh is due).
    fn pending(&mut self) -> Result<bool> {
        while let Some(event) = self.conn.poll_for_event()? {
            if let x11rb::protocol::Event::DamageNotify(_) = event {
                self.damaged = true;
            }
        }
        Ok(self.damaged || !self.primed || self.last.elapsed() > Duration::from_secs(1))
    }

    fn grab(&mut self, offset: u32) -> Result<()> {
        if self.damaged {
            self.conn.damage_subtract(self.damage, x11rb::NONE, x11rb::NONE)?;
        }
        self.conn
            .shm_get_image(self.root, 0, 0, self.size.0, self.size.1, !0, x11rb::protocol::xproto::ImageFormat::Z_PIXMAP.into(), self.seg, offset)?
            .reply()?;
        self.damaged = false;
        self.primed = true;
        self.last = Instant::now();
        Ok(())
    }
}

// ---------------------------------------------------------------- entry point

#[allow(clippy::just_underscores_and_digits)]
fn physical_size(info: &smithay_client_toolkit::output::OutputInfo) -> (u32, u32) {
    let mode = info.modes.iter().find(|m| m.current).or(info.modes.first());
    let (w, h) = mode.map(|m| (m.dimensions.0 as u32, m.dimensions.1 as u32)).unwrap_or((1920, 1080));
    use wl_output::Transform::*;
    match info.transform {
        _90 | _270 | Flipped90 | Flipped270 => (h, w),
        _ => (w, h),
    }
}

pub fn run(options: Options) -> Result<i32> {
    use smithay_client_toolkit::reexports::calloop::signals::{Signal, Signals};
    let conn = Connection::connect_to_env().context("No hay conexión con Wayland.")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("El compositor no admite capas de fondo (wlr-layer-shell).")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm")?;
    let viewporter: wp_viewporter::WpViewporter = globals.bind(&qh, 1..=1, ()).context("El compositor no admite wp_viewporter.")?;

    let mut event_loop: EventLoop<'static, State> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    // Block termination signals before any thread exists so they reach the loop.
    let signals = Signals::new(&[Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP])?;
    handle.insert_source(signals, |_, _, state: &mut State| state.exit = Some(0)).map_err(|e| anyhow!("{e}"))?;

    let mut state = State {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        shm,
        outputs: Vec::new(),
        streams: Vec::new(),
        scaling: options.scaling.clone(),
        handle: handle.clone(),
        exit: None,
    };
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let mut selected = Vec::new();
    for output in state.output_state.outputs() {
        let Some(info) = state.output_state.info(&output) else { continue };
        let name = info.name.clone().unwrap_or_default();
        if options.output == "*" || options.output == name {
            selected.push((output, name, physical_size(&info)));
        }
    }
    if selected.is_empty() {
        bail!("El monitor seleccionado no está conectado.");
    }

    let (sender, receiver): (channel::Sender<Message>, Channel<Message>) = channel::channel();
    let children: Arc<Mutex<Vec<u32>>> = Arc::default();
    let fps = options.fps.clamp(1, 60);

    // One stream per distinct output size; the X11 mirror is a single stream.
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    let mut stream_of = Vec::new();
    for (_, _, physical) in &selected {
        let index = match &options.source {
            Source::X11 { .. } => 0,
            _ => sizes.iter().position(|s| s == physical).unwrap_or_else(|| {
                sizes.push(*physical);
                sizes.len() - 1
            }),
        };
        if sizes.is_empty() {
            sizes.push(*physical);
        }
        stream_of.push(index);
    }

    let mut threads: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    match &options.source {
        Source::Image(path) => {
            let image = image::ImageReader::open(path)
                .and_then(|r| r.with_guessed_format())
                .map_err(|_| anyhow!("No se pudo abrir la imagen."))?
                .decode()
                .map_err(|_| anyhow!("No se pudo abrir la imagen."))?
                .into_rgba8();
            for &size in &sizes {
                let layout = frames::layout(image.dimensions(), size, &options.scaling, false);
                let mut stream = new_stream(&state.shm, &qh, layout.frame, 1, false)?;
                let bytes = stream.frame_bytes();
                frames::compose(&image, &layout, &options.scaling, stream.pool.slice(0, bytes));
                stream.slots[0] = Slot::Ready;
                stream.ready.push_back((0, Duration::ZERO));
                state.streams.push(stream);
            }
            // The decoded image is released here; only the composed buffers remain.
        }
        Source::Gif(path) => {
            let dims = {
                use image::ImageDecoder;
                let file = std::fs::File::open(path).map_err(|_| anyhow!("No se pudo abrir el GIF."))?;
                image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)).map_err(|_| anyhow!("No se pudo abrir el GIF."))?.dimensions()
            };
            for (index, &size) in sizes.iter().enumerate() {
                let layout = frames::layout(dims, size, &options.scaling, false);
                let (free_tx, free_rx) = mpsc::channel();
                let mut stream = new_stream(&state.shm, &qh, layout.frame, 3, true)?;
                stream.free_tx = Some(free_tx);
                state.streams.push(stream);
                let producer = Producer { stream: index, frame: layout.frame, free: free_rx, sender: sender.clone(), spare: None };
                let (path, scaling) = (path.clone(), options.scaling.clone());
                let min_delay = Duration::from_secs_f64(1.0 / fps as f64);
                threads.push(Box::new(move || produce_gif(producer, path, layout, scaling, min_delay)));
            }
        }
        Source::Video { path, audio } => {
            let (width, height, source_fps) = media_size(path)?;
            let rate = (source_fps.round() as u32).clamp(1, fps);
            let device = vaapi_device();
            for (index, &size) in sizes.iter().enumerate() {
                let layout = frames::layout((width, height), size, &options.scaling, true);
                let (free_tx, free_rx) = mpsc::channel();
                let mut stream = new_stream(&state.shm, &qh, layout.frame, 3, true)?;
                stream.free_tx = Some(free_tx);
                state.streams.push(stream);
                // Only the first output's decoder plays sound.
                let with_audio = *audio && index == 0;
                let mut attempts = Vec::new();
                if let Some(device) = &device {
                    attempts.push(ffmpeg_command(path, &layout, &options.scaling, rate, with_audio, Some(device)));
                }
                attempts.push(ffmpeg_command(path, &layout, &options.scaling, rate, with_audio, None));
                let producer = Producer { stream: index, frame: layout.frame, free: free_rx, sender: sender.clone(), spare: None };
                let interval = Duration::from_secs_f64(1.0 / rate as f64);
                let children = children.clone();
                threads.push(Box::new(move || produce_video(producer, attempts, interval, children)));
            }
        }
        Source::X11 { display } => {
            let capture = Capture::connect(display)?;
            let frame = (capture.size.0 as u32, capture.size.1 as u32);
            let mut stream = new_stream(&state.shm, &qh, frame, 3, true)?;
            capture.attach(&stream.pool.fd)?;
            stream.capture = Some(capture);
            state.streams.push(stream);
            let interval = Duration::from_secs_f64(1.0 / fps.min(30) as f64);
            let qh = qh.clone();
            handle
                .insert_source(Timer::from_duration(interval), move |_, _, state: &mut State| {
                    if let Err(error) = state.capture_tick(&qh, 0) {
                        println!("NW_ERROR:{error}");
                        state.exit = Some(1);
                    }
                    TimeoutAction::ToDuration(interval)
                })
                .map_err(|e| anyhow!("{e}"))?;
        }
    }

    for ((wl_output, name, physical), stream) in selected.into_iter().zip(stream_of) {
        let surface = compositor.create_surface(&qh);
        let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Background, Some(NAMESPACE), Some(&wl_output));
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, 0);
        // Pointer and touch input pass through to the desktop.
        let region = Region::new(&compositor)?;
        layer.wl_surface().set_input_region(Some(region.wl_region()));
        let viewport = viewporter.get_viewport(layer.wl_surface(), &qh, ());
        layer.commit();
        let s = &state.streams[stream];
        let bytes = s.frame_bytes();
        let buffers = (0..s.slots.len())
            .map(|slot| {
                s.pool.pool.create_buffer((slot * bytes) as i32, s.frame.0 as i32, s.frame.1 as i32, (s.frame.0 * 4) as i32,
                                          wl_shm::Format::Xrgb8888, &qh, BufferData { stream, slot })
            })
            .collect();
        state.streams[stream].outputs.push(state.outputs.len());
        state.outputs.push(Output { wl_output, name, physical, layer, viewport, logical: None, stream, buffers,
                                    announced: false, awaiting_frame: false });
    }

    // Hand every slot to its producer, then start decoding.
    for index in 0..state.streams.len() {
        if state.streams[index].free_tx.is_some() {
            for slot in 0..state.streams[index].slots.len() {
                state.streams[index].release_slot(slot);
            }
        }
    }
    for thread in threads {
        std::thread::spawn(thread);
    }

    let message_qh = qh.clone();
    handle
        .insert_source(receiver, move |event, _, state: &mut State| {
            if let ChannelEvent::Msg(message) = event {
                state.on_message(&message_qh, message);
            }
        })
        .map_err(|e| anyhow!("{e}"))?;
    WaylandSource::new(conn.clone(), queue).insert(handle).map_err(|e| anyhow!("{e}"))?;

    let code = loop {
        event_loop.dispatch(None, &mut state)?;
        if let Some(code) = state.exit {
            break code;
        }
    };
    for pid in children.lock().unwrap().iter() {
        util::send_signal(*pid as i32, libc::SIGTERM);
    }
    Ok(code)
}

fn new_stream(shm: &Shm, qh: &QueueHandle<State>, frame: (u32, u32), slots: usize, animated: bool) -> Result<Stream> {
    let bytes = (frame.0 * frame.1 * 4) as usize;
    Ok(Stream {
        frame,
        pool: Pool::new(shm, bytes * slots, qh)?,
        slots: vec![Slot::Free; slots],
        busy: vec![0; slots],
        ready: VecDeque::new(),
        shown: None,
        animated,
        outputs: Vec::new(),
        free_tx: None,
        timer_active: false,
        capture: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crops_viewport_for_fill_only() {
        assert_eq!(viewport_source((1920, 1080), (1920, 1200), "fill"), (96.0, 0.0, 1728.0, 1080.0));
        assert_eq!(viewport_source((1920, 1080), (1920, 1200), "stretch"), (0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(viewport_source((1920, 1080), (2560, 1440), "fill"), (0.0, 0.0, 1920.0, 1080.0));
    }

    #[test]
    fn video_command_uses_hardware_then_software() {
        let layout = Layout { frame: (1920, 1080), scaled: (1920, 1080) };
        let hw = ffmpeg_command(Path::new("/v/a.mp4"), &layout, "fill", 30, false, Some(Path::new("/dev/dri/renderD129")));
        assert!(hw.windows(2).any(|w| w == ["-hwaccel_device", "/dev/dri/renderD129"]));
        assert!(!hw.iter().any(|a| a == "pulse"));
        let sw = ffmpeg_command(Path::new("/v/a.mp4"), &layout, "fill", 30, true, None);
        assert!(sw.iter().any(|a| a.starts_with("fps=30,scale=1920:1080")));
        assert!(sw.windows(2).any(|w| w == ["-f", "pulse"]));
    }

    #[test]
    fn clamps_gif_delays() {
        let tiny = image::Delay::from_numer_denom_ms(10, 1);
        assert_eq!(gif_delay(tiny, Duration::from_millis(33)), Duration::from_millis(100));
        let fast = image::Delay::from_numer_denom_ms(25, 1);
        assert_eq!(gif_delay(fast, Duration::from_millis(33)), Duration::from_millis(33));
    }
}
