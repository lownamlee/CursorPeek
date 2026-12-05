use std::{
    io,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use cursorpeek_core::payload::VideoPreview;
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_INVALIDARG, HWND},
        Media::MediaFoundation::{
            IMFPMediaItem, IMFPMediaPlayer, IMFPMediaPlayerCallback, IMFPMediaPlayerCallback_Impl,
            MF_MT_FRAME_SIZE, MF_VERSION, MFP_EVENT_HEADER, MFP_EVENT_TYPE_MEDIAITEM_CREATED,
            MFP_EVENT_TYPE_MEDIAITEM_SET, MFP_EVENT_TYPE_PLAYBACK_ENDED,
            MFP_MEDIAITEM_CREATED_EVENT, MFP_OPTION_NONE, MFPCreateMediaPlayer, MFSTARTUP_FULL,
            MFShutdown, MFStartup,
        },
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_CHILD, WS_VISIBLE},
    },
    core::{Error, HRESULT, PCWSTR, Result, implement, w},
};

use crate::{
    hover::PhysicalScreenPoint,
    preview::PreviewSize,
    video::{PlaybackFileLock, VideoPreviewError, lock_for_playback},
};

const VIDEO_LOAD_DEADLINE: Duration = Duration::from_secs(2);

/// Only scalar notifications cross threads; no event pointers or COM interfaces are posted.
#[derive(Clone, Copy)]
pub(super) struct VideoNotifier {
    context: usize,
    callback: fn(usize),
}

impl VideoNotifier {
    pub(super) const fn new(context: usize, callback: fn(usize)) -> Self {
        Self { context, callback }
    }

    fn notify(self) {
        (self.callback)(self.context);
    }
}

type LockResult = std::result::Result<PlaybackFileLock, VideoPreviewError>;

struct LockRequest {
    preview: VideoPreview,
    cancelled: Arc<AtomicBool>,
    response: SyncSender<LockResult>,
    notifier: VideoNotifier,
}

#[derive(Default)]
struct LockMailbox {
    pending: Mutex<Option<LockRequest>>,
    changed: Condvar,
}

impl LockMailbox {
    fn submit(&self, request: LockRequest) -> Result<()> {
        // At most one request is active and one is pending, even when local I/O stalls.
        *self
            .pending
            .lock()
            .map_err(|_| Error::from_hresult(E_FAIL))? = Some(request);
        self.changed.notify_one();
        Ok(())
    }

    fn run(&self) {
        loop {
            let request = {
                let Ok(mut pending) = self.pending.lock() else {
                    return;
                };
                while pending.is_none() {
                    let Ok(next) = self.changed.wait(pending) else {
                        return;
                    };
                    pending = next;
                }
                pending.take().expect("the mailbox contains one request")
            };
            perform_lock_request(request, lock_for_playback);
        }
    }
}

fn perform_lock_request(request: LockRequest, open: impl FnOnce(&VideoPreview) -> LockResult) {
    if request.cancelled.load(Ordering::Acquire) {
        return;
    }
    let result = open(&request.preview);
    if !request.cancelled.load(Ordering::Acquire) {
        let _ = request.response.try_send(result);
        request.notifier.notify();
    }
}

fn lock_mailbox() -> Result<&'static Arc<LockMailbox>> {
    // One process-wide I/O thread prevents rapid hover cancellation from creating unbounded
    // threads. Its lifetime is independent of preview HWNDs; it never waits for the UI thread.
    static MAILBOX: OnceLock<io::Result<Arc<LockMailbox>>> = OnceLock::new();
    MAILBOX
        .get_or_init(|| {
            let mailbox = Arc::new(LockMailbox::default());
            let worker = Arc::clone(&mailbox);
            thread::Builder::new()
                .name("cursorpeek-video-lock".into())
                .spawn(move || worker.run())?;
            Ok(mailbox)
        })
        .as_ref()
        .map_err(|_| Error::from_hresult(E_FAIL))
}

#[derive(Default)]
struct PlaybackEvents {
    dimensions: Option<(u32, u32)>,
    ready: bool,
    error: Option<HRESULT>,
}

