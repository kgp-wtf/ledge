//! Thumbnails and icons. Two low-priority threads load them; the UI thread
//! only ever looks things up.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::com::{load_image, Pixels};
#[cfg(not(windows))]
use crate::pictures::{load_image, Pixels};
use os::{pump, worker, Events};

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum ImageKey {
    /// The icon shared by all files with this extension.
    Kind { ext: String, px: u32 },
    /// The icon of one file, such as a program.
    Icon { path: PathBuf, px: u32 },
    Thumb { path: PathBuf, modified: u64, px: u32 },
}

const WORKERS: usize = 2;
const MAX_BYTES: usize = 48 << 20;
/// Counted for every entry, so failures and tiny icons are limited too.
const ENTRY_BYTES: usize = 512;
const MAX_QUEUE: usize = 512;
/// Requests closer together than this belong to the same frame.
const SAME_BATCH: Duration = Duration::from_millis(4);
/// An icon normally always loads. If not, its sample file was probably gone.
const RETRY_ICON: Duration = Duration::from_secs(5);

type Loader = dyn Fn(&ImageKey, &Path) -> Option<Pixels> + Send + Sync;

struct Job {
    key: ImageKey,
    sample: PathBuf,
    batch: u64,
}

#[derive(Default)]
struct Work {
    /// In the order they were asked for.
    queue: Vec<Job>,
    done: Vec<(ImageKey, Option<Pixels>)>,
    woken: bool,
    stop: bool,
}

struct Shared {
    work: Mutex<Work>,
    /// One auto-reset event per worker.
    events: Events,
    wake: Box<dyn Fn() + Send + Sync>,
    load: Box<Loader>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Newest batch first, and top to bottom within it.
fn take_next(queue: &mut Vec<Job>) -> Option<Job> {
    let newest = queue.last()?.batch;
    let first = queue.iter().rposition(|job| job.batch != newest).map_or(0, |i| i + 1);
    Some(queue.remove(first))
}

fn work_loop(shared: &Shared, index: usize) {
    loop {
        let job = {
            let mut work = shared.lock();
            if work.stop {
                return;
            }
            take_next(&mut work.queue)
        };
        let Some(job) = job else {
            shared.events.wait(index);
            continue;
        };
        let pixels = (shared.load)(&job.key, &job.sample);
        let first = {
            let mut work = shared.lock();
            if work.stop {
                return;
            }
            work.done.push((job.key, pixels));
            !std::mem::replace(&mut work.woken, true)
        };
        if first {
            (shared.wake)();
        }
        pump();
    }
}

/// The worker threads as Windows needs them: with COM and a message queue.
#[cfg(windows)]
mod os {
    use std::ptr::null;
    use std::sync::Arc;
    use std::time::Duration;

    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_FAILED};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentThread, SetEvent, SetThreadPriority, INFINITE,
        THREAD_PRIORITY_BELOW_NORMAL,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, MSG, MWMO_INPUTAVAILABLE,
        PM_REMOVE, QS_ALLINPUT,
    };

    use super::{work_loop, Shared, WORKERS};

    /// Handles kept as numbers to be Send.
    pub struct Events([usize; WORKERS]);

    impl Events {
        pub fn new() -> Events {
            let event = |_| unsafe { CreateEventW(null(), 0, 0, null()) as usize };
            Events(std::array::from_fn(event))
        }

        pub fn signal(&self) {
            for event in self.0 {
                unsafe { SetEvent(event as _) };
            }
        }

        /// Sleeps until there is work. Shell code can leave hidden windows on
        /// this thread, and they must keep answering or they would stall other
        /// programs.
        pub fn wait(&self, index: usize) {
            let handle = self.0[index] as _;
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(1, &handle, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
            };
            if result == WAIT_FAILED {
                std::thread::sleep(Duration::from_millis(100));
            }
            pump();
        }
    }

    impl Drop for Events {
        fn drop(&mut self) {
            for event in self.0 {
                if event != 0 {
                    unsafe { CloseHandle(event as _) };
                }
            }
        }
    }

    pub fn worker(shared: Arc<Shared>, index: usize) {
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
            work_loop(&shared, index);
            if com {
                CoUninitialize();
            }
        }
    }

    pub fn pump() {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
    }
}

#[cfg(not(windows))]
mod os {
    use std::sync::{Arc, Condvar, Mutex};

    use super::{work_loop, Shared, WORKERS};

