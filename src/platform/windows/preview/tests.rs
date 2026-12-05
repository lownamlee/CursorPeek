use super::{
    ContentLayouts, D2D_SIZE_U, ImageContent, MAX_Z_ORDER_SCAN, PreviewColors, PreviewWindow,
    PreviewWindowState, RetainedContent, TextContent, VideoChildWindow, adjusted_window_pixel_size,
    checked_image_layout, checked_window_rect, client_pixel_size, color_from_colorref,
    format_file_size, image_client_pixel_size, image_destination_rect, image_preview_metadata,
    media_foundation_path, rectangles_overlap, system_dark_mode, system_message_font,
    text_preview_metadata, video_client_pixel_size, video_destination_pixel_rect,
    video_preview_metadata,
};
use crate::{
    hover::PhysicalScreenPoint,
    platform::{ApartmentKind, ComApartment},
    preview::PreviewSize,
    settings::Theme,
    worker::{
        ImageAnimationPreview, ImageFormat, ImagePreview, TextPreview, image_corpus_previews,
    },
};
use cursorpeek_core::payload::{VideoContainer, VideoPreview};
use std::{env, path::PathBuf, thread};
use windows::Win32::{
    Foundation::{HWND, LPARAM, RECT, WPARAM},
    Graphics::DirectWrite::DWRITE_TEXT_METRICS,
    UI::WindowsAndMessaging::{
        GW_HWNDPREV, GetForegroundWindow, GetWindow, GetWindowRect, GetWindowTextLengthW, IsWindow,
        IsWindowVisible, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetWindowPos,
        WM_DPICHANGED,
    },
};

fn window_is_above(above: HWND, below: HWND) -> bool {
    // SAFETY: Both HWND values belong to live test windows while this helper is called.
    let mut candidate = unsafe { GetWindow(below, GW_HWNDPREV) }.ok();
    for _ in 0..MAX_Z_ORDER_SCAN {
        let Some(window) = candidate else {
            return false;
        };
        if window == above {
            return true;
        }
        // SAFETY: The candidate came from the preceding synchronous Z-order query and both
        // test windows remain live for the bounded traversal.
        candidate = unsafe { GetWindow(window, GW_HWNDPREV) }.ok();
    }
    false
}

fn text_preview() -> TextPreview {
    TextPreview {
        file_size: 12_800,
        last_write_time: 133_000_000_000_000_000,
        linked_content: true,
        encoding_was_guessed: true,
        truncated: true,
        display_name: "sample.txt".to_owned(),
        encoding: "windows-1252".to_owned(),
        text: "Hello, 世界\nPlain text only.".to_owned(),
    }
}

fn image_preview() -> ImagePreview {
    ImagePreview {
        file_size: 12_800,
        last_write_time: 133_000_000_000_000_000,
        linked_content: true,
        first_frame_only: true,
        display_name: "sample.png".to_owned(),
        format: ImageFormat::Png,
        source_width: 2,
        source_height: 1,
        width: 2,
        height: 1,
        animation_source: None,
        premultiplied_bgra: vec![10, 20, 30, 40, 0, 0, 0, 0],
    }
}

fn video_preview() -> VideoPreview {
    VideoPreview {
        file_size: 7_340_032,
        last_write_time: 133_000_000_000_000_000,
        volume_serial_number: 0x0123_4567_89ab_cdef,
        file_id: [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ],
        container: VideoContainer::IsoBaseMedia,
        linked_content: true,
        display_name: "sample.mp4".to_owned(),
        path: r"\\?\C:\Videos\sample.mp4".encode_utf16().collect(),
    }
}

