//! Chromium can retain an earlier PRIMARY when a page selects text from JS.
//! Ask the focused browser for a fresh Copy without sending keys to terminals.
use arboard::Clipboard;
use std::time::{Duration, Instant};
use x11rb::{
    connection::Connection,
    protocol::{
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::*,
        Event,
    },
    CURRENT_TIME, NONE,
};

fn property(conn: &impl Connection, window: Window, board: Atom, name: &[u8]) -> Option<Vec<u32>> {
    let target = conn.intern_atom(false, name).ok()?.reply().ok()?.atom;
    conn.convert_selection(window, board, target, target, CURRENT_TIME)
        .ok()?;
    conn.flush().ok()?;
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        if let Some(Event::SelectionNotify(event)) = conn.poll_for_event().ok()? {
            if event.property != target || event.selection != board {
                return None;
            }
            let data = conn
                .get_property(true, window, target, AtomEnum::ANY, 0, 64)
                .ok()?
                .reply()
                .ok()?;
            if data.bytes_after != 0 {
                return None;
            }
            return Some(data.value32()?.collect());
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    None
}

// Only replace clipboard contents that we can restore in full. In particular,
// leave files, images, rich content and password-manager markers untouched.
fn plain_text(conn: &impl Connection, window: Window, board: Atom) -> Option<bool> {
    for atom in property(conn, window, board, b"TARGETS")? {
        let name = conn.get_atom_name(atom).ok()?.reply().ok()?.name;
        if !matches!(
            name.as_slice(),
            b"TARGETS"
                | b"SAVE_TARGETS"
                | b"MULTIPLE"
                | b"TIMESTAMP"
                | b"STRING"
                | b"TEXT"
                | b"UTF8_STRING"
                | b"COMPOUND_TEXT"
                | b"text/plain"
                | b"text/plain;charset=utf-8"
                | b"text/plain;charset=UTF-8"
        ) {
            return Some(false);
        }
    }
    Some(true)
}

// Closing a tab need not release PRIMARY. Remember only its X11 ownership
// timestamp, never its contents, so a failed Copy cannot replay the last tab.
fn fresh_primary(conn: &impl Connection, requestor: Window, window: Window) -> Option<bool> {
    use std::sync::Mutex;
    static LAST: Mutex<Option<(Window, Timestamp)>> = Mutex::new(None);
    let primary = AtomEnum::PRIMARY.into();
    let owner = conn.get_selection_owner(primary).ok()?.reply().ok()?.owner;
    if owner == NONE || (owner ^ window) & !conn.setup().resource_id_mask != 0 {
        return Some(false);
    }
    let stamp = *property(conn, requestor, primary, b"TIMESTAMP")?.first()?;
    let generation = (owner, stamp);
    Some(LAST.lock().ok()?.replace(generation) != Some(generation))
}

pub fn browser_copy() -> Option<Result<String, String>> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let focus = || Some(conn.get_input_focus().ok()?.reply().ok()?.focus);
    let window = focus()?;
    let class = conn
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 128)
        .ok()?
        .reply()
        .ok()?;
    let name = class.value.split(|&c| c == 0).nth(1)?;
    if !matches!(
        name.to_ascii_lowercase().as_slice(),
        b"google-chrome"
            | b"google-chrome-for-testing"
            | b"chromium"
            | b"chromium-browser"
            | b"brave-browser"
            | b"microsoft-edge"
    ) {
        return None;
    }
    let root = conn.setup().roots[screen].root;
    let requestor = conn.generate_id().ok()?;
    conn.create_window(
        0,
        requestor,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new(),
    )
    .ok()?;
    let board = conn
        .intern_atom(false, b"CLIPBOARD")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let owner = || Some(conn.get_selection_owner(board).ok()?.reply().ok()?.owner);
    let unavailable = || Some(Err(super::UNAVAILABLE.into()));
    let fallback = || {
        if fresh_primary(&conn, requestor, window) == Some(true) && focus() == Some(window) {
            None
        } else {
            unavailable()
        }
    };
    let previous = owner()?;
    let mut clipboard = Clipboard::new().ok()?;
    let saved = if previous == NONE {
        None
    } else {
        if plain_text(&conn, requestor, board) != Some(true) {
            return fallback();
        }
        Some(clipboard.get_text().ok()?)
    };
    let first = conn.setup().min_keycode;
    let keys = conn
        .get_keyboard_mapping(first, conn.setup().max_keycode - first + 1)
        .ok()?
        .reply()
        .ok()?;
    let insert = keys
        .keysyms
        .chunks(keys.keysyms_per_keycode as usize)
        .position(|row| row.first() == Some(&0xff63))?;
    conn.xfixes_query_version(5, 0).ok()?.reply().ok()?;
    conn.xfixes_select_selection_input(requestor, board, SelectionEventMask::SET_SELECTION_OWNER)
        .ok()?
        .check()
        .ok()?;
    // Some editors replace their selection asynchronously. Retry once if
    // Copy returned no text and the user hasn't moved on to another window.
    let mut expected = previous;
    let mut copied = false;
    for timeout in [210, 400] {
        if focus() != Some(window) || owner() != Some(expected) {
            return unavailable();
        }
        // Send Ctrl+Insert to this window only, with no changes to physical modifiers.
        for response_type in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            let event = KeyPressEvent {
                response_type,
                detail: first + insert as u8,
                sequence: 0,
                time: CURRENT_TIME,
                root,
                event: window,
                child: NONE,
                root_x: 0,
                root_y: 0,
                event_x: 0,
                event_y: 0,
                state: KeyButMask::CONTROL,
                same_screen: true,
            };
            conn.send_event(false, window, EventMask::NO_EVENT, event)
                .ok()?;
        }
        conn.flush().ok()?;
        let deadline = Instant::now() + Duration::from_millis(timeout);
        while Instant::now() < deadline {
            if let Ok(Some(Event::XfixesSelectionNotify(change))) = conn.poll_for_event() {
                // Only accept ownership by the same X client as the focused window.
                if (change.owner ^ window) & !conn.setup().resource_id_mask != 0 {
                    return unavailable();
                }
                let text = clipboard
                    .get_text()
                    .map_err(|_| super::UNAVAILABLE.to_owned());
                if owner() != Some(change.owner) || !matches!(conn.poll_for_event(), Ok(None)) {
                    return unavailable();
                }
                let restored = match &saved {
                    Some(value) => clipboard.set_text(value.as_str()),
                    None => clipboard.clear(),
                };
                if restored.is_err() || focus() != Some(window) {
                    return unavailable();
                }
                if text.as_ref().is_ok_and(|value| super::has_text(value)) {
                    fresh_primary(&conn, requestor, window);
                    return Some(text);
                }
                // Consume the ownership notification from our own restoration
                // before waiting for a new browser event on the retry.
                copied = true;
                expected = owner()?;
                if !matches!(conn.poll_for_event(), Ok(Some(Event::XfixesSelectionNotify(e))) if e.owner == expected)
                {
                    return unavailable();
                }
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    // Chrome's built-in PDF viewer publishes PRIMARY but can ignore
    // Ctrl+Insert. Only allow that fallback for the same browser client.
    if copied {
        unavailable()
    } else {
        fallback()
    }
}