impl PlaybackEvents {
    fn take_ready(&mut self) -> Option<(u32, u32)> {
        if self.error.is_some() || !std::mem::take(&mut self.ready) {
            return None;
        }
        self.dimensions
    }
}

pub(super) enum VideoProgress {
    Pending,
    Ready,
    Playing,
}

pub(super) struct VideoLoad {
    pub(super) preview: VideoPreview,
    pub(super) anchor: PhysicalScreenPoint,
    pub(super) size: PreviewSize,
    pub(super) play_audio: bool,
    pub(super) player: Option<VideoPlayer>,
    pub(super) visible: bool,
    started: Instant,
    cancelled: Arc<AtomicBool>,
    lock: Receiver<LockResult>,
    notifier: VideoNotifier,
}

impl VideoLoad {
    pub(super) fn start(
        preview: VideoPreview,
        anchor: PhysicalScreenPoint,
        size: PreviewSize,
        play_audio: bool,
        notifier: VideoNotifier,
    ) -> Result<Self> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (response, lock) = mpsc::sync_channel(1);
        lock_mailbox()?.submit(LockRequest {
            preview: preview.clone(),
            cancelled: Arc::clone(&cancelled),
            response,
            notifier,
        })?;
        Ok(Self {
            preview,
            anchor,
            size,
            play_audio,
            player: None,
            visible: false,
            started: Instant::now(),
            cancelled,
            lock,
            notifier,
        })
    }

    pub(super) fn poll(&mut self, hwnd: HWND) -> Result<VideoProgress> {
        if !self.visible && self.started.elapsed() >= VIDEO_LOAD_DEADLINE {
            return Err(Error::from_hresult(HRESULT::from_win32(1460)));
        }
        if self.player.is_none() {
            match self.lock.try_recv() {
                Ok(Ok(lock)) => {
                    self.player = Some(VideoPlayer::create(
                        hwnd,
                        &self.preview.path,
                        lock,
                        Arc::clone(&self.cancelled),
                        self.notifier,
                    )?)
                }
                Ok(Err(error)) => {
                    crate::diagnostics::record("video.lock.failed", format_args!("error={error}"));
                    return Err(Error::from_hresult(E_INVALIDARG));
                }
                Err(TryRecvError::Empty) => return Ok(VideoProgress::Pending),
                Err(TryRecvError::Disconnected) => return Err(Error::from_hresult(E_FAIL)),
            }
        }
        let player = self
            .player
            .as_mut()
            .expect("the lock result created a player");
        let mut events = player
            .events
            .lock()
            .map_err(|_| Error::from_hresult(E_FAIL))?;
        if let Some(code) = events.error {
            return Err(Error::from_hresult(code));
        }
        if let Some((width, height)) = events.take_ready() {
            player.native_width = width;
            player.native_height = height;
            return Ok(VideoProgress::Ready);
        }
        Ok(if self.visible {
            VideoProgress::Playing
        } else {
            VideoProgress::Pending
        })
    }
}

impl Drop for VideoLoad {
    fn drop(&mut self) {
        // Mark cancelled before either a delayed I/O result or a native callback can act.
        self.cancelled.store(true, Ordering::Release);
    }
}

#[implement(IMFPMediaPlayerCallback)]
struct VideoPlayerCallback {
    events: Arc<Mutex<PlaybackEvents>>,
    cancelled: Arc<AtomicBool>,
    notifier: VideoNotifier,
}

