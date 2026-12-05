use std::{
    cell::RefCell,
    ffi::c_void,
    marker::PhantomData,
    mem::size_of,
    panic::AssertUnwindSafe,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{
    diagnostics,
    hover::PhysicalScreenPoint,
    preview::{PreviewPlacement, PreviewSize, ScreenRect, place_preview, place_preview_pixels},
    settings::Theme,
    worker::{ImageAnimationPreview, ImagePreview, TextPreview},
};
use cursorpeek_core::{ExplorerWindowId, layout::fit_dimensions, payload::VideoPreview};

use super::explorer::is_explorer_infotip_window;

use windows::{
    Foundation::TypedEventHandler,
    UI::ViewManagement::{UIColorType, UISettings},
    Win32::{
        Foundation::{
            D2DERR_RECREATE_TARGET, E_INVALIDARG, FILETIME, HINSTANCE, HWND, LPARAM, LRESULT, RECT,
            SYSTEMTIME, WPARAM,
        },
        Globalization::{DATE_SHORTDATE, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS},
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                    D2D1_PIXEL_FORMAT,
                },
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES,
                D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FACTORY_TYPE_SINGLE_THREADED,
                D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE,
                D2D1_RENDER_TARGET_PROPERTIES, D2D1CreateFactory, ID2D1Bitmap, ID2D1Factory,
                ID2D1HwndRenderTarget, ID2D1SolidColorBrush,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
                DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory,
                IDWriteFontCollection, IDWriteTextFormat, IDWriteTextLayout,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{
                BeginPaint, COLOR_GRAYTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, EndPaint,
                GetMonitorInfoW, GetSysColor, MONITOR_DEFAULTTONEAREST, MONITORINFO,
                MonitorFromPoint, PAINTSTRUCT, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW,
                RedrawWindow,
            },
        },
        Media::MediaFoundation::IMFPMediaPlayer,
        System::{
            LibraryLoader::GetModuleHandleW,
            Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx},
        },
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow, SystemParametersInfoForDpi},
            WindowsAndMessaging::{
                CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDPREV,
                GWLP_USERDATA, GetClientRect, GetWindow, GetWindowLongPtrW, GetWindowRect,
                HWND_TOPMOST, IsWindowVisible, KillTimer, MA_NOACTIVATEANDEAT, NONCLIENTMETRICSW,
                PostMessageW, RegisterClassW, SPI_GETHIGHCONTRAST, SPI_GETNONCLIENTMETRICS,
                SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
                SWP_NOZORDER, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW,
                SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, SystemParametersInfoW,
                UnregisterClassW, WINDOW_EX_STYLE, WM_APP, WM_DISPLAYCHANGE, WM_DPICHANGED,
                WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCCREATE, WM_NCDESTROY, WM_PAINT,
                WM_SETTINGCHANGE, WM_SIZE, WM_SYSCOLORCHANGE, WM_THEMECHANGED, WM_TIMER, WNDCLASSW,
                WS_BORDER, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{Error, HRESULT, PCWSTR, Result, w},
};
use windows_numerics::Vector2;

mod video;

use video::{MediaFoundationSession, VideoLoad, VideoNotifier, VideoProgress};
#[cfg(test)]
use video::{VideoChildWindow, media_foundation_path};

const CLASS_NAME_PREFIX: &str = "CursorPeek.PreviewWindow";
static NEXT_CLASS_ID: AtomicU64 = AtomicU64::new(1);
const BASE_DPI: f32 = 96.0;
const TEXT_MARGIN: f32 = 4.0;
const TEXT_BODY_METADATA_GAP: f32 = 4.0;
const TEXT_METADATA_HEIGHT: f32 = 56.0;
const TEXT_MINIMUM_WIDTH: f32 = 158.0;
const TEXT_MEASUREMENT_GUARD: f32 = 1.0;
const IMAGE_MARGIN: f32 = 4.0;
const IMAGE_METADATA_HEIGHT: f32 = 56.0;
const IMAGE_MINIMUM_WIDTH: f32 = 158.0;
const SYSTEM_APPEARANCE_CHANGED_MESSAGE: u32 = WM_APP + 20;
const VIDEO_AUDIO_FADE_TIMER_ID: usize = 2;
const IMAGE_ANIMATION_TIMER_ID: usize = 3;
const VIDEO_AUDIO_FADE_INTERVAL_MS: u32 = 20;
const VIDEO_AUDIO_FADE_STEPS: u8 = 8;
const MAX_Z_ORDER_SCAN: usize = 64;

pub(crate) struct PreviewWindow {
    hwnd: HWND,
    state: Box<RefCell<PreviewWindowState>>,
    theme_observer: Option<ThemeObserver>,
    video_player: RefCell<Option<VideoLoad>>,
    media_foundation: RefCell<Option<MediaFoundationSession>>,
    _class: RegisteredPreviewClass,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl PreviewWindow {
    pub(crate) fn create() -> Result<Self> {
        Self::create_with_theme(Theme::System)
    }

    pub(crate) fn create_with_theme(theme: Theme) -> Result<Self> {
        let class = RegisteredPreviewClass::register()?;
        let class_name = class.name();
        let state = Box::new(RefCell::new(PreviewWindowState::new(theme)?));
        let state_pointer = std::ptr::from_ref(state.as_ref()).cast::<c_void>();
        let ex_style: WINDOW_EX_STYLE = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;

        // SAFETY: The registered class and boxed state outlive the HWND. WM_NCCREATE copies the
        // stable RefCell pointer into GWLP_USERDATA, and Drop clears that pointer before destroying
        // the window.
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                class_name,
                w!("CursorPeek preview"),
                WS_POPUP | WS_BORDER,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(class.instance),
                Some(state_pointer),
            )?
        };
        let theme_observer = ThemeObserver::new(hwnd);
        let media_foundation_started = diagnostics::counter();
        let media_foundation = match MediaFoundationSession::start() {
            Ok(session) => {
                diagnostics::record(
                    "video.platform.ready",
                    format_args!(
                        "elapsed_us={}",
                        diagnostics::elapsed_us(media_foundation_started).unwrap_or(0)
                    ),
                );
                Some(session)
            }
            Err(error) => {
                diagnostics::record(
                    "video.platform.deferred",
                    format_args!(
                        "elapsed_us={} error={error}",
                        diagnostics::elapsed_us(media_foundation_started).unwrap_or(0)
                    ),
                );
                None
            }
        };