#[test]
fn preview_window_lifecycle_and_mouse_activation_policy_are_sound() {
    thread::spawn(|| {
        for _ in 0..100 {
            let preview = PreviewWindow::create().expect("the preview window should be created");
            let handle = preview.handle();

            // SAFETY: handle belongs to the live preview on this test thread.
            assert!(unsafe { IsWindow(Some(handle)).as_bool() });
            assert!(!preview.is_visible());
            assert!(preview.eats_mouse_activation());
            drop(preview);

            // SAFETY: IsWindow is the documented stale-HWND validity probe.
            assert!(!unsafe { IsWindow(Some(handle)).as_bool() });
        }
    })
    .join()
    .expect("the preview-window test thread should not panic");
}

#[test]
fn video_surface_starts_without_a_visible_caption() {
    thread::spawn(|| {
        let preview = PreviewWindow::create().expect("the preview window should be created");
        let surface = VideoChildWindow::create(preview.handle())
            .expect("the video surface should be created");

        // SAFETY: surface.hwnd belongs to the live child window on this test thread.
        assert_eq!(unsafe { GetWindowTextLengthW(surface.hwnd) }, 0);
    })
    .join()
    .expect("the video-surface test thread should not panic");
}

#[test]
fn topmost_repair_changes_relative_order_without_activation() {
    thread::spawn(|| {
        let preview = PreviewWindow::create().expect("the preview window should be created");
        let later_topmost =
            PreviewWindow::create().expect("the later topmost window should be created");
        preview
            .show_at(PhysicalScreenPoint::new(200, 200))
            .expect("the preview should be visible");
        later_topmost
            .show_at(PhysicalScreenPoint::new(220, 220))
            .expect("the competing topmost window should be visible");

        // SAFETY: Both topmost HWNDs are live on this test thread. This deliberately places
        // the preview immediately below the competing window without activating either one.
        unsafe {
            SetWindowPos(
                preview.handle(),
                Some(later_topmost.handle()),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            )
        }
        .expect("the test should establish the losing relative Z order");
        assert!(window_is_above(later_topmost.handle(), preview.handle()));

        // SAFETY: GetForegroundWindow performs a synchronous query with no ownership
        // transfer. This short test makes no request that could change the foreground window.
        let foreground_before = unsafe { GetForegroundWindow() };
        preview
            .raise_topmost_without_activation()
            .expect("the preview should return to the top of the topmost band");
        assert!(window_is_above(preview.handle(), later_topmost.handle()));
        // SAFETY: GetForegroundWindow performs a synchronous query with no ownership transfer.
        assert_eq!(unsafe { GetForegroundWindow() }, foreground_before);
    })
    .join()
    .expect("the topmost-repair test thread should not panic");
}

#[test]
fn overlap_detection_uses_nonempty_half_open_rectangles() {
    let preview = RECT {
        left: 100,
        top: 100,
        right: 300,
        bottom: 250,
    };
    assert!(rectangles_overlap(
        preview,
        RECT {
            left: 250,
            top: 200,
            right: 350,
            bottom: 300,
        }
    ));
    assert!(!rectangles_overlap(
        preview,
        RECT {
            left: 300,
            top: 100,
            right: 400,
            bottom: 200,
        }
    ));
    assert!(!rectangles_overlap(
        preview,
        RECT {
            left: 150,
            top: 150,
            right: 150,
            bottom: 200,
        }
    ));
}

#[test]
fn explicit_palettes_are_distinct_and_high_contrast_uses_system_colors() {
    let light = PreviewColors::resolve_for_environment(Theme::Light, false, Some(true));
    let dark = PreviewColors::resolve_for_environment(Theme::Dark, false, Some(false));
    assert!(light.background.r > dark.background.r);
    assert!(light.body.r < dark.body.r);

    let system = PreviewColors::system();
    let overridden = PreviewColors::resolve_for_environment(Theme::Dark, true, Some(true));
    assert_eq!(overridden.background, system.background);
    assert_eq!(overridden.body, system.body);
    assert_eq!(overridden.metadata, system.metadata);

    let system_dark = PreviewColors::resolve_for_environment(Theme::System, false, Some(true));
    let system_light = PreviewColors::resolve_for_environment(Theme::System, false, Some(false));
    assert_eq!(system_dark.background, dark.background);
    assert_eq!(system_light.background, light.background);
}

