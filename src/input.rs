//! Reader commands, rebindable keyboard shortcuts, tap zones and gamepad buttons.

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::sync::mpsc::{Receiver, channel};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum Cmd {
    Next,
    Prev,
    First,
    Last,
    ScrollUp,
    ScrollDown,
    NextChapter,
    PrevChapter,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Bookmark,
    ToggleUi,
    Fullscreen,
    CycleLayout,
    CycleFit,
    MangaMode,
    Colorize,
    NextTab,
    PrevTab,
    CloseTab,
    Back,
    Nothing,
}

impl Cmd {
    pub const ALL: [Cmd; 22] = [
        Cmd::Next,
        Cmd::Prev,
        Cmd::First,
        Cmd::Last,
        Cmd::ScrollUp,
        Cmd::ScrollDown,
        Cmd::NextChapter,
        Cmd::PrevChapter,
        Cmd::ZoomIn,
        Cmd::ZoomOut,
        Cmd::ZoomReset,
        Cmd::Bookmark,
        Cmd::ToggleUi,
        Cmd::Fullscreen,
        Cmd::CycleLayout,
        Cmd::CycleFit,
        Cmd::MangaMode,
        Cmd::Colorize,
        Cmd::NextTab,
        Cmd::PrevTab,
        Cmd::CloseTab,
        Cmd::Back,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Cmd::Next => "Next page",
            Cmd::Prev => "Previous page",
            Cmd::First => "First page",
            Cmd::Last => "Last page",
            Cmd::ScrollUp => "Scroll up",
            Cmd::ScrollDown => "Scroll down",
            Cmd::NextChapter => "Next chapter",
            Cmd::PrevChapter => "Previous chapter",
            Cmd::ZoomIn => "Zoom in",
            Cmd::ZoomOut => "Zoom out",
            Cmd::ZoomReset => "Reset zoom",
            Cmd::Bookmark => "Toggle bookmark",
            Cmd::ToggleUi => "Show/hide toolbars",
            Cmd::Fullscreen => "Fullscreen",
            Cmd::CycleLayout => "Change page layout",
            Cmd::CycleFit => "Change fit mode",
            Cmd::MangaMode => "Manga (right-to-left) mode",
            Cmd::Colorize => "AI colorize",
            Cmd::NextTab => "Next tab",
            Cmd::PrevTab => "Previous tab",
            Cmd::CloseTab => "Close tab",
            Cmd::Back => "Back to library",
            Cmd::Nothing => "Nothing",
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Keymap {
    /// Shortcut text like "Ctrl+ArrowRight", one entry per binding.
    pub keys: Vec<(Cmd, String)>,
    /// Click zones: left, middle, right third of the page.
    pub taps: [Cmd; 3],
}

impl Default for Keymap {
    fn default() -> Self {
        use Cmd::*;
        let keys = [
            (Next, "ArrowRight"),
            (Next, "PageDown"),
            (Next, "Space"),
            (Prev, "ArrowLeft"),
            (Prev, "PageUp"),
            (Prev, "Shift+Space"),
            (First, "Home"),
            (Last, "End"),
            (ScrollUp, "ArrowUp"),
            (ScrollDown, "ArrowDown"),
            (NextChapter, "Ctrl+ArrowRight"),
            (PrevChapter, "Ctrl+ArrowLeft"),
            (ZoomIn, "Plus"),
            (ZoomIn, "Equals"),
            (ZoomOut, "Minus"),
            (ZoomReset, "0"),
            (Bookmark, "B"),
            (ToggleUi, "Tab"),
            (Fullscreen, "F11"),
            (Fullscreen, "F"),
            (CycleLayout, "L"),
            (CycleFit, "W"),
            (MangaMode, "M"),
            (Colorize, "C"),
            (NextTab, "Ctrl+Tab"),
            (PrevTab, "Ctrl+Shift+Tab"),
            (CloseTab, "Ctrl+W"),
            (Back, "Escape"),
            (Back, "Backspace"),
        ];
        Keymap { keys: keys.into_iter().map(|(c, k)| (c, k.to_string())).collect(), taps: [Prev, ToggleUi, Next] }
    }
}

/// A saved binding in the exact form `shortcut_text` produces for a key press.
/// egui accepts several names per key ("ArrowRight" and "Right"), so both sides are normalized.
fn canonical(binding: &str) -> Option<String> {
    let (mods, key) = match binding.rsplit_once('+') {
        Some((m, "")) => (m.strip_suffix('+').unwrap_or(m), "+"), // "Ctrl++"
        Some((m, k)) => (m, k),
        None => ("", binding),
    };
    let mut m = egui::Modifiers::default();
    for part in mods.split('+').filter(|p| !p.is_empty()) {
        match part {
            "Ctrl" => m.ctrl = true,
            "Shift" => m.shift = true,
            "Alt" => m.alt = true,
            _ => return None,
        }
    }
    Some(shortcut_text(egui::Key::from_name(key)?, m))
}

pub fn shortcut_text(key: egui::Key, m: egui::Modifiers) -> String {
    let mut s = String::new();
    if m.ctrl || m.command {
        s += "Ctrl+";
    }
    if m.shift {
        s += "Shift+";
    }
    if m.alt {
        s += "Alt+";
    }
    s + key.name()
}

impl Keymap {
    /// Commands triggered by this frame's key presses. `flip` swaps the left/right arrows for right-to-left reading.
    pub fn pressed(&self, ctx: &egui::Context, flip: bool) -> Vec<Cmd> {
        ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Key { key, pressed: true, modifiers, .. } => {
                        let key = match (flip, *key) {
                            (true, egui::Key::ArrowLeft) => egui::Key::ArrowRight,
                            (true, egui::Key::ArrowRight) => egui::Key::ArrowLeft,
                            (_, k) => k,
                        };
                        Some(shortcut_text(key, *modifiers))
                    }
                    _ => None,
                })
                .flat_map(|t| self.commands_for(&t))
                .collect()
        })
    }

    /// Commands bound to a pressed key, given as `shortcut_text`.
    fn commands_for(&self, pressed: &str) -> Vec<Cmd> {
        self.keys.iter().filter(|(_, k)| canonical(k).as_deref() == Some(pressed)).map(|(c, _)| *c).collect()
    }

    pub fn keys_for(&self, c: Cmd) -> Vec<String> {
        self.keys.iter().filter(|(x, _)| *x == c).map(|(_, k)| k.clone()).collect()
    }
}