        Ok(Self {
            hwnd,
            state,
            theme_observer,
            video_player: RefCell::new(None),
            media_foundation: RefCell::new(media_foundation),
            _class: class,
            _thread_affinity: PhantomData,
        })
    }

    pub(crate) fn set_theme(&self, theme: Theme) -> Result<()> {
        let dpi = self.window_dpi()?;
        self.state.borrow_mut().set_theme(theme, dpi)?;
        self.redraw()
    }

    pub(crate) fn show_at(&self, anchor: PhysicalScreenPoint) -> Result<PreviewPlacement> {
        self.show(anchor, PreviewSize::diagnostic(), None)
    }

    pub(crate) fn show_text_at(
        &self,
        anchor: PhysicalScreenPoint,
        size: PreviewSize,
        preview: &TextPreview,
    ) -> Result<PreviewPlacement> {
        self.stop_video();
        self.stop_image_animation();
        self.show(
            anchor,
            size,
            Some(RetainedContent::Text(TextContent::from_preview(preview))),
        )
    }

    pub(crate) fn show_image_at(
        &self,
        anchor: PhysicalScreenPoint,
        size: PreviewSize,
        preview: ImagePreview,
    ) -> Result<PreviewPlacement> {
        self.stop_video();
        self.stop_image_animation();
        self.show(
            anchor,
            size,
            Some(RetainedContent::Image(ImageContent::from_preview(preview))),
        )
    }

    pub(crate) fn attach_image_animation(&self, animation: ImageAnimationPreview) -> Result<bool> {
        self.stop_image_animation();
        let delay = {
            let mut state = self.state.borrow_mut();
            if !state.attach_image_animation(animation) {
                return Ok(false);
            }
            state
                .current_image_delay_ms()
                .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?
        };
        if let Err(error) = self.redraw() {
            self.stop_image_animation();
            let _ = self.redraw();
            return Err(error);
        }
        if let Err(error) = self.start_image_animation_timer(delay) {
            self.stop_image_animation();
            let _ = self.redraw();
            return Err(error);
        }
        Ok(true)
    }

    pub(crate) fn show_video_at(
        &self,
        anchor: PhysicalScreenPoint,
        size: PreviewSize,
        preview: VideoPreview,
        play_audio: bool,
        notify_context: usize,
        notify_callback: fn(usize),
    ) -> Result<PreviewPlacement> {
        self.hide()?;
        self.ensure_media_foundation()?;
        let loading = VideoLoad::start(
            preview,
            anchor,
            size,
            play_audio,
            VideoNotifier::new(notify_context, notify_callback),
        )?;
        // Reserve placement while retaining an invisible window. The coordinator starts its
        // ordinary context guard immediately, so loading is cancelled as soon as hover ends.
        let placement = self.show_with_visibility(anchor, size, None, false)?;
        self.video_player.replace(Some(loading));
        Ok(placement)
    }

    pub(crate) fn advance_video(&self) -> Result<bool> {
        let result: Result<bool> = (|| {
            let mut current = self.video_player.borrow_mut();
            let Some(loading) = current.as_mut() else {
                return Ok(false);
            };
            if !matches!(loading.poll(self.hwnd)?, VideoProgress::Ready) {
                return Ok(false);
            }
            let player = loading
                .player
                .as_ref()
                .expect("ready playback owns a player");
            let (width, height) = player.native_size();
            let content = VideoContent::from_preview(&loading.preview, width, height);
            self.show_with_visibility(
                loading.anchor,
                loading.size,
                Some(RetainedContent::Video(content)),
                true,
            )?;
            self.state
                .borrow_mut()
                .attach_video_surface(player.video_window.hwnd)?;
            // SAFETY: MEDIAITEM_SET completed on this UI thread, and the retained owner keeps
            // the player, child window, and validated file lock alive through playback.
            unsafe { player.player.Play()? };
            if loading.play_audio {
                self.state
                    .borrow_mut()
                    .begin_audio_fade(player.player.clone())?;
                self.start_audio_fade_timer()?;
            }
            loading.visible = true;
            diagnostics::record("video.visible.actual", format_args!("mode=asynchronous"));
            Ok(true)
        })();
        if let Err(error) = &result {
            diagnostics::record(
                "video.playback.failed",
                format_args!("code={:?}", error.code()),
            );
            let _ = self.hide();
        }
        result
    }

    fn stop_video(&self) {
        // SAFETY: Killing an absent timer is benign; this HWND remains live for the UI-thread call.
        let _ = unsafe { KillTimer(Some(self.hwnd), VIDEO_AUDIO_FADE_TIMER_ID) };
        let mut state = self.state.borrow_mut();
        state.cancel_audio_fade();
        state.detach_video_surface();
        drop(state);
        self.video_player.borrow_mut().take();
    }

    fn stop_image_animation(&self) {
        // SAFETY: Killing an absent timer is benign; this HWND remains live for the UI-thread call.
        let _ = unsafe { KillTimer(Some(self.hwnd), IMAGE_ANIMATION_TIMER_ID) };
        self.state.borrow_mut().detach_image_animation();
    }

    fn ensure_media_foundation(&self) -> Result<()> {
        if self.media_foundation.borrow().is_some() {
            return Ok(());
        }
        self.media_foundation
            .borrow_mut()
            .replace(MediaFoundationSession::start()?);
        Ok(())
    }

    fn start_audio_fade_timer(&self) -> Result<()> {
        // SAFETY: This live preview HWND owns the fixed private timer identifier.
        if unsafe {
            SetTimer(
                Some(self.hwnd),
                VIDEO_AUDIO_FADE_TIMER_ID,
                VIDEO_AUDIO_FADE_INTERVAL_MS,
                None,
            )
        } == 0
        {
            return Err(Error::from_thread());
        }
        Ok(())
    }

    fn start_image_animation_timer(&self, delay_ms: u32) -> Result<()> {
        // SAFETY: The live preview HWND owns this fixed private timer identifier. Payload
        // validation has already bounded the nonzero interval.
        if unsafe { SetTimer(Some(self.hwnd), IMAGE_ANIMATION_TIMER_ID, delay_ms, None) } == 0 {
            return Err(Error::from_thread());
        }
        Ok(())
    }

    fn show(
        &self,
        anchor: PhysicalScreenPoint,
        size: PreviewSize,
        content: Option<RetainedContent>,
    ) -> Result<PreviewPlacement> {
        self.show_with_visibility(anchor, size, content, true)
    }

    fn show_with_visibility(
        &self,
        anchor: PhysicalScreenPoint,
        size: PreviewSize,
        content: Option<RetainedContent>,
        visible: bool,
    ) -> Result<PreviewPlacement> {
        let visibility = if visible {
            SWP_SHOWWINDOW
        } else {
            Default::default()
        };
        // SAFETY: The hidden top-level HWND is owned by this UI thread. Moving the one-pixel setup
        // window first associates it with the anchor monitor without activating or showing it.
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                anchor.x,
                anchor.y,
                1,
                1,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )?;
        }

        let dpi = self.window_dpi()?;

        // SAFETY: MonitorFromPoint returns a borrowed monitor handle and transfers no ownership.
        let monitor = unsafe {
            MonitorFromPoint(
                windows::Win32::Foundation::POINT {
                    x: anchor.x,
                    y: anchor.y,
                },
                MONITOR_DEFAULTTONEAREST,
            )
        };
        if monitor.0.is_null() {
            return Err(Error::from_thread());
        }

        let mut monitor_info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: The borrowed monitor is valid and monitor_info is writable storage with the
        // required size initialized.
        if !unsafe { GetMonitorInfoW(monitor, &mut monitor_info) }.as_bool() {
            return Err(Error::from_thread());
        }

        let work_area = ScreenRect {
            left: monitor_info.rcWork.left,
            top: monitor_info.rcWork.top,
            right: monitor_info.rcWork.right,
            bottom: monitor_info.rcWork.bottom,
        };
        let title = content
            .as_ref()
            .map_or(w!("CursorPeek preview"), RetainedContent::accessible_title);
        let has_content = content.is_some();
        self.state.borrow_mut().configure(content, dpi)?;
        let placement = if has_content {
            let client_size = self.state.borrow().content_client_pixel_size(size)?;
            let window_size = adjusted_window_pixel_size(client_size, dpi)?;
            place_preview_pixels(
                anchor,
                work_area,
                dpi,
                window_size.width,
                window_size.height,
            )
        } else {
            place_preview(anchor, work_area, dpi, size)
        }
        .ok_or_else(Error::from_thread)?;

        // SAFETY: The live preview HWND and selected static terminated title remain valid.
        unsafe { SetWindowTextW(self.hwnd, title)? };

        // SAFETY: The HWND is positioned wholly inside the selected work area. TOPMOST and
        // SHOWWINDOW display it; NOACTIVATE plus WS_EX_NOACTIVATE preserve the foreground window.
        // Any synchronous WM_SIZE callback observes the already-updated RefCell state.
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                placement.x,
                placement.y,
                placement.width,
                placement.height,
                SWP_NOACTIVATE | visibility,
            )?;
        }

        self.state.borrow_mut().prepare(self.hwnd)?;
        self.redraw()?;
        Ok(placement)
    }

    fn redraw(&self) -> Result<()> {
        // SAFETY: Invalidating and synchronously updating this live UI-thread HWND causes its
        // WM_PAINT path to render retained state. No borrowed pointer is carried in a message.
        if !unsafe {
            RedrawWindow(
                Some(self.hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW,
            )
        }
        .as_bool()
        {
            return Err(Error::from_thread());
        }

        match self.state.borrow_mut().last_paint_error.take() {
            Some(code) => Err(Error::from_hresult(code)),
            None => Ok(()),
        }
    }

    fn window_dpi(&self) -> Result<u32> {
        // SAFETY: The preview HWND remains live for the owning UI-thread call.
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        (dpi != 0).then_some(dpi).ok_or_else(Error::from_thread)
    }

    pub(crate) fn hide(&self) -> Result<()> {
        self.stop_video();
        self.stop_image_animation();
        // SAFETY: The live HWND belongs to this UI thread. The flags hide it without changing
        // position, size, Z order, or activation.
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            )
        }
    }

    pub(crate) fn repair_explorer_infotip_overlap(
        &self,
        explorer_window: ExplorerWindowId,
    ) -> Result<bool> {
        // SAFETY: The preview HWND is owned by this UI thread. A hidden preview has no visual
        // overlap to repair.
        if !unsafe { IsWindowVisible(self.hwnd).as_bool() } {
            return Ok(false);
        }

        let mut preview_bounds = RECT::default();
        // SAFETY: `preview_bounds` is live writable storage and the preview HWND remains valid.
        unsafe { GetWindowRect(self.hwnd, &mut preview_bounds) }?;
        // SAFETY: The preview HWND remains live. GetWindow returns a borrowed adjacent top-level
        // HWND or no relation; the bounded scan never stores a handle beyond this synchronous call.
        let mut candidate = unsafe { GetWindow(self.hwnd, GW_HWNDPREV) }.ok();

        for _ in 0..MAX_Z_ORDER_SCAN {
            let Some(window) = candidate else {
                return Ok(false);
            };
            // Query the next relation before inspecting the borrowed candidate so a window that
            // disappears during inspection simply ends this bounded fallback scan.
            // SAFETY: `window` is the borrowed live-or-stale result of the preceding synchronous
            // Z-order query. A stale handle produces no relation and terminates the scan.
            candidate = unsafe { GetWindow(window, GW_HWNDPREV) }.ok();

            if !is_explorer_infotip_window(window, explorer_window) {
                continue;
            }

            let mut infotip_bounds = RECT::default();
            // SAFETY: `infotip_bounds` is writable storage. The borrowed cross-process HWND is
            // queried synchronously and may disappear, in which case this candidate is ignored.
            if unsafe { GetWindowRect(window, &mut infotip_bounds) }.is_err()
                || !rectangles_overlap(preview_bounds, infotip_bounds)
            {
                continue;
            }

            self.raise_topmost_without_activation()?;
            return Ok(true);
        }

        Ok(false)
    }

    fn raise_topmost_without_activation(&self) -> Result<()> {
        // SAFETY: Reordering this live top-level HWND with no move, size, owner, or activation
        // change affects only CursorPeek. HWND_TOPMOST restores it above a later topmost infotip.
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER,
            )
        }
    }

    #[cfg(test)]
    pub(crate) fn is_visible(&self) -> bool {
        // SAFETY: The handle is owned and live for self.
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    pub(crate) fn eats_mouse_activation(&self) -> bool {
        // SAFETY: This synchronous policy probe sends the popup's documented activation message
        // with zeroed informational parameters and retains no borrowed data.
        let result = unsafe { SendMessageW(self.hwnd, WM_MOUSEACTIVATE, None, None) };
        result.0 == isize::try_from(MA_NOACTIVATEANDEAT).expect("the constant fits isize")
    }

    pub(crate) const fn handle(&self) -> HWND {
        self.hwnd
    }

    #[cfg(test)]
    fn has_content_layouts(&self) -> bool {
        self.state.borrow().layouts.is_some()
    }

    #[cfg(test)]
    fn has_image_bitmap(&self) -> bool {
        self.state.borrow().image_bitmap.is_some()
    }

    #[cfg(test)]
    fn has_device_resources(&self) -> bool {
        self.state.borrow().device.is_some()
    }

    #[cfg(test)]
    fn force_device_loss_and_redraw(&self) -> Result<()> {
        self.state.borrow_mut().force_recreate_target = true;
        self.redraw()
    }

    #[cfg(test)]
    fn accessible_title(&self) -> String {
        // SAFETY: Both calls synchronously inspect the live preview HWND. The allocation includes
        // room for the terminator required by GetWindowTextW.
        let length =
            unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextLengthW(self.hwnd) };
        let mut units = vec![0_u16; usize::try_from(length).unwrap_or(0) + 1];
        // SAFETY: `units` is writable for the advertised length plus its terminator, and the live
        // HWND is used synchronously on its owning thread.
        let copied = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(self.hwnd, &mut units)
        };
        String::from_utf16_lossy(&units[..usize::try_from(copied).unwrap_or(0)])
    }
}