#[test]
fn documented_system_theme_source_is_available_in_a_runtime_apartment() {
    thread::spawn(|| {
        let _apartment = ComApartment::initialize(ApartmentKind::SingleThreaded)
            .expect("the Windows Runtime apartment should initialize");
        assert!(
            system_dark_mode().is_some(),
            "UISettings should expose the current foreground mode"
        );
        let preview = PreviewWindow::create_with_theme(Theme::System)
            .expect("the system-themed preview should be created");
        assert!(
            preview.theme_observer.is_some(),
            "the system appearance observer should subscribe while the preview is alive"
        );
    })
    .join()
    .expect("the system-theme query thread should not panic");
}

#[test]
fn system_message_font_is_terminated_and_dpi_bounded() {
    for dpi in [96, 120, 144, 168, 192] {
        let font = system_message_font(dpi);
        assert_eq!(font.family.last(), Some(&0));
        assert!(!font.family[..font.family.len() - 1].contains(&0));
        assert!((9.0..=32.0).contains(&font.size));
    }
}

#[test]
fn suggested_dpi_rectangles_require_positive_checked_dimensions() {
    assert_eq!(
        checked_window_rect(&RECT {
            left: -320,
            top: 40,
            right: 320,
            bottom: 520,
        })
        .expect("the physical rectangle should be valid"),
        (-320, 40, 640, 480)
    );
    assert!(
        checked_window_rect(&RECT {
            left: 10,
            top: 10,
            right: 10,
            bottom: 20,
        })
        .is_err()
    );
    assert!(
        checked_window_rect(&RECT {
            left: i32::MIN,
            top: 0,
            right: i32::MAX,
            bottom: 1,
        })
        .is_err()
    );
}

#[test]
fn dpi_change_applies_suggested_bounds_and_rebuilds_visible_resources() {
    thread::spawn(|| {
        let preview = PreviewWindow::create().expect("the preview window should be created");
        preview
            .show_text_at(
                PhysicalScreenPoint::new(200, 200),
                PreviewSize::new(640, 480),
                &text_preview(),
            )
            .expect("the initial preview should render");

        let suggested = RECT {
            left: 50,
            top: 60,
            right: 370,
            bottom: 300,
        };
        let packed_dpi = usize::from(144_u16) | (usize::from(144_u16) << 16);
        // SAFETY: SendMessageW consumes the pointer synchronously, and suggested stays alive
        // for the complete WM_DPICHANGED callback.
        unsafe {
            SendMessageW(
                preview.handle(),
                WM_DPICHANGED,
                Some(WPARAM(packed_dpi)),
                Some(LPARAM(std::ptr::from_ref(&suggested) as isize)),
            );
        }
        preview
            .redraw()
            .expect("the DPI-refreshed preview should repaint");

        let mut actual = RECT::default();
        // SAFETY: The preview HWND remains live and actual is writable output storage.
        unsafe { GetWindowRect(preview.handle(), &mut actual) }
            .expect("the physical window rectangle should be queryable");
        assert_eq!(actual, suggested);
        assert!(preview.has_content_layouts());
        assert!(preview.has_device_resources());
    })
    .join()
    .expect("the DPI-change render test thread should not panic");
}

#[test]
fn changing_theme_recreates_visible_device_resources() {
    thread::spawn(|| {
        let preview = PreviewWindow::create_with_theme(Theme::Dark)
            .expect("the dark preview window should be created");
        preview
            .show_text_at(
                PhysicalScreenPoint::new(200, 200),
                PreviewSize::new(640, 480),
                &text_preview(),
            )
            .expect("the dark preview should render");
        assert!(preview.has_device_resources());

        preview
            .set_theme(Theme::Light)
            .expect("the visible preview should refresh in light mode");
        assert!(preview.has_content_layouts());
        assert!(preview.has_device_resources());
    })
    .join()
    .expect("the theme-refresh test thread should not panic");
}

