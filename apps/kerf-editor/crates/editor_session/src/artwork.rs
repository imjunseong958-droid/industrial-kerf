//! What each media looks like, for views to paint: a poster (a
//! representative frame).
//!
//! FFmpeg makes them on worker threads, never on the window's. Each is kept
//! per media under a key of the media's id, file and modification time, so a
//! relink, a replace or a new take makes it again, and media taken out of
//! the project lets go of its artwork. A file that is missing or cannot be
//! decoded has none, and the view draws its stand-in; nothing here panics
//! on what a file holds. FFmpeg is looked for where kerfd looks
//! ([`ffmpeg_bin`]: `KERF_FFMPEG`, beside the editor, the PATH).
//!
//! [`crate::session::Session`] holds one [`Artwork`] (`session.artwork`),
//! tells it the project's media on each snapshot, and redraws the window
//! when something new has come. A view asks it while it renders:
//! [`Artwork::poster`] gives the media's poster, as a BGRA [`RenderImage`]
//! to paint fitted (a cut's card, the stage's stand-in).
//!
//! Asking is cheap: what is not made yet is answered None until it comes.

use editor_state::model::Source;
use gpui::{point, px, Bounds, Pixels, RenderImage};
use kerf_sidecar::Sidecar;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

/// A poster is made at about this size, at its own shape.
pub const POSTER_SIZE: (u32, u32) = (248, 140);

/// How many FFmpegs run at once.
const WORKERS: usize = 2;

// -------------------------------------------------------------- pictures

/// One picture FFmpeg wrote, as RGBA rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The PAM pictures (`-c:v pam`) in `stream`, back to back as FFmpeg's
/// image2pipe writes them: RGB, RGB with alpha, grey or grey with alpha at
/// 8 bits, made RGBA. Reading stops at the first one that does not read.
pub fn parse_pam_stream(stream: &[u8]) -> Vec<Picture> {
    let mut pictures = Vec::new();
    let mut at = 0;
    while at < stream.len() {
        match parse_pam(&stream[at..]) {
            Some((picture, used)) => {
                pictures.push(picture);
                at += used;
            }
            None => break,
        }
    }
    pictures
}

/// One PAM picture at the start of `bytes`, and how many bytes it took.
fn parse_pam(bytes: &[u8]) -> Option<(Picture, usize)> {
    let header_end = bytes.windows(7).position(|window| window == b"ENDHDR\n")? + 7;
    let header = std::str::from_utf8(&bytes[..header_end]).ok()?;
    let mut lines = header.lines();
    if lines.next()?.trim() != "P7" {
        return None;
    }
    let (mut width, mut height, mut depth, mut maxval) = (0u32, 0u32, 0u32, 0u32);
    for line in lines {
        let mut words = line.split_whitespace();
        let (Some(key), value) = (words.next(), words.next()) else {
            continue;
        };
        let number = || value.and_then(|value| value.parse::<u32>().ok());
        match key {
            "WIDTH" => width = number()?,
            "HEIGHT" => height = number()?,
            "DEPTH" => depth = number()?,
            "MAXVAL" => maxval = number()?,
            _ => {}
        }
    }
    if width == 0 || height == 0 || maxval != 255 || !(1..=4).contains(&depth) {
        return None;
    }
    let pixels = (width as usize).checked_mul(height as usize)?;
    let size = pixels.checked_mul(depth as usize)?;
    let body = bytes.get(header_end..header_end.checked_add(size)?)?;
    let mut rgba = Vec::with_capacity(pixels * 4);
    for pixel in body.chunks_exact(depth as usize) {
        match depth {
            1 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255]),
            2 => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]),
            3 => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
            _ => rgba.extend_from_slice(pixel),
        }
    }
    Some((
        Picture {
            width,
            height,
            rgba,
        },
        header_end + size,
    ))
}

/// A picture as GPUI paints it (its textures take BGRA).
pub fn render_image(picture: &Picture) -> Option<Arc<RenderImage>> {
    crate::session::render_image(&picture.rgba, picture.width, picture.height)
}