    #[derive(Default)]
    pub struct Events {
        set: Mutex<[bool; WORKERS]>,
        changed: Condvar,
    }

    impl Events {
        pub fn new() -> Events {
            Events::default()
        }

        pub fn signal(&self) {
            *self.set.lock().unwrap_or_else(|e| e.into_inner()) = [true; WORKERS];
            self.changed.notify_all();
        }

        /// Sleeps until there is work.
        pub fn wait(&self, index: usize) {
            let mut set = self.set.lock().unwrap_or_else(|e| e.into_inner());
            while !std::mem::take(&mut set[index]) {
                set = self.changed.wait(set).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    pub fn worker(shared: Arc<Shared>, index: usize) {
        // On Linux this is about the calling thread only.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 5);
        }
        work_loop(&shared, index);
    }

    pub fn pump() {}
}

struct Finished<B> {
    /// `None`: it could not be loaded.
    image: Option<B>,
    since: Instant,
    bytes: usize,
    used: std::cell::Cell<u64>,
}

enum Slot<B> {
    Pending,
    Finished(Finished<B>),
}

/// `B` is the uploaded bitmap type.
pub struct Images<B> {
    shared: Arc<Shared>,
    slots: HashMap<ImageKey, Slot<B>>,
    bytes: usize,
    limit: usize,
    /// Counts lookups. Orders entries by last use without reading the time.
    clock: std::cell::Cell<u64>,
    /// `clock` at the last few `receive` calls that had lookups in between.
    /// Whatever was used after the oldest is on screen and never evicted.
    marks: [u64; 3],
    workers: usize,
    batch: u64,
    last_ask: Option<Instant>,
}

impl<B> Images<B> {
    /// `wake` is called on a worker when results are waiting for `receive`,
    /// once until `receive` has run.
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::with_loader(wake, |key, sample| match key {
            ImageKey::Kind { px, .. } | ImageKey::Icon { px, .. } => load_image(sample, *px, false),
            ImageKey::Thumb { px, .. } => load_image(sample, *px, true),
        })
    }

    fn with_loader(
        wake: impl Fn() + Send + Sync + 'static,
        load: impl Fn(&ImageKey, &Path) -> Option<Pixels> + Send + Sync + 'static,
    ) -> Self {
        Images {
            shared: Arc::new(Shared {
                work: Mutex::new(Work::default()),
                events: Events::new(),
                wake: Box::new(wake),
                load: Box::new(load),
            }),
            slots: HashMap::new(),
            bytes: 0,
            limit: MAX_BYTES,
            clock: std::cell::Cell::new(1),
            marks: [0; 3],
            workers: 0,
            batch: 0,
            last_ask: None,
        }
    }

    fn touch(&self, entry: &Finished<B>) {
        let now = self.clock.get() + 1;
        self.clock.set(now);
        entry.used.set(now);
    }

    /// The image and the seconds since it arrived, or `None` while it is being
    /// loaded from `sample`. One hash lookup once the image is known.
    pub fn get(&mut self, key: &ImageKey, sample: &Path) -> Option<(&B, f32)> {
        let ask = match self.slots.get(key) {
            None => true,
            Some(Slot::Pending) => false,
            Some(Slot::Finished(entry)) => {
                self.touch(entry);
                entry.image.is_none()
                    && !matches!(key, ImageKey::Thumb { .. })
                    && entry.since.elapsed() > RETRY_ICON
            }
        };
        if ask {
            self.queue(key, sample);
            return None;
        }
        match self.slots.get(key) {
            Some(Slot::Finished(Finished { image: Some(image), since, .. })) => {
                Some((image, since.elapsed().as_secs_f32()))
            }
            _ => None,
        }
    }

    /// True if it could not be loaded, e.g. the file has no thumbnail.
    pub fn failed(&self, key: &ImageKey) -> bool {
        match self.slots.get(key) {
            Some(Slot::Finished(entry)) => {
                self.touch(entry);
                entry.image.is_none()
            }
            _ => false,
        }
    }