#[test]
fn text_layout_renders_and_recovers_device_resources() {
    thread::spawn(|| {
        let preview = PreviewWindow::create().expect("the preview window should be created");
        let maximum = PreviewSize::new(640, 480);
        let placement = preview
            .show_text_at(PhysicalScreenPoint::new(200, 200), maximum, &text_preview())
            .expect("bounded text should render");
        let dpi = preview
            .window_dpi()
            .expect("the shown window should expose its monitor DPI");
        let expected_client = preview
            .state
            .borrow()
            .content_client_pixel_size(maximum)
            .expect("retained text should produce a measured client size");
        assert_eq!(
            client_pixel_size(preview.handle())
                .expect("the live window client rectangle should be queryable"),
            expected_client
        );
        let expected_window = adjusted_window_pixel_size(expected_client, dpi)
            .expect("the measured text client should produce a window rectangle");
        assert_eq!(
            placement.width,
            i32::try_from(expected_window.width).unwrap()
        );
        assert_eq!(
            placement.height,
            i32::try_from(expected_window.height).unwrap()
        );
        assert!(preview.is_visible());
        assert_eq!(preview.accessible_title(), "CursorPeek text preview");
        assert!(preview.has_content_layouts());
        assert!(preview.has_device_resources());

        preview
            .force_device_loss_and_redraw()
            .expect("a lost target should be discarded and recreated once");
        assert!(preview.has_device_resources());
    })
    .join()
    .expect("the render test thread should not panic");
}

#[test]
fn image_bitmap_renders_and_recovers_device_resources() {
    thread::spawn(|| {
        let preview = PreviewWindow::create().expect("the preview window should be created");
        let content = image_preview();
        let placement = preview
            .show_image_at(
                PhysicalScreenPoint::new(200, 200),
                PreviewSize::new(640, 480),
                content.clone(),
            )
            .expect("bounded image pixels should render");
        let dpi = preview
            .window_dpi()
            .expect("the shown window should expose its monitor DPI");
        let expected_client = image_client_pixel_size(&content, PreviewSize::new(640, 480), dpi)
            .expect("the valid image should produce a bounded natural client size");
        assert_eq!(
            client_pixel_size(preview.handle())
                .expect("the live window client rectangle should be queryable"),
            expected_client
        );
        let expected_window = adjusted_window_pixel_size(expected_client, dpi)
            .expect("the natural client should produce a window rectangle");
        assert_eq!(
            placement.width,
            i32::try_from(expected_window.width).unwrap()
        );
        assert_eq!(
            placement.height,
            i32::try_from(expected_window.height).unwrap()
        );
        assert!(preview.is_visible());
        assert_eq!(preview.accessible_title(), "CursorPeek image preview");
        assert!(preview.has_content_layouts());
        assert!(preview.has_image_bitmap());
        assert!(preview.has_device_resources());

        preview
            .force_device_loss_and_redraw()
            .expect("a lost target and bitmap should be recreated once");
        assert!(preview.has_image_bitmap());
        assert!(preview.has_device_resources());
    })
    .join()
    .expect("the image-render test thread should not panic");
}

#[test]
fn generated_image_corpus_renders_and_recovers_device_resources() {
    thread::spawn(|| {
        let preview = PreviewWindow::create().expect("the preview window should be created");
        for case in image_corpus_previews() {
            preview
                .show_image_at(
                    PhysicalScreenPoint::new(200, 200),
                    PreviewSize::new(640, 480),
                    case.preview,
                )
                .unwrap_or_else(|error| {
                    panic!("image corpus case `{}` should render: {error}", case.id)
                });
            assert!(preview.has_content_layouts(), "corpus case `{}`", case.id);
            assert!(preview.has_image_bitmap(), "corpus case `{}`", case.id);
            preview
                .force_device_loss_and_redraw()
                .unwrap_or_else(|error| {
                    panic!(
                        "image corpus case `{}` should recover device loss: {error}",
                        case.id
                    )
                });
            assert!(preview.has_image_bitmap(), "corpus case `{}`", case.id);
            assert!(preview.has_device_resources(), "corpus case `{}`", case.id);
        }
    })
    .join()
    .expect("the image-corpus render thread should not panic");
}