/// Where `image` goes when fitted into `bounds` at its own shape: inside
/// them whole (`cover` false, bars either side), or covering them (`cover`
/// true, its edges given up).
pub fn fitted(bounds: Bounds<Pixels>, image: (u32, u32), cover: bool) -> Bounds<Pixels> {
    let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    if image.0 == 0 || image.1 == 0 || width <= 0.0 || height <= 0.0 {
        return bounds;
    }
    let (across, down) = (width / image.0 as f32, height / image.1 as f32);
    let scale = if cover {
        across.max(down)
    } else {
        across.min(down)
    };
    let size = gpui::size(px(image.0 as f32 * scale), px(image.1 as f32 * scale));
    Bounds {
        origin: point(
            bounds.origin.x + (bounds.size.width - size.width) / 2.0,
            bounds.origin.y + (bounds.size.height - size.height) / 2.0,
        ),
        size,
    }
}

/// The size of `image`'s first frame, in pixels.
pub fn image_size(image: &RenderImage) -> (u32, u32) {
    let size = image.size(0);
    (size.width.0.max(0) as u32, size.height.0.max(0) as u32)
}

// ---------------------------------------------------------------- the cache

/// What is known of a piece of artwork.
enum Slot<T> {
    /// Asked for, not come yet.
    Asked,
    Ready(T),
    /// The file is missing or would not decode: none, until the media's
    /// file changes.
    Failed,
}

impl<T: Clone> Slot<T> {
    fn ready(&self) -> Option<T> {
        match self {
            Slot::Ready(value) => Some(value.clone()),
            _ => None,
        }
    }
}

/// One media's artwork, under the key it was made for.
struct Entry {
    key: String,
    poster: Option<Slot<Arc<RenderImage>>>,
}

impl Entry {
    /// Every picture it holds, to let go of.
    fn images(&self) -> Vec<Arc<RenderImage>> {
        self.poster.iter().filter_map(Slot::ready).collect()
    }
}

/// A poster to make.
struct Job {
    id: String,
    key: String,
    path: PathBuf,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// The posters to make, in the order they were asked for.
    queue: VecDeque<Job>,
    /// Pictures let go of, for the window to take out of its atlas.
    dropped: Vec<Arc<RenderImage>>,
    workers: usize,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    changed: AtomicBool,
    /// Tells the window that something has come ([`Artwork::wake_with`]).
    on_change: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Set when the artwork is dropped: workers end, and FFmpegs are stopped.
    stop: Arc<AtomicBool>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Every media's artwork for one project. Dropped, its FFmpegs are stopped.
pub struct Artwork {
    shared: Arc<Shared>,
    /// The directory relative paths are read against.
    directory: Option<PathBuf>,
}

impl Default for Artwork {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Drop for Artwork {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.wake.notify_all();
    }
}

/// When a media's file was last changed, in milliseconds; 0 when it is not there.
fn modified(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_millis())
}