    fn queue(&mut self, key: &ImageKey, sample: &Path) {
        while self.workers < WORKERS {
            let (shared, index) = (self.shared.clone(), self.workers);
            let name = "images".to_string();
            let thread = std::thread::Builder::new().name(name);
            // Room for deeply nested SVG pictures; only what is used costs memory.
            #[cfg(not(windows))]
            let thread = thread.stack_size(crate::pictures::STACK);
            if thread.spawn(move || worker(shared, index)).is_err() {
                break;
            }
            self.workers += 1;
        }
        if self.workers == 0 {
            return;
        }
        let now = Instant::now();
        if self.last_ask.is_none_or(|last| now - last > SAME_BATCH) {
            self.batch += 1;
        }
        self.last_ask = Some(now);
        match self.slots.get_mut(key) {
            // A retry: stays "failed" until the new answer, so nothing flickers.
            Some(Slot::Finished(entry)) => entry.since = now,
            _ => {
                self.slots.insert(key.clone(), Slot::Pending);
            }
        }
        let job = Job { key: key.clone(), sample: sample.to_path_buf(), batch: self.batch };
        let dropped = {
            let mut work = self.shared.lock();
            work.queue.push(job);
            (work.queue.len() > MAX_QUEUE).then(|| work.queue.remove(0))
        };
        if let Some(job) = dropped {
            self.unqueue(&job.key);
        }
        self.shared.events.signal();
    }

    /// Lets a dropped request be asked for again.
    fn unqueue(&mut self, key: &ImageKey) {
        if let Some(Slot::Pending) = self.slots.get(key) {
            self.slots.remove(key);
        }
    }

    /// Takes over what the workers finished. Call it on the UI thread after
    /// `wake`; true if something arrived.
    pub fn receive(&mut self, mut upload: impl FnMut(&Pixels) -> Option<B>) -> bool {
        let done = {
            let mut work = self.shared.lock();
            work.woken = false;
            std::mem::take(&mut work.done)
        };
        if done.is_empty() {
            return false;
        }
        // Only a real frame in between moves the marks on.
        if self.clock.get() > self.marks[2] {
            self.marks = [self.marks[1], self.marks[2], self.clock.get()];
        }
        for (key, pixels) in done {
            let image = pixels.as_ref().and_then(&mut upload);
            let size = if image.is_some() { pixels.map_or(0, |p| p.data.len()) } else { 0 };
            let entry = Finished {
                image,
                since: Instant::now(),
                bytes: size + ENTRY_BYTES,
                used: std::cell::Cell::new(self.clock.get()),
            };
            self.bytes += entry.bytes;
            if let Some(Slot::Finished(old)) = self.slots.insert(key, Slot::Finished(entry)) {
                self.bytes -= old.bytes;
            }
        }
        self.evict();
        true
    }

    fn evict(&mut self) {
        if self.bytes <= self.limit {
            return;
        }
        let mut old: Vec<(u64, ImageKey)> = Vec::new();
        for (key, slot) in &self.slots {
            if let Slot::Finished(entry) = slot {
                if entry.used.get() <= self.marks[0] {
                    old.push((entry.used.get(), key.clone()));
                }
            }
        }
        old.sort_unstable_by_key(|(used, _)| *used);
        // A little below the limit, so this does not run for every arrival.
        let goal = self.limit / 8 * 7;
        for (_, key) in old {
            if self.bytes <= goal {
                break;
            }
            if let Some(Slot::Finished(entry)) = self.slots.remove(&key) {
                self.bytes -= entry.bytes;
            }
        }
    }

    /// Drops queued work, e.g. when the folder changed. Finished images stay.
    pub fn forget(&mut self) {
        let dropped = std::mem::take(&mut self.shared.lock().queue);
        for job in dropped {
            self.unqueue(&job.key);
        }
    }
}

impl<B> Drop for Images<B> {
    fn drop(&mut self) {
        // Not joined: a worker may be stuck on a slow network file.
        {
            let mut work = self.shared.lock();
            work.stop = true;
            work.queue.clear();
        }
        self.shared.events.signal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{channel, Receiver, Sender};

    fn kind(name: &str) -> ImageKey {
        ImageKey::Kind { ext: name.into(), px: 16 }
    }
    fn thumb(i: usize) -> ImageKey {
        ImageKey::Thumb { path: format!("{i}").into(), modified: 0, px: 16 }
    }
    fn pixels(bytes: usize) -> Option<Pixels> {
        Some(Pixels { w: 1, h: 1, data: vec![0; bytes] })
    }

    /// Loads report their key, then wait for the test to supply a result.
    struct Bench {
        images: Images<usize>,
        started: Receiver<ImageKey>,
        results: Sender<Option<Pixels>>,
        woken: Receiver<()>,
        wakes: Arc<AtomicUsize>,
    }

    const SOON: Duration = Duration::from_secs(10);

    fn bench() -> Bench {
        let (start, started) = channel();
        let (results, inbox) = channel();
        let (woke, woken) = channel();
        let (start, inbox, woke) = (Mutex::new(start), Mutex::new(inbox), Mutex::new(woke));
        let wakes = Arc::new(AtomicUsize::new(0));
        let count = wakes.clone();
        let images = Images::with_loader(
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = woke.lock().unwrap().send(());
            },
            move |key, _| {
                let _ = start.lock().unwrap().send(key.clone());
                inbox.lock().unwrap().recv().ok().flatten()
            },
        );
        Bench { images, started, results, woken, wakes }
    }