impl Drop for PreviewWindow {
    fn drop(&mut self) {
        let _ = self.hide();
        drop(self.theme_observer.take());

        // SAFETY: Clearing GWLP_USERDATA prevents teardown callbacks from reaching the boxed state
        // through an alias to this exclusive Drop borrow. The !Send owner destroys its HWND on the
        // creating UI thread before the state and registered class are released.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

struct ThemeObserver {
    settings: UISettings,
    token: i64,
}

impl ThemeObserver {
    fn new(hwnd: HWND) -> Option<Self> {
        let settings = UISettings::new().ok()?;
        let raw_hwnd = hwnd.0 as usize;
        let handler =
            TypedEventHandler::<UISettings, windows::core::IInspectable>::new(move |_, _| {
                let hwnd = HWND(raw_hwnd as *mut c_void);
                // SAFETY: The observer is removed before the owning preview HWND is destroyed.
                // The event carries no borrowed state and a late post is allowed to fail.
                let _ = unsafe {
                    PostMessageW(
                        Some(hwnd),
                        SYSTEM_APPEARANCE_CHANGED_MESSAGE,
                        WPARAM(0),
                        LPARAM(0),
                    )
                };
                Ok(())
            });
        let token = settings.ColorValuesChanged(&handler).ok()?;
        Some(Self { settings, token })
    }
}

impl Drop for ThemeObserver {
    fn drop(&mut self) {
        let _ = self.settings.RemoveColorValuesChanged(self.token);
    }
}

struct PreviewWindowState {
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    formats: TextFormats,
    theme: Theme,
    colors: PreviewColors,
    content: Option<RetainedContent>,
    layouts: Option<ContentLayouts>,
    device: Option<DeviceResources>,
    image_bitmap: Option<ID2D1Bitmap>,
    video_surface: Option<HWND>,
    pixel_size: D2D_SIZE_U,
    dpi: u32,
    last_paint_error: Option<HRESULT>,
    audio_fade_player: Option<IMFPMediaPlayer>,
    audio_fade_step: u8,
    #[cfg(test)]
    force_recreate_target: bool,
}

impl PreviewWindowState {
    fn new(theme: Theme) -> Result<Self> {
        // SAFETY: Both factory calls write a fresh COM interface. The Direct2D factory is used only
        // on this UI thread; the recommended shared DirectWrite factory is retained with COM
        // reference counting.
        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }?;
        // SAFETY: The current UI thread has a live COM apartment and the call returns an owned,
        // reference-counted factory interface without borrowing caller storage.
        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }?;

        let formats = TextFormats::create(&dwrite_factory, 96)?;

        Ok(Self {
            d2d_factory,
            dwrite_factory,
            formats,
            theme,
            colors: PreviewColors::resolve(theme),
            content: None,
            layouts: None,
            device: None,
            image_bitmap: None,
            video_surface: None,
            pixel_size: D2D_SIZE_U::default(),
            dpi: 96,
            last_paint_error: None,
            audio_fade_player: None,
            audio_fade_step: 0,
            #[cfg(test)]
            force_recreate_target: false,
        })
    }

    fn configure(&mut self, content: Option<RetainedContent>, dpi: u32) -> Result<()> {
        if self.dpi != dpi {
            self.dpi = dpi;
            self.refresh_environment()?;
        }
        self.content = content;
        self.layouts = None;
        self.image_bitmap = None;
        self.video_surface = None;
        self.last_paint_error = None;
        Ok(())
    }

    fn attach_image_animation(&mut self, animation: ImageAnimationPreview) -> bool {
        let Some(RetainedContent::Image(content)) = self.content.as_mut() else {
            return false;
        };
        if !content.attach_animation(animation) {
            return false;
        }
        self.layouts = None;
        self.image_bitmap = None;
        true
    }

    fn detach_image_animation(&mut self) {
        let Some(RetainedContent::Image(content)) = self.content.as_mut() else {
            return;
        };
        if content.animation.take().is_some() {
            self.layouts = None;
            self.image_bitmap = None;
            content.metadata = image_preview_metadata(&content.preview)
                .encode_utf16()
                .collect();
        }
    }

    fn current_image_delay_ms(&self) -> Option<u32> {
        let Some(RetainedContent::Image(content)) = self.content.as_ref() else {
            return None;
        };
        content.current_frame_delay_ms()
    }

    fn advance_image_animation(&mut self) -> Option<u32> {
        let Some(RetainedContent::Image(content)) = self.content.as_mut() else {
            return None;
        };
        let delay = content.advance_animation()?;
        self.image_bitmap = None;
        Some(delay)
    }

    fn begin_audio_fade(&mut self, player: IMFPMediaPlayer) -> Result<()> {
        // Playback already owns an open, unmuted audio path at zero volume. Only changing volume
        // here avoids the endpoint transition that can produce a click on some audio drivers.
        // SAFETY: The retained player belongs to the live video preview on this UI thread.
        unsafe { player.SetVolume(0.0)? };
        self.audio_fade_player = Some(player);
        self.audio_fade_step = 0;
        Ok(())
    }

    fn advance_audio_fade(&mut self) -> bool {
        let Some(player) = self.audio_fade_player.as_ref() else {
            return true;
        };
        self.audio_fade_step = self.audio_fade_step.saturating_add(1);
        let volume = f32::from(self.audio_fade_step) / f32::from(VIDEO_AUDIO_FADE_STEPS);
        // SAFETY: The retained player belongs to the live video preview on this UI thread.
        if unsafe { player.SetVolume(volume.min(1.0)) }.is_err()
            || self.audio_fade_step >= VIDEO_AUDIO_FADE_STEPS
        {
            self.cancel_audio_fade();
            return true;
        }
        false
    }

    fn cancel_audio_fade(&mut self) {
        self.audio_fade_player = None;
        self.audio_fade_step = 0;
    }