impl Artwork {
    /// Artwork for the project in `directory` (None: nothing to read).
    /// Its workers start with its first job.
    pub fn new(directory: Option<PathBuf>) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
                changed: AtomicBool::new(false),
                on_change: OnceLock::new(),
                stop: Arc::new(AtomicBool::new(false)),
            }),
            directory,
        }
    }

    /// Follows the project's media (each snapshot's sources): media new to
    /// it, or whose file is another or has changed since, has its poster
    /// asked for again; media gone lets go of its artwork, and its jobs
    /// still queued are skipped.
    pub fn sync(&self, sources: &[Source]) {
        let mut state = self.shared.lock();
        let mut present = HashSet::new();
        let mut queued = false;
        for source in sources {
            present.insert(source.id.clone());
            let path = if source.path.is_empty() {
                PathBuf::new()
            } else {
                let path = PathBuf::from(&source.path);
                match (&self.directory, path.is_absolute()) {
                    (Some(directory), false) => directory.join(path),
                    _ => path,
                }
            };
            let key = format!("{}\u{0}{}", path.display(), modified(&path));
            if state
                .entries
                .get(&source.id)
                .is_some_and(|entry| entry.key == key)
            {
                continue;
            }
            if let Some(old) = state.entries.remove(&source.id) {
                let images = old.images();
                state.dropped.extend(images);
            }
            let exists = !source.path.is_empty() && path.is_file();
            let picture = source.is_picture() || !source.has_audio;
            let mut entry = Entry {
                key: key.clone(),
                poster: picture.then_some(Slot::Failed),
            };
            if exists && picture {
                entry.poster = Some(Slot::Asked);
                state.queue.push_back(Job {
                    id: source.id.clone(),
                    key,
                    path,
                });
                queued = true;
            }
            state.entries.insert(source.id.clone(), entry);
        }
        let gone: Vec<String> = state
            .entries
            .keys()
            .filter(|id| !present.contains(*id))
            .cloned()
            .collect();
        for id in gone {
            if let Some(entry) = state.entries.remove(&id) {
                let images = entry.images();
                state.dropped.extend(images);
                self.shared.changed.store(true, Ordering::Relaxed);
            }
        }
        if queued {
            self.start_workers(&mut state);
            self.shared.wake.notify_all();
        }
    }

    fn start_workers(&self, state: &mut State) {
        while state.workers < WORKERS {
            state.workers += 1;
            let shared = self.shared.clone();
            let started = std::thread::Builder::new()
                .name("kerf-artwork".into())
                .spawn(move || work(&shared));
            if started.is_err() {
                state.workers -= 1;
                break;
            }
        }
    }

    /// Media `id`'s poster: one representative frame at its own shape,
    /// about [`POSTER_SIZE`]. None while it is made, and for sound alone,
    /// a missing file or one that does not decode.
    pub fn poster(&self, id: &str) -> Option<Arc<RenderImage>> {
        self.shared.lock().entries.get(id)?.poster.as_ref()?.ready()
    }

    /// Has `on_change` called from the thread that made it each time
    /// something comes, for the window to ask [`Artwork::take_changed`]
    /// then. Only the first one given is kept.
    pub fn wake_with(&self, on_change: impl Fn() + Send + Sync + 'static) {
        let _ = self.shared.on_change.set(Box::new(on_change));
    }

    /// Whether anything has come or gone since this was last asked: the
    /// window draws again.
    pub fn take_changed(&self) -> bool {
        self.shared.changed.swap(false, Ordering::Relaxed)
    }

    /// The pictures let go of since this was last asked, for the window to
    /// take out of its atlas (`Window::drop_image`).
    pub fn take_dropped(&self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.shared.lock().dropped)
    }
}

/// A worker: takes the next job whose media still has the key it
/// was asked for under, makes it, and keeps what it made.
fn work(shared: &Shared) {
    loop {
        let job = {
            let mut state = shared.lock();
            loop {
                if shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                let next = state.queue.pop_front();
                match next {
                    Some(job) => {
                        let current = state
                            .entries
                            .get(&job.id)
                            .is_some_and(|entry| entry.key == job.key);
                        if current {
                            break job;
                        }
                    }
                    None => {
                        state = shared
                            .wake
                            .wait_timeout(state, Duration::from_millis(500))
                            .unwrap_or_else(PoisonError::into_inner)
                            .0;
                    }
                }
            }
        };
        let made = poster(shared, &job).and_then(|picture| render_image(&picture));
        keep(shared, &job, |entry| {
            entry.poster = Some(made.map_or(Slot::Failed, Slot::Ready));
        });
    }
}

/// Keeps what `job` made, if its media still has the key it was asked
/// under; else what was made is let go of, never having been drawn.
fn keep(shared: &Shared, job: &Job, store: impl FnOnce(&mut Entry)) {
    let mut state = shared.lock();
    if let Some(entry) = state
        .entries
        .get_mut(&job.id)
        .filter(|entry| entry.key == job.key)
    {
        store(entry);
        shared.changed.store(true, Ordering::Relaxed);
        drop(state);
        if let Some(on_change) = shared.on_change.get() {
            on_change();
        }
    }
}

