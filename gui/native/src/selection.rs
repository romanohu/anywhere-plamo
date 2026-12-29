//! Read the selection before bringing our window to the foreground.
//! On macOS, inaccessible selections fall back to Copy with clipboard restoration.

#[cfg(target_os = "macos")]
#[path = "selection_copy.rs"]
mod copy;

#[cfg(target_os = "linux")]
#[path = "selection_x11.rs"]
mod x11;

#[cfg(windows)]
#[path = "selection_windows.rs"]
mod windows;

const UNAVAILABLE: &str = "選択した文字を取得できませんでした。文章を選択して、もう一度ショートカットを押してください。対応しないアプリでは、コピーして「貼り付け」を使えます。";
const TOO_LONG: &str = "一度に翻訳できるのは12,000文字までです。文章を短く分けてください。";

pub fn read() -> Result<String, String> {
    validate(read_platform()?)
}

fn validate(text: String) -> Result<String, String> {
    if text.encode_utf16().count() > crate::protocol::MAX_CHARACTERS {
        return Err(TOO_LONG.into());
    }
    if !has_text(&text) {
        return Err(UNAVAILABLE.into());
    }
    Ok(text)
}

fn has_text(text: &str) -> bool {
    // Web editors use zero-width placeholders and embedded-object markers.
    text.chars()
        .any(|ch| !ch.is_whitespace() && !matches!(ch, '\u{200b}' | '\u{feff}' | '\u{fffc}'))
}

#[cfg(target_os = "linux")]
fn read_platform() -> Result<String, String> {
    use arboard::{Clipboard, GetExtLinux, LinuxClipboardKind};

    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|session| session == "wayland")
    {
        use wl_clipboard_rs::paste::{get_contents, ClipboardType, MimeType, Seat};

        // Do not fall back to an unrelated, potentially stale XWayland selection.
        let (pipe, _) = get_contents(ClipboardType::Primary, Seat::Unspecified, MimeType::Text)
            .map_err(|_| UNAVAILABLE.to_owned())?;
        return read_pipe(pipe, std::time::Duration::from_secs(2));
    }

    if let Some(result) = x11::browser_copy() {
        return result;
    }

    // arboard bounds an X11 owner's response and incremental-transfer inactivity.
    Clipboard::new()
        .and_then(|mut clipboard| {
            clipboard
                .get()
                .clipboard(LinuxClipboardKind::Primary)
                .text()
        })
        .map_err(|_| UNAVAILABLE.to_owned())
}