    fn attach_video_surface(&mut self, surface: HWND) -> Result<()> {
        if !matches!(self.content, Some(RetainedContent::Video(_))) {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        self.video_surface = Some(surface);
        if let Err(error) = self.position_video_surface() {
            self.video_surface = None;
            return Err(error);
        }
        Ok(())
    }

    fn detach_video_surface(&mut self) {
        self.video_surface = None;
    }

    fn position_video_surface(&self) -> Result<()> {
        let Some(surface) = self.video_surface else {
            return Ok(());
        };
        if self.pixel_size.width == 0 || self.pixel_size.height == 0 {
            return Ok(());
        }
        let Some(RetainedContent::Video(content)) = self.content.as_ref() else {
            return Err(Error::from_hresult(E_INVALIDARG));
        };
        let destination = video_destination_pixel_rect(
            content.native_width,
            content.native_height,
            self.pixel_size,
            self.dpi,
        )
        .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        let width = destination
            .right
            .checked_sub(destination.left)
            .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        let height = destination
            .bottom
            .checked_sub(destination.top)
            .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        // SAFETY: The retained child HWND is owned by the active video player and remains live
        // while attached. The checked destination stays inside the current preview client area.
        unsafe {
            SetWindowPos(
                surface,
                None,
                destination.left,
                destination.top,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        }
    }

    fn content_client_pixel_size(&self, maximum: PreviewSize) -> Result<D2D_SIZE_U> {
        match self
            .content
            .as_ref()
            .expect("content sizing runs only for retained preview content")
        {
            RetainedContent::Text(content) => text_client_pixel_size(
                &self.dwrite_factory,
                &self.formats,
                content,
                maximum,
                self.dpi,
            ),
            RetainedContent::Image(content) => {
                image_client_pixel_size(&content.preview, maximum, self.dpi)
                    .ok_or_else(Error::from_thread)
            }
            RetainedContent::Video(content) => video_client_pixel_size(
                content.native_width,
                content.native_height,
                maximum,
                self.dpi,
            )
            .ok_or_else(Error::from_thread),
        }
    }

    fn set_theme(&mut self, theme: Theme, dpi: u32) -> Result<()> {
        self.theme = theme;
        self.dpi = dpi;
        self.refresh_environment()
    }

    fn refresh_environment(&mut self) -> Result<()> {
        let colors = PreviewColors::resolve(self.theme);
        let formats = TextFormats::create(&self.dwrite_factory, self.dpi)?;
        self.colors = colors;
        self.formats = formats;
        self.layouts = None;
        self.discard_device_resources();
        Ok(())
    }

    fn discard_device_resources(&mut self) {
        self.image_bitmap = None;
        self.device = None;
    }

    fn prepare(&mut self, hwnd: HWND) -> Result<()> {
        let pixel_size = client_pixel_size(hwnd)?;
        if self.pixel_size != pixel_size {
            self.pixel_size = pixel_size;
            if let Some(device) = self.device.as_ref() {
                // SAFETY: The render target belongs to this HWND and UI thread. pixel_size was
                // measured from the same live client area.
                if let Err(error) = unsafe { device.target.Resize(&pixel_size) } {
                    if error.code() == D2DERR_RECREATE_TARGET {
                        self.discard_device_resources();
                    } else {
                        return Err(error);
                    }
                }
            }
            self.layouts = None;
        }

        if self.content.is_some()
            && self.layouts.is_none()
            && pixel_size.width != 0
            && pixel_size.height != 0
        {
            self.layouts = Some(self.create_layouts()?);
        }
        self.position_video_surface()?;
        Ok(())
    }

    fn create_layouts(&self) -> Result<ContentLayouts> {
        let content = self
            .content
            .as_ref()
            .expect("layouts are created only for retained content");
        let width = pixels_to_dips(self.pixel_size.width, self.dpi);
        let height = pixels_to_dips(self.pixel_size.height, self.dpi);
        match content {
            RetainedContent::Text(content) => {
                let layout_width = (width - TEXT_MARGIN * 2.0).max(1.0);
                let metadata_origin_y =
                    (height - TEXT_MARGIN - TEXT_METADATA_HEIGHT).max(TEXT_MARGIN);
                let body_height =
                    (metadata_origin_y - TEXT_BODY_METADATA_GAP - TEXT_MARGIN).max(1.0);
                let body = if content.body.is_empty() {
                    None
                } else {
                    // SAFETY: The bounded UTF-16 body and retained format remain valid for this
                    // synchronous call; DirectWrite returns an independently owned layout.
                    Some(unsafe {
                        self.dwrite_factory.CreateTextLayout(
                            &content.body,
                            &self.formats.body,
                            layout_width,
                            body_height,
                        )?
                    })
                };
                // SAFETY: The bounded UTF-16 metadata remains alive in content for this
                // synchronous call. The returned layout owns its DirectWrite state.
                let metadata = unsafe {
                    self.dwrite_factory.CreateTextLayout(
                        &content.metadata,
                        &self.formats.metadata,
                        layout_width,
                        TEXT_METADATA_HEIGHT,
                    )?
                };
                Ok(ContentLayouts::Text {
                    body,
                    metadata,
                    metadata_origin_y,
                })
            }
            RetainedContent::Image(content) => {
                let (metadata, metadata_origin_y) =
                    self.create_media_metadata_layout(&content.metadata, width, height)?;
                Ok(ContentLayouts::Image {
                    metadata,
                    metadata_origin_y,
                })
            }
            RetainedContent::Video(content) => {
                let (metadata, metadata_origin_y) =
                    self.create_media_metadata_layout(&content.metadata, width, height)?;
                Ok(ContentLayouts::Video {
                    metadata,
                    metadata_origin_y,
                })
            }
        }
    }

    fn create_media_metadata_layout(
        &self,
        metadata: &[u16],
        width: f32,
        height: f32,
    ) -> Result<(IDWriteTextLayout, f32)> {
        let layout_width = (width - IMAGE_MARGIN * 2.0).max(1.0);
        let metadata_origin_y = (height - IMAGE_MARGIN - IMAGE_METADATA_HEIGHT).max(IMAGE_MARGIN);
        // SAFETY: The bounded UTF-16 metadata and retained format remain live for this synchronous
        // call. The returned layout owns its DirectWrite state.
        let layout = unsafe {
            self.dwrite_factory.CreateTextLayout(
                metadata,
                &self.formats.metadata,
                layout_width,
                IMAGE_METADATA_HEIGHT,
            )?
        };
        Ok((layout, metadata_origin_y))
    }

    fn render_with_recovery(&mut self, hwnd: HWND) -> Result<()> {
        match self.render_once(hwnd) {
            Err(error) if error.code() == D2DERR_RECREATE_TARGET => {
                self.discard_device_resources();
                self.render_once(hwnd)
            }
            result => result,
        }
    }

    fn render_once(&mut self, hwnd: HWND) -> Result<()> {
        #[cfg(test)]
        if std::mem::take(&mut self.force_recreate_target) {
            return Err(Error::from_hresult(D2DERR_RECREATE_TARGET));
        }

        self.prepare(hwnd)?;
        if self.pixel_size.width == 0 || self.pixel_size.height == 0 {
            return Ok(());
        }
        if self.device.is_none() {
            self.device = Some(self.create_device_resources(hwnd)?);
        }
        if matches!(self.content, Some(RetainedContent::Image(_))) && self.image_bitmap.is_none() {
            self.image_bitmap = Some(self.create_image_bitmap()?);
        }

        let device = self
            .device
            .as_ref()
            .expect("device resources are created before drawing");
        // SAFETY: BeginDraw and EndDraw are paired without an early return. Every retained layout,
        // brush, and target is a live COM resource created for this UI-thread HWND.
        unsafe {
            device.target.BeginDraw();
            device.target.Clear(Some(&self.colors.background));
            if let (Some(bitmap), Some(RetainedContent::Image(content))) =
                (self.image_bitmap.as_ref(), self.content.as_ref())
                && let Some(destination) =
                    image_destination_rect(&content.preview, self.pixel_size, self.dpi)
            {
                device.target.DrawBitmap(
                    bitmap,
                    Some(&destination),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    None,
                );
            }
            if let Some(layouts) = self.layouts.as_ref() {
                match layouts {
                    ContentLayouts::Text {
                        body,
                        metadata,
                        metadata_origin_y,
                    } => {
                        if let Some(body) = body.as_ref() {
                            device.target.DrawTextLayout(
                                Vector2 {
                                    X: TEXT_MARGIN,
                                    Y: TEXT_MARGIN,
                                },
                                body,
                                &device.body_brush,
                                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            );
                        }
                        device.target.DrawTextLayout(
                            Vector2 {
                                X: TEXT_MARGIN,
                                Y: *metadata_origin_y,
                            },
                            metadata,
                            &device.metadata_brush,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    }
                    ContentLayouts::Image {
                        metadata,
                        metadata_origin_y,
                    }
                    | ContentLayouts::Video {
                        metadata,
                        metadata_origin_y,
                    } => {
                        device.target.DrawTextLayout(
                            Vector2 {
                                X: IMAGE_MARGIN,
                                Y: *metadata_origin_y,
                            },
                            metadata,
                            &device.body_brush,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    }
                }
            }
            device.target.EndDraw(None, None)
        }
    }

    fn create_image_bitmap(&self) -> Result<ID2D1Bitmap> {
        let device = self
            .device
            .as_ref()
            .expect("an image bitmap is created only after the render target");
        let RetainedContent::Image(content) = self
            .content
            .as_ref()
            .expect("an image bitmap is created only for retained content")
        else {
            return Err(Error::from_hresult(E_INVALIDARG));
        };
        let (width, height, pixels) = content.current_frame();
        let (pitch, expected) = checked_raw_bgra_layout(width, height)
            .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        if pixels.len() != expected {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        let properties = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: self.dpi as f32,
            dpiY: self.dpi as f32,
        };
        // SAFETY: checked_image_layout proves exact pitch/length and premultiplied BGRA pixels.
        // Direct2D copies the borrowed buffer into a new target-owned bitmap during this call.
        unsafe {
            device.target.CreateBitmap(
                D2D_SIZE_U { width, height },
                Some(pixels.as_ptr().cast()),
                pitch,
                &properties,
            )
        }
    }

    fn create_device_resources(&self, hwnd: HWND) -> Result<DeviceResources> {
        let target_properties = D2D1_RENDER_TARGET_PROPERTIES {
            dpiX: self.dpi as f32,
            dpiY: self.dpi as f32,
            ..Default::default()
        };
        let hwnd_properties = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: self.pixel_size,
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };

        // SAFETY: Both property structures are initialized for this live HWND and client size.
        // The returned target and brushes are owned COM references retained together.
        let target = unsafe {
            self.d2d_factory
                .CreateHwndRenderTarget(&target_properties, &hwnd_properties)?
        };
        // SAFETY: `target` is a live render target and the color value is fully initialized; the
        // call returns an owned COM brush without retaining the Rust reference.
        let body_brush = unsafe { target.CreateSolidColorBrush(&self.colors.body, None) }?;
        // SAFETY: The same live target synchronously copies the initialized metadata color and
        // returns a separate owned COM brush.
        let metadata_brush = unsafe { target.CreateSolidColorBrush(&self.colors.metadata, None) }?;
        Ok(DeviceResources {
            target,
            body_brush,
            metadata_brush,
        })
    }
}

struct TextContent {
    body: Vec<u16>,
    metadata: Vec<u16>,
}

impl TextContent {
    fn from_preview(preview: &TextPreview) -> Self {
        Self {
            body: preview.text.encode_utf16().collect(),
            metadata: text_preview_metadata(preview).encode_utf16().collect(),
        }
    }
}

// Keeping the active payload inline avoids another allocation on the first-visible preview path.
#[allow(clippy::large_enum_variant)]
enum RetainedContent {
    Text(TextContent),
    Image(ImageContent),
    Video(VideoContent),
}

impl RetainedContent {
    const fn accessible_title(&self) -> PCWSTR {
        match self {
            Self::Text(_) => w!("CursorPeek text preview"),
            Self::Image(_) => w!("CursorPeek image preview"),
            Self::Video(_) => w!("CursorPeek video preview"),
        }
    }
}

struct ImageContent {
    metadata: Vec<u16>,
    preview: ImagePreview,
    animation: Option<ImageAnimationPlayback>,
}

impl ImageContent {
    fn from_preview(preview: ImagePreview) -> Self {
        Self {
            metadata: image_preview_metadata(&preview).encode_utf16().collect(),
            preview,
            animation: None,
        }
    }

    fn attach_animation(&mut self, preview: ImageAnimationPreview) -> bool {
        if preview.file_size != self.preview.file_size
            || preview.last_write_time != self.preview.last_write_time
            || preview.format != self.preview.format
            || preview.source_width != self.preview.source_width
            || preview.source_height != self.preview.source_height
        {
            return false;
        }
        self.metadata = image_animation_metadata(&self.preview, preview.truncated)
            .encode_utf16()
            .collect();
        self.animation = Some(ImageAnimationPlayback {
            preview,
            frame_index: 0,
        });
        true
    }

    fn current_frame(&self) -> (u32, u32, &[u8]) {
        self.animation.as_ref().map_or(
            (
                self.preview.width,
                self.preview.height,
                &self.preview.premultiplied_bgra,
            ),
            |animation| {
                (
                    animation.preview.width,
                    animation.preview.height,
                    animation
                        .preview
                        .frame(animation.frame_index)
                        .expect("validated animation retains every indexed frame"),
                )
            },
        )
    }

    fn current_frame_delay_ms(&self) -> Option<u32> {
        let animation = self.animation.as_ref()?;
        animation
            .preview
            .frame_delays_ms
            .get(animation.frame_index)
            .copied()
    }

    fn advance_animation(&mut self) -> Option<u32> {
        let animation = self.animation.as_mut()?;
        animation.frame_index = (animation.frame_index + 1) % animation.preview.frames.len();
        animation
            .preview
            .frame_delays_ms
            .get(animation.frame_index)
            .copied()
    }
}

struct ImageAnimationPlayback {
    preview: ImageAnimationPreview,
    frame_index: usize,
}

struct VideoContent {
    metadata: Vec<u16>,
    native_width: u32,
    native_height: u32,
}

impl VideoContent {
    fn from_preview(preview: &VideoPreview, native_width: u32, native_height: u32) -> Self {
        Self {
            metadata: video_preview_metadata(preview, native_width, native_height)
                .encode_utf16()
                .collect(),
            native_width,
            native_height,
        }
    }
}

enum ContentLayouts {
    Text {
        body: Option<IDWriteTextLayout>,
        metadata: IDWriteTextLayout,
        metadata_origin_y: f32,
    },
    Image {
        metadata: IDWriteTextLayout,
        metadata_origin_y: f32,
    },
    Video {
        metadata: IDWriteTextLayout,
        metadata_origin_y: f32,
    },
}

struct DeviceResources {
    target: ID2D1HwndRenderTarget,
    body_brush: ID2D1SolidColorBrush,
    metadata_brush: ID2D1SolidColorBrush,
}

struct TextFormats {
    body: IDWriteTextFormat,
    metadata: IDWriteTextFormat,
}

impl TextFormats {
    fn create(factory: &IDWriteFactory, dpi: u32) -> Result<Self> {
        let font = system_message_font(dpi);
        let family = PCWSTR(font.family.as_ptr());

        // SAFETY: The terminated family buffer remains live for this synchronous call, the
        // factory is valid, and DirectWrite retains its own format state.
        let body = unsafe {
            factory.CreateTextFormat(
                family,
                None::<&IDWriteFontCollection>,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                (font.size + 1.0).min(32.0),
                w!("en-US"),
            )?
        };
        // SAFETY: The same terminated family buffer remains live for this synchronous call.
        let metadata = unsafe {
            factory.CreateTextFormat(
                family,
                None::<&IDWriteFontCollection>,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font.size,
                w!("en-US"),
            )?
        };
        // SAFETY: These calls mutate only newly created device-independent formats owned here.
        unsafe {
            body.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            body.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
            body.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            metadata.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            metadata.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
            metadata.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        }
        Ok(Self { body, metadata })
    }
}

struct SystemFont {
    family: Vec<u16>,
    size: f32,
}

fn system_message_font(dpi: u32) -> SystemFont {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: metrics is writable storage with the required size and dpi is obtained from the
    // target window. A failed query falls back to the documented Windows UI family.
    let queried = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            size_of::<NONCLIENTMETRICSW>() as u32,
            Some(std::ptr::from_mut(&mut metrics).cast()),
            0,
            dpi,
        )
    }
    .is_ok();

    if queried {
        let face = &metrics.lfMessageFont.lfFaceName;
        let length = face
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(face.len());
        if length != 0 {
            let mut family = face[..length].to_vec();
            family.push(0);
            let pixel_height = metrics.lfMessageFont.lfHeight.unsigned_abs().max(1);
            let size = (pixel_height as f32 * BASE_DPI / dpi.max(1) as f32).clamp(9.0, 32.0);
            return SystemFont { family, size };
        }
    }

    SystemFont {
        family: "Segoe UI"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect(),
        size: 12.0,
    }
}

#[derive(Clone, Copy)]
struct PreviewColors {
    background: D2D1_COLOR_F,
    body: D2D1_COLOR_F,
    metadata: D2D1_COLOR_F,
}

impl PreviewColors {
    fn system() -> Self {
        // SAFETY: GetSysColor returns process-independent COLORREF values and transfers no handle.
        unsafe {
            Self {
                background: color_from_colorref(GetSysColor(COLOR_WINDOW)),
                body: color_from_colorref(GetSysColor(COLOR_WINDOWTEXT)),
                metadata: color_from_colorref(GetSysColor(COLOR_GRAYTEXT)),
            }
        }
    }