/// Gamepad buttons → commands, read on a background thread.
/// shortcut: the button layout is fixed (shown in Settings); make it rebindable if anyone asks.
pub const PAD: &[(gilrs::Button, Cmd, &str)] = &[
    (gilrs::Button::DPadRight, Cmd::Next, "D-pad right"),
    (gilrs::Button::RightTrigger, Cmd::Next, "Right bumper"),
    (gilrs::Button::DPadLeft, Cmd::Prev, "D-pad left"),
    (gilrs::Button::LeftTrigger, Cmd::Prev, "Left bumper"),
    (gilrs::Button::DPadUp, Cmd::ScrollUp, "D-pad up"),
    (gilrs::Button::DPadDown, Cmd::ScrollDown, "D-pad down"),
    (gilrs::Button::RightTrigger2, Cmd::NextChapter, "Right trigger"),
    (gilrs::Button::LeftTrigger2, Cmd::PrevChapter, "Left trigger"),
    (gilrs::Button::North, Cmd::Bookmark, "Y / Triangle"),
    (gilrs::Button::West, Cmd::ToggleUi, "X / Square"),
    (gilrs::Button::East, Cmd::Back, "B / Circle"),
    (gilrs::Button::Start, Cmd::Fullscreen, "Start"),
    (gilrs::Button::Select, Cmd::CycleLayout, "Back / Select"),
];

pub fn gamepad(ctx: &egui::Context) -> Receiver<Cmd> {
    let (tx, rx) = channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let Ok(mut g) = gilrs::Gilrs::new() else { return };
        loop {
            while let Some(ev) = g.next_event_blocking(None) {
                if let gilrs::EventType::ButtonPressed(b, _) = ev.event
                    && let Some((_, c, _)) = PAD.iter().find(|(pb, _, _)| *pb == b)
                {
                    if tx.send(*c).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_names_round_trip() {
        let m = egui::Modifiers { ctrl: true, shift: true, ..Default::default() };
        assert_eq!(shortcut_text(egui::Key::Tab, m), "Ctrl+Shift+Tab");
        // Every default binding must name a real key, or it could never fire.
        for (_, k) in Keymap::default().keys {
            let name = k.rsplit('+').next().unwrap();
            let name = if name.is_empty() { "+" } else { name };
            assert!(egui::Key::from_name(name).is_some(), "unknown key {k}");
        }
    }

    #[test]
    fn key_presses_find_their_commands() {
        let km = Keymap::default();
        let none = egui::Modifiers::default();
        let ctrl = egui::Modifiers { ctrl: true, ..Default::default() };
        let shift = egui::Modifiers { shift: true, ..Default::default() };
        assert_eq!(km.commands_for(&shortcut_text(egui::Key::ArrowRight, none)), [Cmd::Next]);
        assert_eq!(km.commands_for(&shortcut_text(egui::Key::ArrowLeft, none)), [Cmd::Prev]);
        assert_eq!(km.commands_for(&shortcut_text(egui::Key::Space, none)), [Cmd::Next]);
        assert_eq!(km.commands_for(&shortcut_text(egui::Key::Space, shift)), [Cmd::Prev]);
        assert_eq!(km.commands_for(&shortcut_text(egui::Key::ArrowRight, ctrl)), [Cmd::NextChapter]);
        // Every default binding must be reachable by some key press.
        for (c, k) in &km.keys {
            let t = canonical(k).unwrap_or_else(|| panic!("binding {k} never fires"));
            assert!(km.commands_for(&t).contains(c), "{k}");
        }
    }
}
