use eframe::egui::{self, Key, PointerButton};
use ironrdp::input::{Database, MouseButton, Operation, Scancode, WheelRotations};
use ironrdp::pdu::input::fast_path::FastPathInputEvent;

/// Translates `egui` keyboard and mouse events into IronRDP `FastPathInputEvent`s.
pub struct InputTranslator {
    database: Database,
}

impl Default for InputTranslator {
    fn default() -> Self {
        Self {
            database: Database::new(),
        }
    }
}

impl InputTranslator {
    /// Translates cursor movement into FastPath mouse events.
    pub fn on_cursor_moved(&mut self, x: u16, y: u16) -> Vec<FastPathInputEvent> {
        self.apply_ops([Operation::MouseMove(ironrdp::input::MousePosition { x, y })])
    }

    /// Translates `egui::PointerButton` press/release into FastPath mouse events.
    pub fn on_mouse_button(
        &mut self,
        button: PointerButton,
        pressed: bool,
    ) -> Vec<FastPathInputEvent> {
        let Some(rdp_button) = map_mouse_button(button) else {
            return Vec::new();
        };
        let op = if pressed {
            Operation::MouseButtonPressed(rdp_button)
        } else {
            Operation::MouseButtonReleased(rdp_button)
        };
        self.apply_ops([op])
    }

    /// Translates `egui::MouseWheel` scroll deltas into FastPath wheel events.
    pub fn on_mouse_wheel(&mut self, delta: egui::Vec2) -> Vec<FastPathInputEvent> {
        let (is_vertical, amount) = if delta.y.abs() >= delta.x.abs() {
            (true, (delta.y * 3.0).round().clamp(-32768.0, 32767.0) as i16)
        } else {
            (false, (delta.x * 3.0).round().clamp(-32768.0, 32767.0) as i16)
        };

        if amount == 0 {
            return Vec::new();
        }

        self.apply_ops([Operation::WheelRotations(WheelRotations {
            is_vertical,
            rotation_units: amount,
        })])
    }

    /// Translates `egui::Key` press/release into XT Set-1 scancodes.
    pub fn on_key(&mut self, key: Key, pressed: bool) -> Vec<FastPathInputEvent> {
        let Some(scancode) = map_egui_key_to_scancode(key) else {
            return Vec::new();
        };
        let op = if pressed {
            Operation::KeyPressed(scancode)
        } else {
            Operation::KeyReleased(scancode)
        };
        self.apply_ops([op])
    }

    /// Translates modifier key state changes (Shift, Ctrl, Alt, Command/Win) into scancodes.
    pub fn on_modifier(&mut self, scancode: Scancode, pressed: bool) -> Vec<FastPathInputEvent> {
        let op = if pressed {
            Operation::KeyPressed(scancode)
        } else {
            Operation::KeyReleased(scancode)
        };
        self.apply_ops([op])
    }

    /// Releases every key and mouse button currently held inside IronRDP's input database.
    pub fn release_all(&mut self) -> Vec<FastPathInputEvent> {
        self.database.release_all().into_vec()
    }

    fn apply_ops(&mut self, ops: impl IntoIterator<Item = Operation>) -> Vec<FastPathInputEvent> {
        self.database.apply(ops).into_vec()
    }
}

fn map_mouse_button(button: PointerButton) -> Option<MouseButton> {
    match button {
        PointerButton::Primary => Some(MouseButton::Left),
        PointerButton::Secondary => Some(MouseButton::Right),
        PointerButton::Middle => Some(MouseButton::Middle),
        PointerButton::Extra1 => Some(MouseButton::X1),
        PointerButton::Extra2 => Some(MouseButton::X2),
    }
}