#[cfg(target_os = "linux")]
fn read_pipe(
    mut pipe: impl std::io::Read + std::os::fd::AsRawFd,
    timeout: std::time::Duration,
) -> Result<String, String> {
    use std::{io::ErrorKind, time::Instant};

    const TIMED_OUT: &str =
        "選択した文字の取得がタイムアウトしました。文章をコピーして「貼り付け」を使ってください。";
    let fd = pipe.as_raw_fd();
    // The descriptor stays owned by pipe; nonblocking reads ensure even a
    // source that keeps its pipe open cannot strand this worker after poll.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(UNAVAILABLE.into());
    }
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TIMED_OUT.into());
        }
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // poll borrows one live descriptor and never outlives this stack value.
        let ready = unsafe {
            libc::poll(
                &mut pollfd,
                1,
                remaining.as_millis().clamp(1, i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(UNAVAILABLE.into());
        }
        if ready == 0 {
            continue;
        }
        match pipe.read(&mut buffer) {
            Ok(0) => return String::from_utf8(bytes).map_err(|_| UNAVAILABLE.to_owned()),
            Ok(count) => {
                if bytes.len() + count > 4 * crate::protocol::MAX_CHARACTERS {
                    return Err(TOO_LONG.into());
                }
                bytes.extend_from_slice(&buffer[..count]);
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(_) => return Err(UNAVAILABLE.into()),
        }
    }
}

#[cfg(target_os = "macos")]
fn read_platform() -> Result<String, String> {
    macos::read()
}

#[cfg(windows)]
fn read_platform() -> Result<String, String> {
    windows::read()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn read_platform() -> Result<String, String> {
    Err(UNAVAILABLE.into())
}

#[cfg(target_os = "macos")]
mod macos {
    use core_foundation::{
        array::CFArray,
        base::{Boolean, CFType, CFTypeID, CFTypeRef, TCFType},
        boolean::CFBoolean,
        dictionary::{CFDictionary, CFDictionaryRef},
        number::CFNumber,
        string::{CFString, CFStringRef},
    };

    // ApplicationServices' AX objects are reference-counted Core Foundation types.
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> Boolean;
        fn AXUIElementCreateSystemWide() -> CFTypeRef;
        fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
        fn AXUIElementGetTypeID() -> CFTypeID;
        fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> i32;
        fn AXUIElementSetMessagingTimeout(element: CFTypeRef, timeout: f32) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: CFTypeRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> i32;
        fn AXUIElementCopyParameterizedAttributeValue(
            element: CFTypeRef,
            attribute: CFStringRef,
            parameter: CFTypeRef,
            value: *mut CFTypeRef,
        ) -> i32;
        fn AXUIElementPerformAction(element: CFTypeRef, action: CFStringRef) -> i32;
    }

    fn attribute(element: &CFType, name: &str) -> Result<CFType, String> {
        let name = CFString::new(name);
        let mut value = std::ptr::null();
        // Both inputs are live CF objects; a successful Copy transfers ownership.
        let result = unsafe {
            AXUIElementCopyAttributeValue(
                element.as_CFTypeRef(),
                name.as_concrete_TypeRef(),
                &mut value,
            )
        };
        if result != 0 || value.is_null() {
            return Err(super::UNAVAILABLE.into());
        }
        Ok(unsafe { CFType::wrap_under_create_rule(value) })
    }

    fn range_text(element: &CFType, range: &str, query: &str) -> Option<String> {
        let range = attribute(element, range).ok()?;
        let name = CFString::new(query);
        let mut value = std::ptr::null();
        // The opaque range comes from this same element. Copy owns its result.
        let result = unsafe {
            AXUIElementCopyParameterizedAttributeValue(
                element.as_CFTypeRef(),
                name.as_concrete_TypeRef(),
                range.as_CFTypeRef(),
                &mut value,
            )
        };
        if result != 0 || value.is_null() {
            return None;
        }
        unsafe { CFType::wrap_under_create_rule(value) }
            .downcast::<CFString>()
            .map(|text| text.to_string())
            .filter(|text| super::has_text(text))
    }

    fn selected_text(mut element: CFType) -> Option<String> {
        // A link or editor can have focus while the surrounding web area
        // owns the selection. Only walk the focused branch, never other tabs.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(350);
        for _ in 0..10 {
            if element.type_of() != unsafe { AXUIElementGetTypeID() }
                || std::time::Instant::now() >= deadline
            {
                break;
            }
            unsafe { AXUIElementSetMessagingTimeout(element.as_CFTypeRef(), 0.12) };
            let role = attribute(&element, "AXRole")
                .ok()
                .and_then(|role| role.downcast::<CFString>())
                .map(|role| role.to_string())
                .unwrap_or_default();
            if matches!(role.as_str(), "AXWindow" | "AXApplication") {
                break;
            }
            let text = attribute(&element, "AXSelectedText")
                .ok()
                .and_then(|value| value.downcast::<CFString>())
                .map(|value| value.to_string())
                .filter(|text| super::has_text(text))
                .or_else(|| {
                    range_text(
                        &element,
                        "AXSelectedTextMarkerRange",
                        "AXStringForTextMarkerRange",
                    )
                })
                .or_else(|| range_text(&element, "AXSelectedTextRange", "AXStringForRange"));
            if text.is_some() || role == "AXWebArea" {
                return text;
            }
            element = attribute(&element, "AXParent").ok()?;
        }
        None
    }

    fn frontmost_pid() -> Option<i32> {
        objc2_app_kit::NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| app.processIdentifier())
            .filter(|&pid| pid > 0)
    }

    fn application(pid: i32) -> Option<CFType> {
        let raw = unsafe { AXUIElementCreateApplication(pid) };
        (!raw.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(raw) })
    }

    fn read_selection(
        source_pid: i32,
        frontmost: impl Fn() -> Option<i32>,
        direct: impl FnOnce() -> Option<String>,
        fallback: impl FnOnce() -> Option<String>,
    ) -> Result<String, String> {
        let still_focused = || frontmost() == Some(source_pid);
        let mut text = direct();
        if !still_focused() {
            return Err(super::UNAVAILABLE.into());
        }
        if text.is_none() {
            text = fallback();
            if !still_focused() {
                return Err(super::UNAVAILABLE.into());
            }
        }
        match text {
            Some(text) => Ok(text),
            None => super::copy::read(source_pid, still_focused),
        }
    }

    pub(super) fn copy_menu_item(pid: i32) -> Option<CFType> {
        use std::{
            collections::VecDeque,
            time::{Duration, Instant},
        };

        let app = application(pid)?;
        // Menu lookup must not strand selection translation in an unresponsive app.
        unsafe { AXUIElementSetMessagingTimeout(app.as_CFTypeRef(), 0.15) };
        let deadline = Instant::now() + Duration::from_millis(500);
        let menu = attribute(&app, "AXMenuBar").ok()?;
        let mut pending = VecDeque::from([(menu, 0)]);
        let mut remaining = 256;
        while let Some((element, depth)) = pending.pop_front() {
            if Instant::now() >= deadline {
                break;
            }
            // AX menu modifiers are not CGEvent flags: zero means Command only.
            // Match the shortcut, so localized Copy titles work as well.
            let command = attribute(&element, "AXMenuItemCmdChar")
                .ok()
                .and_then(|value| value.downcast::<CFString>());
            if command.is_some_and(|value| value.to_string().eq_ignore_ascii_case("c")) {
                let modifiers = attribute(&element, "AXMenuItemCmdModifiers")
                    .ok()
                    .and_then(|value| value.downcast::<CFNumber>())
                    .and_then(|value| value.to_i64());
                let enabled = attribute(&element, "AXEnabled")
                    .ok()
                    .and_then(|value| value.downcast::<CFBoolean>());
                if modifiers == Some(0) && enabled.is_some_and(bool::from) {
                    return Some(element);
                }
            }
            if depth >= 4 || remaining == 0 {
                continue;
            }
            if let Some(children) = attribute(&element, "AXChildren")
                .ok()
                .and_then(|value| value.downcast::<CFArray>())
            {
                for child in children.iter().take(remaining) {
                    // AXChildren contains retained AX elements; the queue must
                    // keep its own reference after the array is released.
                    let child = unsafe { CFType::wrap_under_get_rule(*child) };
                    if child.type_of() == unsafe { AXUIElementGetTypeID() } {
                        pending.push_back((child, depth + 1));
                        remaining -= 1;
                    }
                }
            }
        }
        None
    }

    pub(super) fn press_copy_menu(item: &CFType) -> bool {
        let action = CFString::new("AXPress");
        unsafe { AXUIElementPerformAction(item.as_CFTypeRef(), action.as_concrete_TypeRef()) == 0 }
    }

    pub fn read() -> Result<String, String> {
        let options = CFDictionary::from_CFType_pairs(&[(
            CFString::new("AXTrustedCheckOptionPrompt"),
            CFBoolean::true_value(),
        )]);
        // Ask the OS for permission only when the user invokes selection translation.
        if unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) } == 0 {
            return Err("選択した文字を読むには、システム設定 → プライバシーとセキュリティ → アクセシビリティでAnywhere Plamoを許可してください。その後、元のアプリで文章を選択して再試行してください。".into());
        }
        let system = unsafe { AXUIElementCreateSystemWide() };
        if system.is_null() {
            return Err(super::UNAVAILABLE.into());
        }
        let system = unsafe { CFType::wrap_under_create_rule(system) };
        unsafe { AXUIElementSetMessagingTimeout(system.as_CFTypeRef(), 2.0) };
        // AXFocusedApplication can be unavailable even when the focused
        // control exposes a selection. Track the keyboard recipient separately.
        let source_pid = frontmost_pid().ok_or_else(|| super::UNAVAILABLE.to_owned())?;
        read_selection(
            source_pid,
            frontmost_pid,
            || {
                let focused = attribute(&system, "AXFocusedUIElement").ok()?;
                let mut pid = 0;
                if focused.type_of() != unsafe { AXUIElementGetTypeID() }
                    || unsafe { AXUIElementGetPid(focused.as_CFTypeRef(), &mut pid) } != 0
                    || pid != source_pid
                {
                    return None;
                }
                selected_text(focused)
            },
            || {
                let app = application(source_pid)?;
                unsafe { AXUIElementSetMessagingTimeout(app.as_CFTypeRef(), 0.35) };
                selected_text(attribute(&app, "AXFocusedUIElement").ok()?)
            },
        )
    }

    #[test]
    fn selection_survives_a_missing_system_focus_but_not_an_app_switch() {
        let read = |pid| read_selection(42, || pid, || None, || Some("selected text".into()));
        assert_eq!(read(Some(42)).as_deref(), Ok("selected text"));
        assert!(read(Some(43)).is_err());
        assert!(read(None).is_err());
        assert!(
            read_selection(42, || Some(43), || Some("stale".into()), || unreachable!()).is_err()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_placeholders_are_not_selections() {
        assert_eq!(
            validate(" \u{200b}\u{fffc}\u{feff}".into()),
            Err(UNAVAILABLE.into())
        );
        assert!(validate("日本\u{200b}語".into()).is_ok());
    }

    #[test]
    fn selection_limit_matches_the_utf16_input_limit() {
        assert!(validate("😀".repeat(crate::protocol::MAX_CHARACTERS / 2)).is_ok());
        assert_eq!(
            validate("😀".repeat(crate::protocol::MAX_CHARACTERS / 2 + 1)),
            Err(TOO_LONG.into())
        );
        assert_eq!(validate(" \n\t".into()), Err(UNAVAILABLE.into()));
    }

    #[cfg(target_os = "linux")]
    mod pipe {
        use super::*;
        use std::{
            io::{pipe, Write},
            time::{Duration, Instant},
        };

        #[test]
        fn preserves_utf8_split_across_reads() {
            let (reader, mut writer) = pipe().unwrap();
            let text = "日本語😀".repeat(2000);
            let bytes = text.clone().into_bytes();
            let source = std::thread::spawn(move || writer.write_all(&bytes).unwrap());
            assert_eq!(read_pipe(reader, Duration::from_secs(1)), Ok(text));
            source.join().unwrap();
        }

        #[test]
        fn rejects_oversized_transfers() {
            let (reader, mut writer) = pipe().unwrap();
            let source = std::thread::spawn(move || {
                writer
                    .write_all(&vec![b'a'; 4 * crate::protocol::MAX_CHARACTERS + 1])
                    .unwrap();
            });
            assert_eq!(
                read_pipe(reader, Duration::from_secs(1)),
                Err(TOO_LONG.into())
            );
            source.join().unwrap();
        }

        #[test]
        fn times_out_when_the_source_keeps_its_pipe_open() {
            let (reader, _writer) = pipe().unwrap();
            let started = Instant::now();
            let error = read_pipe(reader, Duration::from_millis(20)).unwrap_err();
            assert!(error.contains("タイムアウト"));
            assert!(started.elapsed() < Duration::from_secs(1));
        }

        #[test]
        fn arriving_bytes_do_not_extend_the_deadline() {
            let (reader, mut writer) = pipe().unwrap();
            let source = std::thread::spawn(move || {
                for _ in 0..200 {
                    if writer.write_all(b"a").is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            let started = Instant::now();
            let error = read_pipe(reader, Duration::from_millis(30)).unwrap_err();
            assert!(error.contains("タイムアウト"));
            assert!(started.elapsed() < Duration::from_secs(1));
            source.join().unwrap();
        }
    }
}