    fn resolve(theme: Theme) -> Self {
        Self::resolve_for_environment(theme, high_contrast_active(), system_dark_mode())
    }

    fn resolve_for_environment(
        theme: Theme,
        high_contrast: bool,
        system_dark: Option<bool>,
    ) -> Self {
        if high_contrast {
            return Self::system();
        }

        match (theme, system_dark) {
            (Theme::System, Some(true)) => Self::dark(),
            (Theme::System, Some(false)) => Self::light(),
            (Theme::System, None) => Self::system(),
            (Theme::Light, _) => Self::light(),
            (Theme::Dark, _) => Self::dark(),
        }
    }

    const fn light() -> Self {
        Self {
            background: color_from_rgb(250, 250, 250),
            body: color_from_rgb(27, 27, 27),
            metadata: color_from_rgb(79, 79, 79),
        }
    }

    const fn dark() -> Self {
        Self {
            background: color_from_rgb(32, 32, 32),
            body: color_from_rgb(245, 245, 245),
            metadata: color_from_rgb(200, 200, 200),
        }
    }
}

fn system_dark_mode() -> Option<bool> {
    let foreground = UISettings::new()
        .and_then(|settings| settings.GetColorValue(UIColorType::Foreground))
        .ok()?;
    let weighted_brightness =
        5 * u16::from(foreground.G) + 2 * u16::from(foreground.R) + u16::from(foreground.B);
    Some(weighted_brightness > 8 * 128)
}

fn high_contrast_active() -> bool {
    let mut high_contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: high_contrast is writable storage with the required size. This is a read-only
    // accessibility query; failure conservatively falls back to the selected palette.
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            size_of::<HIGHCONTRASTW>() as u32,
            Some(std::ptr::from_mut(&mut high_contrast).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS::default(),
        )
    }
    .is_ok()
        && high_contrast.dwFlags.contains(HCF_HIGHCONTRASTON)
}