/// Maps `egui::Key` to XT Set-1 scancodes (`Scancode::from_u8(extended, code)`).
fn map_egui_key_to_scancode(key: Key) -> Option<Scancode> {
    let (extended, sc) = match key {
        Key::Escape => (false, 0x01),
        Key::Num1 => (false, 0x02),
        Key::Num2 => (false, 0x03),
        Key::Num3 => (false, 0x04),
        Key::Num4 => (false, 0x05),
        Key::Num5 => (false, 0x06),
        Key::Num6 => (false, 0x07),
        Key::Num7 => (false, 0x08),
        Key::Num8 => (false, 0x09),
        Key::Num9 => (false, 0x0A),
        Key::Num0 => (false, 0x0B),
        Key::Minus => (false, 0x0C),
        Key::Equals => (false, 0x0D),
        Key::Backspace => (false, 0x0E),
        Key::Tab => (false, 0x0F),
        Key::Q => (false, 0x10),
        Key::W => (false, 0x11),
        Key::E => (false, 0x12),
        Key::R => (false, 0x13),
        Key::T => (false, 0x14),
        Key::Y => (false, 0x15),
        Key::U => (false, 0x16),
        Key::I => (false, 0x17),
        Key::O => (false, 0x18),
        Key::P => (false, 0x19),
        Key::OpenBracket => (false, 0x1A),
        Key::CloseBracket => (false, 0x1B),
        Key::Enter => (false, 0x1C),
        Key::A => (false, 0x1E),
        Key::S => (false, 0x1F),
        Key::D => (false, 0x20),
        Key::F => (false, 0x21),
        Key::G => (false, 0x22),
        Key::H => (false, 0x23),
        Key::J => (false, 0x24),
        Key::K => (false, 0x25),
        Key::L => (false, 0x26),
        Key::Semicolon => (false, 0x27),
        Key::Quote => (false, 0x28),
        Key::Backtick => (false, 0x29),
        Key::Backslash => (false, 0x2B),
        Key::Z => (false, 0x2C),
        Key::X => (false, 0x2D),
        Key::C => (false, 0x2E),
        Key::V => (false, 0x2F),
        Key::B => (false, 0x30),
        Key::N => (false, 0x31),
        Key::M => (false, 0x32),
        Key::Comma => (false, 0x33),
        Key::Period => (false, 0x34),
        Key::Slash | Key::Questionmark => (false, 0x35),
        Key::Plus => (false, 0x0D),
        Key::Colon => (false, 0x27),
        Key::Pipe => (false, 0x2B),
        Key::OpenCurlyBracket => (false, 0x1A),
        Key::CloseCurlyBracket => (false, 0x1B),
        Key::Exclamationmark => (false, 0x02),
        Key::Space => (false, 0x39),
        Key::F1 => (false, 0x3B),
        Key::F2 => (false, 0x3C),
        Key::F3 => (false, 0x3D),
        Key::F4 => (false, 0x3E),
        Key::F5 => (false, 0x3F),
        Key::F6 => (false, 0x40),
        Key::F7 => (false, 0x41),
        Key::F8 => (false, 0x42),
        Key::F9 => (false, 0x43),
        Key::F10 => (false, 0x44),
        Key::F11 => (false, 0x57),
        Key::F12 => (false, 0x58),
        Key::F13 => (false, 0x64),
        Key::F14 => (false, 0x65),
        Key::F15 => (false, 0x66),
        Key::F16 => (false, 0x67),
        Key::F17 => (false, 0x68),
        Key::F18 => (false, 0x69),
        Key::F19 => (false, 0x6A),
        Key::F20 => (false, 0x6B),
        Key::Home => (true, 0x47),
        Key::ArrowUp => (true, 0x48),
        Key::PageUp => (true, 0x49),
        Key::ArrowLeft => (true, 0x4B),
        Key::ArrowRight => (true, 0x4D),
        Key::End => (true, 0x4F),
        Key::ArrowDown => (true, 0x50),
        Key::PageDown => (true, 0x51),
        Key::Insert => (true, 0x52),
        Key::Delete => (true, 0x53),
        _ => return None,
    };

    Some(Scancode::from_u8(extended, sc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_mouse_and_keyboard_events() {
        let mut translator = InputTranslator::default();

        let move_events = translator.on_cursor_moved(100, 200);
        assert_eq!(move_events.len(), 1);

        let click_events = translator.on_mouse_button(PointerButton::Primary, true);
        assert_eq!(click_events.len(), 1);

        let key_events = translator.on_key(Key::A, true);
        assert_eq!(key_events.len(), 1);
    }
}