#[test]
fn text_window_tracks_rendered_content_until_the_selected_maximum() {
    thread::spawn(|| {
        let maximum = PreviewSize::new(640, 480);
        let measure = |preview: &TextPreview, dpi: u32| {
            let mut state = PreviewWindowState::new(Theme::System)
                .expect("DirectWrite factories should initialize");
            state
                .configure(
                    Some(RetainedContent::Text(TextContent::from_preview(preview))),
                    dpi,
                )
                .expect("system fonts should refresh for the target DPI");
            state
                .content_client_pixel_size(maximum)
                .expect("bounded text should produce a measured client size")
        };

        let mut empty = text_preview();
        empty.text.clear();
        let empty_size = measure(&empty, 96);

        let mut short = text_preview();
        short.text = "A short line.".to_owned();
        let short_size = measure(&short, 96);

        let mut multiline = text_preview();
        multiline.text = "alpha\nβeta\n中文\nemoji 👩🏽‍💻".to_owned();
        let multiline_size = measure(&multiline, 96);

        let mut long = text_preview();
        long.text = (0..160)
            .map(|_| "W".repeat(180))
            .collect::<Vec<_>>()
            .join("\n");
        let long_size = measure(&long, 96);

        assert!(empty_size.width < maximum.width());
        assert!(empty_size.height < short_size.height);
        assert!(short_size.width < maximum.width());
        assert!(short_size.height < maximum.height());
        assert!(multiline_size.height > short_size.height);
        assert!(multiline_size.width <= maximum.width());
        assert_eq!(long_size.width, maximum.width());
        assert_eq!(long_size.height, maximum.height());

        let short_at_200 = measure(&short, 192);
        assert!(short_at_200.width.abs_diff(short_size.width * 2) <= 2);
        assert!(short_at_200.height.abs_diff(short_size.height * 2) <= 2);
    })
    .join()
    .expect("the adaptive text sizing test thread should not panic");
}

#[test]
fn multilingual_layout_keeps_logical_bounds_from_100_to_200_percent_dpi() {
    thread::spawn(|| {
        let preview = TextPreview {
            file_size: 4_096,
            last_write_time: 133_000_000_000_000_000,
            linked_content: false,
            encoding_was_guessed: false,
            truncated: false,
            display_name: "multilingual.txt".to_owned(),
            encoding: "UTF-8".to_owned(),
            text: concat!(
                "Latin café · Ελληνικά · Русский\n",
                "العربية · עברית · हिन्दी · ไทย\n",
                "中文 · 日本語 · 한국어 · 👩🏽‍💻 · e\u{301}"
            )
            .to_owned(),
        };

        for dpi in [96, 120, 144, 168, 192] {
            let mut state = PreviewWindowState::new(Theme::System)
                .expect("DirectWrite factories should initialize");
            state
                .configure(
                    Some(RetainedContent::Text(TextContent::from_preview(&preview))),
                    dpi,
                )
                .expect("system fonts should refresh for the target DPI");
            state.pixel_size = D2D_SIZE_U {
                width: 640 * dpi / 96,
                height: 480 * dpi / 96,
            };
            let layouts = state
                .create_layouts()
                .expect("the multilingual text should produce layouts");
            let ContentLayouts::Text { body, .. } = layouts else {
                panic!("text content should create text layouts");
            };
            let body = body.expect("the corpus body is not empty");
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: metrics is writable storage and body is a live retained layout.
            unsafe {
                body.GetMetrics(&mut metrics)
                    .expect("DirectWrite should return layout metrics");
            }

            assert!((metrics.layoutWidth - 632.0).abs() < f32::EPSILON);
            assert!((metrics.layoutHeight - 412.0).abs() < f32::EPSILON);
            assert!(metrics.lineCount >= 3);
        }
    })
    .join()
    .expect("the high-DPI layout test thread should not panic");
}