const fn color_from_rgb(red: u8, green: u8, blue: u8) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: red as f32 / 255.0,
        g: green as f32 / 255.0,
        b: blue as f32 / 255.0,
        a: 1.0,
    }
}

fn text_preview_metadata(preview: &TextPreview) -> String {
    let mut details = format!(
        "{}    ({})",
        format_file_size(preview.file_size),
        preview.encoding
    );
    if preview.encoding_was_guessed {
        details.push_str("  \u{b7}  guessed");
    }
    if preview.truncated {
        details.push_str("  \u{b7}  truncated");
    }
    if preview.linked_content {
        details.push_str("  \u{b7}  linked");
    }
    let modified = format_last_write_time(preview.last_write_time)
        .unwrap_or_else(|| "Modified time unavailable".to_owned());
    format!("{}\n{details}\n{modified}", preview.display_name)
}

fn image_preview_metadata(preview: &ImagePreview) -> String {
    let mut details = format!(
        "{}    ({} \u{d7} {})",
        format_file_size(preview.file_size),
        preview.source_width,
        preview.source_height,
    );
    if preview.first_frame_only {
        details.push_str("  \u{b7}  first frame");
    }
    if preview.linked_content {
        details.push_str("  \u{b7}  linked");
    }
    let modified = format_last_write_time(preview.last_write_time)
        .unwrap_or_else(|| "Modified time unavailable".to_owned());
    format!("{}\n{details}\n{modified}", preview.display_name)
}

fn image_animation_metadata(preview: &ImagePreview, truncated: bool) -> String {
    let mut details = format!(
        "{}    ({} \u{d7} {})  \u{b7}  animated",
        format_file_size(preview.file_size),
        preview.source_width,
        preview.source_height,
    );
    if truncated {
        details.push_str("  \u{b7}  bounded");
    }
    if preview.linked_content {
        details.push_str("  \u{b7}  linked");
    }
    let modified = format_last_write_time(preview.last_write_time)
        .unwrap_or_else(|| "Modified time unavailable".to_owned());
    format!("{}\n{details}\n{modified}", preview.display_name)
}

fn video_preview_metadata(preview: &VideoPreview, native_width: u32, native_height: u32) -> String {
    let mut details = format!(
        "{}    ({} \u{d7} {})",
        format_file_size(preview.file_size),
        native_width,
        native_height,
    );
    if preview.linked_content {
        details.push_str("  \u{b7}  linked");
    }
    let modified = format_last_write_time(preview.last_write_time)
        .unwrap_or_else(|| "Modified time unavailable".to_owned());
    format!("{}\n{details}\n{modified}", preview.display_name)
}

fn format_last_write_time(value: i64) -> Option<String> {
    let value = u64::try_from(value).ok()?;
    let file_time = FILETIME {
        dwLowDateTime: value as u32,
        dwHighDateTime: (value >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: Both calls read fully initialized time structures and write to distinct valid
    // outputs. A null time-zone argument selects the current dynamic Windows time zone.
    unsafe {
        FileTimeToSystemTime(&file_time, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local).ok()?;
    }

    let date = localized_system_time_part(&local, true)
        .unwrap_or_else(|| format!("{:04}-{:02}-{:02}", local.wYear, local.wMonth, local.wDay));
    let time = localized_system_time_part(&local, false)
        .unwrap_or_else(|| format!("{:02}:{:02}", local.wHour, local.wMinute));
    Some(format!("{date} {time}"))
}

fn localized_system_time_part(time: &SYSTEMTIME, date: bool) -> Option<String> {
    let mut buffer = [0_u16; 96];
    // SAFETY: `time` is initialized local calendar time. Null locale/format pointers request the
    // current user's defaults, and the fixed writable buffer supplies its exact element count.
    let length = unsafe {
        if date {
            GetDateFormatEx(
                PCWSTR::null(),
                DATE_SHORTDATE,
                Some(std::ptr::from_ref(time)),
                PCWSTR::null(),
                Some(&mut buffer),
                PCWSTR::null(),
            )
        } else {
            GetTimeFormatEx(
                PCWSTR::null(),
                TIME_NOSECONDS,
                Some(std::ptr::from_ref(time)),
                PCWSTR::null(),
                Some(&mut buffer),
            )
        }
    };
    let length = usize::try_from(length).ok()?;
    if !(2..=buffer.len()).contains(&length) || buffer[length - 1] != 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buffer[..length - 1]))
}

fn checked_image_layout(preview: &ImagePreview) -> Option<(u32, usize)> {
    if preview.width == 0
        || preview.height == 0
        || preview.source_width == 0
        || preview.source_height == 0
    {
        return None;
    }

    let (pitch, length) = checked_raw_bgra_layout(preview.width, preview.height)?;
    if preview.premultiplied_bgra.len() != length
        || !preview
            .premultiplied_bgra
            .chunks_exact(4)
            .all(|pixel| pixel[0] <= pixel[3] && pixel[1] <= pixel[3] && pixel[2] <= pixel[3])
    {
        return None;
    }

    Some((pitch, length))
}

fn checked_raw_bgra_layout(width: u32, height: u32) -> Option<(u32, usize)> {
    if width == 0 || height == 0 {
        return None;
    }
    let pitch = width.checked_mul(4)?;
    let length = usize::try_from(pitch)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    Some((pitch, length))
}

fn text_client_pixel_size(
    factory: &IDWriteFactory,
    formats: &TextFormats,
    content: &TextContent,
    maximum: PreviewSize,
    dpi: u32,
) -> Result<D2D_SIZE_U> {
    if dpi == 0 {
        return Err(Error::from_thread());
    }

    let maximum_width = maximum.width() as f32;
    let maximum_height = maximum.height() as f32;
    let horizontal_chrome = TEXT_MARGIN * 2.0;
    let body_gap = if content.body.is_empty() {
        0.0
    } else {
        TEXT_BODY_METADATA_GAP
    };
    let vertical_chrome = TEXT_MARGIN * 2.0 + TEXT_METADATA_HEIGHT + body_gap;
    let available_width = maximum_width - horizontal_chrome;
    let available_body_height = maximum_height - vertical_chrome;
    if available_width <= 0.0 || available_body_height <= 0.0 {
        return Err(Error::from_thread());
    }

    // SAFETY: Both bounded UTF-16 buffers and retained formats remain valid for the complete
    // synchronous measurement calls. DirectWrite owns the returned layout state.
    let metadata_layout = unsafe {
        factory.CreateTextLayout(
            &content.metadata,
            &formats.metadata,
            available_width,
            TEXT_METADATA_HEIGHT,
        )?
    };
    let metadata_metrics = text_layout_metrics(&metadata_layout)?;
    let body_metrics = if content.body.is_empty() {
        None
    } else {
        // SAFETY: The bounded body buffer and retained format remain valid for this synchronous
        // call. The layout is measured and dropped on the same UI thread.
        let body_layout = unsafe {
            factory.CreateTextLayout(
                &content.body,
                &formats.body,
                available_width,
                available_body_height,
            )?
        };
        Some(text_layout_metrics(&body_layout)?)
    };

    let measured_width = body_metrics
        .as_ref()
        .map_or(0.0, |metrics| metrics.widthIncludingTrailingWhitespace)
        .max(metadata_metrics.widthIncludingTrailingWhitespace)
        + TEXT_MEASUREMENT_GUARD;
    let minimum_width = TEXT_MINIMUM_WIDTH.min(available_width);
    let content_width = measured_width.max(minimum_width).min(available_width);
    let body_height = body_metrics.as_ref().map_or(0.0, |metrics| {
        (metrics.height + TEXT_MEASUREMENT_GUARD).min(available_body_height)
    });
    let client_width = (content_width + horizontal_chrome).min(maximum_width);
    let client_height = (body_height + vertical_chrome).min(maximum_height);

    Ok(D2D_SIZE_U {
        width: dips_to_pixels(client_width, dpi).ok_or_else(Error::from_thread)?,
        height: dips_to_pixels(client_height, dpi).ok_or_else(Error::from_thread)?,
    })
}