/// Anamorphic pictures squared up first, at their display shape.
const SQUARE: &str = "scale=trunc(iw*sar/2)*2:ih,setsar=1";

fn quiet() -> Vec<String> {
    ["-nostdin", "-v", "error"].map(str::to_owned).to_vec()
}

fn pam_out() -> Vec<String> {
    [
        "-f",
        "image2pipe",
        "-c:v",
        "pam",
        "-pix_fmt",
        "rgba",
        "pipe:1",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn poster(shared: &Shared, job: &Job) -> Option<Picture> {
    let (width, height) = POSTER_SIZE;
    let mut args = quiet();
    args.extend([
        "-i".into(),
        job.path.to_string_lossy().into_owned(),
        "-an".into(),
        "-sn".into(),
        "-vf".into(),
        // Scaled before the thumbnail filter looks for a representative
        // frame, so it holds a hundred small frames rather than 4K ones.
        format!("{SQUARE},scale={width}:{height}:force_original_aspect_ratio=increase:flags=lanczos,thumbnail"),
        "-frames:v".into(),
        "1".into(),
    ]);
    args.extend(pam_out());
    let mut out = Vec::new();
    let ok = run(shared, &args, Duration::from_secs(30), |bytes| {
        out.extend_from_slice(bytes)
    });
    if !ok {
        return None;
    }
    parse_pam_stream(&out).into_iter().next()
}

/// The FFmpeg the editor runs: the one kerfd runs
/// ([`kerf_bridge::ffmpeg_bin`]: `KERF_FFMPEG`, beside the editor, where
/// each package puts it, Homebrew's ffmpeg-full, then the PATH), found
/// once (off the window's thread, the first time a frame is read);
/// `ffmpeg` when none runs, to say so as it fails. Focus Region, the
/// artwork (posters) and a shot's graph's pictures read
/// with it.
pub fn ffmpeg_bin() -> &'static Path {
    Path::new(kerf_bridge::ffmpeg_bin())
}

/// Runs FFmpeg with `args`, handing what it writes to `sink` as it comes;
/// true when it ended well. It is stopped after `limit`, or when the
/// artwork is dropped.
fn run(shared: &Shared, args: &[String], limit: Duration, mut sink: impl FnMut(&[u8])) -> bool {
    // The FFmpeg kerfd would run (`KERF_FFMPEG`, beside the editor, the
    // PATH), found once off the window's thread.
    let mut command = Command::new(ffmpeg_bin());
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window flashing up for each picture.
        command.creation_flags(0x0800_0000);
    }
    // A sidecar, so that stopping it stops what it started too.
    let Ok(mut ffmpeg) = Sidecar::start(&mut command) else {
        return false;
    };
    let Some(mut out) = ffmpeg.stdout.take() else {
        // Stopped and reaped, if it has not ended already: it is not read.
        ffmpeg.kill();
        return false;
    };
    let stopper = ffmpeg.stopper();
    let (done, finished) = mpsc::channel::<()>();
    let stopping = shared.stop.clone();
    let watchdog = std::thread::spawn(move || {
        let mut waited = Duration::ZERO;
        let tick = Duration::from_millis(200);
        loop {
            match finished.recv_timeout(tick) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    waited += tick;
                    if waited >= limit || stopping.load(Ordering::Relaxed) {
                        // At once: it has nothing to undo, and what it wrote is
                        // not wanted. One that has just ended needs no stopping;
                        // the wait below says how it ended either way.
                        stopper.kill();
                        return;
                    }
                }
            }
        }
    });
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match out.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => sink(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    // The watchdog may have returned already, having stopped it; it only
    // kills, which does not panic.
    let _ = done.send(());
    let _ = watchdog.join();
    let status = ffmpeg.wait();
    status.is_ok_and(|status| status.success()) && !shared.stop.load(Ordering::Relaxed)
}