#[test]
fn text_metadata_and_size_labels_are_bounded_and_explicit() {
    let metadata = text_preview_metadata(&text_preview());
    let lines: Vec<_> = metadata.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], "sample.txt");
    assert_eq!(
        lines[1],
        "12.5 KiB    (windows-1252)  ·  guessed  ·  truncated  ·  linked"
    );
    assert!(!lines[2].is_empty());
    assert_eq!(format_file_size(0), "0 B");
    assert_eq!(format_file_size(1023), "1023 B");
    assert_eq!(format_file_size(1024), "1.0 KiB");
    assert_eq!(format_file_size(1024 * 1024), "1.0 MiB");
    assert_eq!(format_file_size(1024 * 1024 * 1024), "1.0 GiB");
}

#[test]
fn image_metadata_and_renderer_boundary_are_explicit() {
    let preview = image_preview();
    let metadata = image_preview_metadata(&preview);
    let lines: Vec<_> = metadata.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], "sample.png");
    assert_eq!(lines[1], "12.5 KiB    (2 × 1)  ·  first frame  ·  linked");
    assert!(!lines[2].is_empty());
    assert_eq!(checked_image_layout(&preview), Some((8, 8)));

    let mut wrong_length = preview.clone();
    wrong_length.premultiplied_bgra.pop();
    assert_eq!(checked_image_layout(&wrong_length), None);

    let mut straight_alpha = preview;
    straight_alpha.premultiplied_bgra[2] = 41;
    assert_eq!(checked_image_layout(&straight_alpha), None);
}

#[test]
fn animated_image_upgrade_matches_identity_advances_and_loops() {
    let mut still = image_preview();
    still.display_name = "sample.gif".to_owned();
    still.format = ImageFormat::Gif;
    let mut content = ImageContent::from_preview(still);
    let first = vec![10, 20, 30, 255, 40, 50, 60, 255];
    let second = vec![60, 50, 40, 255, 30, 20, 10, 255];
    let animation = ImageAnimationPreview {
        file_size: 12_800,
        last_write_time: 133_000_000_000_000_000,
        format: ImageFormat::Gif,
        source_width: 2,
        source_height: 1,
        width: 2,
        height: 1,
        truncated: false,
        frame_delays_ms: vec![40, 60],
        frames: vec![first.clone(), second.clone()],
    };

    assert!(content.attach_animation(animation.clone()));
    assert_eq!(content.current_frame(), (2, 1, first.as_slice()));
    assert_eq!(content.current_frame_delay_ms(), Some(40));
    assert_eq!(content.advance_animation(), Some(60));
    assert_eq!(content.current_frame(), (2, 1, second.as_slice()));
    assert_eq!(content.advance_animation(), Some(40));
    assert_eq!(content.current_frame(), (2, 1, first.as_slice()));

    let mut changed = animation;
    changed.last_write_time += 1;
    assert!(!content.attach_animation(changed));
}

#[test]
fn video_metadata_and_surface_follow_the_image_footer_contract() {
    let preview = video_preview();
    let metadata = video_preview_metadata(&preview, 1_920, 1_080);
    let lines: Vec<_> = metadata.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], "sample.mp4");
    assert_eq!(lines[1], "7.0 MiB    (1920 × 1080)  ·  linked");
    assert!(!lines[2].is_empty());

    let maximum = PreviewSize::new(640, 480);
    assert_eq!(
        video_client_pixel_size(1_920, 1_080, maximum, 96),
        Some(D2D_SIZE_U {
            width: 640,
            height: 420,
        })
    );
    assert_eq!(
        video_destination_pixel_rect(
            1_920,
            1_080,
            D2D_SIZE_U {
                width: 640,
                height: 420,
            },
            96,
        ),
        Some(RECT {
            left: 4,
            top: 4,
            right: 636,
            bottom: 360,
        })
    );
}