fn text_layout_metrics(layout: &IDWriteTextLayout) -> Result<DWRITE_TEXT_METRICS> {
    let mut metrics = DWRITE_TEXT_METRICS::default();
    // SAFETY: `metrics` is valid writable storage and the retained layout is live for this call.
    unsafe { layout.GetMetrics(&mut metrics)? };
    Ok(metrics)
}

fn image_client_pixel_size(
    preview: &ImagePreview,
    maximum: PreviewSize,
    dpi: u32,
) -> Option<D2D_SIZE_U> {
    if dpi == 0 || checked_image_layout(preview).is_none() {
        return None;
    }
    media_client_pixel_size(preview.width, preview.height, maximum, dpi)
}

fn video_client_pixel_size(
    native_width: u32,
    native_height: u32,
    maximum: PreviewSize,
    dpi: u32,
) -> Option<D2D_SIZE_U> {
    media_client_pixel_size(native_width, native_height, maximum, dpi)
}

fn media_client_pixel_size(
    content_width: u32,
    content_height: u32,
    maximum: PreviewSize,
    dpi: u32,
) -> Option<D2D_SIZE_U> {
    if dpi == 0 || content_width == 0 || content_height == 0 {
        return None;
    }
    let max_width = dips_to_pixels(maximum.width() as f32, dpi)?;
    let max_height = dips_to_pixels(maximum.height() as f32, dpi)?;
    let margin = dips_to_pixels(IMAGE_MARGIN, dpi)?;
    let metadata_height = dips_to_pixels(IMAGE_METADATA_HEIGHT, dpi)?;
    let horizontal_chrome = margin.checked_mul(2)?;
    let vertical_chrome = horizontal_chrome.checked_add(metadata_height)?;
    let available_width = max_width.checked_sub(horizontal_chrome)?;
    let available_height = max_height.checked_sub(vertical_chrome)?;
    let (rendered_width, rendered_height) = fit_dimensions(
        content_width,
        content_height,
        available_width,
        available_height,
    )?;
    let minimum_width = dips_to_pixels(IMAGE_MINIMUM_WIDTH, dpi)?.min(available_width);
    let client_content_width = rendered_width.max(minimum_width);

    Some(D2D_SIZE_U {
        width: client_content_width.checked_add(horizontal_chrome)?,
        height: rendered_height.checked_add(vertical_chrome)?,
    })
}

fn adjusted_window_pixel_size(client: D2D_SIZE_U, dpi: u32) -> Result<D2D_SIZE_U> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: i32::try_from(client.width).map_err(|_| Error::from_thread())?,
        bottom: i32::try_from(client.height).map_err(|_| Error::from_thread())?,
    };
    // SAFETY: `rect` describes a desired client area and remains writable for the complete call.
    // The style values exactly match the preview HWND created by this module.
    unsafe {
        AdjustWindowRectExForDpi(
            &mut rect,
            WS_POPUP | WS_BORDER,
            false,
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            dpi,
        )?;
    }
    let (_, _, width, height) = checked_window_rect(&rect)?;
    Ok(D2D_SIZE_U {
        width: u32::try_from(width).map_err(|_| Error::from_thread())?,
        height: u32::try_from(height).map_err(|_| Error::from_thread())?,
    })
}

fn image_destination_rect(
    preview: &ImagePreview,
    pixel_size: D2D_SIZE_U,
    dpi: u32,
) -> Option<D2D_RECT_F> {
    if dpi == 0 || checked_image_layout(preview).is_none() {
        return None;
    }

    let client_width = pixels_to_dips(pixel_size.width, dpi);
    let client_height = pixels_to_dips(pixel_size.height, dpi);
    let available_width = client_width - IMAGE_MARGIN * 2.0;
    let available_height = client_height - IMAGE_MARGIN * 2.0 - IMAGE_METADATA_HEIGHT;
    if available_width <= 0.0 || available_height <= 0.0 {
        return None;
    }

    let image_width = pixels_to_dips(preview.width, dpi);
    let image_height = pixels_to_dips(preview.height, dpi);
    let scale = (available_width / image_width)
        .min(available_height / image_height)
        .min(1.0);
    let rendered_width = image_width * scale;
    let rendered_height = image_height * scale;
    let left = IMAGE_MARGIN + (available_width - rendered_width) / 2.0;
    let top = IMAGE_MARGIN;

    Some(D2D_RECT_F {
        left,
        top,
        right: left + rendered_width,
        bottom: top + rendered_height,
    })
}

fn video_destination_pixel_rect(
    native_width: u32,
    native_height: u32,
    pixel_size: D2D_SIZE_U,
    dpi: u32,
) -> Option<RECT> {
    if dpi == 0 || native_width == 0 || native_height == 0 {
        return None;
    }
    let margin = dips_to_pixels(IMAGE_MARGIN, dpi)?;
    let metadata_height = dips_to_pixels(IMAGE_METADATA_HEIGHT, dpi)?;
    let horizontal_chrome = margin.checked_mul(2)?;
    let vertical_chrome = horizontal_chrome.checked_add(metadata_height)?;
    let available_width = pixel_size.width.checked_sub(horizontal_chrome)?;
    let available_height = pixel_size.height.checked_sub(vertical_chrome)?;
    let (rendered_width, rendered_height) = fit_dimensions(
        native_width,
        native_height,
        available_width,
        available_height,
    )?;
    let left = margin.checked_add(available_width.checked_sub(rendered_width)? / 2)?;
    let top = margin;
    let right = left.checked_add(rendered_width)?;
    let bottom = top.checked_add(rendered_height)?;
    Some(RECT {
        left: i32::try_from(left).ok()?,
        top: i32::try_from(top).ok()?,
        right: i32::try_from(right).ok()?,
        bottom: i32::try_from(bottom).ok()?,
    })
}

fn format_file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KiB", bytes as f64 / KIB),
        1_048_576..=1_073_741_823 => format!("{:.1} MiB", bytes as f64 / MIB),
        _ => format!("{:.1} GiB", bytes as f64 / GIB),
    }
}

fn color_from_colorref(color: u32) -> D2D1_COLOR_F {
    const CHANNEL_MAX: f32 = 255.0;
    D2D1_COLOR_F {
        r: (color & 0xff) as f32 / CHANNEL_MAX,
        g: ((color >> 8) & 0xff) as f32 / CHANNEL_MAX,
        b: ((color >> 16) & 0xff) as f32 / CHANNEL_MAX,
        a: 1.0,
    }
}

fn pixels_to_dips(pixels: u32, dpi: u32) -> f32 {
    pixels as f32 * BASE_DPI / dpi as f32
}

fn dips_to_pixels(dips: f32, dpi: u32) -> Option<u32> {
    if !dips.is_finite() || dips <= 0.0 || dpi == 0 {
        return None;
    }
    let pixels = (dips * dpi as f32 / BASE_DPI).ceil();
    if pixels > u32::MAX as f32 {
        None
    } else {
        Some(pixels as u32)
    }
}

fn client_pixel_size(hwnd: HWND) -> Result<D2D_SIZE_U> {
    let mut client = RECT::default();
    // SAFETY: client is valid writable storage and hwnd is the live preview window.
    unsafe { GetClientRect(hwnd, &mut client)? };
    let width = u32::try_from(client.right.saturating_sub(client.left))
        .map_err(|_| Error::from_thread())?;
    let height = u32::try_from(client.bottom.saturating_sub(client.top))
        .map_err(|_| Error::from_thread())?;
    Ok(D2D_SIZE_U { width, height })
}

struct RegisteredPreviewClass {
    instance: HINSTANCE,
    name: Vec<u16>,
    _thread_affinity: PhantomData<Rc<()>>,
}