    impl Bench {
        fn ask(&mut self, key: &ImageKey) -> Option<usize> {
            self.images.get(key, Path::new("sample")).map(|(b, _)| *b)
        }
        fn started(&self) -> ImageKey {
            self.started.recv_timeout(SOON).unwrap()
        }
        fn receive(&mut self) -> bool {
            self.images.receive(|p| Some(p.data.len()))
        }
        /// Loads one image completely.
        fn load(&mut self, key: &ImageKey, result: Option<Pixels>) {
            assert!(self.ask(key).is_none());
            self.started();
            self.results.send(result).unwrap();
            self.woken.recv_timeout(SOON).unwrap();
            assert!(self.receive());
        }
    }

    #[test]
    fn loads_once_and_ages() {
        let mut b = bench();
        assert_eq!(b.images.workers, 0, "threads start lazily");
        assert!(!b.receive());
        assert_eq!(b.ask(&kind("a")), None);
        assert_eq!(b.ask(&kind("a")), None);
        assert_eq!(b.started(), kind("a"));
        assert!(!b.images.failed(&kind("a")));
        b.results.send(pixels(7)).unwrap();
        b.woken.recv_timeout(SOON).unwrap();
        assert_eq!(b.ask(&kind("a")), None, "not before receive");
        assert!(b.receive());
        assert!(!b.receive());
        std::thread::sleep(Duration::from_millis(20));
        let (bitmap, age) = b.images.get(&kind("a"), Path::new("x")).unwrap();
        assert_eq!(*bitmap, 7);
        assert!((0.02..5.0).contains(&age));
        assert!(b.started.try_recv().is_err(), "one load only");
    }

    #[test]
    fn failures_are_remembered() {
        let mut b = bench();
        b.load(&thumb(1), None);
        assert!(b.images.failed(&thumb(1)));
        assert_eq!(b.ask(&thumb(1)), None);
        assert!(!b.images.failed(&thumb(2)));
        // A changed file has a new key, so it gets another chance.
        let changed = ImageKey::Thumb { path: "1".into(), modified: 1, px: 16 };
        assert!(!b.images.failed(&changed));
        b.load(&changed, pixels(3));
        assert_eq!(b.ask(&changed), Some(3));
        // An upload that fails counts as a failure too.
        assert_eq!(b.ask(&thumb(3)), None);
        b.results.send(pixels(3)).unwrap();
        b.woken.recv_timeout(SOON).unwrap();
        assert!(b.images.receive(|_| None));
        assert!(b.images.failed(&thumb(3)));
    }

    #[test]
    fn failed_icons_are_retried_later() {
        let mut b = bench();
        for key in [kind("a"), thumb(1)] {
            b.load(&key, None);
            if let Some(Slot::Finished(entry)) = b.images.slots.get_mut(&key) {
                entry.since = Instant::now().checked_sub(RETRY_ICON * 2).unwrap();
            }
        }
        assert_eq!(b.ask(&thumb(1)), None);
        assert_eq!(b.ask(&kind("a")), None);
        assert_eq!(b.ask(&kind("a")), None);
        assert_eq!(b.started(), kind("a"));
        assert!(b.images.failed(&kind("a")), "until the new answer");
        b.results.send(pixels(1)).unwrap();
        b.woken.recv_timeout(SOON).unwrap();
        b.receive();
        assert_eq!(b.ask(&kind("a")), Some(1));
        assert!(b.started.try_recv().is_err());
    }

    #[test]
    fn newest_batch_first_in_order() {
        let job = |name: &str, batch| Job { key: kind(name), sample: PathBuf::new(), batch };
        let mut queue = vec![job("a", 1), job("b", 1), job("c", 2), job("d", 2)];
        let mut order = String::new();
        while let Some(job) = take_next(&mut queue) {
            let ImageKey::Kind { ext, .. } = job.key else { panic!() };
            order += &ext;
        }
        assert_eq!(order, "cdab");
    }