#[test]
fn image_window_uses_natural_pixels_until_the_selected_maximum() {
    let preview = |width: u32, height: u32| ImagePreview {
        file_size: 1,
        last_write_time: 133_000_000_000_000_000,
        linked_content: false,
        first_frame_only: false,
        display_name: "sample.png".to_owned(),
        format: ImageFormat::Png,
        source_width: width,
        source_height: height,
        width,
        height,
        animation_source: None,
        premultiplied_bgra: vec![0; width as usize * height as usize * 4],
    };
    let maximum = PreviewSize::new(640, 480);

    assert_eq!(
        image_client_pixel_size(&preview(480, 300), maximum, 96),
        Some(D2D_SIZE_U {
            width: 488,
            height: 364,
        })
    );
    assert_eq!(
        image_client_pixel_size(&preview(960, 540), maximum, 96),
        Some(D2D_SIZE_U {
            width: 640,
            height: 420,
        })
    );
    assert_eq!(
        image_client_pixel_size(&preview(540, 960), maximum, 96),
        Some(D2D_SIZE_U {
            width: 242,
            height: 480,
        })
    );
    assert_eq!(
        image_client_pixel_size(&preview(480, 300), maximum, 192),
        Some(D2D_SIZE_U {
            width: 496,
            height: 428,
        })
    );
    assert_eq!(
        image_client_pixel_size(&preview(2, 1), maximum, 96),
        Some(D2D_SIZE_U {
            width: 166,
            height: 65,
        })
    );
}

#[test]
fn image_destination_preserves_aspect_ratio_without_upscaling() {
    let preview = ImagePreview {
        file_size: 1,
        last_write_time: 133_000_000_000_000_000,
        linked_content: false,
        first_frame_only: false,
        display_name: "wallpaper.jpg".to_owned(),
        format: ImageFormat::Jpeg,
        source_width: 960,
        source_height: 540,
        width: 960,
        height: 540,
        animation_source: None,
        premultiplied_bgra: vec![0; 960 * 540 * 4],
    };

    let at_100 = image_destination_rect(
        &preview,
        D2D_SIZE_U {
            width: 640,
            height: 480,
        },
        96,
    )
    .expect("the image should fit at 100 percent");
    assert!((at_100.left - 4.0).abs() < 0.01);
    assert!((at_100.top - 4.0).abs() < 0.01);
    assert!((at_100.right - 636.0).abs() < 0.01);
    assert!((at_100.bottom - 359.5).abs() < 0.01);

    let at_200 = image_destination_rect(
        &preview,
        D2D_SIZE_U {
            width: 1_280,
            height: 960,
        },
        192,
    )
    .expect("the image should fit at 200 percent");
    assert!((at_200.left - 80.0).abs() < 0.01);
    assert!((at_200.top - 4.0).abs() < 0.01);
    assert!((at_200.right - 560.0).abs() < 0.01);
    assert!((at_200.bottom - 274.0).abs() < 0.01);
}

#[test]
fn colorref_conversion_preserves_windows_channel_order() {
    let color = color_from_colorref(0x00_33_22_11);
    assert!((color.r - 0x11 as f32 / 255.0).abs() < f32::EPSILON);
    assert!((color.g - 0x22 as f32 / 255.0).abs() < f32::EPSILON);
    assert!((color.b - 0x33 as f32 / 255.0).abs() < f32::EPSILON);
    assert_eq!(color.a, 1.0);
}