impl RegisteredPreviewClass {
    fn register() -> Result<Self> {
        // SAFETY: The returned module handle is borrowed from the current process.
        let instance = HINSTANCE::from(unsafe { GetModuleHandleW(None)? });
        let class_id = NEXT_CLASS_ID.fetch_add(1, Ordering::Relaxed);
        let name: Vec<u16> = format!("{CLASS_NAME_PREFIX}.{}.{class_id}", std::process::id())
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let window_class = WNDCLASSW {
            lpfnWndProc: Some(preview_window_proc),
            hInstance: instance,
            lpszClassName: PCWSTR(name.as_ptr()),
            ..Default::default()
        };

        // SAFETY: The initialized callback and owned class string remain valid until the only
        // preview HWND is destroyed and this class is unregistered on the same thread. The
        // process-local suffix permits independent preview owners in concurrent tests.
        let atom = unsafe { RegisterClassW(&window_class) };
        if atom == 0 {
            return Err(Error::from_thread());
        }

        Ok(Self {
            instance,
            name,
            _thread_affinity: PhantomData,
        })
    }

    fn name(&self) -> PCWSTR {
        PCWSTR(self.name.as_ptr())
    }
}

impl Drop for RegisteredPreviewClass {
    fn drop(&mut self) {
        // SAFETY: PreviewWindow destroys its only HWND before this field drops.
        unsafe {
            let _ = UnregisterClassW(self.name(), Some(self.instance));
        }
    }
}

struct PaintSession {
    hwnd: HWND,
    paint: PAINTSTRUCT,
}

impl PaintSession {
    fn begin(hwnd: HWND) -> Self {
        let mut paint = PAINTSTRUCT::default();
        // SAFETY: paint is valid writable storage and EndPaint is guaranteed by Drop.
        unsafe {
            let _ = BeginPaint(hwnd, &mut paint);
        }
        Self { hwnd, paint }
    }
}

impl Drop for PaintSession {
    fn drop(&mut self) {
        // SAFETY: This exactly balances the successful BeginPaint call for the same HWND and
        // PAINTSTRUCT, including while unwinding inside the callback containment boundary.
        unsafe {
            let _ = EndPaint(self.hwnd, &self.paint);
        }
    }
}

unsafe extern "system" fn preview_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(AssertUnwindSafe(|| {
        dispatch_preview_message(hwnd, message, wparam, lparam)
    }))
    .unwrap_or(LRESULT(0))
}

fn dispatch_preview_message(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: WM_NCCREATE supplies a valid CREATESTRUCTW whose lpCreateParams is the stable
        // RefCell pointer passed to CreateWindowExW.
        let state = unsafe { &*(lparam.0 as *const CREATESTRUCTW) }.lpCreateParams;
        // SAFETY: `hwnd` is being initialized and `state` is the stable non-owning pointer supplied
        // by this process. Storing the integer value does not dereference or transfer it.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        }
        return LRESULT(1);
    }

    if message == WM_NCDESTROY {
        // SAFETY: Clearing the non-owning pointer prevents later callbacks from observing state.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
    }

    if message == WM_MOUSEACTIVATE {
        return LRESULT(isize::try_from(MA_NOACTIVATEANDEAT).expect("the constant fits isize"));
    }

    if message == WM_ERASEBKGND {
        return LRESULT(1);
    }

    if message == WM_TIMER && wparam.0 == IMAGE_ANIMATION_TIMER_ID {
        let next_delay =
            preview_state(hwnd).and_then(|state| state.borrow_mut().advance_image_animation());
        let Some(next_delay) = next_delay else {
            // SAFETY: Killing an absent timer is benign for this live preview HWND.
            let _ = unsafe { KillTimer(Some(hwnd), IMAGE_ANIMATION_TIMER_ID) };
            return LRESULT(0);
        };
        // SAFETY: The live preview HWND owns this timer and the validated delay is nonzero.
        let timer = unsafe { SetTimer(Some(hwnd), IMAGE_ANIMATION_TIMER_ID, next_delay, None) };
        // SAFETY: The live HWND is synchronously repainted after releasing the state borrow.
        let redrawn = unsafe {
            RedrawWindow(
                Some(hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_UPDATENOW,
            )
        }
        .as_bool();
        if timer == 0 || !redrawn {
            // SAFETY: Killing an absent timer is benign for this live preview HWND.
            let _ = unsafe { KillTimer(Some(hwnd), IMAGE_ANIMATION_TIMER_ID) };
            if let Some(state) = preview_state(hwnd) {
                state.borrow_mut().detach_image_animation();
            }
        }
        return LRESULT(0);
    }

    if message == WM_TIMER && wparam.0 == VIDEO_AUDIO_FADE_TIMER_ID {
        let finished =
            preview_state(hwnd).is_none_or(|state| state.borrow_mut().advance_audio_fade());
        if finished {
            // SAFETY: Killing an absent timer is benign for this live preview HWND.
            let _ = unsafe { KillTimer(Some(hwnd), VIDEO_AUDIO_FADE_TIMER_ID) };
        }
        return LRESULT(0);
    }

    if message == WM_DPICHANGED {
        let result = (|| {
            let dpi = u32::from((wparam.0 & 0xffff) as u16);
            if dpi == 0 || lparam.0 == 0 {
                return Err(Error::from_hresult(E_INVALIDARG));
            }
            let state = preview_state(hwnd).ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
            {
                let mut state = state.borrow_mut();
                state.dpi = dpi;
                state.refresh_environment()?;
            }

            // SAFETY: WM_DPICHANGED supplies a synchronous pointer to one suggested RECT that
            // remains valid for the duration of this callback.
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            let (x, y, width, height) = checked_window_rect(suggested)?;
            // SAFETY: The callback HWND is live, the rectangle was copied and checked above, and
            // these flags preserve both activation and Z order.
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )?
            };
            Ok(())
        })();
        if let Some(state) = preview_state(hwnd) {
            state.borrow_mut().last_paint_error = result.err().map(|error| error.code());
        }
        // SAFETY: Schedule one repaint after applying the new DPI and suggested physical bounds.
        let _ = unsafe { RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ERASE) };
        return LRESULT(0);
    }

    if matches!(
        message,
        WM_DISPLAYCHANGE
            | WM_SETTINGCHANGE
            | WM_SYSCOLORCHANGE
            | WM_THEMECHANGED
            | SYSTEM_APPEARANCE_CHANGED_MESSAGE
    ) {
        if let Some(state) = preview_state(hwnd) {
            // SAFETY: The callback HWND is live for this synchronous DPI query.
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            let result = if dpi == 0 {
                Err(Error::from_thread())
            } else {
                let mut state = state.borrow_mut();
                state.dpi = dpi;
                state.refresh_environment()
            };
            state.borrow_mut().last_paint_error = result.err().map(|error| error.code());
        }
        // SAFETY: This schedules a repaint of the live preview without forcing synchronous work
        // inside a broadcast settings callback.
        let _ = unsafe { RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ERASE) };
    } else if message == WM_SIZE {
        if let Some(state) = preview_state(hwnd) {
            let mut state = state.borrow_mut();
            let result = state.prepare(hwnd);
            state.last_paint_error = result.err().map(|error| error.code());
        }
    } else if message == WM_PAINT {
        let _paint = PaintSession::begin(hwnd);
        if let Some(state) = preview_state(hwnd) {
            let mut state = state.borrow_mut();
            let result = state.render_with_recovery(hwnd);
            state.last_paint_error = result.err().map(|error| error.code());
        }
        return LRESULT(0);
    }

    // SAFETY: These are the untouched parameters supplied by Windows to this WNDPROC.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn checked_window_rect(rect: &RECT) -> Result<(i32, i32, i32, i32)> {
    let width = rect
        .right
        .checked_sub(rect.left)
        .filter(|width| *width > 0)
        .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
    let height = rect
        .bottom
        .checked_sub(rect.top)
        .filter(|height| *height > 0)
        .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
    Ok((rect.left, rect.top, width, height))
}

fn rectangles_overlap(left: RECT, right: RECT) -> bool {
    left.left < left.right
        && left.top < left.bottom
        && right.left < right.right
        && right.top < right.bottom
        && left.left < right.right
        && right.left < left.right
        && left.top < right.bottom
        && right.top < left.bottom
}

fn preview_state(hwnd: HWND) -> Option<&'static RefCell<PreviewWindowState>> {
    // SAFETY: PreviewWindow stores a stable Box pointer at WM_NCCREATE and clears it before either
    // HWND or Box teardown. This helper is called only synchronously on the owning UI thread.
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if pointer == 0 {
        None
    } else {
        // SAFETY: The nonzero value is exactly the stable Box pointer described above; access is
        // confined to the owning UI thread and ends before either the HWND or Box can be destroyed.
        Some(unsafe { &*(pointer as *const RefCell<PreviewWindowState>) })
    }
}

#[cfg(test)]
mod tests;