    #[test]
    fn forgets_queued_work_only() {
        let mut b = bench();
        b.load(&kind("done"), pixels(1));
        b.ask(&kind("a"));
        b.ask(&kind("b"));
        let busy = [b.started(), b.started()];
        assert!(busy.contains(&kind("a")) && busy.contains(&kind("b")));
        b.ask(&kind("c"));
        b.images.forget();
        assert_eq!(b.images.slots.len(), 3);
        assert_eq!(b.ask(&kind("done")), Some(1));
        // Work that was running still arrives, and wakes are coalesced.
        let before = b.wakes.load(Ordering::SeqCst);
        b.results.send(pixels(1)).unwrap();
        b.results.send(pixels(1)).unwrap();
        while b.images.shared.lock().done.len() < 2 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(b.wakes.load(Ordering::SeqCst), before + 1);
        b.receive();
        assert_eq!((b.ask(&kind("a")), b.ask(&kind("b"))), (Some(1), Some(1)));
        // The dropped one can be asked for again.
        assert!(b.started.try_recv().is_err());
        b.ask(&kind("c"));
        assert_eq!(b.started(), kind("c"));
    }

    #[test]
    fn the_queue_is_capped() {
        let mut b = bench();
        b.ask(&kind("a"));
        b.ask(&kind("b"));
        b.started();
        b.started();
        for i in 0..MAX_QUEUE + 5 {
            b.ask(&thumb(i));
        }
        assert_eq!(b.images.shared.lock().queue.len(), MAX_QUEUE);
        assert_eq!(b.images.slots.len(), MAX_QUEUE + 2);
        assert!(!b.images.slots.contains_key(&thumb(4)));
        assert!(b.images.slots.contains_key(&thumb(5)));
        b.ask(&thumb(0));
        assert!(b.images.slots.contains_key(&thumb(0)));
    }

    #[test]
    fn evicts_old_but_never_visible() {
        let mut b = bench();
        b.images.limit = 10_000;
        let visible: Vec<_> = (0..8).map(thumb).collect();
        for key in &visible {
            b.load(key, pixels(1000));
        }
        // All eight are drawn every frame while others arrive.
        for i in 100..130 {
            for key in &visible {
                assert_eq!(b.ask(key), Some(1000));
            }
            b.load(&thumb(i), pixels(1000));
            // More arrivals without a frame in between must not age them.
            for _ in 0..5 {
                b.images.shared.lock().done.push((kind("x"), None));
                b.receive();
            }
        }
        for key in &visible {
            assert_eq!(b.ask(key), Some(1000));
        }
        assert!(b.images.bytes < 20_000, "{}", b.images.bytes);
        assert!(!b.images.slots.contains_key(&thumb(100)));
        let total: usize = b.images.slots.values().map(|slot| match slot {
            Slot::Finished(entry) => entry.bytes,
            Slot::Pending => 0,
        }).sum();
        assert_eq!(total, b.images.bytes);
    }

    #[test]
    fn dropping_stops_the_workers() {
        let mut b = bench();
        b.load(&kind("a"), pixels(1));
        let shared = Arc::downgrade(&b.images.shared);
        drop(b);
        let end = Instant::now() + SOON;
        while shared.upgrade().is_some() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn real_icons_and_a_fast_lookup() {
        let dir = std::env::temp_dir().join(format!("ledge-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, "x").unwrap();
        let (woke, woken) = channel();
        let woke = Mutex::new(woke);
        let mut images = Images::new(move || woke.lock().unwrap().send(()).unwrap_or(()));
        let icon = ImageKey::Icon { path: file.clone(), px: 32 };
        let none = ImageKey::Thumb { path: file.clone(), modified: 1, px: 32 };
        images.get(&icon, &file);
        images.get(&none, &file);
        let end = Instant::now() + SOON;
        while images.slots.values().any(|s| matches!(s, Slot::Pending)) {
            assert!(Instant::now() < end);
            let _ = woken.recv_timeout(Duration::from_millis(100));
            images.receive(|p| Some((p.w, p.h)));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(images.get(&icon, &file).unwrap().0, &(32, 32));
        assert!(images.failed(&none));
        let start = Instant::now();
        for _ in 0..100_000 {
            std::hint::black_box(images.get(&icon, &file));
        }
        println!("get: {:?}", start.elapsed() / 100_000);
    }
}