#[test]
#[ignore = "requires CURSORPEEK_TEST_VIDEO pointing to a local playable supported video"]
fn native_video_player_loads_asynchronously_and_stops_with_the_preview() {
    let path = PathBuf::from(
        env::var_os("CURSORPEEK_TEST_VIDEO")
            .expect("CURSORPEEK_TEST_VIDEO must point to a local playable supported video"),
    );
    let _apartment = ComApartment::initialize(ApartmentKind::SingleThreaded)
        .expect("the test thread should initialize COM");
    let window = PreviewWindow::create().expect("the preview window should be created");
    let preview = crate::video::preview_path(&path)
        .expect("the worker should validate the local video fixture");
    window
        .show_video_at(
            PhysicalScreenPoint::new(100, 100),
            PreviewSize::new(480, 360),
            preview.clone(),
            false,
            0,
            |_| {},
        )
        .expect("MFPlay should queue the local video");
    // SAFETY: Loading reserves a hidden live window and returns before native decoding.
    assert!(!unsafe { IsWindowVisible(window.handle()).as_bool() });
    pump_video_until_visible(&window);
    // SAFETY: Readiness reveals the live preview on its owning thread.
    assert!(unsafe { IsWindowVisible(window.handle()).as_bool() });
    let video_surface = window
        .video_player
        .borrow()
        .as_ref()
        .expect("the player should be retained while visible")
        .player
        .as_ref()
        .expect("the ready load should retain its player")
        .video_window
        .hwnd;
    window.hide().expect("hiding should stop native playback");
    // SAFETY: The captured HWND belonged to the video child and should now be stale.
    assert!(!unsafe { IsWindow(Some(video_surface)).as_bool() });
    window
        .show_image_at(
            PhysicalScreenPoint::new(100, 100),
            PreviewSize::new(480, 360),
            image_preview(),
        )
        .expect("an image should render after the video surface is destroyed");
    window.hide().expect("the image preview should hide");
    window
        .show_video_at(
            PhysicalScreenPoint::new(100, 100),
            PreviewSize::new(480, 360),
            preview.clone(),
            false,
            0,
            |_| {},
        )
        .expect("the same video should start again");
    pump_video_until_visible(&window);
    // SAFETY: Readiness reveals the live preview on its owning thread.
    assert!(unsafe { IsWindowVisible(window.handle()).as_bool() });
    window.hide().expect("the repeated preview should hide");

    window
        .show_video_at(
            PhysicalScreenPoint::new(100, 100),
            PreviewSize::new(480, 360),
            preview,
            false,
            0,
            |_| {},
        )
        .expect("another load should queue");
    window
        .hide()
        .expect("a pending load should cancel immediately");
    for _ in 0..30 {
        pump_video_messages();
        window
            .advance_video()
            .expect("cancelled playback should stay idle");
        assert!(window.video_player.borrow().is_none());
        // SAFETY: The cancelled preview HWND remains live and must never be revealed by late work.
        assert!(!unsafe { IsWindowVisible(window.handle()).as_bool() });
        thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn pump_video_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let mut message = MSG::default();
    // SAFETY: Writable message storage is retained while this test services its UI thread.
    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
        // SAFETY: Each message was just removed from this thread's queue.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

fn pump_video_until_visible(window: &PreviewWindow) {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        pump_video_messages();
        window
            .advance_video()
            .expect("asynchronous playback should become ready");
        // SAFETY: The window remains live throughout this loop.
        if unsafe { IsWindowVisible(window.handle()).as_bool() } {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "video readiness should be bounded"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn media_foundation_receives_an_ordinary_absolute_dos_path() {
    let converted = media_foundation_path(
        &r"\\?\C:\Video\sample.mp4"
            .encode_utf16()
            .collect::<Vec<_>>(),
    )
    .expect("the worker's canonical drive path should convert");
    assert_eq!(
        String::from_utf16(&converted).unwrap(),
        "C:\\Video\\sample.mp4\0"
    );
    assert!(
        media_foundation_path(&r"\\server\share\a.mp4".encode_utf16().collect::<Vec<_>>()).is_err()
    );
}
