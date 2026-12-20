//! Lazy thumbnails: decoded off the UI thread, cached on disk, and kept in a
//! small in-memory LRU so a large library never holds every image in RAM.

use ninetales_wallpapers::util;
use sha2::{Digest, Sha256};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

pub const CARD: (u32, u32) = (320, 180);
pub const LARGE: (u32, u32) = (640, 360);
const MEMORY_SLOTS: usize = 72;
const QUEUE_LIMIT: usize = 96;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Request {
    pub path: String,
    /// Videos without a preview get a frame extracted by ffmpeg.
    pub video: bool,
    pub size: (u32, u32),
}

fn cache_file(request: &Request) -> Option<PathBuf> {
    let meta = std::fs::metadata(&request.path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(request.path.as_bytes());
    hasher.update(format!("{}:{}:{}:{}x{}", meta.mtime(), meta.mtime_nsec(), meta.len(), request.size.0, request.size.1));
    Some(util::cache_dir().join("thumbnails").join(format!("{}.png", util::hex(&hasher.finalize()[..16]))))
}

/// Decode, cover-crop and cache one thumbnail. Runs on the worker thread.
pub fn load(request: &Request) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let cached = cache_file(request);
    if let Some(file) = cached.as_ref().filter(|f| f.is_file()) {
        if let Ok(image) = image::open(file) {
            return Some(buffer(image.into_rgba8()));
        }
    }
    let (w, h) = request.size;
    let image = if request.video {
        let ffmpeg = util::which("ffmpeg")?;
        let file = cached.clone()?;
        std::fs::create_dir_all(file.parent()?).ok()?;
        let status = std::process::Command::new(ffmpeg)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-ss", "1", "-i"])
            .arg(&request.path)
            .args(["-frames:v", "1", "-vf", &format!("scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h}"), "-threads", "1"])
            .arg(&file)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
        return image::open(&file).ok().map(|i| buffer(i.into_rgba8()));
    } else {
        // GIF previews decode their first frame here.
        image::ImageReader::open(&request.path).ok()?.with_guessed_format().ok()?.decode().ok()?
    };
    let thumb = image.resize_to_fill(w, h, image::imageops::FilterType::Triangle).into_rgba8();
    if let Some(file) = cached {
        if std::fs::create_dir_all(file.parent().unwrap()).is_ok() {
            let _ = thumb.save_with_format(&file, image::ImageFormat::Png);
        }
    }
    Some(buffer(thumb))
}

fn buffer(image: image::RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = image.dimensions();
    SharedPixelBuffer::clone_from_slice(image.as_raw(), w, h)
}

pub fn image_from_path(path: &Path, size: (u32, u32)) -> Option<Image> {
    let request = Request { path: path.to_string_lossy().into_owned(), video: false, size };
    load(&request).map(Image::from_rgba8)
}

/// Most recent requests first: what is on screen now loads before what scrolled away.
#[derive(Default)]
pub struct Queue {
    items: Mutex<VecDeque<Request>>,
    ready: Condvar,
}

impl Queue {
    /// Returns the paths dropped from the queue so they can be requested again later.
    pub fn push(&self, request: Request) -> Vec<String> {
        let mut items = self.items.lock().unwrap();
        items.retain(|r| r != &request);
        items.push_back(request);
        let mut dropped = Vec::new();
        while items.len() > QUEUE_LIMIT {
            if let Some(old) = items.pop_front() {
                dropped.push(old.path);
            }
        }
        self.ready.notify_one();
        dropped
    }

    pub fn pop(&self) -> Request {
        let mut items = self.items.lock().unwrap();
        loop {
            if let Some(request) = items.pop_back() {
                return request;
            }
            items = self.ready.wait(items).unwrap();
        }
    }
}

pub struct Cache {
    images: RefCell<HashMap<String, Image>>,
    order: RefCell<VecDeque<String>>,
    pending: RefCell<HashSet<String>>,
    missing: RefCell<HashSet<String>>,
    queue: Option<Arc<Queue>>,
}

impl Cache {
    /// `queue` is None for synchronous loading (screenshots, tests).
    pub fn new(queue: Option<Arc<Queue>>) -> Cache {
        Cache { images: Default::default(), order: Default::default(), pending: Default::default(), missing: Default::default(), queue }
    }

    pub fn get(&self, path: &str, video: bool) -> Option<Image> {
        if path.is_empty() || self.missing.borrow().contains(path) {
            return None;
        }
        if let Some(image) = self.images.borrow().get(path).cloned() {
            let mut order = self.order.borrow_mut();
            if let Some(position) = order.iter().position(|p| p == path) {
                let key = order.remove(position).unwrap();
                order.push_back(key);
            }
            return Some(image);
        }
        let request = Request { path: path.to_string(), video, size: CARD };
        match &self.queue {
            Some(queue) => {
                if self.pending.borrow_mut().insert(path.to_string()) {
                    for dropped in queue.push(request) {
                        self.pending.borrow_mut().remove(&dropped);
                    }
                }
                None
            }
            None => match load(&request) {
                Some(buffer) => {
                    self.insert(path, Some(buffer));
                    self.images.borrow().get(path).cloned()
                }
                None => {
                    self.insert(path, None);
                    None
                }
            },
        }
    }

    pub fn insert(&self, path: &str, buffer: Option<SharedPixelBuffer<Rgba8Pixel>>) {
        self.pending.borrow_mut().remove(path);
        let Some(buffer) = buffer else {
            self.missing.borrow_mut().insert(path.to_string());
            return;
        };
        self.images.borrow_mut().insert(path.to_string(), Image::from_rgba8(buffer));
        let mut order = self.order.borrow_mut();
        order.retain(|p| p != path);
        order.push_back(path.to_string());
        while order.len() > MEMORY_SLOTS {
            if let Some(old) = order.pop_front() {
                self.images.borrow_mut().remove(&old);
            }
        }
    }

    /// Forget requests for items that are no longer listed.
    pub fn forget_pending(&self) {
        self.pending.borrow_mut().clear();
        self.missing.borrow_mut().clear();
    }
}