impl VideoPlayerCallback_Impl {
    fn handle_event(&self, event: *const MFP_EVENT_HEADER) -> Result<()> {
        // SAFETY: The caller checked for null; MFPlay owns this header for this callback.
        let header = unsafe { &*event };
        header.hrEvent.ok()?;
        let player = header
            .pMediaPlayer
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        match header.eEventType {
            MFP_EVENT_TYPE_MEDIAITEM_CREATED => {
                // SAFETY: The event discriminator identifies this full event structure, which
                // MFPlay owns until the callback returns. No event pointer is retained.
                let created = unsafe { &*event.cast::<MFP_MEDIAITEM_CREATED_EVENT>() };
                let item = created
                    .pMediaItem
                    .as_ref()
                    .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
                let dimensions = media_dimensions(item)?;
                self.events
                    .lock()
                    .map_err(|_| Error::from_hresult(E_FAIL))?
                    .dimensions = Some(dimensions);
                // SAFETY: Both interfaces are live; SetMediaItem queues asynchronous setup.
                unsafe { player.SetMediaItem(item)? };
            }
            MFP_EVENT_TYPE_MEDIAITEM_SET => {
                self.events
                    .lock()
                    .map_err(|_| Error::from_hresult(E_FAIL))?
                    .ready = true;
                self.notifier.notify();
            }
            MFP_EVENT_TYPE_PLAYBACK_ENDED => {
                // SAFETY: The callback holds a live player; both operations queue playback work.
                unsafe {
                    player.Stop()?;
                    player.Play()?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl IMFPMediaPlayerCallback_Impl for VideoPlayerCallback_Impl {
    fn OnMediaPlayerEvent(&self, event: *const MFP_EVENT_HEADER) {
        if event.is_null() || self.cancelled.load(Ordering::Acquire) {
            return;
        }
        // Contain Rust panics at the COM boundary, just as the window procedures do.
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.handle_event(event)));
        let code = match outcome {
            Ok(Ok(())) => return,
            Ok(Err(error)) => error.code(),
            Err(_) => E_FAIL,
        };
        if let Ok(mut events) = self.events.lock() {
            events.error = Some(code);
        }
        self.notifier.notify();
    }
}

fn media_dimensions(item: &IMFPMediaItem) -> Result<(u32, u32)> {
    // SAFETY: This interface is borrowed from the live media-item-created event.
    let stream_count = unsafe { item.GetNumberOfStreams()? };
    for stream in 0..stream_count {
        // SAFETY: The item owns this stream index and returns an owned PROPVARIANT.
        let Ok(value) = (unsafe { item.GetStreamAttribute(stream, &MF_MT_FRAME_SIZE) }) else {
            continue;
        };
        if let Ok(packed) = u64::try_from(&value) {
            let width = (packed >> 32) as u32;
            let height = packed as u32;
            if width != 0 && height != 0 {
                return Ok((width, height));
            }
        }
    }
    Err(Error::from_hresult(E_INVALIDARG))
}

pub(super) struct VideoPlayer {
    pub(super) player: IMFPMediaPlayer,
    pub(super) video_window: VideoChildWindow,
    native_width: u32,
    native_height: u32,
    events: Arc<Mutex<PlaybackEvents>>,
    cancelled: Arc<AtomicBool>,
    _file_lock: PlaybackFileLock,
}

impl VideoPlayer {
    fn create(
        hwnd: HWND,
        path: &[u16],
        file_lock: PlaybackFileLock,
        cancelled: Arc<AtomicBool>,
        notifier: VideoNotifier,
    ) -> Result<Self> {
        let terminated = media_foundation_path(path)?;
        let video_window = VideoChildWindow::create(hwnd)?;
        let events = Arc::new(Mutex::new(PlaybackEvents::default()));
        let callback: IMFPMediaPlayerCallback = VideoPlayerCallback {
            events: Arc::clone(&events),
            cancelled: Arc::clone(&cancelled),
            notifier,
        }
        .into();
        let mut player = None;
        // SAFETY: The callback, live child HWND and output storage survive this call. Default
        // callbacks run on this COM-initialized UI thread and only copy state or queue work.
        unsafe {
            MFPCreateMediaPlayer(
                PCWSTR::null(),
                false,
                MFP_OPTION_NONE,
                &callback,
                Some(video_window.hwnd),
                Some(&mut player),
            )?
        };
        let player = player.ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        let owner = Self {
            player,
            video_window,
            native_width: 0,
            native_height: 0,
            events,
            cancelled,
            _file_lock: file_lock,
        };
        // SAFETY: These calls use the live player. The false sync argument queues file parsing;
        // completion arrives via MEDIAITEM_CREATED, without blocking the UI on media loading.
        unsafe {
            owner.player.SetVolume(0.0)?;
            owner.player.SetMute(false)?;
            owner
                .player
                .CreateMediaItemFromURL(PCWSTR(terminated.as_ptr()), false, 0, None)?;
        }
        Ok(owner)
    }

    pub(super) const fn native_size(&self) -> (u32, u32) {
        (self.native_width, self.native_height)
    }
}

pub(super) struct VideoChildWindow {
    pub(super) hwnd: HWND,
}

impl VideoChildWindow {
    pub(super) fn create(parent: HWND) -> Result<Self> {
        // SAFETY: This UI thread creates and owns the child while its parent remains live.
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!(""),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                None,
                None,
            )?
        };
        Ok(Self { hwnd })
    }
}

impl Drop for VideoChildWindow {
    fn drop(&mut self) {
        // SAFETY: The child HWND is owned once and destroyed on its creating thread.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

pub(super) fn media_foundation_path(path: &[u16]) -> Result<Vec<u16>> {
    if path.is_empty() || path.contains(&0) {
        return Err(Error::from_hresult(E_INVALIDARG));
    }
    let extended_prefix = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let path = path.strip_prefix(&extended_prefix).unwrap_or(path);
    if path.len() < 3
        || !u8::try_from(path[0]).is_ok_and(|unit| unit.is_ascii_alphabetic())
        || path[1] != b':' as u16
        || path[2] != b'\\' as u16
    {
        return Err(Error::from_hresult(E_INVALIDARG));
    }
    let mut terminated = Vec::with_capacity(path.len() + 1);
    terminated.extend_from_slice(path);
    terminated.push(0);
    Ok(terminated)
}

pub(super) struct MediaFoundationSession;

impl MediaFoundationSession {
    pub(super) fn start() -> Result<Self> {
        // SAFETY: Startup and shutdown are balanced by this thread-affine playback owner.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        Ok(Self)
    }
}

impl Drop for MediaFoundationSession {
    fn drop(&mut self) {
        // SAFETY: The player is shut down before the successful MFStartup is balanced here.
        let _ = unsafe { MFShutdown() };
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        // SAFETY: This owner shuts down its player once before releasing its child and file lock.
        let _ = unsafe { self.player.Shutdown() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_preview(file_size: u64) -> VideoPreview {
        VideoPreview {
            file_size,
            last_write_time: 0,
            linked_content: false,
            display_name: format!("sample-{file_size}.mp4"),
            container: cursorpeek_core::payload::VideoContainer::IsoBaseMedia,
            path: r"C:\sample.mp4".encode_utf16().collect(),
            volume_serial_number: 0,
            file_id: [0; 16],
        }
    }

    fn record_test_notification(context: usize) {
        // SAFETY: Tests pass a pointer to a stack counter that outlives the synchronous helper.
        let count = unsafe { &*(context as *const AtomicUsize) };
        count.fetch_add(1, Ordering::SeqCst);
    }

    fn lock_request(
        preview: VideoPreview,
        cancelled: Arc<AtomicBool>,
        response: SyncSender<LockResult>,
        notifications: &AtomicUsize,
    ) -> LockRequest {
        LockRequest {
            preview,
            cancelled,
            response,
            notifier: VideoNotifier::new(
                notifications as *const AtomicUsize as usize,
                record_test_notification,
            ),
        }
    }

    fn pending_load() -> VideoLoad {
        let (_sender, lock) = mpsc::sync_channel(1);
        VideoLoad {
            preview: test_preview(24),
            anchor: PhysicalScreenPoint::new(10, 10),
            size: PreviewSize::new(640, 480),
            play_audio: false,
            player: None,
            visible: false,
            started: Instant::now(),
            cancelled: Arc::new(AtomicBool::new(false)),
            lock,
            notifier: VideoNotifier::new(0, |_| {}),
        }
    }

    #[test]
    fn pending_video_times_out_without_waiting_for_the_io_thread() {
        let mut load = pending_load();
        load.started = Instant::now() - VIDEO_LOAD_DEADLINE;
        assert_eq!(
            load.poll(HWND::default()).err().unwrap().code(),
            HRESULT::from_win32(1460)
        );
    }

    #[test]
    fn dropping_a_pending_load_cancels_late_io_and_native_callbacks() {
        let load = pending_load();
        let cancelled = Arc::clone(&load.cancelled);
        drop(load);
        assert!(cancelled.load(Ordering::Acquire));
    }

    #[test]
    fn already_cancelled_lock_request_skips_open_and_notification() {
        let cancelled = Arc::new(AtomicBool::new(true));
        let notifications = AtomicUsize::new(0);
        let (response, result) = mpsc::sync_channel(1);
        let request = lock_request(test_preview(10), cancelled, response, &notifications);
        let opened = AtomicBool::new(false);

        perform_lock_request(request, |_| {
            opened.store(true, Ordering::SeqCst);
            Err(VideoPreviewError::Unsupported)
        });

        assert!(!opened.load(Ordering::SeqCst));
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        assert!(matches!(result.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn cancellation_during_open_drops_result_without_sending_or_notifying() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let notifications = AtomicUsize::new(0);
        let (response, result) = mpsc::sync_channel(1);
        let request = lock_request(
            test_preview(10),
            Arc::clone(&cancelled),
            response,
            &notifications,
        );
        let opened = AtomicBool::new(false);

        perform_lock_request(request, |_| {
            opened.store(true, Ordering::SeqCst);
            cancelled.store(true, Ordering::Release);
            Err(VideoPreviewError::Unsupported)
        });

        assert!(opened.load(Ordering::SeqCst));
        assert_eq!(notifications.load(Ordering::SeqCst), 0);
        assert!(matches!(result.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[test]
    fn replacing_pending_lock_request_disconnects_old_and_retains_newest() {
        let mailbox = LockMailbox::default();
        let notifications = AtomicUsize::new(0);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (old_response, old_result) = mpsc::sync_channel(1);
        mailbox
            .submit(lock_request(
                test_preview(10),
                Arc::clone(&cancelled),
                old_response,
                &notifications,
            ))
            .unwrap();
        let (new_response, new_result) = mpsc::sync_channel(1);
        mailbox
            .submit(lock_request(
                test_preview(20),
                cancelled,
                new_response,
                &notifications,
            ))
            .unwrap();

        assert!(matches!(
            old_result.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
        let newest = mailbox.pending.lock().unwrap().take().unwrap();
        perform_lock_request(newest, |preview| {
            assert_eq!(preview.file_size, 20);
            assert_eq!(preview.display_name, "sample-20.mp4");
            Err(VideoPreviewError::Unsupported)
        });

        assert!(matches!(
            new_result.try_recv(),
            Ok(Err(VideoPreviewError::Unsupported))
        ));
        assert_eq!(notifications.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn asynchronous_playback_failure_is_retained_and_notified() {
        use std::sync::atomic::AtomicUsize;
        static NOTIFIED: AtomicUsize = AtomicUsize::new(0);
        let events = Arc::new(Mutex::new(PlaybackEvents::default()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let callback: IMFPMediaPlayerCallback = VideoPlayerCallback {
            events: Arc::clone(&events),
            cancelled: Arc::clone(&cancelled),
            notifier: VideoNotifier::new(0, |_| {
                NOTIFIED.fetch_add(1, Ordering::SeqCst);
            }),
        }
        .into();
        let header = MFP_EVENT_HEADER {
            hrEvent: E_INVALIDARG,
            ..Default::default()
        };
        // SAFETY: This owned event header remains live for the synchronous test callback.
        unsafe { callback.OnMediaPlayerEvent(&header) };
        assert_eq!(events.lock().unwrap().error, Some(E_INVALIDARG));
        assert_eq!(NOTIFIED.load(Ordering::SeqCst), 1);
        cancelled.store(true, Ordering::Release);
        // SAFETY: The same live header simulates a delayed event after cancellation.
        unsafe { callback.OnMediaPlayerEvent(&header) };
        assert_eq!(NOTIFIED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn playback_error_wins_over_a_queued_ready_event() {
        let mut events = PlaybackEvents {
            dimensions: Some((640, 360)),
            ready: true,
            error: Some(E_FAIL),
        };
        assert_eq!(events.take_ready(), None);
    }

    #[test]
    fn playback_ready_is_delivered_once() {
        let mut events = PlaybackEvents {
            dimensions: Some((640, 360)),
            ready: true,
            error: None,
        };
        assert_eq!(events.take_ready(), Some((640, 360)));
        assert_eq!(events.take_ready(), None);
    }
}
