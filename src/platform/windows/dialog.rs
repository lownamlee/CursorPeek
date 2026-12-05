use windows::{
    Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO,
        MESSAGEBOX_RESULT, MESSAGEBOX_STYLE, MessageBoxW,
    },
    core::PCWSTR,
};

pub(crate) fn show_information(title: &str, message: &str) {
    show(title, message, MB_OK | MB_ICONINFORMATION);
}

pub(crate) fn show_error(title: &str, message: &str) {
    show(title, message, MB_OK | MB_ICONERROR);
}

pub(crate) fn confirm_settings_recovery(error: &str) -> bool {
    let message = format!(
        "CursorPeek cannot use its settings:\n\n{error}\n\nStart with default settings?\n\n\
         Yes preserves the original file beside config.ini as config.ini.invalid (or a numbered \
         backup), then saves defaults. No exits without changing the file."
    );
    show(
        "CursorPeek settings recovery",
        &message,
        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
    ) == IDYES
}

fn show(title: &str, message: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let title = wide_z(title);
    let message = wide_z(message);
    // SAFETY: Both strings are terminated and remain alive for this synchronous call. A null owner
    // is appropriate before the application's hidden coordinator window exists.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            style,
        )
    }
}

fn wide_z(value: &str) -> Vec<u16> {
    value
        .chars()
        .map(|scalar| if scalar == '\0' { '\u{fffd}' } else { scalar })
        .collect::<String>()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::wide_z;

    #[test]
    fn dialog_text_is_terminated_and_cannot_be_truncated_by_an_embedded_null() {
        assert_eq!(
            wide_z("Cursor\0Peek"),
            [
                'C' as u16, 'u' as u16, 'r' as u16, 's' as u16, 'o' as u16, 'r' as u16, 0xfffd,
                'P' as u16, 'e' as u16, 'e' as u16, 'k' as u16, 0,
            ]
        );
    }
}
